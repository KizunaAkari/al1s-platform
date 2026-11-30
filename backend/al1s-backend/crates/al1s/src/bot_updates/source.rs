use std::{sync::LazyLock, time::Duration};

use chrono::{DateTime, Utc};
use regex::Regex;
use reqwest::{Client, RequestBuilder, header};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

const GITHUB_RELEASES: &str =
    "https://api.github.com/repos/LLOneBot/LuckyLilliaBot/releases?per_page=20";
const DOCKER_AUTH: &str =
    "https://auth.docker.io/token?service=registry.docker.io&scope=repository:linyuchen/llbot:pull";
const DOCKER_MANIFESTS: &str = "https://registry-1.docker.io/v2/linyuchen/llbot/manifests/";
const RELEASE_URL: &str = "https://github.com/LLOneBot/LuckyLilliaBot/releases/tag/";
const REGISTRY_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json";
const MAX_BODY: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct OfficialQqSource {
    client: Client,
    releases_url: String,
    token_url: String,
    manifest_root: String,
}

#[derive(Clone)]
pub(crate) struct Candidate {
    pub(crate) native_version: String,
    pub(crate) registry_digest: String,
    pub(crate) platform_manifest_digest: String,
    pub(crate) runtime_artifact_digest: String,
    pub(crate) runtime_version: String,
    pub(crate) source_url: String,
    pub(crate) source_published_at: Option<DateTime<Utc>>,
    pub(crate) source_notes: String,
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    published_at: Option<DateTime<Utc>>,
    body: Option<String>,
}

#[derive(Deserialize)]
struct RegistryToken {
    token: String,
}

impl OfficialQqSource {
    pub(super) fn new() -> Result<Self, &'static str> {
        let client = Client::builder()
            .user_agent("AL1S-Bot-Updates")
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| "cannot initialize QQ release source")?;
        Ok(Self {
            client,
            releases_url: GITHUB_RELEASES.to_owned(),
            token_url: DOCKER_AUTH.to_owned(),
            manifest_root: DOCKER_MANIFESTS.to_owned(),
        })
    }

    #[cfg(test)]
    pub(super) fn loopback(address: std::net::SocketAddr) -> Self {
        assert!(address.ip().is_loopback());
        let mut source = Self::new().unwrap();
        source.client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        source.releases_url = format!("http://{address}/releases?per_page=20");
        source.token_url = format!("http://{address}/token");
        source.manifest_root = format!("http://{address}/v2/linyuchen/llbot/manifests/");
        source
    }

    pub(super) async fn check(
        &self,
        runtime_version: &str,
        runtime_digest: &str,
    ) -> Result<Vec<Candidate>, &'static str> {
        static TAG: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\Av8\.[0-9]{1,4}\.[0-9]{1,4}\z").unwrap());
        static RUNTIME: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\A[0-9][A-Za-z0-9._+-]{0,31}\z").unwrap());

        if !RUNTIME.is_match(runtime_version) || !valid_digest(runtime_digest) {
            return Err("qq_no_verified_candidates");
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        let (payload, _) = fetch(self.client.get(&self.releases_url), deadline).await?;
        let releases = payload.as_array().ok_or("qq_releases_invalid")?;
        let (auth, _) = fetch(self.client.get(&self.token_url), deadline).await?;
        let auth: RegistryToken =
            serde_json::from_value(auth).map_err(|_| "qq_registry_auth_unavailable")?;

        let mut candidates = Vec::new();
        for release in releases.iter().take(20).cloned() {
            let Ok(release) = serde_json::from_value::<GithubRelease>(release) else {
                continue;
            };
            if release.draft || release.prerelease || !TAG.is_match(&release.tag_name) {
                continue;
            }
            let version = &release.tag_name[1..];
            let request = self
                .client
                .get(format!("{}{version}", self.manifest_root))
                .bearer_auth(&auth.token)
                .header(header::ACCEPT, REGISTRY_ACCEPT);
            let Ok((manifest, Some(registry_digest))) = fetch(request, deadline).await else {
                continue;
            };
            let Some(platform_manifest_digest) = linux_amd64_digest(&manifest) else {
                continue;
            };
            candidates.push(Candidate {
                native_version: version.to_owned(),
                registry_digest,
                platform_manifest_digest: platform_manifest_digest.to_owned(),
                runtime_artifact_digest: runtime_digest.to_owned(),
                runtime_version: runtime_version.to_owned(),
                source_url: format!("{RELEASE_URL}{}", release.tag_name),
                source_published_at: release.published_at,
                source_notes: release
                    .body
                    .as_deref()
                    .unwrap_or_default()
                    .chars()
                    .filter(|character| *character != '\0')
                    .take(4000)
                    .collect(),
            });
        }
        if candidates.is_empty() {
            Err("qq_no_verified_candidates")
        } else {
            Ok(candidates)
        }
    }
}

fn linux_amd64_digest(manifest: &Value) -> Option<&str> {
    let linux = manifest
        .get("manifests")?
        .as_array()?
        .iter()
        .find(|entry| {
            entry.pointer("/platform/os").and_then(Value::as_str) == Some("linux")
                && entry
                    .pointer("/platform/architecture")
                    .and_then(Value::as_str)
                    == Some("amd64")
        })?;
    linux
        .get("digest")?
        .as_str()
        .filter(|value| valid_digest(value))
}

fn valid_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

async fn fetch(
    request: RequestBuilder,
    deadline: Instant,
) -> Result<(Value, Option<String>), &'static str> {
    let duration = deadline.saturating_duration_since(Instant::now());
    if duration.is_zero() {
        return Err("qq_source_check_timeout");
    }
    let mut response = request
        .timeout(duration.min(Duration::from_secs(5)))
        .send()
        .await
        .map_err(|_| "qq_upstream_unavailable")?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|n| n > MAX_BODY as u64)
    {
        return Err("qq_upstream_unavailable");
    }
    let digest = response
        .headers()
        .get("Docker-Content-Digest")
        .map(|value| value.to_str().map(str::to_owned))
        .transpose()
        .map_err(|_| "qq_upstream_unavailable")?;
    let mut bytes = Vec::new();
    while let Some(part) = response
        .chunk()
        .await
        .map_err(|_| "qq_upstream_unavailable")?
    {
        if part.len() > MAX_BODY - bytes.len() {
            return Err("qq_upstream_unavailable");
        }
        bytes.extend_from_slice(&part);
    }
    if let Some(expected) = &digest {
        let verified = format!("sha256:{:x}", Sha256::digest(&bytes));
        if expected != &verified {
            return Err("qq_upstream_unavailable");
        }
    }
    let result = serde_json::from_slice(&bytes).map_err(|_| "qq_upstream_unavailable")?;
    Ok((result, digest))
}
