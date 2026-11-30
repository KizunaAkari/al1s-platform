use super::*;
use crate::inventory::{ComponentInventory, QqInventory, QqMode, valid_version};

#[derive(Deserialize)]
struct Observations {
    items: Vec<Value>,
}

#[derive(Deserialize)]
struct Current {
    component: Component,
    version: Option<String>,
    architecture: Option<String>,
    status: String,
    source_identity: Option<String>,
    storage_layout: Option<String>,
    #[serde(flatten)]
    qq: QqInventory,
}

#[derive(Serialize)]
pub(super) struct Preflight {
    pub(super) component: Component,
    target: Target,
    release_id: Uuid,
    pub(super) expected_source: String,
    current_version: Option<String>,
    target_version: String,
    allowed: bool,
    pub(super) reasons: Vec<&'static str>,
    affected_services: &'static [&'static str],
    backup_required: bool,
}

impl Operations {
    pub(crate) async fn preflight(
        &self,
        target: Target,
        release_id: Uuid,
    ) -> Result<Value, ApiError> {
        Ok(json!(self.check(target, release_id, true).await?))
    }

    pub(super) async fn check(
        &self,
        target: Target,
        release_id: Uuid,
        check_blockers: bool,
    ) -> Result<Preflight, ApiError> {
        let release = self.releases.get(release_id).await?;
        let component = release.input.component;
        if !target.matches(component) {
            return Err(TARGET_MISMATCH);
        }

        let current = self
            .current(target, component)
            .await?
            .ok_or(ApiError::Conflict(
                "component_target_unavailable",
                "Refresh the component inventory",
            ))?;
        let mut reasons = compatible(&current, &release.input);
        if !release.published() {
            reasons.push("component_version_unpublished");
        }
        let available = target.terminal_id.map_or(self.host.is_some(), |terminal| {
            self.terminals.available(terminal)
        });
        if !available {
            reasons.push("component_host_unconfigured");
        }
        if check_blockers {
            let mut db = self.pool.acquire().await?;
            if repository::blocked(&mut db, target).await? {
                reasons.push("component_active_work");
            }
        }
        Ok(Preflight {
            component,
            target,
            release_id,
            expected_source: current.source_identity.unwrap_or_default(),
            current_version: current.version,
            target_version: release.input.native_version,
            allowed: reasons.is_empty(),
            reasons,
            affected_services: affected_services(component, current.storage_layout.as_deref()),
            backup_required: component != Component::LinuxTerminal,
        })
    }

    async fn current(
        &self,
        target: Target,
        component: Component,
    ) -> Result<Option<Current>, ApiError> {
        if let Some(terminal) = target.terminal_id {
            let inventory = ComponentInventory::new(self.pool.clone(), None);
            let Some(entry) = inventory.linux_upgrade_entry(terminal).await? else {
                return Ok(None);
            };
            let mut status = entry.status;
            let mut source_identity = entry.source_identity;
            if self.terminals.available(terminal) {
                source_identity = match (source_identity, self.terminals.health(terminal).await) {
                    (Some(profile), Ok(health))
                        if health.healthy && health.unresolved_upgrade_id.is_none() =>
                    {
                        super::linux::fingerprint(&profile, &health)
                    }
                    _ => None,
                };
                if source_identity.is_none() {
                    status = "unknown";
                }
            }
            return Ok(Some(Current {
                component,
                version: entry.version,
                architecture: entry.architecture,
                status: status.to_owned(),
                source_identity,
                storage_layout: None,
                qq: QqInventory::default(),
            }));
        }
        let Some(host) = &self.host else {
            return Ok(None);
        };
        let path = if target.kind == TargetKind::Bot {
            "inventory"
        } else {
            "inventory?include_bots=false"
        };
        let Some(items) = host
            .request::<Observations>(path, None)
            .await
            .filter(|reply| reply.items.len() <= 8)
        else {
            return Ok(None);
        };
        Ok(items
            .items
            .into_iter()
            .filter_map(|item| serde_json::from_value::<Current>(item).ok())
            .find(|entry| entry.component == component && entry.qq.valid(component.name()))
            .map(|mut entry| {
                entry.version = entry.version.filter(|version| valid_version(version));
                entry
            }))
    }
}

fn compatible(
    current: &Current,
    release: &crate::component_releases::ReleaseInput,
) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if release.component == Component::QqBot {
        qq_compatibility(&current.qq, release, &mut reasons);
    }
    if release.component == Component::S3 {
        let bundle = release
            .candidate_image
            .as_deref()
            .is_some_and(|image| image.starts_with("al1s-platform-storage:"));
        if bundle != (current.storage_layout.as_deref() == Some("bundle")) {
            reasons.push("component_storage_layout_mismatch");
        }
    }
    if current.component != release.component {
        reasons.push("component_mismatch");
    }
    let is_bot = matches!(current.component, Component::QqBot | Component::DiscordBot);
    if (!is_bot && current.status != "healthy")
        || current
            .source_identity
            .as_ref()
            .is_none_or(String::is_empty)
    {
        reasons.push("component_not_ready");
    }
    if current.architecture.as_deref() != Some(release.architecture.name()) {
        reasons.push("architecture_mismatch");
    }
    let version = current.version.as_deref().unwrap_or_default();
    if !release.compatible_from.split(',').any(|from| {
        version == from
            || version
                .strip_prefix(from)
                .is_some_and(|tail| tail.starts_with('.'))
    }) {
        reasons.push("source_version_incompatible");
    }
    if version.split('.').next() != release.native_version.split('.').next() {
        match release.component {
            Component::Postgresql => reasons.push("postgres_major_migration_required"),
            Component::S3 | Component::Mqtt => reasons.push("component_data_migration_required"),
            _ => {}
        }
    }
    reasons
}

fn qq_compatibility(
    qq: &QqInventory,
    release: &crate::component_releases::ReleaseInput,
    reasons: &mut Vec<&'static str>,
) {
    // Match the reviewed runtime allowlists in components/operations.py.
    let supported = [
        "2.0.0", "2.0.1", "2.1.0", "2.2.0", "2.3.0", "2.4.0", "2.5.0", "2.6.0", "2.7.0", "2.7.1",
        "2.8.0", "2.9.0", "2.10.0", "2.11.0", "2.12.0", "2.13.0",
    ];
    let runtime = release.runtime_version.as_deref().unwrap_or_default();
    let headed = qq.qq_protocol_mode == QqMode::Pmhq;
    for (has_feature, first, reason) in [
        (headed, 0, "qq_headed_runtime_required"),
        (qq.qq_quant_v1, 2, "qq_quant_runtime_required"),
        (qq.qq_freqtrade_v1, 3, "qq_freqtrade_runtime_required"),
        (
            qq.qq_freqtrade_futures_v1,
            4,
            "qq_freqtrade_futures_runtime_required",
        ),
        (
            qq.qq_freqtrade_visual_v1,
            5,
            "qq_freqtrade_visual_runtime_required",
        ),
        (
            qq.qq_freqtrade_capital_v1,
            6,
            "qq_freqtrade_capital_runtime_required",
        ),
        (
            qq.qq_command_replies_v1,
            7,
            "qq_command_replies_runtime_required",
        ),
        (qq.qq_ai_v1, 8, "qq_ai_runtime_required"),
        (qq.qq_ai_personas_v1, 10, "qq_ai_personas_runtime_required"),
        (
            qq.qq_ai_network_routes_v1,
            11,
            "qq_ai_network_routes_runtime_required",
        ),
        (
            qq.qq_ai_group_reply_v1,
            12,
            "qq_ai_group_reply_runtime_required",
        ),
        (
            qq.qq_ai_smart_reply_v1,
            13,
            "qq_ai_smart_reply_runtime_required",
        ),
        (
            qq.qq_comfy_drawing_v1,
            15,
            "qq_comfy_drawing_runtime_required",
        ),
    ] {
        if has_feature && !supported[first..].contains(&runtime) {
            reasons.push(reason);
        }
    }
    if let Some(identity) = qq.qq_identity.as_ref().filter(|_| !headed) {
        if identity.pending {
            reasons.push("qq_identity_pending_restart");
        }
        if identity.failed {
            reasons.push("qq_identity_apply_unresolved");
        }
        if identity.configured && !identity_runtime_supported(runtime) {
            reasons.push("qq_identity_runtime_unsupported");
        }
        if identity.custom_name && release.native_version != "8.3.2" {
            reasons.push("qq_device_name_override_unsupported");
        }
    }
}

fn identity_runtime_supported(version: &str) -> bool {
    let components: Vec<_> = version.split('.').collect();
    if components.len() != 3
        || components.iter().any(|part| {
            !(1..=5).contains(&part.len()) || !part.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return false;
    }
    let parts: Vec<u32> = components
        .into_iter()
        .map(|part| part.parse().expect("validated version"))
        .collect();
    parts.as_slice() >= [1, 1, 0].as_slice()
}

fn affected_services(component: Component, layout: Option<&str>) -> &'static [&'static str] {
    match component {
        Component::Platform => &["backend"],
        Component::Postgresql => &["backend", "postgres"],
        Component::S3 if layout == Some("bundle") => &["backend", "storage"],
        Component::S3 => &[
            "backend",
            "seaweed-master",
            "seaweed-volume",
            "seaweed-filer",
            "seaweed-s3",
        ],
        Component::Mqtt => &["backend", "mosquitto"],
        Component::LinuxTerminal => &["terminal-agent"],
        Component::QqBot => &["llbot"],
        Component::DiscordBot => &["discord-worker"],
    }
}
