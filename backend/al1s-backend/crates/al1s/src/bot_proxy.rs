use std::{io, time::Duration};

use axum::{
    body::Bytes,
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
};
use reqwest::{Client, Url};
use serde_json::Value;

mod routes;

pub(crate) use routes::{Destination, RequestPlan, RouteError, admin_plan, worker_plan};

const DEFAULT_VISION_ORIGIN: &str = "http://host.docker.internal:8188";
const MAX_RESPONSE: usize = 8 * 1024 * 1024;
const VISION_RESPONSE_LIMIT: usize = 64 * 1024;
const CONTROL_HEADER: &str = "x-al1s-meme-control";
const ROLE_HEADER: &str = "x-al1s-meme-role";

#[derive(Clone)]
pub(crate) struct BotProxy {
    client: Client,
    discord: Option<Url>,
    qq: Option<Url>,
    credential: Option<HeaderValue>,
    vision: Url,
}

pub(crate) struct BackendResponse {
    pub(crate) status: StatusCode,
    pub(crate) media_type: HeaderValue,
    pub(crate) body: Vec<u8>,
}

#[derive(Debug)]
pub(crate) enum ProxyError {
    Unconfigured,
    Unavailable,
    InvalidResponse,
}

impl ProxyError {
    pub(crate) fn message(&self) -> &'static str {
        match self {
            Self::Unconfigured => "表情包Bot后端尚未配置",
            Self::Unavailable => "表情包Bot后端暂时不可用, 请核对后重试",
            Self::InvalidResponse => "表情包Bot后端响应无效",
        }
    }
}

impl BotProxy {
    pub(crate) fn new(discord: &str, qq: &str, token: &str) -> Result<Self, &'static str> {
        let client = Client::builder()
            .no_proxy()
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "cannot initialize Bot proxy")?;
        let credential = if token.len() < 32 {
            None
        } else {
            let mut header =
                HeaderValue::from_str(token).map_err(|_| "invalid Bot proxy credential")?;
            header.set_sensitive(true);
            Some(header)
        };
        Ok(Self {
            client,
            discord: parse_origin(discord)?,
            qq: parse_origin(qq)?,
            credential,
            vision: Url::parse(DEFAULT_VISION_ORIGIN).expect("fixed local vision origin"),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_vision_fixture(mut self, address: std::net::SocketAddr) -> Self {
        assert!(address.ip().is_loopback());
        self.vision = Url::parse(&format!("http://{address}")).unwrap();
        self
    }

    pub(crate) async fn forward(
        &self,
        request: RequestPlan,
        method: Method,
        body: Bytes,
        headers: &HeaderMap,
    ) -> Result<BackendResponse, ProxyError> {
        let (origin, role) = match request.destination {
            Destination::Default => (self.discord.as_ref(), None),
            Destination::Discord => (self.discord.as_ref(), Some("discord")),
            Destination::Qq => (self.qq.as_ref(), Some("qq")),
        };
        let mut endpoint = origin.cloned().ok_or(ProxyError::Unconfigured)?;
        let credential = self.credential.as_ref().ok_or(ProxyError::Unconfigured)?;
        endpoint.set_path(&request.path);
        endpoint.set_query(request.query.as_deref());
        let mut outgoing = self
            .client
            .request(method, endpoint)
            .timeout(Duration::from_secs(request.timeout))
            .header(CONTROL_HEADER, credential);
        for name in [
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            header::IF_MATCH,
            HeaderName::from_static("idempotency-key"),
        ] {
            if let Some(value) = headers.get(&name) {
                let mut value = value.clone();
                if name == header::AUTHORIZATION {
                    value.set_sensitive(true);
                }
                outgoing = outgoing.header(name, value);
            }
        }
        if !body.is_empty() {
            outgoing = outgoing.body(body);
        }
        let response = outgoing.send().await.map_err(|_| ProxyError::Unavailable)?;
        let status = response.status();
        if status.is_redirection()
            || role.is_some_and(|expected| {
                response
                    .headers()
                    .get(ROLE_HEADER)
                    .and_then(|value| value.to_str().ok())
                    != Some(expected)
            })
        {
            return Err(ProxyError::InvalidResponse);
        }
        let media_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .cloned()
            .unwrap_or_else(|| HeaderValue::from_static("application/json"));
        if media_type.as_bytes().len() > 128 {
            return Err(ProxyError::InvalidResponse);
        }
        let body = read_body(response, MAX_RESPONSE).await?;
        Ok(BackendResponse {
            status,
            media_type,
            body,
        })
    }

    pub(crate) async fn local_vision(&self) -> &'static str {
        match self.vision_status().await {
            Ok(()) => "running",
            Err(state) => state,
        }
    }

    async fn vision_status(&self) -> Result<(), &'static str> {
        let stats = self.vision_get("/system_stats").await?;
        let version = stats
            .pointer("/system/comfyui_version")
            .and_then(Value::as_str)
            .ok_or("incompatible")?;
        let mut parts = version.split('.');
        let major = version_part(parts.next()).ok_or("incompatible")?;
        let minor = version_part(parts.next()).ok_or("incompatible")?;
        if (major, minor) < (0, 43) {
            return Err("incompatible");
        }
        for (path, node) in [
            (
                "/object_info/AILab_QwenVL_Advanced",
                "AILab_QwenVL_Advanced",
            ),
            ("/object_info/ImageReceiver", "ImageReceiver"),
            ("/object_info/ShowText%7Cpysssss", "ShowText|pysssss"),
        ] {
            let info = self.vision_get(path).await?;
            if !info.get(node).is_some_and(Value::is_object) {
                return Err("incompatible");
            }
        }
        Ok(())
    }

    async fn vision_get(&self, path: &str) -> Result<Value, &'static str> {
        use std::error::Error as _;
        let endpoint = self.vision.join(path).expect("fixed vision request path");
        let response =
            self.client
                .get(endpoint)
                .timeout(Duration::from_secs(2))
                .send()
                .await
                .map_err(|error| {
                    let mut source = error.source();
                    while let Some(cause) = source {
                        if cause.downcast_ref::<io::Error>().is_some_and(|io_error| {
                            io_error.kind() == io::ErrorKind::ConnectionRefused
                        }) {
                            return "stopped";
                        }
                        source = cause.source();
                    }
                    "unknown"
                })?;
        if !response.status().is_success() {
            return Err(if response.status().is_server_error() {
                "unknown"
            } else {
                "incompatible"
            });
        }
        let body =
            read_body(response, VISION_RESPONSE_LIMIT)
                .await
                .map_err(|error| match error {
                    ProxyError::InvalidResponse => "incompatible",
                    _ => "unknown",
                })?;
        serde_json::from_slice(&body).map_err(|_| "incompatible")
    }
}

fn version_part(value: Option<&str>) -> Option<u64> {
    value
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))?
        .parse()
        .ok()
}

fn parse_origin(value: &str) -> Result<Option<Url>, &'static str> {
    if value.is_empty() {
        return Ok(None);
    }
    if value.contains('\\') || value.chars().any(char::is_whitespace) {
        return Err("invalid Bot backend origin");
    }
    let url = Url::parse(value).map_err(|_| "invalid Bot backend origin")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("invalid Bot backend origin");
    }
    Ok(Some(url))
}

async fn read_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, ProxyError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(ProxyError::InvalidResponse);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ProxyError::Unavailable)?
    {
        if chunk.len() > limit - bytes.len() {
            return Err(ProxyError::InvalidResponse);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
