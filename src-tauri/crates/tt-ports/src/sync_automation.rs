use async_trait::async_trait;
use tt_contracts::sync_automation::ScheduledSyncRule;
use tt_domain::errors::DomainError;

#[async_trait]
pub trait SyncAutomationRuleRepository: Send + Sync {
    async fn load_or_create_rule(&self) -> Result<LoadedScheduledSyncRule, DomainError>;
    async fn save_rule(&self, rule: &ScheduledSyncRule) -> Result<(), DomainError>;
}

pub struct LoadedScheduledSyncRule {
    pub rule: ScheduledSyncRule,
    pub legacy_lan_server_auto_start: Option<bool>,
    pub legacy_missing_sync_mode: bool,
    pub rewrite_canonical: bool,
}

impl LoadedScheduledSyncRule {
    pub fn new(rule: ScheduledSyncRule) -> Self {
        Self {
            rule,
            legacy_lan_server_auto_start: None,
            legacy_missing_sync_mode: false,
            rewrite_canonical: false,
        }
    }
}
