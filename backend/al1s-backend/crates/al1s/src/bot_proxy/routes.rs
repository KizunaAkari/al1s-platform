use axum::http::StatusCode;
use url::form_urlencoded;
use uuid::Uuid;

const ROOT: &str = "/api/v1/bots";
const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;
const MEME_SIZE_ERROR: &str = "表情请求超过大小限制";

#[derive(Clone, Copy)]
pub(crate) enum Destination {
    Default,
    Discord,
    Qq,
}

pub(crate) struct RequestPlan {
    pub(crate) destination: Destination,
    pub(crate) path: String,
    pub(crate) query: Option<String>,
    pub(crate) limit: usize,
    pub(crate) timeout: u64,
    pub(crate) size_error: &'static str,
}

impl RequestPlan {
    pub(crate) fn worker_query(&mut self, query: Option<&str>) -> Result<(), RouteError> {
        self.query = encode_query(query, Query::Paging)?;
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct RouteError(pub(crate) StatusCode, pub(crate) &'static str);

const INVALID_PATH: RouteError =
    RouteError(StatusCode::UNPROCESSABLE_ENTITY, "Invalid Bot runtime path");
const NOT_FOUND: RouteError = RouteError(StatusCode::NOT_FOUND, "Not Found");
const MEME_MISSING: RouteError = RouteError(StatusCode::NOT_FOUND, "meme_endpoint_not_found");
const DRAWING_MISSING: RouteError = RouteError(StatusCode::NOT_FOUND, "drawing_route_not_found");
const METHOD_NOT_ALLOWED: RouteError =
    RouteError(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");

#[derive(Clone, Copy)]
enum Query {
    None(&'static str),
    Paging,
    Drawing,
    Trading,
}

pub(crate) fn admin_plan(
    group: &str,
    path: &str,
    method: &str,
    query: Option<&str>,
) -> Result<RequestPlan, RouteError> {
    let parts: Vec<_> = path.split('/').collect();
    match group {
        "ai" => ai(&parts, method, query),
        "quant" => quant(&parts, method, query),
        "freqtrade" => freqtrade(&parts, method, query),
        "trading" => trading(&parts, method, query),
        "memes" => memes(&parts, method, query),
        _ => Err(NOT_FOUND),
    }
}

pub(crate) fn worker_plan(path: &str, method: &str) -> Result<RequestPlan, RouteError> {
    if !matches!(method, "GET" | "POST") {
        return Err(METHOD_NOT_ALLOWED);
    }
    let parts: Vec<_> = path.split('/').collect();
    let allowed = match parts.as_slice() {
        ["catalog" | "claim" | "render"] => true,
        [id, "send" | "result"] => legacy_id(id),
        _ => false,
    };
    if !allowed {
        return Err(MEME_MISSING);
    }
    Ok(RequestPlan {
        destination: Destination::Default,
        path: format!("{ROOT}/worker/memes/{path}"),
        query: None,
        limit: 56 * MIB,
        timeout: 15,
        size_error: MEME_SIZE_ERROR,
    })
}

fn qq(
    path: String,
    limit: usize,
    timeout: u64,
    query: Option<&str>,
    policy: Query,
) -> Result<RequestPlan, RouteError> {
    Ok(RequestPlan {
        destination: Destination::Qq,
        path: format!("{ROOT}/{path}"),
        query: encode_query(query, policy)?,
        limit,
        timeout,
        size_error: MEME_SIZE_ERROR,
    })
}

fn quant(parts: &[&str], method: &str, query: Option<&str>) -> Result<RequestPlan, RouteError> {
    let (path, limit) = match parts {
        ["settings", service] => {
            only(method, &["GET", "PUT"])?;
            (format!("quant/settings/{}", id(service)?), 64 * KIB)
        }
        ["status"] => {
            only(method, &["GET"])?;
            ("quant/status".to_owned(), 0)
        }
        ["credentials"] => {
            only(method, &["GET"])?;
            ("quant/credentials".to_owned(), 0)
        }
        ["credentials", provider] => {
            only(method, &["PUT"])?;
            enum_value(provider, &["tushare", "gugudata"])?;
            (format!("quant/credentials/{provider}"), 4 * KIB)
        }
        _ => return Err(NOT_FOUND),
    };
    qq(path, limit, 15, query, Query::None("invalid_quant_query"))
}

fn freqtrade(parts: &[&str], method: &str, query: Option<&str>) -> Result<RequestPlan, RouteError> {
    let (path, limit) = match parts {
        ["settings", service] => {
            only(method, &["GET", "PUT"])?;
            (format!("freqtrade/settings/{}", id(service)?), 64 * KIB)
        }
        ["status"] => {
            only(method, &["GET"])?;
            ("freqtrade/status".to_owned(), 0)
        }
        _ => return Err(NOT_FOUND),
    };
    qq(
        path,
        limit,
        15,
        query,
        Query::None("invalid_freqtrade_query"),
    )
}

fn trading(parts: &[&str], method: &str, query: Option<&str>) -> Result<RequestPlan, RouteError> {
    let trading_query = Query::None("invalid_trading_query");
    let reply_query = Query::None("invalid_reply_query");
    let (path, limit, timeout, policy) = match parts {
        ["account-owner"] => {
            only(method, &["GET", "PUT"])?;
            ("trading/account-owner".to_owned(), KIB, 15, trading_query)
        }
        ["commands", service, engine] => {
            only(method, &["GET"])?;
            enum_value(engine, &["quant", "freqtrade"])?;
            (
                format!("trading/commands/{}/{engine}", id(service)?),
                0,
                15,
                reply_query,
            )
        }
        ["commands", service, engine, action]
        | ["commands", service, engine, action, "preview"] => {
            let preview = parts.len() == 5;
            only(method, if preview { &["POST"] } else { &["PUT"] })?;
            enum_value(engine, &["quant", "freqtrade"])?;
            if !(1..=16).contains(&action.len())
                || !action.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            {
                return Err(RouteError(StatusCode::BAD_REQUEST, "invalid_reply_query"));
            }
            let suffix = if preview { "/preview" } else { "" };
            (
                format!(
                    "trading/commands/{}/{engine}/{action}{suffix}",
                    id(service)?
                ),
                64 * KIB,
                15,
                reply_query,
            )
        }
        [service, market, "actions"] => {
            only(method, &["POST"])?;
            enum_value(market, &["a-share", "spot", "futures"])?;
            (
                format!("trading/{}/{market}/actions", id(service)?),
                4 * KIB,
                160,
                trading_query,
            )
        }
        [service, market, "actions", operation] => {
            only(method, &["GET"])?;
            enum_value(market, &["a-share", "spot", "futures"])?;
            (
                format!(
                    "trading/{}/{market}/actions/{}",
                    id(service)?,
                    id(operation)?
                ),
                0,
                15,
                trading_query,
            )
        }
        [service, market, view] => {
            only(method, &["GET"])?;
            enum_value(market, &["a-share", "spot", "futures"])?;
            enum_value(view, &["account", "positions", "orders"])?;
            (
                format!("trading/{}/{market}/{view}", id(service)?),
                0,
                130,
                Query::Trading,
            )
        }
        _ => return Err(NOT_FOUND),
    };
    qq(path, limit, timeout, query, policy)
}

fn ai(parts: &[&str], method: &str, query: Option<&str>) -> Result<RequestPlan, RouteError> {
    let no_query = Query::None("invalid_ai_query");
    let (path, limit, timeout, policy) = match parts {
        ["drawing", service, tail @ ..] if !tail.is_empty() => {
            return drawing(id(service)?, tail, method, query);
        }
        ["settings", service] => {
            only(method, &["GET", "PUT"])?;
            (
                format!("ai/settings/{}", id(service)?),
                64 * KIB,
                15,
                no_query,
            )
        }
        ["image-search", service, "settings"] => {
            only(method, &["GET", "PUT"])?;
            (
                format!("ai/image-search/{}/settings", id(service)?),
                32 * KIB,
                15,
                Query::None("invalid_image_search_query"),
            )
        }
        ["image-search", service, "test", engine] => {
            only(method, &["POST"])?;
            enum_value(
                engine,
                &[
                    "lens", "saucenao", "tracemoe", "iqdb", "baidu", "bing", "yandex", "google",
                ],
            )?;
            let mut selected = qq(
                format!("ai/image-search/{}/test/{engine}", id(service)?),
                8 * MIB,
                180,
                query,
                Query::None("invalid_image_search_query"),
            )?;
            selected.size_error = "测试图片不能超过 8 MiB。";
            return Ok(selected);
        }
        [route @ ("status" | "chat-profiles"), service] => {
            only(method, &["GET"])?;
            (format!("ai/{route}/{}", id(service)?), 0, 15, no_query)
        }
        ["requests", service] => {
            only(method, &["GET"])?;
            (
                format!("ai/requests/{}", id(service)?),
                0,
                15,
                Query::Paging,
            )
        }
        ["stickers", service] => {
            only(method, &["POST"])?;
            (
                format!("ai/stickers/{}", id(service)?),
                16 * KIB,
                15,
                no_query,
            )
        }
        ["stickers", service, "import", group, offset] => {
            only(method, &["POST"])?;
            let offset: i32 = offset.parse().map_err(|_| INVALID_PATH)?;
            if !group_id(group) || !(0..=100).contains(&offset) {
                return Err(RouteError(StatusCode::BAD_REQUEST, "invalid_ai_query"));
            }
            (
                format!("ai/stickers/{}/import/{group}/{offset}", id(service)?),
                32 * MIB,
                15,
                no_query,
            )
        }
        ["chat-profiles", service, profile] => {
            only(method, &["PUT", "DELETE"])?;
            (
                format!("ai/chat-profiles/{}/{}", id(service)?, id(profile)?),
                if method == "PUT" { 64 * KIB } else { 0 },
                15,
                no_query,
            )
        }
        ["chat-profiles", service, profile, "test"] => {
            only(method, &["POST"])?;
            (
                format!("ai/chat-profiles/{}/{}/test", id(service)?, id(profile)?),
                0,
                65,
                no_query,
            )
        }
        ["providers", "test", service] => {
            only(method, &["POST"])?;
            (
                format!("ai/providers/test/{}", id(service)?),
                4 * KIB,
                65,
                no_query,
            )
        }
        ["sessions", service, "clear"] => {
            only(method, &["POST"])?;
            (
                format!("ai/sessions/{}/clear", id(service)?),
                4 * KIB,
                15,
                no_query,
            )
        }
        _ => return Err(NOT_FOUND),
    };
    qq(path, limit, timeout, query, policy)
}

fn drawing(
    service: Uuid,
    path: &[&str],
    method: &str,
    query: Option<&str>,
) -> Result<RequestPlan, RouteError> {
    let (limit, timeout) = match (path, method) {
        (["prompt-models"], "GET") => (0, 15),
        (["prompt-models"], "POST") => (8 * KIB, 15),
        (["prompt-models", "active"], "PUT") => (4 * KIB, 15),
        (["prompt-models", id], "PUT" | "DELETE") if legacy_id(id) => (8 * KIB, 15),
        (["prompt-models", id, "test"], "POST") if legacy_id(id) => (4 * KIB, 25),
        (["settings" | "group-modes" | "presets" | "loras" | "tasks" | "resources"], "GET") => {
            (0, 15)
        }
        (["settings"], "PUT") | (["presets"], "POST") => (320 * KIB, 15),
        (["group-modes", id], "PUT") if group_id(id) => (4 * KIB, 15),
        (["online-presets"], "POST") => (8 * KIB, 15),
        (["online-presets", id], "PUT") if legacy_id(id) => (8 * KIB, 15),
        (["presets", id], "GET") if legacy_id(id) => (0, 15),
        (["presets", id], "DELETE") if legacy_id(id) => (0, 15),
        (["presets", id], "PUT") if legacy_id(id) => (320 * KIB, 15),
        (["presets", id, "check"], "POST") if legacy_id(id) => (9 * MIB, 120),
        (["presets", id, "preview"], "POST") if legacy_id(id) => (17 * MIB, 15),
        (["tasks", "batch-delete"], "POST") => (8 * KIB, 15),
        (["tasks", id] | ["tasks", id, "image" | "intermediate-image"], "GET") if legacy_id(id) => (0, 15),
        (["tasks", id, "cancel" | "retry-send"], "POST") if legacy_id(id) => (4 * KIB, 15),
        (["resources", "warmup"], "POST") => (4 * KIB, 120),
        (["resources", "release"], "POST") => (4 * KIB, 15),
        _ => return Err(DRAWING_MISSING),
    };
    let policy = if method == "GET" && path == ["tasks"] {
        Query::Drawing
    } else {
        Query::None("invalid_drawing_query")
    };
    let mut selected = qq(
        format!("ai/drawing/{service}/{}", path.join("/")),
        limit,
        timeout,
        query,
        policy,
    )?;
    selected.size_error = "绘图请求超过大小限制";
    Ok(selected)
}

fn memes(parts: &[&str], method: &str, query: Option<&str>) -> Result<RequestPlan, RouteError> {
    only(method, &["GET", "POST", "PUT", "DELETE"])?;
    let (destination, path) = match parts {
        ["qq", tail @ ..] if !tail.is_empty() => (Destination::Qq, tail),
        ["discord", tail @ ..] if !tail.is_empty() => (Destination::Discord, tail),
        [_] => (Destination::Default, parts),
        _ => return Err(MEME_MISSING),
    };
    let allowed = match path {
        ["templates" | "assets" | "preview" | "rate-limits" | "runtime"] => true,
        ["templates" | "settings" | "assets", id] => legacy_id(id),
        ["rate-limits", "discord" | "qq"] => true,
        _ => false,
    };
    if !allowed {
        return Err(MEME_MISSING);
    }
    Ok(RequestPlan {
        destination,
        path: format!("{ROOT}/memes/{}", path.join("/")),
        query: encode_query(query, Query::Paging)?,
        limit: 56 * MIB,
        timeout: 15,
        size_error: MEME_SIZE_ERROR,
    })
}

fn encode_query(raw: Option<&str>, policy: Query) -> Result<Option<String>, RouteError> {
    let Some(raw) = raw.filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    let mut encoded = form_urlencoded::Serializer::new(String::new());
    for (key, value) in form_urlencoded::parse(raw.as_bytes()) {
        let allowed = match policy {
            Query::None(code) => return Err(RouteError(StatusCode::BAD_REQUEST, code)),
            Query::Paging => matches!(key.as_ref(), "after_id" | "limit"),
            Query::Drawing => matches!(key.as_ref(), "after_id" | "limit" | "view"),
            Query::Trading => key == "page",
        };
        if !allowed {
            return Err(RouteError(StatusCode::BAD_REQUEST, "invalid_meme_query"));
        }
        encoded.append_pair(&key, &value);
    }
    let value = encoded.finish();
    Ok((!value.is_empty()).then_some(value))
}

fn id(value: &str) -> Result<Uuid, RouteError> {
    value.parse().map_err(|_| INVALID_PATH)
}

fn legacy_id(value: &str) -> bool {
    value.len() == 36
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

fn group_id(value: &str) -> bool {
    (1..=20).contains(&value.len())
        && !value.starts_with('0')
        && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn only(method: &str, allowed: &[&str]) -> Result<(), RouteError> {
    if allowed.contains(&method) {
        Ok(())
    } else {
        Err(METHOD_NOT_ALLOWED)
    }
}

fn enum_value(value: &str, allowed: &[&str]) -> Result<(), RouteError> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(INVALID_PATH)
    }
}
