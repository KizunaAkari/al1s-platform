use std::sync::Arc;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::bot_control::Alias;
use crate::component_releases::{Component, Releases};
use crate::inventory::InventoryHost;
use crate::notification::ApiError;

mod source;

pub(crate) use source::Candidate;
use source::OfficialQqSource;

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/bot_updates.rs"]
mod tests;

#[derive(Clone)]
pub(crate) struct BotUpdates {
    releases: Releases,
    host: Option<InventoryHost>,
    source: OfficialQqSource,
    runtime_version: Arc<str>,
    runtime_digest: Arc<str>,
}

impl BotUpdates {
    pub(crate) fn new(
        releases: Releases,
        host: Option<InventoryHost>,
        runtime_version: String,
        runtime_digest: String,
    ) -> Result<Self, &'static str> {
        Ok(Self {
            releases,
            host,
            source: OfficialQqSource::new()?,
            runtime_version: runtime_version.into(),
            runtime_digest: runtime_digest.into(),
        })
    }

    pub(crate) async fn current(&self, alias: Alias) -> Option<Value> {
        let row = self.host.as_ref()?.bot_entry(alias).await?;
        Some(json!({"alias":alias,"current":row,"runtime_version":row.runtime_version}))
    }

    pub(crate) async fn versions(
        &self,
        alias: Alias,
        limit: i64,
        cursor: Option<Uuid>,
    ) -> Result<Value, ApiError> {
        let component = match alias {
            Alias::Qq => Component::QqBot,
            Alias::Discord => Component::DiscordBot,
        };
        self.releases.bot_versions(component, limit, cursor).await
    }

    pub(crate) async fn check_qq(&self) -> Result<Value, ApiError> {
        if self.runtime_version.is_empty() || self.runtime_digest.is_empty() {
            return Err(ApiError::Conflict(
                "qq_runtime_unconfigured",
                "The complete QQ runtime has not been registered",
            ));
        }
        let candidates = self
            .source
            .check(&self.runtime_version, &self.runtime_digest)
            .await
            .map_err(|code| ApiError::Conflict(code, "Official QQ source could not be verified"))?;
        self.releases.freeze_qq_candidates(&candidates).await
    }

    pub(crate) async fn prepare_qq(&self, id: Uuid, revision: i32) -> Result<Value, ApiError> {
        self.releases.prepare_qq(id, revision).await
    }
}
