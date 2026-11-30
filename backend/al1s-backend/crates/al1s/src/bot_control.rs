use std::{borrow::Cow, time::Duration};

use chrono::{DateTime, FixedOffset};
use reqwest::{
    Client, Method, Response, Url,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue, IF_MATCH},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct Ops {
    base: Url,
    authorization: HeaderValue,
    client: Client,
}

pub(crate) struct Error(pub u16, pub Cow<'static, str>);

const UNKNOWN: Error = Error(503, Cow::Borrowed("control_unavailable_or_result_unknown"));
const UNKNOWN_IDENTITY: Error = Error(
    503,
    Cow::Borrowed("qq_identity_unavailable_or_result_unknown"),
);

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Alias {
    Qq,
    Discord,
}

impl Alias {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Qq => "qq",
            Self::Discord => "discord",
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Start,
    Stop,
    Restart,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Command {
    action: Action,
    revision: String,
}

impl Command {
    pub(crate) fn valid(&self) -> bool {
        revision_valid(&self.revision)
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ContainerState {
    alias: Alias,
    instance_id: String,
    running: bool,
    status: String,
    started_at: String,
    finished_at: String,
    health: String,
    revision: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdentitySettings {
    device_name: String,
    guid: String,
}

impl IdentitySettings {
    fn normalize(&mut self) -> bool {
        if self.device_name.chars().count() > 64 || self.device_name.chars().any(char::is_control) {
            return false;
        }
        let guid = crate::unicode::strip(&self.guid);
        let valid = match guid.len() {
            32 => guid.bytes().all(|b| b.is_ascii_hexdigit()),
            36 => guid.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            }),
            _ => false,
        };
        if !valid || guid.bytes().all(|b| matches!(b, b'0' | b'-')) {
            return false;
        }
        self.guid = guid.replace('-', "").to_ascii_lowercase();
        self.device_name = crate::unicode::strip(&self.device_name).to_owned();
        true
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdentitySave {
    settings: IdentitySettings,
    #[serde(default)]
    confirm_guid_change: bool,
}

impl IdentitySave {
    pub(crate) fn normalize(&mut self) -> bool {
        self.settings.normalize()
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Direct,
    Pmhq,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppliedIdentity {
    settings: IdentitySettings,
    reported_device_name: String,
    applied_at: DateTime<FixedOffset>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdentityState {
    #[serde(default)]
    mode: Mode,
    #[serde(default = "available")]
    available: bool,
    unavailable_reason: Option<String>,
    revision: String,
    configured: bool,
    desired: IdentitySettings,
    #[serde(deserialize_with = "required_applied")]
    applied: Option<AppliedIdentity>,
    current_guid: String,
    pending: bool,
    phase: String,
    #[serde(deserialize_with = "required_error")]
    error_code: Option<String>,
    observed_at: DateTime<FixedOffset>,
}

fn available() -> bool {
    true
}
fn required_applied<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<AppliedIdentity>, D::Error> {
    Option::deserialize(d)
}
fn required_error<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Option::deserialize(d)
}

pub(crate) fn revision_valid(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Ops {
    pub(crate) fn new(url: &str, token: &str) -> Option<Self> {
        let base = Url::parse(url).ok()?;
        if url.contains('\\')
            || url.chars().any(char::is_whitespace)
            || !matches!(base.scheme(), "http" | "https")
            || base.host().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
            || base.path() != "/"
            || token.chars().count() < 32
        {
            return None;
        }
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
        authorization.set_sensitive(true);
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .ok()?;
        Some(Self {
            base,
            authorization,
            client,
        })
    }

    fn request(&self, method: Method, path: &str, seconds: u64) -> reqwest::RequestBuilder {
        let mut endpoint = self.base.clone();
        endpoint.set_path(path);
        self.client
            .request(method, endpoint)
            .timeout(Duration::from_secs(seconds))
            .header(AUTHORIZATION, self.authorization.clone())
            .header(CONTENT_TYPE, "application/json")
    }

    pub(crate) async fn container(
        &self,
        alias: Alias,
        command: Option<Command>,
    ) -> Result<ContainerState, Error> {
        let seconds = if alias == Alias::Qq
            && command
                .as_ref()
                .is_some_and(|c| !matches!(c.action, Action::Start))
        {
            230
        } else {
            80
        };
        let method = if command.is_some() {
            Method::POST
        } else {
            Method::GET
        };
        let mut request = self.request(method, &format!("/containers/{}", alias.name()), seconds);
        if let Some(command) = command {
            request = request.body(serde_json::to_vec(&command).map_err(|_| UNKNOWN)?);
        }
        let response = request.send().await.map_err(|_| UNKNOWN)?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            return Err(match status {
                404 => Error(404, Cow::Borrowed("control_rejected")),
                409 => Error(409, Cow::Borrowed("control_conflict_refresh_required")),
                _ => Error(502, Cow::Borrowed("control_rejected")),
            });
        }
        let bytes = bounded(
            response,
            16_384,
            Error(502, Cow::Borrowed("invalid_control_response")),
            UNKNOWN,
        )
        .await?;
        let state: ContainerState = serde_json::from_slice(&bytes).map_err(|_| UNKNOWN)?;
        if state.alias != alias {
            return Err(Error(502, Cow::Borrowed("invalid_control_response")));
        }
        Ok(state)
    }

    pub(crate) async fn identity(
        &self,
        update: Option<(IdentitySave, &str, Uuid)>,
    ) -> Result<IdentityState, Error> {
        let method = if update.is_some() {
            Method::PUT
        } else {
            Method::GET
        };
        let mut request = self.request(method, "/qq/device-identity", 25);
        if let Some((settings, revision, key)) = update {
            request = request
                .header(IF_MATCH, revision)
                .header("Idempotency-Key", key.to_string())
                .body(serde_json::to_vec(&settings).map_err(|_| UNKNOWN_IDENTITY)?);
        }
        let response = request.send().await.map_err(|_| UNKNOWN_IDENTITY)?;
        let status = response.status().as_u16();
        let invalid = || Error(502, Cow::Borrowed("qq_identity_response_invalid"));
        let bytes = bounded(response, 32_768, invalid(), UNKNOWN_IDENTITY).await?;
        if status != 200 {
            let value: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|_| UNKNOWN_IDENTITY)?;
            if !value.is_object() {
                return Err(invalid());
            }
            let code = value["code"]
                .as_str()
                .filter(|code| {
                    code.strip_prefix("qq_").is_some_and(|suffix| {
                        (1..=60).contains(&suffix.len())
                            && suffix.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
                    })
                })
                .unwrap_or("qq_identity_request_rejected");
            return Err(Error(
                if matches!(status, 409 | 422 | 503) {
                    status
                } else {
                    502
                },
                Cow::Owned(code.to_owned()),
            ));
        }
        let mut state: IdentityState =
            serde_json::from_slice(&bytes).map_err(|_| UNKNOWN_IDENTITY)?;
        if !state.desired.normalize()
            || state
                .applied
                .as_mut()
                .is_some_and(|i| !i.settings.normalize())
        {
            return Err(UNKNOWN_IDENTITY);
        }
        Ok(state)
    }
}

async fn bounded(
    mut response: Response,
    limit: usize,
    large: Error,
    unknown: Error,
) -> Result<Vec<u8>, Error> {
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(large);
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= limit - bytes.len() => {
                bytes.extend_from_slice(&chunk)
            }
            Ok(Some(_)) => return Err(large),
            Ok(None) => return Ok(bytes),
            Err(_) => return Err(unknown),
        }
    }
}
