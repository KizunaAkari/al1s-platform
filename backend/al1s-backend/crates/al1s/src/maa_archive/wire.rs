use std::{
    collections::{BTreeMap, HashSet},
    io::{Cursor, Write},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zip::{CompressionMethod, System, ZipWriter, write::SimpleFileOptions};

use crate::{
    quick_tests::Error,
    unicode::{casefold, strip},
};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/maa_archive_wire.rs"]
mod tests;

pub(super) const MAX_DOCUMENT: usize = 16 * 1024 * 1024;
pub(super) const MAX_RESOURCE: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = super::input::MAX_UPLOAD_ENTRIES as usize;
pub(super) const MAX_EXPANDED: usize = super::input::MAX_UPLOAD_EXPANDED as usize;
const MAX_COMPRESSED: usize = super::input::MAX_UPLOAD as usize;
pub(super) const SCRIPT_SCHEMA: &str = "al1s-script-archive/v2";
pub(super) const STRATEGY_SCHEMA: &str = "al1s-script-archive/v3";
pub(super) const INVALID: Error = Error::maa(
    422,
    "archive_export_invalid",
    "Script archive exceeds limits or contains invalid resources",
);

pub(super) struct Script {
    pub id: Uuid,
    pub name: String,
    pub package: String,
    pub display_name: String,
    pub document: Value,
}

struct Resource {
    mime: String,
    body: Vec<u8>,
}

pub(super) fn sha256(value: &[u8]) -> String {
    format!("{:x}", Sha256::digest(value))
}

pub(super) fn json_bytes(value: &Value) -> Vec<u8> {
    let mut result = al1s_maa::canonical_json(value).into_bytes();
    result.push(b'\n');
    result
}

pub(super) fn logical_digest(manifest: &Value) -> Option<String> {
    let mut payload = json!({"scope":manifest.get("source")?.get("scope")?});
    for key in [
        "schema",
        "categories_sha256",
        "report_sha256",
        "statistics",
        "scripts",
        "resources",
    ] {
        payload[key] = manifest.get(key)?.clone();
    }
    if manifest["schema"] == STRATEGY_SCHEMA {
        payload["strategy"] = manifest.get("strategy")?.clone();
    }
    Some(sha256(&json_bytes(&payload)))
}

pub(super) fn mime_suffix(mime: &str) -> Result<&str, Error> {
    let (family, subtype) = mime.split_once('/').ok_or(INVALID)?;
    let valid = |part: &str| {
        part.as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".+-".contains(&byte))
    };
    if !valid(family) || !valid(subtype) {
        return Err(INVALID);
    }
    Ok(if subtype == "jpeg" { "jpg" } else { subtype })
}

fn resource_path(digest: &str, mime: &str) -> Result<String, Error> {
    Ok(format!("resources/sha256/{digest}.{}", mime_suffix(mime)?))
}

fn resources_in(
    document: &Value,
    pointer: &str,
    resources: &mut BTreeMap<String, Resource>,
    refs: &mut Vec<Value>,
    expanded: &mut usize,
    script_count: usize,
) -> Result<(), Error> {
    match document {
        Value::Object(fields) => {
            if fields.contains_key("$blob") {
                return Err(INVALID);
            }
            for (key, value) in fields {
                let key = key.replace('~', "~0").replace('/', "~1");
                resources_in(
                    value,
                    &format!("{pointer}/{key}"),
                    resources,
                    refs,
                    expanded,
                    script_count,
                )?;
            }
        }
        Value::Array(items) => {
            for (index, value) in items.iter().enumerate() {
                resources_in(
                    value,
                    &format!("{pointer}/{index}"),
                    resources,
                    refs,
                    expanded,
                    script_count,
                )?;
            }
        }
        Value::String(value) if value.starts_with("data:") => {
            let (mime, data) = value[5..].split_once(";base64,").ok_or(INVALID)?;
            let body = STANDARD.decode(data).map_err(|_| INVALID)?;
            if body.len() > MAX_RESOURCE {
                return Err(INVALID);
            }
            let digest = sha256(&body);
            let path = resource_path(&digest, mime)?;
            let size = body.len();
            if let Some(previous) = resources.get(&digest) {
                if previous.mime != mime {
                    return Err(INVALID);
                }
            } else {
                *expanded += size;
                if *expanded > MAX_EXPANDED || 3 + script_count + resources.len() + 1 > MAX_ENTRIES
                {
                    return Err(INVALID);
                }
                resources.insert(
                    digest.clone(),
                    Resource {
                        mime: mime.to_owned(),
                        body,
                    },
                );
            }
            refs.push(
                json!({"mime":mime,"path":path,"pointer":pointer,"sha256":digest,"size":size}),
            );
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn encode(
    scripts: Vec<Script>,
    strategy: Option<Value>,
    now: DateTime<Utc>,
) -> Result<Vec<u8>, Error> {
    let mut categories = BTreeMap::new();
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    let mut resources = BTreeMap::new();
    let mut entries = Vec::new();
    let mut documents = Vec::new();
    let mut reference_count = 0;
    let mut expanded = 0;
    for (index, script) in scripts.into_iter().enumerate() {
        let ordinal = index + 1;
        if 3 + ordinal + resources.len() > MAX_ENTRIES {
            return Err(INVALID);
        }
        let (name, package, display) = (
            strip(&script.name),
            strip(&script.package),
            strip(&script.display_name),
        );
        if name.is_empty()
            || package.is_empty()
            || display.is_empty()
            || !ids.insert(script.id)
            || !names.insert((package.to_owned(), casefold(name)))
        {
            return Err(INVALID);
        }
        if categories
            .insert(package.to_owned(), display.to_owned())
            .is_some_and(|old| old != display)
        {
            return Err(INVALID);
        }
        let script_type = script
            .document
            .get("script_type")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or(INVALID)?;
        let body = json_bytes(&script.document);
        expanded += body.len();
        if body.len() > MAX_DOCUMENT || expanded > MAX_EXPANDED {
            return Err(INVALID);
        }
        let mut refs = Vec::new();
        resources_in(
            &script.document,
            "",
            &mut resources,
            &mut refs,
            &mut expanded,
            ordinal,
        )?;
        reference_count += refs.len();
        let path = format!("scripts/{ordinal:04}.json");
        entries.push(json!({"category_display_name":display,"category_package":package,"document_path":path,
            "document_sha256":sha256(&body),"document_size":body.len(),"name":name,"resources":refs,
            "script_type":script_type,"source_activity":null,"source_package":null,"source_script_id":script.id}));
        documents.push((path, body));
    }

    let mut resource_entries = Vec::new();
    let mut objects = Vec::new();
    for (digest, resource) in resources {
        let path = resource_path(&digest, &resource.mime)?;
        resource_entries.push(json!({"mime_types":[resource.mime],"path":path,"sha256":digest,"size":resource.body.len()}));
        objects.push((path, resource.body));
    }
    let category_count = categories.len();
    let categories = json_bytes(&json!(
        categories
            .into_iter()
            .map(|(package, display)| json!({"package_name":package,"display_name":display}))
            .collect::<Vec<_>>()
    ));
    let report = json_bytes(&json!({"errors":[],"warnings":[]}));
    let mut manifest = json!({"schema":if strategy.is_some(){STRATEGY_SCHEMA}else{SCRIPT_SCHEMA},"source":{"scope":"__global__"},
        "categories_sha256":sha256(&categories),"report_sha256":sha256(&report),
        "statistics":{"categories":category_count,"resource_references":reference_count,"scripts":entries.len(),"unique_resources":resource_entries.len()},
        "scripts":entries,"resources":resource_entries});
    if let Some(strategy) = strategy {
        manifest["strategy"] = strategy;
    }
    let digest = logical_digest(&manifest).ok_or(INVALID)?;
    manifest["generated_at"] = json!(now.to_rfc3339_opts(SecondsFormat::Secs, true));
    manifest["categories_path"] = json!("categories.json");
    manifest["report_path"] = json!("report.json");
    manifest["logical_sha256"] = json!(digest);
    let manifest = json_bytes(&manifest);
    if expanded + manifest.len() + categories.len() + report.len() > MAX_EXPANDED {
        return Err(INVALID);
    }

    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .last_modified_time(zip::DateTime::default())
        .system(System::Dos)
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(6));
    let metadata = [
        ("manifest.json".to_owned(), manifest),
        ("categories.json".to_owned(), categories),
        ("report.json".to_owned(), report),
    ];
    for (name, body) in metadata.into_iter().chain(documents).chain(objects) {
        zip.start_file(name, options).map_err(|_| INVALID)?;
        zip.write_all(&body).map_err(|_| INVALID)?;
    }
    let body = zip.finish().map_err(|_| INVALID)?.into_inner();
    if body.is_empty() || body.len() > MAX_COMPRESSED {
        return Err(INVALID);
    }
    super::input::open(Cursor::new(&body), super::input::Intake::Upload)?;
    Ok(body)
}
