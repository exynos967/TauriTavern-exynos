//! Shell and JavaScript execution over the caller's scoped workspace filesystem.

mod engine;
mod filesystem;
mod javascript;
mod kit;

pub use engine::WorkspaceShellEngine;

pub(crate) static JAVASCRIPT_JOBS: tt_adapter_quickjs::QuickJsConcurrencyPool =
    tt_adapter_quickjs::QuickJsConcurrencyPool::new(2);

#[cfg(test)]
mod tests;
