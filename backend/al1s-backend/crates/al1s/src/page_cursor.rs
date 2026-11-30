use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

#[derive(Debug)]
pub(crate) struct InvalidCursor;

#[derive(Deserialize)]
struct Cursor<T> {
    v: u8,
    #[serde(flatten)]
    position: T,
    id: Uuid,
}

#[derive(Deserialize)]
struct At {
    at: DateTime<Utc>,
}

#[derive(Deserialize)]
struct Ordinal {
    ordinal: i64,
}

fn decode<T: for<'de> Deserialize<'de>>(
    cursor: Option<&str>,
) -> Result<Option<Cursor<T>>, InvalidCursor> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    if cursor.len() > 512 {
        return Err(InvalidCursor);
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(cursor.trim_end_matches('='))
        .map_err(|_| InvalidCursor)?;
    let wire: Cursor<T> = serde_json::from_slice(&bytes).map_err(|_| InvalidCursor)?;
    if wire.v != 1 {
        return Err(InvalidCursor);
    }
    Ok(Some(wire))
}

pub(crate) fn timestamp(
    cursor: Option<&str>,
) -> Result<Option<(DateTime<Utc>, Uuid)>, InvalidCursor> {
    Ok(decode::<At>(cursor)?.map(|wire| (wire.position.at, wire.id)))
}

pub(crate) fn ordinal(cursor: Option<&str>) -> Result<Option<(i64, Uuid)>, InvalidCursor> {
    let result = decode::<Ordinal>(cursor)?.map(|wire| (wire.position.ordinal, wire.id));
    if result.is_some_and(|(ordinal, _)| ordinal < 1) {
        return Err(InvalidCursor);
    }
    Ok(result)
}

pub(crate) fn time_token(at: DateTime<Utc>, id: Uuid) -> String {
    let precision = if at.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    URL_SAFE_NO_PAD
        .encode(json!({"v":1,"at":at.to_rfc3339_opts(precision,false),"id":id}).to_string())
}

pub(crate) fn ordinal_token(ordinal: i64, id: Uuid) -> String {
    URL_SAFE_NO_PAD.encode(json!({"v":1,"ordinal":ordinal,"id":id}).to_string())
}
