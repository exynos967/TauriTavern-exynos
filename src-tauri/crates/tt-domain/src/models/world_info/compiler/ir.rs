//! Typed Intermediate Representation (IR) models for compiled WorldInfo entries.

use serde::{Deserialize, Serialize};

/// Schema version of the compiled WorldInfo IR persisted and consumed by the planner.
///
/// Version 2 incorporates UTF-8 BOM / SQL-cond / unclosed `<WORLD_...>` module splitting
/// and EJS control-flow stripping, automatically invalidating and recompiling stale v1
/// persisted IR without requiring source edits.
/// Version 3 introduces first-class `turn_contract` classification and expanded
/// RPG/gameplay/contract cues, automatically invalidating and recompiling stale v2
/// persisted IR without requiring source edits.
/// Version 4 adds compound Chinese key splitting, pure structural XML/HTML wrapper
/// filtering, and structured rule metadata (`rule_name`/`rule_key`/`tags`) trigger intent
/// extraction, automatically invalidating and recompiling stale v3 persisted IR.
pub const WORLD_IR_VERSION: u32 = 4;

/// Semantic role inferred or compiled for a WorldInfo entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntrySemanticRole {
    Executable,
    #[default]
    DeclarativeEntity,
    ProceduralSkill,
    ReferenceKnowledge,
    AssetComponent,
}

impl EntrySemanticRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Executable => "executable",
            Self::DeclarativeEntity => "declarative_entity",
            Self::ProceduralSkill => "procedural_skill",
            Self::ReferenceKnowledge => "reference_knowledge",
            Self::AssetComponent => "asset_component",
        }
    }

    pub fn try_parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "executable" => Some(Self::Executable),
            "declarative_entity" => Some(Self::DeclarativeEntity),
            "procedural_skill" => Some(Self::ProceduralSkill),
            "reference_knowledge" => Some(Self::ReferenceKnowledge),
            "asset_component" => Some(Self::AssetComponent),
            _ => None,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::try_parse_str(value).unwrap_or_default()
    }
}

/// Runtime audience controlling whether an entry belongs in foreground context synthesis.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryAudience {
    #[default]
    Foreground,
    BackgroundUpdaterOnly,
    SystemOnly,
}

impl EntryAudience {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Foreground => "foreground",
            Self::BackgroundUpdaterOnly => "background_updater_only",
            Self::SystemOnly => "system_only",
        }
    }

    pub fn try_parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "foreground" => Some(Self::Foreground),
            "background_updater_only" => Some(Self::BackgroundUpdaterOnly),
            "system_only" => Some(Self::SystemOnly),
            _ => None,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::try_parse_str(value).unwrap_or_default()
    }
}

/// Provenance of how a compiled entry record was produced.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompilerSourceMode {
    #[default]
    LocalHeuristic,
    LlmCompiled,
    AcuImported,
}

impl CompilerSourceMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalHeuristic => "local_heuristic",
            Self::LlmCompiled => "llm_compiled",
            Self::AcuImported => "acu_imported",
        }
    }

    pub fn try_parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "local_heuristic" => Some(Self::LocalHeuristic),
            "llm_compiled" => Some(Self::LlmCompiled),
            "acu_imported" => Some(Self::AcuImported),
            _ => None,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::try_parse_str(value).unwrap_or_default()
    }
}

/// Granular kind of a compiled unit extracted from an entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitKind {
    #[default]
    EntityFacet,
    SkillDirective,
    ReferenceFact,
}

impl UnitKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EntityFacet => "entity_facet",
            Self::SkillDirective => "skill_directive",
            Self::ReferenceFact => "reference_fact",
        }
    }

    pub fn try_parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "entity_facet" => Some(Self::EntityFacet),
            "skill_directive" => Some(Self::SkillDirective),
            "reference_fact" => Some(Self::ReferenceFact),
            _ => None,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::try_parse_str(value).unwrap_or_default()
    }
}

/// Epistemic view attached to a compiled knowledge triple.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TripleViewKind {
    #[default]
    World,
    Belief,
    Development,
}

impl TripleViewKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::World => "world",
            Self::Belief => "belief",
            Self::Development => "development",
        }
    }

    pub fn try_parse_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "world" => Some(Self::World),
            "belief" => Some(Self::Belief),
            "development" => Some(Self::Development),
            _ => None,
        }
    }

    pub fn parse_str(value: &str) -> Self {
        Self::try_parse_str(value).unwrap_or_default()
    }
}

/// Byte-accurate provenance pointer back into a WorldInfo entry's UTF-8 `content`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSpan {
    pub book_name: String,
    pub uid: i64,
    pub byte_start: usize,
    pub byte_end: usize,
}

impl SourceSpan {
    /// Extracts the referenced slice from `content`, returning `None` if offsets are
    /// out of bounds, inverted, or do not lie on valid UTF-8 character boundaries.
    pub fn extract_slice<'a>(&self, content: &'a str) -> Option<&'a str> {
        if self.byte_start > self.byte_end || self.byte_end > content.len() {
            return None;
        }
        if !content.is_char_boundary(self.byte_start) || !content.is_char_boundary(self.byte_end) {
            return None;
        }
        content.get(self.byte_start..self.byte_end)
    }
}

/// Entry-level compiled IR metadata (`world_compiled_entries`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledEntryRecord {
    pub book_name: String,
    pub uid: i64,
    pub content_sha256: String,
    pub ir_version: u32,
    pub role_kind: EntrySemanticRole,
    pub audience: EntryAudience,
    pub compiler_mode: CompilerSourceMode,
    pub core_card: String,
    #[serde(default)]
    pub disambiguation_hints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guarded_external_predicate: Option<String>,
    pub compiled_at_ms: i64,
}

/// Structural unit compiled from a WorldInfo entry (`world_compiled_units`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledUnit {
    pub unit_id: String,
    pub book_name: String,
    pub uid: i64,
    pub content_sha256: String,
    pub unit_kind: UnitKind,
    pub facet: String,
    pub domain_slot: String,
    #[serde(default)]
    pub exclusive_group: String,
    pub title: String,
    pub compact_text: String,
    pub activation_condition: String,
    pub termination_condition: String,
    #[serde(default)]
    pub trigger_intents: Vec<String>,
    pub byte_start: usize,
    pub byte_end: usize,
    pub token_count: usize,
}

impl CompiledUnit {
    /// Returns the byte-accurate `SourceSpan` pointing back into the source entry's content.
    pub fn source_span(&self) -> SourceSpan {
        SourceSpan {
            book_name: self.book_name.clone(),
            uid: self.uid,
            byte_start: self.byte_start,
            byte_end: self.byte_end,
        }
    }
}

/// Weighted relational triple extracted during compilation (`world_compiled_triples`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledTriple {
    pub book_name: String,
    pub uid: i64,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub view_kind: TripleViewKind,
    pub unit_id: String,
    pub weight: f32,
}

/// Book-level compiled manifest summarizing domain coverage and skill slots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledBookManifest {
    pub book_name: String,
    pub book_revision: i64,
    pub book_role: String,
    pub domain_summary: String,
    #[serde(default)]
    pub skill_slots: Vec<String>,
    pub entity_count: usize,
    pub compiled_entry_count: usize,
    pub updated_at_ms: i64,
}

/// Complete compiled output for a single WorldInfo entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledEntryBundle {
    pub entry: CompiledEntryRecord,
    #[serde(default)]
    pub units: Vec<CompiledUnit>,
    #[serde(default)]
    pub triples: Vec<CompiledTriple>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_str_roundtrips_and_defaults_are_stable() {
        for role in [
            EntrySemanticRole::Executable,
            EntrySemanticRole::DeclarativeEntity,
            EntrySemanticRole::ProceduralSkill,
            EntrySemanticRole::ReferenceKnowledge,
            EntrySemanticRole::AssetComponent,
        ] {
            assert_eq!(EntrySemanticRole::parse_str(role.as_str()), role);
            assert_eq!(EntrySemanticRole::try_parse_str(role.as_str()), Some(role));
        }
        assert_eq!(
            EntrySemanticRole::parse_str("unknown"),
            EntrySemanticRole::DeclarativeEntity
        );

        for audience in [
            EntryAudience::Foreground,
            EntryAudience::BackgroundUpdaterOnly,
            EntryAudience::SystemOnly,
        ] {
            assert_eq!(EntryAudience::parse_str(audience.as_str()), audience);
        }

        for mode in [
            CompilerSourceMode::LocalHeuristic,
            CompilerSourceMode::LlmCompiled,
            CompilerSourceMode::AcuImported,
        ] {
            assert_eq!(CompilerSourceMode::parse_str(mode.as_str()), mode);
        }

        for kind in [
            UnitKind::EntityFacet,
            UnitKind::SkillDirective,
            UnitKind::ReferenceFact,
        ] {
            assert_eq!(UnitKind::parse_str(kind.as_str()), kind);
        }

        for view in [
            TripleViewKind::World,
            TripleViewKind::Belief,
            TripleViewKind::Development,
        ] {
            assert_eq!(TripleViewKind::parse_str(view.as_str()), view);
        }
    }

    #[test]
    fn source_span_extract_slice_validates_cjk_utf8_boundaries() {
        let content = "<外貌>拉菲有着白色长发与兔耳发饰。</外貌>";
        let start = content.find("拉菲").expect("substring present");
        let end = content.find("</外貌>").expect("closing tag present");

        let valid = SourceSpan {
            book_name: "碧蓝航线".to_string(),
            uid: 1,
            byte_start: start,
            byte_end: end,
        };
        assert_eq!(
            valid.extract_slice(content),
            Some("拉菲有着白色长发与兔耳发饰。")
        );

        // Mid-character UTF-8 byte boundary must fail safely without panicking.
        let invalid_boundary = SourceSpan {
            book_name: "碧蓝航线".to_string(),
            uid: 1,
            byte_start: start + 1,
            byte_end: end,
        };
        assert_eq!(invalid_boundary.extract_slice(content), None);

        // Inverted or out-of-bounds offsets must return None.
        let inverted = SourceSpan {
            book_name: "碧蓝航线".to_string(),
            uid: 1,
            byte_start: end,
            byte_end: start,
        };
        assert_eq!(inverted.extract_slice(content), None);

        let oob = SourceSpan {
            book_name: "碧蓝航线".to_string(),
            uid: 1,
            byte_start: 0,
            byte_end: content.len() + 1,
        };
        assert_eq!(oob.extract_slice(content), None);
    }
}
