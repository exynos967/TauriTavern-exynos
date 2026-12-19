use serde_json::json;

use super::{WORLDINFO_LIST_CATALOG, WORLDINFO_READ_ENTRY, WORLDINFO_SEARCH};
use tt_domain::models::tool::{ToolDescriptor, ToolId};

pub(in crate::services::agent_tools) fn worldinfo_list_catalog_descriptor() -> ToolDescriptor {
    ToolDescriptor {
        id: ToolId::builtin(WORLDINFO_LIST_CATALOG).expect("builtin tool name must be valid"),
        title: Some("World Info List Catalog".to_string()),
        description: Some(
            "Browse the L0 catalog of World Info entries across active or all installed lorebooks without loading full entry bodies. Use this to inspect available lorebook entries and obtain worldinfo:{book}#{uid} refs for worldinfo_read_entry."
                .to_string(),
        ),
        input_schema: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "book": {
                    "type": "string",
                    "description": "Optional specific World Info book name to inspect."
                },
                "scope": {
                    "type": "string",
                    "enum": ["active", "all"],
                    "description": "Which books to browse when `book` is omitted: `active` (chat/character bound books, default) or `all` (every installed book)."
                },
                "filter": {
                    "type": "string",
                    "enum": ["all", "constant", "activated"],
                    "description": "Filter returned entries: `all` (default), `constant` (blue-light), or `activated` (activated in current turn)."
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "0-based pagination offset (default 0)."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 100,
                    "description": "Maximum number of catalog entries to return (default 50, max 100)."
                }
            }
        }),
        output_schema: None,
        annotations: json!({ "readOnly": true, "sourceKind": "worldInfo" }),
    }
}

pub(in crate::services::agent_tools) fn worldinfo_search_descriptor() -> ToolDescriptor {
    ToolDescriptor {
        id: ToolId::builtin(WORLDINFO_SEARCH).expect("builtin tool name must be valid"),
        title: Some("World Info Search".to_string()),
        description: Some(
            "Search across World Info books using hybrid recall (keyword, FTS5 full-text, semantic vector, and entity-relation graph). Returns ranked L1 summary cards and worldinfo:{book}#{uid} refs. Follow up with worldinfo_read_entry for exact L2 text."
                .to_string(),
        ),
        input_schema: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query text (keywords, entity names, or natural-language question)."
                },
                "books": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional list of World Info book names to search. Omit to search active books (or all books when none are bound)."
                },
                "modes": {
                    "type": "array",
                    "items": {
                        "type": "string",
                        "enum": ["keyword", "fts", "vector", "graph"]
                    },
                    "description": "Optional recall channels to enable. Defaults to all four channels."
                },
                "top_k": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 20,
                    "description": "Maximum number of ranked hits to return (default 8, max 20)."
                }
            },
            "required": ["query"]
        }),
        output_schema: None,
        annotations: json!({ "readOnly": true, "sourceKind": "worldInfo" }),
    }
}

pub(in crate::services::agent_tools) fn worldinfo_read_entry_descriptor() -> ToolDescriptor {
    ToolDescriptor {
        id: ToolId::builtin(WORLDINFO_READ_ENTRY).expect("builtin tool name must be valid"),
        title: Some("World Info Read Entry".to_string()),
        description: Some(
            "Read full or line-sliced L2 content and metadata for one or more World Info entries identified by `worldinfo:{book}#{uid}` refs (from the L0 catalog, L1 cards, worldinfo_list_catalog, or worldinfo_search). Oversized entries return a bounded preview with nextStartLine."
                .to_string(),
        ),
        input_schema: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "entries": {
                    "type": "array",
                    "description": "Entries to read (1 to 20 items).",
                    "minItems": 1,
                    "maxItems": 20,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "ref": {
                                "type": "string",
                                "description": "Canonical World Info ref in `worldinfo:{book}#{uid}` format."
                            },
                            "start_line": {
                                "type": "integer",
                                "minimum": 1,
                                "description": "Optional 1-based starting line inside the entry content."
                            },
                            "line_count": {
                                "type": "integer",
                                "minimum": 1,
                                "description": "Optional number of lines to read."
                            }
                        },
                        "required": ["ref"]
                    }
                }
            },
            "required": ["entries"]
        }),
        output_schema: None,
        annotations: json!({ "readOnly": true, "sourceKind": "worldInfo" }),
    }
}
