mod backups;
mod commit_and_swipes;
mod granular_ops;
mod state_projection;
mod trait_impls;

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};
use std::path::Path;
use std::sync::Arc;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde_json::{Value, value::RawValue};
use tokio::sync::RwLock;

use crate::chat_directory_identity::sanitize_chat_dir_key;
use crate::chat_format_importers::{import_chat_jsonl_bytes, import_chat_payloads_from_json};
use crate::chat_jsonl::{parse_header_metadata, parse_record, validate_metadata_integrity};
use crate::commit_stage::{CommitSessions, PageGeneration};
use crate::extension_store_json;
use crate::sqlite::migration::{
    ParsedChatPayload, parse_chat_jsonl_records, upsert_parsed_chat_with_revision_in_tx,
};
use crate::sqlite::{SqliteLibrary, map_sqlite_error, now_epoch_ms, query_optional};
use tt_contracts::chat::{
    CharacterChatIdentity, ChatMessageReadItem, ChatMessageRole, ChatMessageSearchHit,
    ChatMessageSearchQuery, ChatMessagesReadResult, ChatPayloadChunk, ChatPayloadCursor,
    ChatPayloadTail, ChatSearchResult, ChatTarget, FindLastMessageQuery, LocatedChatMessage,
    PinnedCharacterChat, PinnedGroupChat,
};
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::macro_engine::MAX_EXPANDED_TEXT_BYTES;
use tt_domain::models::chat::{
    Chat, normalize_chat_file_name, normalize_chat_file_stem, strip_jsonl_extension,
};
use tt_domain::models::filename::sanitize_filename;
use tt_domain::models::settings::ChatBackupSettings;
use tt_domain::text_search::normalize_search_query;
use tt_ports::repositories::chat_commit_repository::ChatCommitOperation;

use super::validate_store_identifier;

const SNIPPET_MAX_CHARS: usize = 200;
const SNIPPET_CONTEXT_BEFORE: usize = 40;
const MAX_QUERY_TOKENS: usize = 64;
const MAX_BIGRAM_TOKENS_PER_SEGMENT: usize = 32;
const SQLITE_IN_BATCH_SIZE: usize = 500;
const FTS_GLOBAL_PROBE_LIMIT: usize = 64;

const CHAT_SUMMARY_COLS_WITH_METADATA: &str = "owner_key, file_name, byte_size, message_count,
    last_message_preview, updated_at_ms, chat_id_hash, chat_metadata_raw, revision";
const CHAT_SUMMARY_COLS_WITHOUT_METADATA: &str = "owner_key, file_name, byte_size, message_count,
    last_message_preview, updated_at_ms, chat_id_hash, NULL, revision";
const CHAT_MESSAGES_SQL: &str =
    "SELECT raw_json FROM chat_messages WHERE chat_id = ?1 ORDER BY msg_idx ASC";

fn chat_summary_cols(include_metadata: bool) -> &'static str {
    if include_metadata {
        CHAT_SUMMARY_COLS_WITH_METADATA
    } else {
        CHAT_SUMMARY_COLS_WITHOUT_METADATA
    }
}

fn sql_in_placeholders(len: usize) -> String {
    debug_assert!(len > 0);
    let mut out = String::with_capacity(len * 2 - 1);
    for idx in 0..len {
        if idx > 0 {
            out.push(',');
        }
        out.push('?');
    }
    out
}

pub(super) enum ChatScope {
    AllCharacters,
    CharacterOwner(String),
    AllGroups,
    GroupFiles(Vec<String>),
}

impl ChatScope {
    pub(super) fn character(character_filter: Option<&str>) -> Self {
        match character_filter {
            Some(name) => Self::CharacterOwner(SqliteChatRepository::owner_key_for_character(name)),
            None => Self::AllCharacters,
        }
    }

    pub(super) fn group(chat_ids: Option<&[String]>) -> Self {
        match chat_ids {
            Some(ids) => {
                let mut seen = HashSet::with_capacity(ids.len());
                let mut stems = Vec::with_capacity(ids.len());
                for id in ids {
                    let stem = strip_jsonl_extension(id);
                    if seen.insert(stem) {
                        stems.push(stem.to_owned());
                    }
                }
                Self::GroupFiles(stems)
            }
            None => Self::AllGroups,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::AllCharacters | Self::CharacterOwner(_) => "character",
            Self::AllGroups | Self::GroupFiles(_) => "group",
        }
    }

    fn is_empty_allowlist(&self) -> bool {
        matches!(self, Self::GroupFiles(stems) if stems.is_empty())
    }

    fn is_scoped(&self) -> bool {
        !matches!(self, Self::AllCharacters)
    }
}

struct ActiveChatIds {
    sorted: Vec<i64>,
    set: HashSet<i64>,
}

impl ActiveChatIds {
    fn from_set(set: HashSet<i64>) -> Self {
        let mut sorted: Vec<i64> = set.iter().copied().collect();
        sorted.sort_unstable();
        Self { sorted, set }
    }

    fn from_vec(mut sorted: Vec<i64>) -> Self {
        sorted.sort_unstable();
        sorted.dedup();
        let set = sorted.iter().copied().collect();
        Self { sorted, set }
    }

    fn len(&self) -> usize {
        self.sorted.len()
    }

    fn contains(&self, id: i64) -> bool {
        self.set.contains(&id)
    }

    fn as_slice(&self) -> &[i64] {
        &self.sorted
    }
}

fn resolve_scope_chat_ids(conn: &Connection, scope: &ChatScope) -> Result<Vec<i64>, DomainError> {
    match scope {
        ChatScope::AllCharacters => Ok(Vec::new()),
        ChatScope::CharacterOwner(owner_key) => {
            let mut stmt = conn
                .prepare_cached("SELECT id FROM chats WHERE kind = 'character' AND owner_key = ?1")
                .map_err(|e| map_sqlite_error("Prepare character scope chat_ids", e))?;
            let rows = stmt
                .query_map([owner_key], |r| r.get::<_, i64>(0))
                .map_err(|e| map_sqlite_error("Query character scope chat_ids", e))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| map_sqlite_error("Read character scope chat_id", e))
        }
        ChatScope::AllGroups => {
            let mut stmt = conn
                .prepare_cached("SELECT id FROM chats WHERE kind = 'group' AND owner_key = ''")
                .map_err(|e| map_sqlite_error("Prepare group scope chat_ids", e))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, i64>(0))
                .map_err(|e| map_sqlite_error("Query group scope chat_ids", e))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| map_sqlite_error("Read group scope chat_id", e))
        }
        ChatScope::GroupFiles(stems) => {
            let mut ids = Vec::with_capacity(stems.len());
            for chunk in stems.chunks(SQLITE_IN_BATCH_SIZE) {
                let placeholders = sql_in_placeholders(chunk.len());
                let sql = format!(
                    "SELECT id FROM chats WHERE kind = 'group' AND owner_key = '' AND file_name IN ({placeholders})"
                );
                let mut stmt = conn
                    .prepare(&sql)
                    .map_err(|e| map_sqlite_error("Prepare group file scope chat_ids", e))?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                        r.get::<_, i64>(0)
                    })
                    .map_err(|e| map_sqlite_error("Query group file scope chat_ids", e))?;
                for row in rows {
                    ids.push(
                        row.map_err(|e| map_sqlite_error("Read group file scope chat_id", e))?,
                    );
                }
            }
            Ok(ids)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScopedFtsEntry {
    active_len: usize,
    scope_msg_count: i64,
    // `None` means bounds have not been queried; `Some(None)` means the scope has 0 messages.
    rowid_bounds: Option<Option<(i64, i64)>>,
}

struct ScopedFtsCache {
    total_msg_count: Option<i64>,
    // Cached per-scope metadata inside a single read snapshot: because `active` shrinks
    // monotonically, an unchanged `active_len` guarantees the exact same chat ID set.
    scope_entry: Option<ScopedFtsEntry>,
}

impl ScopedFtsCache {
    fn new() -> Self {
        Self {
            total_msg_count: None,
            scope_entry: None,
        }
    }

    fn total_message_count(&mut self, conn: &Connection) -> Result<i64, DomainError> {
        if let Some(total) = self.total_msg_count {
            return Ok(total);
        }
        let total = query_total_message_count(conn)?;
        self.total_msg_count = Some(total);
        Ok(total)
    }

    fn scope_message_count(
        &mut self,
        conn: &Connection,
        scope_ids: &ActiveChatIds,
    ) -> Result<i64, DomainError> {
        if let Some(entry) = self.scope_entry
            && entry.active_len == scope_ids.len()
        {
            return Ok(entry.scope_msg_count);
        }
        let count = query_scope_message_count(conn, scope_ids.as_slice())?;
        self.scope_entry = Some(ScopedFtsEntry {
            active_len: scope_ids.len(),
            scope_msg_count: count,
            rowid_bounds: None,
        });
        Ok(count)
    }

    fn scope_rowid_bounds(
        &mut self,
        conn: &Connection,
        scope_ids: &ActiveChatIds,
    ) -> Result<Option<(i64, i64)>, DomainError> {
        if let Some(entry) = self.scope_entry
            && entry.active_len == scope_ids.len()
            && let Some(bounds) = entry.rowid_bounds
        {
            return Ok(bounds);
        }
        let bounds = query_message_rowid_bounds(conn, scope_ids.as_slice())?;
        if let Some(entry) = self.scope_entry.as_mut()
            && entry.active_len == scope_ids.len()
        {
            entry.rowid_bounds = Some(bounds);
        }
        Ok(bounds)
    }
}

fn query_total_message_count(conn: &Connection) -> Result<i64, DomainError> {
    let mut stmt = conn
        .prepare_cached("SELECT COALESCE(SUM(message_count), 0) FROM chats")
        .map_err(|e| map_sqlite_error("Prepare total message count", e))?;
    stmt.query_row([], |r| r.get::<_, i64>(0))
        .map_err(|e| map_sqlite_error("Query total message count", e))
}

fn query_scope_message_count(conn: &Connection, chat_ids: &[i64]) -> Result<i64, DomainError> {
    let mut total: i64 = 0;
    for chunk in chat_ids.chunks(SQLITE_IN_BATCH_SIZE) {
        let placeholders = sql_in_placeholders(chunk.len());
        let sql = format!(
            "SELECT COALESCE(SUM(message_count), 0) FROM chats WHERE id IN ({placeholders})"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| map_sqlite_error("Prepare scoped message count", e))?;
        let chunk_sum: i64 = stmt
            .query_row(rusqlite::params_from_iter(chunk.iter()), |r| r.get(0))
            .map_err(|e| map_sqlite_error("Query scoped message count", e))?;
        total = total.saturating_add(chunk_sum);
    }
    Ok(total)
}

fn probe_fts_message_rowids(
    conn: &Connection,
    fts_query: &str,
    limit: usize,
) -> Result<Vec<i64>, DomainError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT rowid FROM chat_messages_fts WHERE chat_messages_fts MATCH ?1 LIMIT ?2",
        )
        .map_err(|e| map_sqlite_error("Prepare FTS global probe", e))?;
    let rows = stmt
        .query_map(params![fts_query, limit as i64], |r| r.get::<_, i64>(0))
        .map_err(|e| map_sqlite_error("Execute FTS global probe", e))?;
    let mut rowids = Vec::new();
    for row in rows {
        rowids.push(row.map_err(|e| map_sqlite_error("Read FTS global probe rowid", e))?);
    }
    Ok(rowids)
}

fn query_chat_ids_for_message_rowids(
    conn: &Connection,
    rowids: &[i64],
    scope_ids: &ActiveChatIds,
    out: &mut HashSet<i64>,
) -> Result<(), DomainError> {
    for chunk in rowids.chunks(SQLITE_IN_BATCH_SIZE) {
        let placeholders = sql_in_placeholders(chunk.len());
        let sql =
            format!("SELECT DISTINCT chat_id FROM chat_messages WHERE id IN ({placeholders})");
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| map_sqlite_error("Prepare FTS probe chat_id lookup", e))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                r.get::<_, i64>(0)
            })
            .map_err(|e| map_sqlite_error("Execute FTS probe chat_id lookup", e))?;
        for row in rows {
            let chat_id = row.map_err(|e| map_sqlite_error("Read FTS probe chat_id", e))?;
            if scope_ids.contains(chat_id) {
                out.insert(chat_id);
            }
        }
    }
    Ok(())
}

fn query_fts_chat_ids_scoped(
    conn: &Connection,
    fts_query: &str,
    scope_ids: &ActiveChatIds,
    cache: &mut ScopedFtsCache,
    out: &mut HashSet<i64>,
) -> Result<(), DomainError> {
    // Stage 1: Fast global FTS5 probe. Absent terms exit immediately without touching
    // `chat_messages`, and globally rare terms (< FTS_GLOBAL_PROBE_LIMIT hits) resolve via PK
    // lookups without running a `MIN(id), MAX(id)` scan over `chat_messages`.
    let probe_rowids = probe_fts_message_rowids(conn, fts_query, FTS_GLOBAL_PROBE_LIMIT)?;
    if probe_rowids.is_empty() {
        return Ok(());
    }
    if probe_rowids.len() < FTS_GLOBAL_PROBE_LIMIT {
        return query_chat_ids_for_message_rowids(conn, &probe_rowids, scope_ids, out);
    }

    // Stage 2: Term is globally frequent (>= FTS_GLOBAL_PROBE_LIMIT hits). Use `chats.message_count`
    // purely as a strategy selector (never to skip scanning) so narrow scopes keep the bounded
    // rowid fast path while huge scopes avoid paying for a `MIN(id), MAX(id)` scan.
    let total_msg_count = cache.total_message_count(conn)?;
    let scope_msg_count = cache.scope_message_count(conn, scope_ids)?;
    if scope_msg_count > 0 && scope_msg_count.saturating_mul(2) < total_msg_count {
        if let Some((min_id, max_id)) = cache.scope_rowid_bounds(conn, scope_ids)? {
            query_fts_chat_ids_bounded(conn, fts_query, min_id, max_id, scope_ids, out)?;
        }
        return Ok(());
    }

    query_fts_chat_ids_unbounded(conn, fts_query, Some(scope_ids), out)
}

fn query_message_rowid_bounds(
    conn: &Connection,
    chat_ids: &[i64],
) -> Result<Option<(i64, i64)>, DomainError> {
    let mut min_id: Option<i64> = None;
    let mut max_id: Option<i64> = None;
    for chunk in chat_ids.chunks(SQLITE_IN_BATCH_SIZE) {
        let placeholders = sql_in_placeholders(chunk.len());
        let sql =
            format!("SELECT MIN(id), MAX(id) FROM chat_messages WHERE chat_id IN ({placeholders})");
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| map_sqlite_error("Prepare scoped message rowid bounds", e))?;
        let (chunk_min, chunk_max): (Option<i64>, Option<i64>) = stmt
            .query_row(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .map_err(|e| map_sqlite_error("Query scoped message rowid bounds", e))?;
        if let (Some(lo), Some(hi)) = (chunk_min, chunk_max) {
            min_id = Some(min_id.map_or(lo, |cur| cur.min(lo)));
            max_id = Some(max_id.map_or(hi, |cur| cur.max(hi)));
        }
    }
    Ok(min_id.zip(max_id))
}

fn query_fts_chat_ids_bounded(
    conn: &Connection,
    fts_query: &str,
    min_id: i64,
    max_id: i64,
    scope_ids: &ActiveChatIds,
    out: &mut HashSet<i64>,
) -> Result<(), DomainError> {
    // CROSS JOIN keeps FTS5 as the driving loop with rowid range constraint (`BETWEEN`),
    // avoiding full posting-list scans on scoped high-frequency terms and avoiding table scans
    // on rare terms over wide interleaved spans. Exact `scope_ids` membership is still verified
    // below because interleaved chats from other scopes may fall inside `[min_id, max_id]`.
    let mut stmt = conn
        .prepare_cached(
            "SELECT DISTINCT m.chat_id
             FROM chat_messages_fts f
             CROSS JOIN chat_messages m ON m.id = f.rowid
             WHERE chat_messages_fts MATCH ?1
               AND f.rowid BETWEEN ?2 AND ?3",
        )
        .map_err(|e| map_sqlite_error("Prepare bounded FTS chat search", e))?;
    let rows = stmt
        .query_map(params![fts_query, min_id, max_id], |r| r.get::<_, i64>(0))
        .map_err(|e| map_sqlite_error("Execute bounded FTS chat search", e))?;
    for row in rows {
        let chat_id = row.map_err(|e| map_sqlite_error("Read bounded FTS chat_id", e))?;
        if scope_ids.contains(chat_id) {
            out.insert(chat_id);
        }
    }
    Ok(())
}

fn query_fts_chat_ids_unbounded(
    conn: &Connection,
    fts_query: &str,
    scope_ids: Option<&ActiveChatIds>,
    out: &mut HashSet<i64>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT DISTINCT m.chat_id
             FROM chat_messages_fts f
             CROSS JOIN chat_messages m ON m.id = f.rowid
             WHERE chat_messages_fts MATCH ?1",
        )
        .map_err(|e| map_sqlite_error("Prepare FTS chat search", e))?;
    let rows = stmt
        .query_map([fts_query], |r| r.get::<_, i64>(0))
        .map_err(|e| map_sqlite_error("Execute FTS chat search", e))?;
    for row in rows {
        let chat_id = row.map_err(|e| map_sqlite_error("Read FTS chat_id", e))?;
        if scope_ids.is_none_or(|allowed| allowed.contains(chat_id)) {
            out.insert(chat_id);
        }
    }
    Ok(())
}

fn query_short_term_chat_ids_scoped(
    conn: &Connection,
    frag: &str,
    chat_ids: &[i64],
    out: &mut HashSet<i64>,
) -> Result<(), DomainError> {
    for chunk in chat_ids.chunks(SQLITE_IN_BATCH_SIZE) {
        let placeholders = sql_in_placeholders(chunk.len());
        let sql = format!(
            "SELECT DISTINCT chat_id FROM chat_messages
             WHERE chat_id IN ({placeholders})
               AND (INSTR(LOWER(mes), ?) > 0 OR INSTR(LOWER(name), ?) > 0)"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| map_sqlite_error("Prepare scoped short chat search", e))?;
        let frag_val = ValueRef::Text(frag.as_bytes());
        let args = chunk
            .iter()
            .map(|&id| ValueRef::Integer(id))
            .chain([frag_val, frag_val]);
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), |r| r.get::<_, i64>(0))
            .map_err(|e| map_sqlite_error("Execute scoped short chat search", e))?;
        for row in rows {
            out.insert(row.map_err(|e| map_sqlite_error("Read scoped short chat_id", e))?);
        }
    }
    Ok(())
}

fn query_short_term_chat_ids_unscoped(
    conn: &Connection,
    frag: &str,
    out: &mut HashSet<i64>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT DISTINCT chat_id FROM chat_messages
             WHERE INSTR(LOWER(mes), ?1) > 0 OR INSTR(LOWER(name), ?1) > 0",
        )
        .map_err(|e| map_sqlite_error("Prepare short chat search", e))?;
    let rows = stmt
        .query_map([frag], |r| r.get::<_, i64>(0))
        .map_err(|e| map_sqlite_error("Execute short chat search", e))?;
    for row in rows {
        out.insert(row.map_err(|e| map_sqlite_error("Read short chat_id", e))?);
    }
    Ok(())
}

fn query_header_chat_ids_scoped(
    conn: &Connection,
    frag: &str,
    chat_ids: &[i64],
    out: &mut HashSet<i64>,
) -> Result<(), DomainError> {
    for chunk in chat_ids.chunks(SQLITE_IN_BATCH_SIZE) {
        let placeholders = sql_in_placeholders(chunk.len());
        let sql = format!(
            "SELECT id FROM chats
             WHERE id IN ({placeholders})
               AND (INSTR(LOWER(file_name), ?) > 0 OR INSTR(LOWER(header_raw), ?) > 0)"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| map_sqlite_error("Prepare scoped header chat search", e))?;
        let frag_val = ValueRef::Text(frag.as_bytes());
        let args = chunk
            .iter()
            .map(|&id| ValueRef::Integer(id))
            .chain([frag_val, frag_val]);
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), |r| r.get::<_, i64>(0))
            .map_err(|e| map_sqlite_error("Execute scoped header chat search", e))?;
        for row in rows {
            out.insert(row.map_err(|e| map_sqlite_error("Read scoped header chat_id", e))?);
        }
    }
    Ok(())
}

fn query_header_chat_ids_unscoped(
    conn: &Connection,
    kind: &'static str,
    frag: &str,
    out: &mut HashSet<i64>,
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id FROM chats
             WHERE kind = ?1
               AND (INSTR(LOWER(file_name), ?2) > 0 OR INSTR(LOWER(header_raw), ?2) > 0)",
        )
        .map_err(|e| map_sqlite_error("Prepare header chat search", e))?;
    let rows = stmt
        .query_map(params![kind, frag], |r| r.get::<_, i64>(0))
        .map_err(|e| map_sqlite_error("Execute header chat search", e))?;
    for row in rows {
        out.insert(row.map_err(|e| map_sqlite_error("Read header chat_id", e))?);
    }
    Ok(())
}

fn load_summaries_by_ids(
    conn: &Connection,
    kind: &'static str,
    chat_ids: &[i64],
    include_metadata: bool,
) -> Result<Vec<ChatSearchResult>, DomainError> {
    if chat_ids.is_empty() {
        return Ok(Vec::new());
    }
    let cols = chat_summary_cols(include_metadata);
    let mut results = Vec::with_capacity(chat_ids.len());
    for chunk in chat_ids.chunks(SQLITE_IN_BATCH_SIZE) {
        let placeholders = sql_in_placeholders(chunk.len());
        let sql = format!("SELECT {cols} FROM chats WHERE kind = ? AND id IN ({placeholders})");
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| map_sqlite_error("Prepare batched chat summaries", e))?;
        let args = std::iter::once(ValueRef::Text(kind.as_bytes()))
            .chain(chunk.iter().map(|&id| ValueRef::Integer(id)));
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), |r| {
                search_result_from_row(r, include_metadata)
            })
            .map_err(|e| map_sqlite_error("Query batched chat summaries", e))?;
        for row in rows {
            results.push(row.map_err(|e| map_sqlite_error("Read batched chat summary", e))?);
        }
    }
    results.sort_by_key(|r| Reverse(r.date));
    Ok(results)
}

fn require_chat_row<T>(
    conn: &Connection,
    kind: &str,
    owner_key: &str,
    stem: &str,
    columns: &'static str,
    map: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    context: &str,
) -> Result<T, DomainError> {
    let sql = format!(
        "SELECT {columns} FROM chats WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3"
    );
    query_optional(conn, &sql, params![kind, owner_key, stem], map, context)?
        .ok_or_else(|| DomainError::NotFound(format!("Chat not found: {kind}/{owner_key}/{stem}")))
}

fn append_message_rows(
    conn: &Connection,
    chat_id: i64,
    out: &mut Vec<u8>,
    separator: u8,
    [prepare, query, read]: [&str; 3],
) -> Result<(), DomainError> {
    let mut stmt = conn
        .prepare_cached(CHAT_MESSAGES_SQL)
        .map_err(|e| map_sqlite_error(prepare, e))?;
    let rows = stmt
        .query_map([chat_id], |r| r.get::<_, String>(0))
        .map_err(|e| map_sqlite_error(query, e))?;
    for row in rows {
        let raw = row.map_err(|e| map_sqlite_error(read, e))?;
        out.push(separator);
        out.extend_from_slice(raw.as_bytes());
    }
    Ok(())
}

fn search_result_from_row(
    r: &Row<'_>,
    include_metadata: bool,
) -> rusqlite::Result<ChatSearchResult> {
    let file_stem: String = r.get(1)?;
    let chat_metadata = if include_metadata {
        r.get::<_, Option<String>>(7)?
            .and_then(|s| RawValue::from_string(s).ok())
    } else {
        None
    };
    Ok(ChatSearchResult {
        character_name: r.get(0)?,
        file_name: format!("{file_stem}.jsonl"),
        file_size: r.get::<_, i64>(2)?.max(0) as u64,
        message_count: r.get::<_, i64>(3)?.max(0) as usize,
        preview: r.get(4)?,
        date: r.get(5)?,
        chat_id: r.get(6)?,
        chat_metadata,
        revision: Some(r.get(8)?),
    })
}

fn select_recent_with_pinned<K, F>(
    mut all: Vec<ChatSearchResult>,
    pinned: &HashSet<K>,
    mut remaining: usize,
    key: F,
) -> Vec<ChatSearchResult>
where
    K: Eq + std::hash::Hash,
    F: Fn(&ChatSearchResult) -> K,
{
    all.retain(|item| {
        if pinned.contains(&key(item)) {
            return true;
        }
        if remaining == 0 {
            return false;
        }
        remaining -= 1;
        true
    });
    all
}

fn missing_chat(kind: &str, owner_key: &str, stem: &str) -> DomainError {
    DomainError::NotFound(if kind == "group" {
        format!("Group chat not found: {stem}")
    } else {
        format!("Chat not found: {owner_key}/{stem}")
    })
}

pub(super) struct CommitMeta {
    pub(super) target: ChatTarget,
    pub(super) operation: ChatCommitOperation,
    pub(super) expected_revision: Option<i64>,
}

pub struct SqliteChatRepository {
    pub(super) library: Arc<SqliteLibrary>,
    pub(super) commits: CommitSessions<CommitMeta>,
    pub(super) backup_policy: Arc<RwLock<ChatBackupSettings>>,
}

impl SqliteChatRepository {
    pub fn new(
        library: Arc<SqliteLibrary>,
        backup_settings: ChatBackupSettings,
        page: Arc<PageGeneration>,
        max_frame_bytes: u64,
    ) -> Self {
        let staging_dir = library.data_root().join("_tauritavern/.staging/chats");
        Self {
            library,
            commits: CommitSessions::with_memory_buffer(
                staging_dir,
                page,
                max_frame_bytes,
                usize::try_from(max_frame_bytes).unwrap_or(4 * 1024 * 1024),
            ),
            backup_policy: Arc::new(RwLock::new(backup_settings)),
        }
    }

    pub async fn cleanup_orphaned_chat_commit_staging(&self) {
        self.commits.cleanup_orphans().await;
    }

    pub(super) fn owner_key_for_character(character_name: &str) -> String {
        sanitize_chat_dir_key(character_name, "character")
    }

    pub(super) fn normalize_stem(file_name: &str) -> Result<String, DomainError> {
        normalize_chat_file_stem(file_name)
            .ok_or_else(|| DomainError::InvalidData(format!("Invalid chat file name: {file_name}")))
    }

    pub(super) fn normalize_jsonl_name(file_name: &str) -> Result<String, DomainError> {
        normalize_chat_file_name(file_name)
            .ok_or_else(|| DomainError::InvalidData(format!("Invalid chat file name: {file_name}")))
    }

    pub(super) fn target_keys(
        target: &ChatTarget,
    ) -> Result<(&'static str, String, String), DomainError> {
        match target {
            ChatTarget::Character {
                character_id,
                file_name,
            } => Ok((
                "character",
                Self::owner_key_for_character(character_id),
                Self::normalize_stem(file_name)?,
            )),
            ChatTarget::Group { chat_id } => {
                Ok(("group", String::new(), Self::normalize_stem(chat_id)?))
            }
        }
    }

    pub(super) fn parse_role(role: &str) -> ChatMessageRole {
        match role {
            "user" => ChatMessageRole::User,
            "system" => ChatMessageRole::System,
            "tool" => ChatMessageRole::Tool,
            _ => ChatMessageRole::Assistant,
        }
    }

    pub(super) fn role_as_str(role: ChatMessageRole) -> &'static str {
        match role {
            ChatMessageRole::User => "user",
            ChatMessageRole::Assistant => "assistant",
            ChatMessageRole::System => "system",
            ChatMessageRole::Tool => "tool",
        }
    }

    pub(super) fn verify_integrity(
        existing: Option<&str>,
        incoming: Option<&str>,
    ) -> Result<(), DomainError> {
        if let Some(existing_val) = existing
            && !existing_val.is_empty()
            && incoming != Some(existing_val)
        {
            return Err(DomainError::InvalidData("integrity".to_string()));
        }
        Ok(())
    }

    pub(super) fn build_jsonl_bytes_with_revision_from_db(
        conn: &Connection,
        kind: &str,
        owner_key: &str,
        stem: &str,
    ) -> Result<(Vec<u8>, i64), DomainError> {
        let (chat_id, header_raw, revision): (i64, String, i64) = require_chat_row(
            conn,
            kind,
            owner_key,
            stem,
            "id, header_raw, revision",
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            "Query chat header",
        )?;

        let mut bytes = Vec::with_capacity(header_raw.len() + 256);
        bytes.extend_from_slice(header_raw.as_bytes());
        append_message_rows(
            conn,
            chat_id,
            &mut bytes,
            b'\n',
            [
                "Prepare read chat_messages",
                "Query chat_messages",
                "Read chat_message row",
            ],
        )?;
        bytes.push(b'\n');
        Ok((bytes, revision))
    }

    pub(super) fn build_jsonl_bytes_from_db(
        conn: &Connection,
        kind: &str,
        owner_key: &str,
        stem: &str,
    ) -> Result<Vec<u8>, DomainError> {
        Self::build_jsonl_bytes_with_revision_from_db(conn, kind, owner_key, stem)
            .map(|(bytes, _)| bytes)
    }

    pub(super) fn upsert_chat_bytes_in_tx(
        tx: &Transaction<'_>,
        kind: &str,
        owner_key: &str,
        stem: &str,
        bytes: &[u8],
        force: bool,
    ) -> Result<i64, DomainError> {
        Self::upsert_chat_bytes_with_revision_in_tx(tx, kind, owner_key, stem, bytes, force, None)
            .map(|(chat_id, _)| chat_id)
    }

    pub(super) fn upsert_chat_bytes_with_revision_in_tx(
        tx: &Transaction<'_>,
        kind: &str,
        owner_key: &str,
        stem: &str,
        bytes: &[u8],
        force: bool,
        expected_revision: Option<i64>,
    ) -> Result<(i64, i64), DomainError> {
        let parsed = parse_chat_jsonl_records(bytes)?;
        let existing: Option<(Option<String>, i64)> = tx
            .query_row(
                "SELECT integrity, revision FROM chats
                 WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3",
                params![kind, owner_key, stem],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| map_sqlite_error("Check existing chat integrity and revision", e))?;

        let current_revision = existing.as_ref().map(|(_, rev)| *rev).unwrap_or(0);
        if let Some(expected) = expected_revision
            && expected != current_revision
        {
            return Err(DomainError::Conflict(format!(
                "Chat revision conflict for {kind}/{owner_key}/{stem}: expected revision {expected}, current revision {current_revision}"
            )));
        }

        if let Some((existing_integrity, _)) = existing
            && !force
        {
            Self::verify_integrity(existing_integrity.as_deref(), parsed.integrity.as_deref())?;
        }

        let now = now_epoch_ms();
        upsert_parsed_chat_with_revision_in_tx(
            tx,
            kind,
            owner_key,
            stem,
            &parsed,
            now,
            expected_revision,
        )
    }

    /// O(1) metadata-only update on `chats` header without touching a single row in `chat_messages`.
    pub(super) fn update_chat_metadata_in_tx(
        tx: &Transaction<'_>,
        kind: &str,
        owner_key: &str,
        stem: &str,
        new_metadata_bytes: &[u8],
        namespace: Option<&str>,
        expected_revision: Option<i64>,
    ) -> Result<i64, DomainError> {
        let (chat_id, header_raw, existing_integrity, current_revision): (
            i64,
            String,
            Option<String>,
            i64,
        ) = require_chat_row(
            tx,
            kind,
            owner_key,
            stem,
            "id, header_raw, integrity, revision",
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            "Read chat header for metadata update",
        )?;

        if let Some(expected) = expected_revision
            && expected != current_revision
        {
            return Err(DomainError::Conflict(format!(
                "Chat revision conflict for {kind}/{owner_key}/{stem}: expected revision {expected}, current revision {current_revision}"
            )));
        }

        let mut header_doc = JsonDocument::parse(header_raw.as_bytes())
            .map_err(|e| DomainError::InvalidData(format!("Invalid stored chat header: {e}")))?;

        let new_val: Value = serde_json::from_slice(new_metadata_bytes)
            .map_err(|e| DomainError::InvalidData(format!("Invalid chat metadata JSON: {e}")))?;

        if let Some(ns) = namespace {
            let ext_obj = header_doc
                .object_entry(&["chat_metadata", "extensions"])
                .map_err(|e| DomainError::InvalidData(format!("Invalid chat metadata: {e}")))?;
            if new_val.is_null() {
                ext_obj.remove(ns);
            } else {
                ext_obj.set(ns, &new_val);
            }
        } else {
            let incoming_integrity = validate_metadata_integrity(&new_val)?;
            Self::verify_integrity(existing_integrity.as_deref(), incoming_integrity)?;
            header_doc.set("chat_metadata", &new_val);
        }

        let updated_header_bytes = header_doc.to_vec();
        let updated_header_str = String::from_utf8(updated_header_bytes.clone())
            .map_err(|e| DomainError::InvalidData(format!("Header UTF-8 error: {e}")))?;
        let parsed_meta = parse_header_metadata(&updated_header_bytes)?;
        let chat_metadata_raw = parsed_meta.map(|r| r.get().to_owned());
        let (new_integrity, new_chat_id_hash) = if let Some(ref raw) = chat_metadata_raw
            && raw.starts_with('{')
        {
            let fields: crate::chat_jsonl::HeaderMetadata = serde_json::from_str(raw)
                .map_err(|e| DomainError::InvalidData(format!("Invalid chat metadata: {e}")))?;
            let cid = fields.chat_id().ok().flatten();
            (fields.integrity, cid)
        } else {
            (None, None)
        };

        let delta = updated_header_str.len() as i64 - header_raw.len() as i64;
        let now = now_epoch_ms();
        let next_revision = current_revision + 1;
        tx.execute(
            "UPDATE chats
             SET header_raw = ?1,
                 chat_metadata_raw = ?2,
                 integrity = ?3,
                 chat_id_hash = ?4,
                 byte_size = MAX(0, byte_size + ?5),
                 revision = ?6,
                 updated_at_ms = ?7
             WHERE id = ?8",
            params![
                updated_header_str,
                chat_metadata_raw,
                new_integrity,
                new_chat_id_hash,
                delta,
                next_revision,
                now,
                chat_id,
            ],
        )
        .map_err(|e| map_sqlite_error("Update chat metadata header", e))?;
        Ok(next_revision)
    }

    async fn get_chat_summary_internal(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        include_metadata: bool,
    ) -> Result<ChatSearchResult, DomainError> {
        let cols = chat_summary_cols(include_metadata);
        self.library.read_async(move |conn| {
            query_optional(
                conn,
                &format!("SELECT {cols} FROM chats WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3"),
                params![kind, owner_key, stem],
                |r| search_result_from_row(r, include_metadata),
                &format!("Query {kind} chat summary"),
            )?.ok_or_else(|| missing_chat(kind, &owner_key, &stem))
        }).await
    }

    async fn get_chat_metadata_internal(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
    ) -> Result<Box<RawValue>, DomainError> {
        self.library.read_async(move |conn| {
            let meta: Option<String> = query_optional(
                conn,
                "SELECT chat_metadata_raw FROM chats WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3",
                params![kind, owner_key, stem],
                |r| r.get(0),
                &format!("Query {kind} chat metadata"),
            )?.ok_or_else(|| missing_chat(kind, &owner_key, &stem))?;
            RawValue::from_string(meta.unwrap_or_else(|| "{}".to_owned())).map_err(|e| {
                let label = if kind == "group" { "group chat metadata" } else { "chat metadata raw" };
                DomainError::InvalidData(format!("Invalid {label} JSON: {e}"))
            })
        }).await
    }

    pub(super) async fn list_summaries_internal(
        &self,
        scope: ChatScope,
        include_metadata: bool,
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        if scope.is_empty_allowlist() {
            return Ok(Vec::new());
        }
        let cols = chat_summary_cols(include_metadata);
        self.library
            .read_async(move |conn| match scope {
                ChatScope::AllCharacters => {
                    let sql = format!(
                        "SELECT {cols} FROM chats WHERE kind = 'character' ORDER BY updated_at_ms DESC"
                    );
                    let mut stmt = conn
                        .prepare_cached(&sql)
                        .map_err(|e| map_sqlite_error("Prepare list_summaries", e))?;
                    let rows = stmt
                        .query_map([], |r| search_result_from_row(r, include_metadata))
                        .map_err(|e| map_sqlite_error("Query list_summaries", e))?;
                    rows.collect::<Result<Vec<_>, _>>()
                        .map_err(|e| map_sqlite_error("Read summary row", e))
                }
                ChatScope::CharacterOwner(owner_key) => {
                    let sql = format!(
                        "SELECT {cols} FROM chats WHERE kind = 'character' AND owner_key = ?1 ORDER BY updated_at_ms DESC"
                    );
                    let mut stmt = conn
                        .prepare_cached(&sql)
                        .map_err(|e| map_sqlite_error("Prepare list_summaries by owner", e))?;
                    let rows = stmt
                        .query_map([owner_key], |r| search_result_from_row(r, include_metadata))
                        .map_err(|e| map_sqlite_error("Query list_summaries by owner", e))?;
                    rows.collect::<Result<Vec<_>, _>>()
                        .map_err(|e| map_sqlite_error("Read summary row", e))
                }
                ChatScope::AllGroups => {
                    let sql = format!(
                        "SELECT {cols} FROM chats WHERE kind = 'group' AND owner_key = '' ORDER BY updated_at_ms DESC"
                    );
                    let mut stmt = conn
                        .prepare_cached(&sql)
                        .map_err(|e| map_sqlite_error("Prepare list group summaries", e))?;
                    let rows = stmt
                        .query_map([], |r| search_result_from_row(r, include_metadata))
                        .map_err(|e| map_sqlite_error("Query list group summaries", e))?;
                    rows.collect::<Result<Vec<_>, _>>()
                        .map_err(|e| map_sqlite_error("Read summary row", e))
                }
                ChatScope::GroupFiles(stems) => {
                    let mut results = Vec::with_capacity(stems.len());
                    for chunk in stems.chunks(SQLITE_IN_BATCH_SIZE) {
                        let placeholders = sql_in_placeholders(chunk.len());
                        let sql = format!(
                            "SELECT {cols} FROM chats WHERE kind = 'group' AND owner_key = '' AND file_name IN ({placeholders})"
                        );
                        let mut stmt = conn
                            .prepare(&sql)
                            .map_err(|e| map_sqlite_error("Prepare scoped group summaries", e))?;
                        let rows = stmt
                            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                                search_result_from_row(r, include_metadata)
                            })
                            .map_err(|e| map_sqlite_error("Query scoped group summaries", e))?;
                        for row in rows {
                            results
                                .push(row.map_err(|e| map_sqlite_error("Read summary row", e))?);
                        }
                    }
                    results.sort_by_key(|r| Reverse(r.date));
                    Ok(results)
                }
            })
            .await
    }

    pub(super) async fn list_recent_character_internal(
        &self,
        character_filter: Option<&str>,
        include_metadata: bool,
        max_entries: usize,
        pinned: &[PinnedCharacterChat],
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        let all = self
            .list_summaries_internal(ChatScope::character(character_filter), include_metadata)
            .await?;
        let pinned_keys: HashSet<(String, String)> = pinned
            .iter()
            .map(|p| {
                (
                    Self::owner_key_for_character(&p.character_name),
                    strip_jsonl_extension(&p.file_name).to_owned(),
                )
            })
            .collect();
        Ok(select_recent_with_pinned(
            all,
            &pinned_keys,
            max_entries,
            |item| {
                (
                    item.character_name.clone(),
                    strip_jsonl_extension(&item.file_name).to_owned(),
                )
            },
        ))
    }

    pub(super) async fn list_recent_group_internal(
        &self,
        chat_ids: Option<&[String]>,
        include_metadata: bool,
        max_entries: usize,
        pinned: &[PinnedGroupChat],
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        let all = self
            .list_summaries_internal(ChatScope::group(chat_ids), include_metadata)
            .await?;
        let pinned_keys: HashSet<String> = pinned
            .iter()
            .map(|p| strip_jsonl_extension(&p.chat_id).to_owned())
            .collect();
        Ok(select_recent_with_pinned(
            all,
            &pinned_keys,
            max_entries,
            |item| strip_jsonl_extension(&item.file_name).to_owned(),
        ))
    }

    /// Full-text search across chats using FTS5 trigram index (with scoped INSTR fallback for 1-2 char terms).
    pub(super) async fn search_chats_internal(
        &self,
        scope: ChatScope,
        query: &str,
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        if scope.is_empty_allowlist() {
            return Ok(Vec::new());
        }
        let normalized = normalize_search_query(query);
        let mut seen_frags = HashSet::new();
        let mut fragments: Vec<String> = normalized
            .split_whitespace()
            .filter(|s| !s.is_empty() && seen_frags.insert(*s))
            .map(ToOwned::to_owned)
            .collect();
        if fragments.is_empty() {
            return self.list_summaries_internal(scope, false).await;
        }
        // Evaluate FTS (>= 3 char) terms before short (< 3 char) scan terms, and longer terms
        // first so selective terms narrow the candidate set before less selective scans.
        fragments.sort_by_key(|frag| {
            let chars = frag.chars().count();
            (chars < 3, Reverse(chars))
        });

        self.library
            .read_async(move |conn| {
                let originally_scoped = scope.is_scoped();
                let mut active: Option<ActiveChatIds> = if originally_scoped {
                    let scoped = resolve_scope_chat_ids(conn, &scope)?;
                    if scoped.is_empty() {
                        return Ok(Vec::new());
                    }
                    Some(ActiveChatIds::from_vec(scoped))
                } else {
                    None
                };

                let mut fts_cache = ScopedFtsCache::new();

                for frag in &fragments {
                    let mut matched_for_frag = HashSet::new();
                    if frag.chars().count() >= 3 {
                        let fts_query = format!("\"{}\"", frag.replace('"', "\"\""));
                        match active.as_ref() {
                            Some(scope_ids)
                                if originally_scoped || scope_ids.len() <= SQLITE_IN_BATCH_SIZE =>
                            {
                                query_fts_chat_ids_scoped(
                                    conn,
                                    &fts_query,
                                    scope_ids,
                                    &mut fts_cache,
                                    &mut matched_for_frag,
                                )?;
                            }
                            Some(scope_ids) => {
                                query_fts_chat_ids_unbounded(
                                    conn,
                                    &fts_query,
                                    Some(scope_ids),
                                    &mut matched_for_frag,
                                )?;
                            }
                            None => {
                                query_fts_chat_ids_unbounded(
                                    conn,
                                    &fts_query,
                                    None,
                                    &mut matched_for_frag,
                                )?;
                            }
                        }
                    } else {
                        match active.as_ref() {
                            Some(scope_ids) => {
                                query_short_term_chat_ids_scoped(
                                    conn,
                                    frag,
                                    scope_ids.as_slice(),
                                    &mut matched_for_frag,
                                )?;
                            }
                            None => {
                                query_short_term_chat_ids_unscoped(
                                    conn,
                                    frag,
                                    &mut matched_for_frag,
                                )?;
                            }
                        }
                    }

                    // Also match chat file_name or header_raw for compatibility with raw JSONL search.
                    match active.as_ref() {
                        Some(scope_ids) => {
                            let unchecked: Vec<i64> = scope_ids
                                .as_slice()
                                .iter()
                                .copied()
                                .filter(|id| !matched_for_frag.contains(id))
                                .collect();
                            if !unchecked.is_empty() {
                                query_header_chat_ids_scoped(
                                    conn,
                                    frag,
                                    &unchecked,
                                    &mut matched_for_frag,
                                )?;
                            }
                        }
                        None => {
                            query_header_chat_ids_unscoped(
                                conn,
                                scope.kind(),
                                frag,
                                &mut matched_for_frag,
                            )?;
                        }
                    }

                    if matched_for_frag.is_empty() {
                        return Ok(Vec::new());
                    }
                    active = Some(ActiveChatIds::from_set(matched_for_frag));
                }

                let Some(final_ids) = active else {
                    return Ok(Vec::new());
                };
                load_summaries_by_ids(conn, scope.kind(), final_ids.as_slice(), false)
            })
            .await
    }

    pub(super) async fn tail_lines_internal(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        max_lines: usize,
    ) -> Result<ChatPayloadTail, DomainError> {
        self.library
            .read_async(move |conn| {
                let (chat_id, header, byte_size, revision): (i64, String, i64, i64) =
                    require_chat_row(
                        conn,
                        kind,
                        &owner_key,
                        &stem,
                        "id, header_raw, byte_size, revision",
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        "Query chat for tail_lines",
                    )?;

                if max_lines == 0 {
                    let count: i64 = conn
                        .query_row(
                            "SELECT message_count FROM chats WHERE id = ?1",
                            [chat_id],
                            |r| r.get(0),
                        )
                        .map_err(|e| map_sqlite_error("Read message_count", e))?;
                    return Ok(ChatPayloadTail {
                        header,
                        lines: Vec::new(),
                        cursor: ChatPayloadCursor {
                            offset: count.max(0) as u64,
                            size: byte_size.max(0) as u64,
                            modified_millis: revision,
                        },
                        has_more_before: count > 0,
                    });
                }

                let mut stmt = conn
                    .prepare_cached(
                        "SELECT msg_idx, raw_json FROM chat_messages
                         WHERE chat_id = ?1
                         ORDER BY msg_idx DESC
                         LIMIT ?2",
                    )
                    .map_err(|e| map_sqlite_error("Prepare tail_lines query", e))?;
                let mut fetched: Vec<(i64, String)> = stmt
                    .query_map(params![chat_id, max_lines as i64], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .map_err(|e| map_sqlite_error("Execute tail_lines query", e))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("Collect tail_lines", e))?;
                fetched.reverse();

                let first_idx = fetched.first().map(|(idx, _)| *idx).unwrap_or(0);
                let lines = fetched.into_iter().map(|(_, raw)| raw).collect();
                Ok(ChatPayloadTail {
                    header,
                    lines,
                    cursor: ChatPayloadCursor {
                        offset: first_idx.max(0) as u64,
                        size: byte_size.max(0) as u64,
                        modified_millis: revision,
                    },
                    has_more_before: first_idx > 0,
                })
            })
            .await
    }

    pub(super) async fn before_lines_internal(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        cursor: ChatPayloadCursor,
        max_lines: usize,
    ) -> Result<ChatPayloadChunk, DomainError> {
        self.library
            .read_async(move |conn| {
                let (chat_id, byte_size, revision): (i64, i64, i64) = require_chat_row(
                    conn,
                    kind,
                    &owner_key,
                    &stem,
                    "id, byte_size, revision",
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    "Query chat for before_lines",
                )?;

                if cursor.size != byte_size.max(0) as u64 || cursor.modified_millis != revision {
                    return Err(DomainError::InvalidData(
                        "Chat file changed since pagination cursor was issued".to_string(),
                    ));
                }

                if cursor.offset == 0 || max_lines == 0 {
                    return Ok(ChatPayloadChunk {
                        lines: Vec::new(),
                        cursor,
                        has_more_before: cursor.offset > 0,
                    });
                }

                let mut stmt = conn
                    .prepare_cached(
                        "SELECT msg_idx, raw_json FROM chat_messages
                         WHERE chat_id = ?1 AND msg_idx < ?2
                         ORDER BY msg_idx DESC
                         LIMIT ?3",
                    )
                    .map_err(|e| map_sqlite_error("Prepare before_lines query", e))?;
                let mut fetched: Vec<(i64, String)> = stmt
                    .query_map(
                        params![chat_id, cursor.offset as i64, max_lines as i64],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| map_sqlite_error("Execute before_lines query", e))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("Collect before_lines", e))?;
                fetched.reverse();

                let first_idx = fetched
                    .first()
                    .map(|(idx, _)| *idx)
                    .unwrap_or(cursor.offset as i64);
                let lines = fetched.into_iter().map(|(_, raw)| raw).collect();
                Ok(ChatPayloadChunk {
                    lines,
                    cursor: ChatPayloadCursor {
                        offset: first_idx.max(0) as u64,
                        size: byte_size.max(0) as u64,
                        modified_millis: revision,
                    },
                    has_more_before: first_idx > 0,
                })
            })
            .await
    }

    pub(super) async fn find_last_message_internal(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        query: FindLastMessageQuery,
    ) -> Result<Option<LocatedChatMessage>, DomainError> {
        let scan_limit = query.scan_limit.unwrap_or(2000);
        if scan_limit == 0 {
            return Err(DomainError::InvalidData(
                "scanLimit must be greater than 0".to_string(),
            ));
        }
        let role_filter = query.role.map(Self::role_as_str);
        let req_top = query.has_top_level_keys.unwrap_or_default();
        let req_extra = query.has_extra_keys.unwrap_or_default();

        self.library
            .read_async(move |conn| {
                let chat_id: i64 = require_chat_row(
                    conn,
                    kind,
                    &owner_key,
                    &stem,
                    "id",
                    |r| r.get(0),
                    "Lookup chat for locate",
                )?;

                let mut stmt = conn
                    .prepare_cached(
                        "SELECT msg_idx, role, raw_json FROM chat_messages
                         WHERE chat_id = ?1
                         ORDER BY msg_idx DESC
                         LIMIT ?2",
                    )
                    .map_err(|e| map_sqlite_error("Prepare locate scan", e))?;
                let rows = stmt
                    .query_map(params![chat_id, scan_limit as i64], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    })
                    .map_err(|e| map_sqlite_error("Execute locate scan", e))?;

                for row in rows {
                    let (msg_idx, role, raw_json) =
                        row.map_err(|e| map_sqlite_error("Read locate row", e))?;
                    if let Some(expected_role) = role_filter
                        && role != expected_role
                    {
                        continue;
                    }
                    let message = parse_record(raw_json.as_bytes())?;
                    if !req_top.is_empty() && !req_top.iter().all(|k| message.get(k).is_some()) {
                        continue;
                    }
                    if !req_extra.is_empty() {
                        let extra = message.get("extra").and_then(Value::as_object);
                        if !extra.is_some_and(|e| req_extra.iter().all(|k| e.get(k).is_some())) {
                            continue;
                        }
                    }
                    return Ok(Some(LocatedChatMessage {
                        index: msg_idx.max(0) as usize,
                        message,
                    }));
                }
                Ok(None)
            })
            .await
    }

    pub(super) async fn read_messages_internal(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        indices: &[usize],
    ) -> Result<ChatMessagesReadResult, DomainError> {
        let indices = indices.to_vec();
        self.library
            .read_async(move |conn| {
                let (chat_id, total_messages): (i64, i64) = require_chat_row(
                    conn,
                    kind,
                    &owner_key,
                    &stem,
                    "id, message_count",
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "Lookup chat for read_messages",
                )?;

                let mut stmt = conn
                    .prepare_cached(
                        "SELECT role, name, send_date, mes FROM chat_messages
                         WHERE chat_id = ?1 AND msg_idx = ?2",
                    )
                    .map_err(|e| map_sqlite_error("Prepare read_message by index", e))?;

                let mut messages = Vec::with_capacity(indices.len());
                for idx in indices {
                    let row = stmt
                        .query_row(params![chat_id, idx as i64], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                            ))
                        })
                        .optional()
                        .map_err(|e| map_sqlite_error("Read message by index", e))?;
                    if let Some((role, name, send_date, text)) = row {
                        messages.push(ChatMessageReadItem {
                            index: idx,
                            role: Self::parse_role(&role),
                            name: (!name.is_empty()).then_some(name),
                            send_date: (!send_date.is_empty()).then_some(send_date),
                            text,
                        });
                    }
                }
                Ok(ChatMessagesReadResult {
                    total_messages: total_messages.max(0) as usize,
                    messages,
                })
            })
            .await
    }

    pub(super) async fn get_raw_message_internal(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        index: usize,
    ) -> Result<Option<Value>, DomainError> {
        let index_i64 = i64::try_from(index).map_err(|_| {
            DomainError::InvalidData(format!("Message index {index} exceeds SQLite range"))
        })?;
        self.library
            .read_async(move |conn| {
                let chat_id: i64 = require_chat_row(
                    conn,
                    kind,
                    &owner_key,
                    &stem,
                    "id",
                    |r| r.get(0),
                    "Lookup chat for raw message by index",
                )?;
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT raw_json FROM chat_messages WHERE chat_id = ?1 AND msg_idx = ?2",
                        params![chat_id, index_i64],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Read raw message by index", e))?;
                match raw {
                    Some(text) => {
                        let parsed = serde_json::from_str::<Value>(&text).map_err(|e| {
                            DomainError::InvalidData(format!(
                                "Corrupt JSONL message at index {index} in {kind} chat `{stem}`: {e}"
                            ))
                        })?;
                        if !parsed.is_object() {
                            return Err(DomainError::InvalidData(format!(
                                "JSONL message at index {index} in {kind} chat `{stem}` must be a JSON object"
                            )));
                        }
                        Ok(Some(parsed))
                    }
                    None => Ok(None),
                }
            })
            .await
    }

    pub(super) async fn search_messages_internal(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        query: ChatMessageSearchQuery,
    ) -> Result<Vec<ChatMessageSearchHit>, DomainError> {
        if query.limit == 0 {
            return Ok(Vec::new());
        }
        let tokens = build_query_tokens(&query.query);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        let needs_lower = tokens
            .iter()
            .any(|t| t.chars().any(|ch| ch.is_ascii_alphabetic()));
        let filters = query.filters.clone();
        let macro_engine = query.macro_engine.clone();
        let limit = query.limit;

        self.library
            .read_async(move |conn| {
                let (chat_id, total_count): (i64, i64) = require_chat_row(
                    conn,
                    kind,
                    &owner_key,
                    &stem,
                    "id, message_count",
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "Lookup chat for message search",
                )?;

                let total = total_count.max(0) as usize;
                let mut start_idx = filters.as_ref().and_then(|f| f.start_index).unwrap_or(0);
                let end_idx = filters
                    .as_ref()
                    .and_then(|f| f.end_index)
                    .unwrap_or(total.saturating_sub(1))
                    .min(total.saturating_sub(1));
                if let Some(scan_limit) = filters.as_ref().and_then(|f| f.scan_limit) {
                    let scan_start = total.saturating_sub(scan_limit);
                    start_idx = start_idx.max(scan_start);
                }
                if total == 0 || start_idx > end_idx {
                    return Ok(Vec::new());
                }
                let role_filter = filters.as_ref().and_then(|f| f.role).map(Self::role_as_str);

                let mut stmt = conn
                    .prepare_cached(
                        "SELECT msg_idx, role, mes FROM chat_messages
                         WHERE chat_id = ?1 AND msg_idx >= ?2 AND msg_idx <= ?3
                         ORDER BY msg_idx DESC",
                    )
                    .map_err(|e| map_sqlite_error("Prepare chat_messages search", e))?;
                let rows = stmt
                    .query_map(params![chat_id, start_idx as i64, end_idx as i64], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    })
                    .map_err(|e| map_sqlite_error("Query chat_messages search", e))?;

                struct ScoredHit {
                    score: f32,
                    index: usize,
                    role: ChatMessageRole,
                    text: String,
                    first_pos: Option<usize>,
                }
                impl PartialEq for ScoredHit {
                    fn eq(&self, other: &Self) -> bool {
                        self.cmp(other).is_eq()
                    }
                }
                impl Eq for ScoredHit {}
                impl PartialOrd for ScoredHit {
                    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                        Some(self.cmp(other))
                    }
                }
                impl Ord for ScoredHit {
                    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                        self.score
                            .total_cmp(&other.score)
                            .then_with(|| self.index.cmp(&other.index))
                    }
                }

                let mut heap: BinaryHeap<Reverse<ScoredHit>> =
                    BinaryHeap::with_capacity(limit.min(1024));
                for row in rows {
                    let (msg_idx, role_str, mes) =
                        row.map_err(|e| map_sqlite_error("Read search message row", e))?;
                    if let Some(expected) = role_filter
                        && role_str != expected
                    {
                        continue;
                    }
                    let text_to_search = if let Some(ref macros) = macro_engine {
                        macros
                            .render(&mes, MAX_EXPANDED_TEXT_BYTES)
                            .map(|cow| cow.into_owned())
                            .unwrap_or(mes)
                    } else {
                        mes
                    };
                    let (score, first_pos) = score_text(&text_to_search, &tokens, needs_lower);
                    if score <= 0.0 {
                        continue;
                    }
                    let index = msg_idx.max(0) as usize;
                    if heap.len() == limit
                        && let Some(Reverse(min_top)) = heap.peek()
                        && score
                            .total_cmp(&min_top.score)
                            .then_with(|| index.cmp(&min_top.index))
                            .is_le()
                    {
                        continue;
                    }
                    let candidate = ScoredHit {
                        score,
                        index,
                        role: Self::parse_role(&role_str),
                        text: text_to_search,
                        first_pos,
                    };
                    if heap.len() < limit {
                        heap.push(Reverse(candidate));
                    } else {
                        heap.pop();
                        heap.push(Reverse(candidate));
                    }
                }

                let mut out: Vec<ScoredHit> = heap.into_iter().map(|Reverse(h)| h).collect();
                out.sort_by(|a, b| b.cmp(a));
                Ok(out
                    .into_iter()
                    .map(|h| {
                        let snippet = snippet_from_text(&h.text, h.first_pos, needs_lower);
                        ChatMessageSearchHit {
                            index: h.index,
                            score: h.score,
                            snippet,
                            role: h.role,
                            text: h.text,
                        }
                    })
                    .collect())
            })
            .await
    }

    pub(super) fn resolve_store_owner_in_conn(
        conn: &Connection,
        kind: &str,
        owner_key: &str,
        stem: &str,
    ) -> Result<(String, String), DomainError> {
        if kind == "group" {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT id FROM chats WHERE kind = 'group' AND owner_key = '' AND file_name = ?1",
                    [stem],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| map_sqlite_error("Lookup group chat for store", e))?;
            if exists.is_none() {
                return Err(DomainError::NotFound(format!(
                    "Group chat not found: {stem}"
                )));
            }
            return Ok((String::new(), stem.to_owned()));
        }

        let integrity: Option<Option<String>> = conn
            .query_row(
                "SELECT integrity FROM chats WHERE kind = 'character' AND owner_key = ?1 AND file_name = ?2",
                params![owner_key, stem],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| map_sqlite_error("Lookup character chat integrity for store", e))?;
        match integrity {
            None => Err(DomainError::NotFound(format!(
                "Character chat not found: {owner_key}/{stem}"
            ))),
            Some(Some(val)) if !val.is_empty() => {
                if tt_domain::models::filename::sanitize_filename(&val) != val {
                    return Err(DomainError::InvalidData(
                        "Chat metadata integrity is not a valid store identity".to_string(),
                    ));
                }
                Ok((owner_key.to_owned(), val))
            }
            Some(_) => Err(DomainError::InvalidData(
                "Character chat has no integrity identity for extension store".to_string(),
            )),
        }
    }

    pub(super) async fn chat_store_get(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        namespace: &str,
        key: &str,
    ) -> Result<Box<RawValue>, DomainError> {
        let ns = validate_store_identifier(namespace, "chat", "namespace")?.to_owned();
        let k = validate_store_identifier(key, "chat", "key")?.to_owned();
        self.library
            .read_async(move |conn| {
                let (store_owner_key, owner_id) =
                    Self::resolve_store_owner_in_conn(conn, kind, &owner_key, &stem)?;
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT raw_json FROM chat_store_kv
                         WHERE scope_kind = ?1 AND owner_key = ?2 AND owner_identity = ?3 AND namespace = ?4 AND entry_key = ?5",
                        params![kind, store_owner_key, owner_id, ns, k],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Read chat_store_kv", e))?;
                let Some(text) = raw else {
                    return Err(DomainError::NotFound(format!(
                        "Chat store entry not found: {ns}/{k}"
                    )));
                };
                RawValue::from_string(text).map_err(|e| {
                    DomainError::InvalidData(format!("Invalid chat store JSON: {e}"))
                })
            })
            .await
    }

    pub(super) async fn chat_store_set(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        namespace: &str,
        key: &str,
        value_json: &str,
    ) -> Result<(), DomainError> {
        let ns = validate_store_identifier(namespace, "chat", "namespace")?.to_owned();
        let k = validate_store_identifier(key, "chat", "key")?.to_owned();
        extension_store_json::validate(value_json.as_bytes())
            .map_err(|e| DomainError::InvalidData(format!("Invalid chat store JSON: {e}")))?;
        let val = value_json.to_owned();
        self.library
            .tx_async(move |tx| {
                let (store_owner_key, owner_id) =
                    Self::resolve_store_owner_in_conn(tx, kind, &owner_key, &stem)?;
                tx.execute(
                    "INSERT OR REPLACE INTO chat_store_kv
                        (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![kind, store_owner_key, owner_id, ns, k, val, now_epoch_ms()],
                )
                .map_err(|e| map_sqlite_error("Write chat_store_kv", e))?;
                Ok(())
            })
            .await
    }

    pub(super) async fn chat_store_update(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        namespace: &str,
        key: &str,
        value_json: &str,
    ) -> Result<(), DomainError> {
        let ns = validate_store_identifier(namespace, "chat", "namespace")?.to_owned();
        let k = validate_store_identifier(key, "chat", "key")?.to_owned();
        extension_store_json::validate(value_json.as_bytes())
            .map_err(|e| DomainError::InvalidData(format!("Invalid chat store patch JSON: {e}")))?;
        let patch = value_json.to_owned();
        self.library
            .tx_async(move |tx| {
                let (store_owner_key, owner_id) =
                    Self::resolve_store_owner_in_conn(tx, kind, &owner_key, &stem)?;
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT raw_json FROM chat_store_kv
                         WHERE scope_kind = ?1 AND owner_key = ?2 AND owner_identity = ?3 AND namespace = ?4 AND entry_key = ?5",
                        params![kind, store_owner_key, owner_id, ns, k],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Read chat_store_kv for update", e))?;
                let merged = extension_store_json::merge(
                    existing.as_deref().map(str::as_bytes),
                    patch.as_bytes(),
                )
                .map_err(|e| DomainError::InvalidData(format!("Merge chat store JSON failed: {e}")))?;
                let merged_str = String::from_utf8(merged)
                    .map_err(|e| DomainError::InvalidData(format!("Merged UTF-8 error: {e}")))?;
                tx.execute(
                    "INSERT OR REPLACE INTO chat_store_kv
                        (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![kind, store_owner_key, owner_id, ns, k, merged_str, now_epoch_ms()],
                )
                .map_err(|e| map_sqlite_error("Persist updated chat_store_kv", e))?;
                Ok(())
            })
            .await
    }

    pub(super) async fn chat_store_rename(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        namespace: &str,
        key: &str,
        new_key: &str,
    ) -> Result<(), DomainError> {
        let ns = validate_store_identifier(namespace, "chat", "namespace")?.to_owned();
        let from = validate_store_identifier(key, "chat", "key")?.to_owned();
        let to = validate_store_identifier(new_key, "chat", "newKey")?.to_owned();
        if from == to {
            return Ok(());
        }
        self.library
            .tx_async(move |tx| {
                let (store_owner_key, owner_id) =
                    Self::resolve_store_owner_in_conn(tx, kind, &owner_key, &stem)?;
                let exists: bool = tx
                    .query_row(
                        "SELECT 1 FROM chat_store_kv
                         WHERE scope_kind = ?1 AND owner_key = ?2 AND owner_identity = ?3 AND namespace = ?4 AND entry_key = ?5",
                        params![kind, store_owner_key, owner_id, ns, to],
                        |_| Ok(()),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check chat_store_kv target", e))?
                    .is_some();
                if exists {
                    return Err(DomainError::InvalidData(format!(
                        "Chat store key already exists: {ns}/{to}"
                    )));
                }
                let updated = tx
                    .execute(
                        "UPDATE chat_store_kv SET entry_key = ?1, updated_at_ms = ?2
                         WHERE scope_kind = ?3 AND owner_key = ?4 AND owner_identity = ?5 AND namespace = ?6 AND entry_key = ?7",
                        params![to, now_epoch_ms(), kind, store_owner_key, owner_id, ns, from],
                    )
                    .map_err(|e| map_sqlite_error("Rename chat_store_kv", e))?;
                if updated == 0 {
                    return Err(DomainError::NotFound(format!(
                        "Chat store entry not found: {ns}/{from}"
                    )));
                }
                Ok(())
            })
            .await
    }

    pub(super) async fn chat_store_delete(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        namespace: &str,
        key: &str,
    ) -> Result<(), DomainError> {
        let ns = validate_store_identifier(namespace, "chat", "namespace")?.to_owned();
        let k = validate_store_identifier(key, "chat", "key")?.to_owned();
        self.library
            .tx_async(move |tx| {
                let (store_owner_key, owner_id) =
                    Self::resolve_store_owner_in_conn(tx, kind, &owner_key, &stem)?;
                let deleted = tx
                    .execute(
                        "DELETE FROM chat_store_kv
                         WHERE scope_kind = ?1 AND owner_key = ?2 AND owner_identity = ?3 AND namespace = ?4 AND entry_key = ?5",
                        params![kind, store_owner_key, owner_id, ns, k],
                    )
                    .map_err(|e| map_sqlite_error("Delete chat_store_kv", e))?;
                if deleted == 0 {
                    return Err(DomainError::NotFound(format!(
                        "Chat store entry not found: {ns}/{k}"
                    )));
                }
                Ok(())
            })
            .await
    }

    pub(super) async fn chat_store_list(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        namespace: &str,
    ) -> Result<Vec<String>, DomainError> {
        let ns = validate_store_identifier(namespace, "chat", "namespace")?.to_owned();
        self.library
            .read_async(move |conn| {
                let (store_owner_key, owner_id) =
                    Self::resolve_store_owner_in_conn(conn, kind, &owner_key, &stem)?;
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT entry_key FROM chat_store_kv
                         WHERE scope_kind = ?1 AND owner_key = ?2 AND owner_identity = ?3 AND namespace = ?4
                         ORDER BY entry_key ASC",
                    )
                    .map_err(|e| map_sqlite_error("Prepare chat_store_kv list", e))?;
                let rows = stmt
                    .query_map(params![kind, store_owner_key, owner_id, ns], |r| {
                        r.get::<_, String>(0)
                    })
                    .map_err(|e| map_sqlite_error("Query chat_store_kv list", e))?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("Collect chat_store_kv list", e))
            })
            .await
    }

    pub(super) async fn import_character_chat_file(
        &self,
        character_name: &str,
        character_display_name: &str,
        user_name: &str,
        file_path: &Path,
        format: &str,
    ) -> Result<Vec<String>, DomainError> {
        let owner_key = Self::owner_key_for_character(character_name);
        let raw_text = tokio::fs::read_to_string(file_path).await.map_err(|e| {
            DomainError::InternalError(format!("Failed to read chat import file: {e}"))
        })?;
        let display = character_display_name.to_owned();
        let user = user_name.to_owned();
        let fmt = format.to_ascii_lowercase();

        let payloads: Vec<Vec<u8>> = if fmt == "jsonl" {
            vec![import_chat_jsonl_bytes(&raw_text)?]
        } else {
            let value: Value = serde_json::from_str(&raw_text)
                .map_err(|e| DomainError::InvalidData(format!("Invalid import JSON: {e}")))?;
            let converted = import_chat_payloads_from_json(&value, &user, &display)?;
            let mut encoded = Vec::with_capacity(converted.len());
            for objects in converted {
                let mut buf = Vec::new();
                for obj in objects {
                    serde_json::to_writer(&mut buf, &obj).map_err(|e| {
                        DomainError::InternalError(format!("Serialize imported chat: {e}"))
                    })?;
                    buf.push(b'\n');
                }
                encoded.push(buf);
            }
            encoded
        };

        let base_stem = sanitize_filename(&format!(
            "{} - {}",
            if display.trim().is_empty() {
                &owner_key
            } else {
                &display
            },
            chrono::Utc::now().format("%Y-%m-%d@%Hh%Mm%Ss")
        ));
        self.library
            .tx_async(move |tx| {
                let mut created = Vec::with_capacity(payloads.len());
                for (idx, bytes) in payloads.into_iter().enumerate() {
                    let candidate_base = if idx == 0 {
                        base_stem.clone()
                    } else {
                        format!("{base_stem}_{idx}")
                    };
                    let stem = next_unique_chat_stem(tx, "character", &owner_key, &candidate_base)?;
                    Self::upsert_chat_bytes_in_tx(
                        tx,
                        "character",
                        &owner_key,
                        &stem,
                        &bytes,
                        true,
                    )?;
                    created.push(format!("{stem}.jsonl"));
                }
                Ok(created)
            })
            .await
    }

    pub(super) async fn list_character_identities_internal(
        &self,
        character_name: &str,
    ) -> Result<Vec<CharacterChatIdentity>, DomainError> {
        let owner_key = Self::owner_key_for_character(character_name);
        self.library
            .read_async(move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT file_name, integrity FROM chats
                         WHERE kind = 'character' AND owner_key = ?1
                         ORDER BY file_name ASC",
                    )
                    .map_err(|e| map_sqlite_error("Prepare list_character_chat_identities", e))?;
                let rows = stmt
                    .query_map([owner_key], |r| {
                        Ok(CharacterChatIdentity {
                            file_name: format!("{}.jsonl", r.get::<_, String>(0)?),
                            integrity: r.get(1)?,
                        })
                    })
                    .map_err(|e| map_sqlite_error("Query list_character_chat_identities", e))?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("Collect list_character_chat_identities", e))
            })
            .await
    }

    pub(super) fn parse_chat_model(
        fallback_character_name: &str,
        stem: &str,
        parsed: &ParsedChatPayload,
    ) -> Result<Chat, DomainError> {
        let header: Value = serde_json::from_str(&parsed.header_raw)
            .map_err(|e| DomainError::InvalidData(format!("Invalid chat header JSON: {e}")))?;
        let user_name = header
            .get("user_name")
            .and_then(Value::as_str)
            .unwrap_or("User")
            .to_string();
        let character_name = header
            .get("character_name")
            .and_then(Value::as_str)
            .unwrap_or(fallback_character_name)
            .to_string();
        let create_date = header
            .get("create_date")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut chat = Chat {
            user_name,
            character_name,
            create_date,
            file_name: Some(stem.to_owned()),
            ..Default::default()
        };
        if let Some(meta) = header.get("chat_metadata") {
            chat.chat_metadata = serde_json::from_value(meta.clone())
                .map_err(|e| DomainError::InvalidData(format!("Invalid chat_metadata: {e}")))?;
        }
        for row in &parsed.messages {
            let msg = serde_json::from_str(&row.raw_json)
                .map_err(|e| DomainError::InvalidData(format!("Invalid chat message: {e}")))?;
            chat.add_message(msg);
        }
        Ok(chat)
    }

    pub(super) fn encode_chat_model_jsonl(chat: &Chat) -> Result<Vec<u8>, DomainError> {
        let mut bytes = Vec::new();
        let header = serde_json::json!({
            "user_name": chat.user_name,
            "character_name": chat.character_name,
            "create_date": chat.create_date,
            "chat_metadata": chat.chat_metadata,
        });
        serde_json::to_writer(&mut bytes, &header)
            .map_err(|e| DomainError::InternalError(format!("Serialize chat header: {e}")))?;
        bytes.push(b'\n');
        for message in &chat.messages {
            serde_json::to_writer(&mut bytes, message)
                .map_err(|e| DomainError::InternalError(format!("Serialize chat message: {e}")))?;
            bytes.push(b'\n');
        }
        Ok(bytes)
    }
}

pub(super) fn next_unique_chat_stem(
    tx: &Transaction<'_>,
    kind: &str,
    owner_key: &str,
    base: &str,
) -> Result<String, DomainError> {
    let mut candidate = base.to_owned();
    let mut counter = 1u32;
    loop {
        let exists: bool = tx
            .query_row(
                "SELECT 1 FROM chats WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3",
                params![kind, owner_key, candidate],
                |_| Ok(()),
            )
            .optional()
            .map_err(|e| map_sqlite_error("Check chat stem uniqueness", e))?
            .is_some();
        if !exists {
            return Ok(candidate);
        }
        candidate = format!("{base} ({counter})");
        counter += 1;
    }
}

fn bigram_tokens(value: &str, limit: usize) -> Vec<String> {
    let chars: Vec<char> = value.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    if chars.len() == 1 {
        return vec![value.to_string()];
    }
    let total = chars.len() - 1;
    let step = total.div_ceil(limit);
    let mut seen = HashSet::new();
    let mut tokens = Vec::new();
    for idx in (0..total).step_by(step) {
        let token = format!("{}{}", chars[idx], chars[idx + 1]);
        if seen.insert(token.clone()) {
            tokens.push(token);
        }
    }
    tokens
}

fn has_word_chars(value: &str) -> bool {
    value.chars().any(|ch| ch.is_alphanumeric() || ch == '_')
}

fn build_query_tokens(query: &str) -> Vec<String> {
    let normalized = normalize_search_query(query);
    if normalized.is_empty() {
        return Vec::new();
    }
    let base: Vec<String> = normalized
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .map(ToString::to_string)
        .collect();
    let expanded = if base.len() == 1 {
        let token = &base[0];
        let count = token.chars().count();
        if count <= 2 || !has_word_chars(token) {
            base
        } else {
            let mut out = bigram_tokens(token, MAX_BIGRAM_TOKENS_PER_SEGMENT);
            if count <= 8 && out.len() < MAX_BIGRAM_TOKENS_PER_SEGMENT {
                out.insert(0, token.clone());
            }
            out
        }
    } else {
        let mut out = Vec::new();
        for token in base {
            let count = token.chars().count();
            let is_ascii = token.chars().any(|ch| ch.is_ascii_alphanumeric());
            if has_word_chars(&token) && !is_ascii && count >= 8 {
                out.extend(bigram_tokens(&token, 8));
            } else {
                out.push(token);
            }
        }
        out
    };

    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for t in expanded {
        if !t.is_empty() && seen.insert(t.clone()) {
            unique.push(t);
        }
    }
    if unique.len() <= MAX_QUERY_TOKENS {
        unique
    } else {
        let step = unique.len().div_ceil(MAX_QUERY_TOKENS);
        unique
            .into_iter()
            .step_by(step)
            .take(MAX_QUERY_TOKENS)
            .collect()
    }
}

fn score_text(text: &str, tokens: &[String], needs_lower: bool) -> (f32, Option<usize>) {
    if text.trim().is_empty() || tokens.is_empty() {
        return (0.0, None);
    }
    let lowered;
    let haystack = if needs_lower {
        lowered = text.to_lowercase();
        lowered.as_str()
    } else {
        text
    };
    let mut total_weight = 0usize;
    let mut matched_weight = 0usize;
    let mut first_match: Option<usize> = None;
    for token in tokens {
        let w = token.chars().count().clamp(1, 8);
        total_weight += w;
        if let Some(pos) = haystack.find(token) {
            matched_weight += w;
            first_match = Some(first_match.map_or(pos, |prev| prev.min(pos)));
        }
    }
    if total_weight == 0 || matched_weight == 0 {
        (0.0, first_match)
    } else {
        (matched_weight as f32 / total_weight as f32, first_match)
    }
}

fn char_index_for_lowercased_byte_offset(text: &str, lowered_byte_offset: usize) -> usize {
    if text.is_ascii() {
        return if lowered_byte_offset <= text.len() {
            lowered_byte_offset
        } else {
            0
        };
    }
    let mut acc = 0usize;
    let mut total_chars = 0usize;
    for (char_idx, ch) in text.chars().enumerate() {
        acc += if ch.is_ascii() {
            1
        } else {
            ch.to_lowercase().map(char::len_utf8).sum::<usize>()
        };
        if lowered_byte_offset < acc {
            return char_idx;
        }
        total_chars = char_idx + 1;
    }
    if lowered_byte_offset == acc {
        total_chars
    } else {
        0
    }
}

fn snippet_from_text(
    text: &str,
    match_byte: Option<usize>,
    match_byte_is_lowercased: bool,
) -> String {
    let total_chars = text.chars().count();
    if total_chars <= SNIPPET_MAX_CHARS {
        return text.to_string();
    }
    if let Some(byte_index) = match_byte {
        let prefix_chars = if match_byte_is_lowercased {
            char_index_for_lowercased_byte_offset(text, byte_index)
        } else {
            text.get(..byte_index).unwrap_or_default().chars().count()
        };
        let start = prefix_chars.saturating_sub(SNIPPET_CONTEXT_BEFORE);
        let end = (start + SNIPPET_MAX_CHARS).min(total_chars);
        let core: String = text.chars().skip(start).take(end - start).collect();
        let prefix = if start > 0 { "..." } else { "" };
        let suffix = if end < total_chars { "..." } else { "" };
        format!("{prefix}{core}{suffix}")
    } else {
        let core: String = text.chars().take(SNIPPET_MAX_CHARS).collect();
        format!("{core}...")
    }
}
