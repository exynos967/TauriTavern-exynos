use serde_json::{Map, Value, json};

use crate::errors::ApplicationError;
use crate::services::agent_tools::common::{
    ToolStepError, ensure_only_args, optional_usize_arg, required_trimmed_string_arg,
};
use crate::services::agent_tools::dispatcher::AgentToolEffect;
use crate::services::agent_tools::session::AgentToolSession;
use crate::services::world_info_engine_service::{
    MAX_CATALOG_PAGE_LIMIT, MAX_SEARCH_TOP_K, MAX_WORLDINFO_ENTRIES_PER_READ, WorldCatalogQuery,
    WorldEntryReadSpec, WorldInfoEngineService,
};
use tt_contracts::world_info::WorldInfoSearchMode;
use tt_domain::models::agent::AgentToolResult;
use tt_domain::models::tool::ToolInvocation;
use tt_ports::repositories::vector_repository::LocalEmbeddingModel;

const DEFAULT_CATALOG_LIMIT: usize = 50;
const DEFAULT_SEARCH_TOP_K: usize = 8;

pub(in crate::services::agent_tools) async fn list_catalog(
    engine: &WorldInfoEngineService,
    session: &AgentToolSession,
    call: &ToolInvocation,
    args: &Map<String, Value>,
) -> Result<(AgentToolResult, AgentToolEffect), ToolStepError> {
    ensure_only_args(args, &["book", "scope", "filter", "offset", "limit"])
        .map_err(ToolStepError::invalid_args)?;

    let book = match args.get("book") {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(ToolStepError::invalid_args("book cannot be empty"));
            }
            Some(trimmed)
        }
        Some(Value::Null) | None => None,
        Some(_) => return Err(ToolStepError::invalid_args("book must be a string")),
    };

    let scope_all = match args.get("scope") {
        Some(Value::String(s)) => match s.as_str() {
            "active" => false,
            "all" => true,
            other => {
                return Err(ToolStepError::invalid_args(format!(
                    "scope must be `active` or `all`, got `{other}`"
                )));
            }
        },
        Some(Value::Null) | None => false,
        Some(_) => return Err(ToolStepError::invalid_args("scope must be a string")),
    };

    let filter = match args.get("filter") {
        Some(Value::String(s)) => match s.as_str() {
            "all" | "constant" | "activated" => s.as_str(),
            other => {
                return Err(ToolStepError::invalid_args(format!(
                    "filter must be `all`, `constant`, or `activated`, got `{other}`"
                )));
            }
        },
        Some(Value::Null) | None => "all",
        Some(_) => return Err(ToolStepError::invalid_args("filter must be a string")),
    };

    let offset = optional_usize_arg(args, "offset")
        .map_err(ToolStepError::invalid_args)?
        .unwrap_or(0);
    let limit = optional_usize_arg(args, "limit")
        .map_err(ToolStepError::invalid_args)?
        .unwrap_or(DEFAULT_CATALOG_LIMIT);
    if limit == 0 || limit > MAX_CATALOG_PAGE_LIMIT {
        return Err(ToolStepError::invalid_args(format!(
            "limit must be between 1 and {MAX_CATALOG_PAGE_LIMIT}"
        )));
    }

    let active_books = if session.active_world_books.is_empty() {
        None
    } else {
        Some(session.active_world_books.as_slice())
    };
    let page = engine
        .list_catalog(WorldCatalogQuery {
            book,
            active_books,
            scope_all,
            filter,
            activated_refs: &session.activated_worldinfo_refs,
            offset,
            limit,
        })
        .await?;

    let mut content = if page.items.is_empty() {
        format!(
            "No World Info catalog entries matched (total={}, offset={}, filter={}).",
            page.total, page.offset, filter
        )
    } else {
        let mut out = format!(
            "World Info catalog: showing {} of {} entries (offset={}, limit={}, filter={}). Use worldinfo_read_entry with ref to read full L2 text.",
            page.items.len(),
            page.total,
            page.offset,
            page.limit,
            filter
        );
        for (i, item) in page.items.iter().enumerate() {
            out.push_str(&format!(
                "\n{}. {} | {} | lines={} | tokens={}",
                page.offset + i + 1,
                item.entry_ref,
                if item.l0_line.is_empty() {
                    item.comment.as_str()
                } else {
                    item.l0_line.as_str()
                },
                item.line_count,
                item.token_count,
            ));
            if item.constant {
                out.push_str(" | constant");
            }
            if item.activated_in_current_turn {
                out.push_str(" | activated");
            }
        }
        out
    };
    if page.offset + page.items.len() < page.total {
        content.push_str(&format!(
            "\nMore entries available; call again with offset={}.",
            page.offset + page.items.len()
        ));
    }

    let resource_refs = page
        .items
        .iter()
        .map(|item| item.entry_ref.clone())
        .collect::<Vec<_>>();
    let structured = serde_json::to_value(&page).map_err(|err| {
        ToolStepError::Fatal(ApplicationError::InternalError(format!(
            "worldinfo.list_catalog failed to serialize catalog page: {err}"
        )))
    })?;
    let mut result = AgentToolResult::ok(call, content, structured);
    result.resource_refs = resource_refs;
    Ok((result, AgentToolEffect::None))
}

pub(in crate::services::agent_tools) async fn search(
    engine: &WorldInfoEngineService,
    session: &AgentToolSession,
    call: &ToolInvocation,
    args: &Map<String, Value>,
) -> Result<(AgentToolResult, AgentToolEffect), ToolStepError> {
    ensure_only_args(args, &["query", "books", "modes", "top_k"])
        .map_err(ToolStepError::invalid_args)?;

    let query = required_trimmed_string_arg(args, "query")
        .ok_or_else(|| ToolStepError::invalid_args("query is required"))?;

    let explicit_books = match args.get("books") {
        Some(Value::Array(arr)) => {
            let mut books = Vec::with_capacity(arr.len());
            for (idx, item) in arr.iter().enumerate() {
                let s = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ToolStepError::invalid_args(format!(
                            "books[{idx}] must be a non-empty string"
                        ))
                    })?;
                books.push(s.to_owned());
            }
            Some(books)
        }
        Some(Value::Null) | None => None,
        Some(_) => {
            return Err(ToolStepError::invalid_args(
                "books must be an array of strings",
            ));
        }
    };

    let modes = match args.get("modes") {
        Some(Value::Array(arr)) => {
            let mut parsed = Vec::with_capacity(arr.len());
            for (idx, item) in arr.iter().enumerate() {
                let s = item.as_str().ok_or_else(|| {
                    ToolStepError::invalid_args(format!("modes[{idx}] must be a string"))
                })?;
                let mode = match s {
                    "keyword" => WorldInfoSearchMode::Keyword,
                    "fts" => WorldInfoSearchMode::Fts,
                    "vector" => WorldInfoSearchMode::Vector,
                    "graph" => WorldInfoSearchMode::Graph,
                    other => {
                        return Err(ToolStepError::invalid_args(format!(
                            "modes[{idx}] unsupported mode `{other}`; expected keyword, fts, vector, or graph"
                        )));
                    }
                };
                parsed.push(mode);
            }
            Some(parsed)
        }
        Some(Value::Null) | None => None,
        Some(_) => {
            return Err(ToolStepError::invalid_args(
                "modes must be an array of strings",
            ));
        }
    };

    let top_k = optional_usize_arg(args, "top_k")
        .map_err(ToolStepError::invalid_args)?
        .unwrap_or(DEFAULT_SEARCH_TOP_K);
    if top_k == 0 || top_k > MAX_SEARCH_TOP_K {
        return Err(ToolStepError::invalid_args(format!(
            "top_k must be between 1 and {MAX_SEARCH_TOP_K}"
        )));
    }

    let books_slice: Option<&[String]> = match &explicit_books {
        Some(b) if !b.is_empty() => Some(b.as_slice()),
        _ if !session.active_world_books.is_empty() => Some(session.active_world_books.as_slice()),
        _ => None,
    };

    let found = engine
        .search(
            query,
            books_slice,
            modes.as_deref(),
            top_k,
            LocalEmbeddingModel::default(),
        )
        .await
        .map_err(|err| match err {
            ApplicationError::ValidationError(msg) => ToolStepError::invalid_args(msg),
            other => ToolStepError::Fatal(other),
        })?;

    let mut content = if found.hits.is_empty() {
        format!("No World Info entries matched `{}`.", found.query)
    } else {
        let mut out = format!(
            "World Info search `{}` returned {} hit(s). Use worldinfo_read_entry with ref to inspect full L2 text.",
            found.query,
            found.hits.len()
        );
        for (i, hit) in found.hits.iter().enumerate() {
            out.push_str(&format!(
                "\n\n{}. {} | {} | score={:.4} | lines={} | tokens={}\n{}",
                i + 1,
                hit.entry_ref,
                if hit.comment.is_empty() {
                    hit.book.as_str()
                } else {
                    hit.comment.as_str()
                },
                hit.score,
                hit.line_count,
                hit.token_count,
                hit.l1_card,
            ));
        }
        out
    };
    if !found.diagnostics.is_empty() {
        content.push_str("\n\nRecall diagnostics:");
        for diag in &found.diagnostics {
            content.push_str(&format!("\n- {diag}"));
        }
    }

    let resource_refs = found
        .hits
        .iter()
        .map(|h| h.entry_ref.clone())
        .collect::<Vec<_>>();
    let structured = serde_json::to_value(&found).map_err(|err| {
        ToolStepError::Fatal(ApplicationError::InternalError(format!(
            "worldinfo.search failed to serialize search result: {err}"
        )))
    })?;
    let mut result = AgentToolResult::ok(call, content, structured);
    result.resource_refs = resource_refs;
    Ok((result, AgentToolEffect::None))
}

pub(in crate::services::agent_tools) async fn read_entry(
    engine: &WorldInfoEngineService,
    call: &ToolInvocation,
    args: &Map<String, Value>,
) -> Result<(AgentToolResult, AgentToolEffect), ToolStepError> {
    ensure_only_args(args, &["entries"]).map_err(ToolStepError::invalid_args)?;
    let values = args
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| ToolStepError::invalid_args("entries is required and must be an array"))?;
    if values.is_empty() {
        return Err(ToolStepError::invalid_args(
            "entries must include at least one item",
        ));
    }
    if values.len() > MAX_WORLDINFO_ENTRIES_PER_READ {
        return Err(ToolStepError::invalid_args(format!(
            "entries can include at most {MAX_WORLDINFO_ENTRIES_PER_READ} items"
        )));
    }

    let mut specs = Vec::with_capacity(values.len());
    for (idx, val) in values.iter().enumerate() {
        let obj = val.as_object().ok_or_else(|| {
            ToolStepError::invalid_args(format!("entries[{idx}] must be an object"))
        })?;
        for key in obj.keys() {
            if key != "ref" && key != "start_line" && key != "line_count" {
                return Err(ToolStepError::invalid_args(format!(
                    "entries[{idx}].{key} is not supported"
                )));
            }
        }
        let entry_ref = obj
            .get("ref")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolStepError::invalid_args(format!("entries[{idx}].ref is required")))?
            .to_owned();
        let start_line =
            optional_entry_usize(obj, "start_line", idx).map_err(ToolStepError::invalid_args)?;
        let line_count =
            optional_entry_usize(obj, "line_count", idx).map_err(ToolStepError::invalid_args)?;
        specs.push(WorldEntryReadSpec {
            entry_ref,
            start_line,
            line_count,
        });
    }

    let entries = engine.read_entries(&specs).await.map_err(|err| match err {
        ApplicationError::NotFound(msg) => ToolStepError::model("worldinfo.entry_not_found", msg),
        ApplicationError::ValidationError(msg) => ToolStepError::invalid_args(msg),
        other => ToolStepError::Fatal(other),
    })?;

    let mut content = format!(
        "Read {} World Info entr{}.",
        entries.len(),
        if entries.len() == 1 { "y" } else { "ies" }
    );
    for entry in &entries {
        content.push_str(&format!(
            "\n\n{} | {} | book={} | lines {}-{} of {} | tokens={}{}",
            entry.entry_ref,
            if entry.comment.is_empty() {
                "untitled"
            } else {
                entry.comment.as_str()
            },
            entry.book,
            entry.start_line,
            entry.end_line,
            entry.total_lines,
            entry.token_count,
            if entry.truncated { " | preview" } else { "" }
        ));
        if !entry.keys.is_empty() {
            content.push_str(&format!(" | keys=[{}]", entry.keys.join(", ")));
        }
        if entry.constant {
            content.push_str(" | constant");
        }
        if !entry.content.is_empty() {
            for (offset, line) in entry.content.lines().enumerate() {
                content.push_str(&format!("\n{}: {line}", entry.start_line + offset));
            }
        }
        if let Some(next_start) = entry.next_start_line {
            content.push_str(&format!(
                "\nContinue {} with start_line={next_start}.",
                entry.entry_ref
            ));
        }
    }

    let resource_refs = entries
        .iter()
        .map(|entry| entry.entry_ref.clone())
        .collect::<Vec<_>>();
    let structured = json!({
        "totalEntries": entries.len(),
        "entries": entries,
    });
    let mut result = AgentToolResult::ok(call, content, structured);
    result.resource_refs = resource_refs;
    Ok((result, AgentToolEffect::None))
}

fn optional_entry_usize(
    object: &Map<String, Value>,
    key: &str,
    position: usize,
) -> Result<Option<usize>, String> {
    let Some(value) = object.get(key) else {
        return Ok(None);
    };
    let Some(value) = value.as_u64() else {
        return Err(format!(
            "entries[{position}].{key} must be a non-negative integer"
        ));
    };
    let n =
        usize::try_from(value).map_err(|_| format!("entries[{position}].{key} is too large"))?;
    if n == 0 {
        return Err(format!("entries[{position}].{key} must be >= 1"));
    }
    Ok(Some(n))
}
