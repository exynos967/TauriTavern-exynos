use serde::{Deserialize, Serialize};

pub use tt_contracts::chat::ChatTarget as ChatHistoryLocator;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CurrentCommitReason {
    #[default]
    Mutation,
    ProviderBarrier,
    GenerationCheckpoint,
    Maintenance,
}
