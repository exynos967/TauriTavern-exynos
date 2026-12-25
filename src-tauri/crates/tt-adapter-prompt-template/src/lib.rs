//! Native QuickJS EJS prompt template evaluator (ST-Prompt-Template compatible).

mod compiler;
mod evaluator;

pub use compiler::{CompiledTemplateCache, compile_ejs_template, extract_inject_directives};
pub use evaluator::QuickJsPromptTemplateEvaluator;
pub use tt_adapter_quickjs::QuickJsRegexFallback;
