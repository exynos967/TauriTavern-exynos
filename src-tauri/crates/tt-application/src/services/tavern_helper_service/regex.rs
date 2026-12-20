use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernFormatRegexRequestDto, TavernRegexQueryDto, TavernScopedRegexDto,
};
use tt_domain::models::regex_script::{
    RegexExecutionOptions, RegexPlacement, RegexScript, RegexScriptScope,
};

use crate::errors::ApplicationError;

use super::TavernHelperService;

impl TavernHelperService {
    // =========================================================================
    // 4. Regex (Global / Preset / Character Scoped)
    // =========================================================================

    pub async fn get_tavern_regexes(
        &self,
        ctx: &TavernChatContextDto,
        query: &TavernRegexQueryDto,
    ) -> Result<Vec<TavernScopedRegexDto>, ApplicationError> {
        let char_stem = self.resolve_context_character_stem(ctx).await.ok();
        self.regex_service
            .list_effective_regexes(char_stem.as_deref(), ctx.preset_name.as_deref(), query)
            .await
    }

    pub async fn replace_tavern_regexes(
        &self,
        ctx: &TavernChatContextDto,
        scope: RegexScriptScope,
        regexes: Vec<RegexScript>,
    ) -> Result<Vec<RegexScript>, ApplicationError> {
        let char_stem = if scope == RegexScriptScope::Scoped {
            Some(self.resolve_context_character_stem(ctx).await?)
        } else {
            self.resolve_context_character_stem(ctx).await.ok()
        };
        self.regex_service
            .replace_regexes_for_scope(
                scope,
                regexes,
                char_stem.as_deref(),
                ctx.preset_name.as_deref(),
            )
            .await
    }

    pub async fn format_as_tavern_regexed_string(
        &self,
        ctx: &TavernChatContextDto,
        request: &TavernFormatRegexRequestDto,
    ) -> Result<String, ApplicationError> {
        let placement = RegexPlacement::from_code(request.placement).ok_or_else(|| {
            ApplicationError::ValidationError(format!(
                "Invalid regex placement code: {}",
                request.placement
            ))
        })?;
        let macros = self.build_macro_engine(ctx).await?;
        let char_stem = self.resolve_context_character_stem(ctx).await.ok();
        self.regex_service
            .format_string(
                &request.text,
                RegexExecutionOptions {
                    placement: Some(placement),
                    is_markdown: request.is_markdown,
                    is_prompt: request.is_prompt,
                    is_edit: request.is_edit,
                    depth: request.depth,
                },
                char_stem.as_deref(),
                ctx.preset_name.as_deref(),
                Some(&macros),
            )
            .await
    }
}
