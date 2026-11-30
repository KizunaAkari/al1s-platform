use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{Read, Seek, SeekFrom};

use base64::{
    Engine, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zip::{ZipArchive, result::ZipError};

use super::{
    input::{self, Intake, MALFORMED},
    wire::{
        MAX_DOCUMENT, MAX_RESOURCE, SCRIPT_SCHEMA, STRATEGY_SCHEMA, logical_digest, mime_suffix,
        sha256,
    },
};
use crate::{
    quick_tests::Error,
    unicode::{casefold, strip},
};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/maa_archive_reader.rs"]
mod tests;

const LEGACY_SCHEMA: &str = "al1s-script-archive/v1";
const INLINE_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical)
        .with_decode_allow_trailing_bits(true),
);

pub(super) struct Archive<R> {
    zip: ZipArchive<R>,
    pub schema: String,
    pub logical_sha256: String,
    pub archive_sha256: String,
    pub categories: Vec<(String, String)>,
    pub scripts: Vec<Script>,
    pub resources: BTreeMap<String, Resource>,
    pub resource_reference_count: usize,
    pub strategy: Option<Value>,
}

pub(super) struct Resource {
    pub media_type: String,
    pub size_bytes: usize,
    path: String,
}

pub(super) struct Script {
    pub ordinal: usize,
    pub name: String,
    pub kind: String,
    pub application_package: Option<String>,
    #[cfg(test)]
    pub application_display_name: Option<String>,
    pub source_script_id: Option<Uuid>,
    pub resources: Vec<Reference>,
    path: String,
    sha256: String,
}

pub(super) struct Reference {
    pub pointer: String,
    pub sha256: String,
    pub media_type: String,
    pub size_bytes: usize,
    pub role: String,
}

impl<R: Read + Seek> Archive<R> {
    pub(super) fn open(mut reader: R, mode: Intake) -> Result<Self, Error> {
        let size = input::check_size(&mut reader, mode)?;
        reader.seek(SeekFrom::Start(0)).map_err(|_| MALFORMED)?;
        let mut hasher = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        let mut limited = (&mut reader).take(size);
        loop {
            let read = limited.read(&mut buffer).map_err(|_| MALFORMED)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        if limited.limit() != 0 {
            return Err(MALFORMED);
        }
        let archive_sha256 = format!("{:x}", hasher.finalize());
        let input::Input { mut zip, names } = input::open(reader, mode)?;
        let manifest = decode_json(
            &read(&mut zip, "manifest.json", MAX_DOCUMENT)?,
            "manifest.json",
        )?;
        let schema = manifest
            .get("schema")
            .and_then(Value::as_str)
            .filter(|value| matches!(*value, LEGACY_SCHEMA | SCRIPT_SCHEMA | STRATEGY_SCHEMA))
            .ok_or_else(|| {
                Error::detailed(
                    422,
                    "unsupported_archive_schema",
                    "Archive schema is not supported",
                    json!({"schema":manifest.get("schema")}),
                )
            })?;
        let categories_path = metadata_path(&manifest, "categories_path")?;
        let report_path = metadata_path(&manifest, "report_path")?;
        let categories_bytes = read(&mut zip, categories_path, MAX_DOCUMENT)?;
        let report_bytes = read(&mut zip, report_path, MAX_DOCUMENT)?;
        require_hash(
            &categories_bytes,
            &manifest["categories_sha256"],
            categories_path,
        )?;
        require_hash(&report_bytes, &manifest["report_sha256"], report_path)?;
        let categories_json = decode_json(&categories_bytes, categories_path)?;
        let report = decode_json(&report_bytes, report_path)?;
        let categories_json = categories_json
            .as_array()
            .filter(|_| report.is_object())
            .ok_or(Error::maa(
                422,
                "invalid_archive_metadata",
                "Categories or report has the wrong JSON shape",
            ))?;
        let categories = parse_categories(categories_json)?;
        let mut expected = BTreeSet::from([
            "manifest.json".to_owned(),
            categories_path.to_owned(),
            report_path.to_owned(),
        ]);
        let resources = parse_resources(&mut zip, &manifest, &mut expected)?;
        let scripts = parse_scripts(&mut zip, &manifest, schema, &resources, &mut expected)?;
        let resource_reference_count = scripts
            .iter()
            .map(|script| script.resources.len())
            .sum::<usize>();
        let statistics = &manifest["statistics"];
        if [
            ("categories", categories.len()),
            ("scripts", scripts.len()),
            ("unique_resources", resources.len()),
            ("resource_references", resource_reference_count),
        ]
        .into_iter()
        .any(|(name, val)| !size_matches(&statistics[name], val))
        {
            return Err(Error::maa(
                422,
                "statistics_mismatch",
                "Archive statistics do not match its contents",
            ));
        }
        let logical_sha256 = logical_digest(&manifest).ok_or(MALFORMED)?;
        if manifest["logical_sha256"] != logical_sha256 {
            return Err(Error::maa(
                422,
                "logical_hash_mismatch",
                "Archive logical digest does not match",
            ));
        }
        if expected != names {
            return Err(Error::detailed(
                422,
                "archive_entry_set_mismatch",
                "Archive contains missing or unlisted entries",
                json!({"missing":expected.difference(&names).collect::<Vec<_>>(),"unexpected":names.difference(&expected).collect::<Vec<_>>()}),
            ));
        }
        let strategy = if schema == STRATEGY_SCHEMA {
            Some(strategy_metadata(&manifest["strategy"], &scripts)?)
        } else {
            None
        };
        Ok(Self {
            zip,
            schema: schema.to_owned(),
            logical_sha256,
            archive_sha256,
            categories,
            scripts,
            resources,
            resource_reference_count,
            strategy,
        })
    }

    pub(super) fn document(&mut self, index: usize) -> Result<Value, Error> {
        let script = self.scripts.get(index).ok_or(MALFORMED)?;
        let content = read(&mut self.zip, &script.path, MAX_DOCUMENT)?;
        if sha256(&content) != script.sha256 {
            return Err(hash_error(&script.path));
        }
        decode_json(&content, &script.path)
    }

    pub(super) fn resource(&mut self, digest: &str) -> Result<Vec<u8>, Error> {
        let metadata = self.resources.get(digest).ok_or(MALFORMED)?;
        let body = read(&mut self.zip, &metadata.path, MAX_RESOURCE)?;
        if body.len() != metadata.size_bytes || sha256(&body) != digest {
            return Err(hash_error(&metadata.path));
        }
        Ok(body)
    }
}

fn parse_categories(items: &[Value]) -> Result<Vec<(String, String)>, Error> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for item in items {
        if !item.is_object() {
            return Err(Error::maa(
                422,
                "invalid_category_entry",
                "Category manifest entry must be an object",
            ));
        }
        let package = strip(text(&item["package_name"]));
        let display = strip(text(&item["display_name"]));
        if package.is_empty() || display.is_empty() || !seen.insert(package) {
            return Err(Error::detailed(
                422,
                "invalid_category_entry",
                "Category package and display name must be unique and non-empty",
                json!({"package":package}),
            ));
        }
        result.push((package.to_owned(), display.to_owned()));
    }
    Ok(result)
}

fn parse_resources<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    manifest: &Value,
    expected: &mut BTreeSet<String>,
) -> Result<BTreeMap<String, Resource>, Error> {
    let mut result = BTreeMap::new();
    for item in manifest["resources"].as_array().ok_or(Error::maa(
        422,
        "invalid_resource_list",
        "Resources must be an array",
    ))? {
        if !item.is_object() {
            return Err(Error::maa(
                422,
                "invalid_resource_entry",
                "Resource manifest entry must be an object",
            ));
        }
        let digest = text(&item["sha256"]);
        let path = text(&item["path"]);
        let body = read(zip, path, MAX_RESOURCE)?;
        if sha256(&body) != digest || !size_matches(&item["size"], body.len()) {
            return Err(Error::detailed(
                422,
                "hash_mismatch",
                "Resource hash or size does not match",
                json!({"path":path}),
            ));
        }
        let media_type = item["mime_types"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|value| !strip(value).is_empty())
            .map(str::to_lowercase)
            .min()
            .unwrap_or_else(|| text(&item["mime"]).to_lowercase());
        if media_type.is_empty() || result.contains_key(digest) {
            return Err(Error::detailed(
                422,
                "duplicate_resource_hash",
                "Resource hash appears more than once",
                json!({"sha256":digest}),
            ));
        }
        expected.insert(path.to_owned());
        result.insert(
            digest.to_owned(),
            Resource {
                media_type,
                size_bytes: body.len(),
                path: path.to_owned(),
            },
        );
    }
    Ok(result)
}

fn parse_scripts<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    manifest: &Value,
    schema: &str,
    resources: &BTreeMap<String, Resource>,
    expected: &mut BTreeSet<String>,
) -> Result<Vec<Script>, Error> {
    let mut result = Vec::new();
    let mut names = HashSet::new();
    let mut identities = HashSet::new();
    let items = manifest["scripts"].as_array().ok_or(Error::maa(
        422,
        "invalid_script_list",
        "Scripts must be an array",
    ))?;
    for (index, item) in items.iter().enumerate() {
        if !item.is_object() {
            return Err(Error::maa(
                422,
                "invalid_script_entry",
                "Script manifest entry must be an object",
            ));
        }
        let name = strip(text(&item["name"]));
        let package = text(&item["category_package"]);
        if name.is_empty() || !names.insert((package, casefold(name))) {
            return Err(Error::detailed(
                422,
                "duplicate_script_name",
                "Script name is empty or duplicated",
                json!({"script":name}),
            ));
        }
        let source_script_id = if schema == LEGACY_SCHEMA {
            None
        } else {
            let id = text(&item["source_script_id"])
                .parse::<Uuid>()
                .map_err(|_| MALFORMED)?;
            if !identities.insert(id) {
                return Err(Error::maa(
                    422,
                    "duplicate_script_identity",
                    "Script identity is duplicated",
                ));
            }
            Some(id)
        };
        let path = text(&item["document_path"]);
        let content = read(zip, path, MAX_DOCUMENT)?;
        require_hash(&content, &item["document_sha256"], path)?;
        if !size_matches(&item["document_size"], content.len()) {
            return Err(Error::detailed(
                422,
                "hash_mismatch",
                "Script document size does not match",
                json!({"script":name}),
            ));
        }
        let document = decode_json(&content, path)?;
        if !document.is_object() {
            return Err(Error::detailed(
                422,
                "invalid_script_document",
                "Archived script root must be an object",
                json!({"script":name}),
            ));
        }
        let references = parse_references(&document, &item["resources"], resources, name)?;
        expected.insert(path.to_owned());
        result.push(Script {
            ordinal: index + 1,
            name: name.to_owned(),
            kind: text(&item["script_type"]).to_owned(),
            application_package: optional_text(package),
            #[cfg(test)]
            application_display_name: optional_text(text(&item["category_display_name"])),
            source_script_id,
            resources: references,
            path: path.to_owned(),
            sha256: text(&item["document_sha256"]).to_owned(),
        });
    }
    Ok(result)
}

fn parse_references(
    document: &Value,
    entries: &Value,
    resources: &BTreeMap<String, Resource>,
    name: &str,
) -> Result<Vec<Reference>, Error> {
    let mut references = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries.as_array().ok_or(Error::maa(
        422,
        "invalid_resource_references",
        "Script resources must be an array",
    ))? {
        if !entry.is_object() {
            return Err(Error::maa(
                422,
                "invalid_resource_reference",
                "Resource reference must be an object",
            ));
        }
        let pointer = text(&entry["pointer"]);
        let error = |code, message| {
            Error::detailed(422, code, message, json!({"script":name,"pointer":pointer}))
        };
        if !seen.insert(pointer) {
            return Err(error(
                "duplicate_resource_pointer",
                "Resource pointer appears more than once",
            ));
        }
        let value = resolve_pointer(document, pointer)?;
        let value = value.as_str().ok_or_else(|| {
            error(
                "resource_reference_not_string",
                "Resource pointer does not reference a string",
            )
        })?;
        let (media_type, data) = value
            .strip_prefix("data:")
            .and_then(|value| value.split_once(";base64,"))
            .filter(|(mime, _)| mime_suffix(mime).is_ok())
            .ok_or_else(|| {
                error(
                    "invalid_data_url",
                    "Embedded data URL must use a MIME type and base64 payload",
                )
            })?;
        let media_type = media_type.to_ascii_lowercase();
        let body = INLINE_BASE64
            .decode(data)
            .map_err(|_| error("invalid_base64", "Embedded resource is not valid base64"))?;
        if body.len() > MAX_RESOURCE {
            return Err(Error::detailed(
                422,
                "resource_too_large",
                "Embedded resource exceeds the per-resource limit",
                json!({"script":name,"pointer":pointer,"size":body.len()}),
            ));
        }
        let digest = sha256(&body);
        if entry["sha256"] != digest
            || entry["mime"] != media_type
            || !size_matches(&entry["size"], body.len())
            || !resources
                .get(&digest)
                .is_some_and(|resource| entry["path"] == resource.path)
        {
            return Err(error(
                "resource_reference_mismatch",
                "Script resource reference does not match its content",
            ));
        }
        let role = decode_token(pointer.rsplit('/').next().unwrap_or_default());
        let role = role.strip_suffix("_base64").unwrap_or(&role);
        references.push(Reference {
            pointer: pointer.to_owned(),
            sha256: digest,
            media_type,
            size_bytes: body.len(),
            role: if role.is_empty() {
                "resource".to_owned()
            } else {
                role.chars().take(64).collect()
            },
        });
    }
    Ok(references)
}

fn resolve_pointer<'a>(mut document: &'a Value, pointer: &str) -> Result<&'a Value, Error> {
    let pointer_error =
        |code, message| Error::detailed(422, code, message, json!({"pointer":pointer}));
    let value = pointer
        .strip_prefix('/')
        .ok_or_else(|| pointer_error("invalid_json_pointer", "JSON Pointer must start with '/'"))?;
    for part in value.split('/') {
        let key = decode_token(part);
        document = if document.is_array() {
            key.bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| key.parse::<usize>().ok())
                .flatten()
                .and_then(|index| document.get(index))
        } else {
            document.get(&key)
        }
        .ok_or_else(|| pointer_error("missing_json_pointer", "JSON Pointer does not exist"))?;
    }
    Ok(document)
}

fn strategy_metadata(value: &Value, scripts: &[Script]) -> Result<Value, Error> {
    let fields = value
        .as_object()
        .filter(|data| data.len() == 3)
        .ok_or(MALFORMED)?;
    let name = fields
        .get("name")
        .and_then(Value::as_str)
        .ok_or(MALFORMED)?;
    if !(1..=200).contains(&strip(name).chars().count()) || !value["default_parameters"].is_object()
    {
        return Err(MALFORMED);
    }
    let modules = value["modules"]
        .as_array()
        .filter(|items| (2..=1002).contains(&items.len()))
        .ok_or(MALFORMED)?;
    let available = scripts
        .iter()
        .filter_map(|script| script.source_script_id.map(|id| (id.to_string(), script)))
        .collect::<BTreeMap<_, _>>();
    let mut package = None;
    for (index, module) in modules.iter().enumerate() {
        if module.as_object().is_none_or(|item| item.len() != 2) {
            return Err(MALFORMED);
        }
        let last = index + 1 == modules.len();
        let role = if index == 0 {
            "module_start"
        } else if last {
            "module_end"
        } else {
            "module_process"
        };
        let script = available
            .get(text(&module["source_script_id"]))
            .filter(|script| script.kind == role)
            .ok_or(MALFORMED)?;
        if package.is_some() && package != script.application_package.as_deref() {
            return Err(MALFORMED);
        }
        package = script.application_package.as_deref();
        let wait = module["wait_after_ms"]
            .as_u64()
            .filter(|n| *n <= 14_400_000)
            .ok_or(MALFORMED)?;
        if last && wait != 0 {
            return Err(MALFORMED);
        }
    }
    Ok(value.clone())
}

fn read<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    path: &str,
    maximum: usize,
) -> Result<Vec<u8>, Error> {
    let entry = zip.by_name(path).map_err(|error| match error {
        ZipError::FileNotFound => Error::detailed(
            422,
            "missing_archive_entry",
            "Archive entry is missing",
            json!({"path":path}),
        ),
        _ => MALFORMED,
    })?;
    let size = entry.size();
    if size > maximum as u64 {
        return Err(Error::detailed(
            422,
            "archive_entry_too_large",
            "Archive entry exceeds its limit",
            json!({"path":path,"size":size}),
        ));
    }
    let mut body = Vec::new();
    entry
        .take(size + 1)
        .read_to_end(&mut body)
        .map_err(|_| MALFORMED)?;
    if body.len() as u64 != size {
        return Err(MALFORMED);
    }
    Ok(body)
}

fn decode_json(bytes: &[u8], path: &str) -> Result<Value, Error> {
    let error = || {
        Error::detailed(
            422,
            "invalid_archive_json",
            "Archive JSON entry is invalid",
            json!({"path":path}),
        )
    };
    let (width, little, bytes) = match bytes {
        [0, 0, 0xfe, 0xff, rest @ ..] => (4, false, rest),
        [0xff, 0xfe, 0, 0, rest @ ..] => (4, true, rest),
        [0xfe, 0xff, rest @ ..] => (2, false, rest),
        [0xff, 0xfe, rest @ ..] => (2, true, rest),
        [0xef, 0xbb, 0xbf, rest @ ..] => (1, false, rest),
        [0, 0, 0, _, ..] => (4, false, bytes),
        [_, 0, 0, 0, ..] => (4, true, bytes),
        [0, _, ..] => (2, false, bytes),
        [_, 0, ..] => (2, true, bytes),
        _ => (1, false, bytes),
    };
    if width == 1 {
        return serde_json::from_slice(bytes).map_err(|_| error());
    }
    if !bytes.len().is_multiple_of(width) {
        return Err(error());
    }
    let decoded = if width == 2 {
        let units = bytes.chunks_exact(2).map(|chunk| {
            let unit = [chunk[0], chunk[1]];
            if little {
                u16::from_le_bytes(unit)
            } else {
                u16::from_be_bytes(unit)
            }
        });
        char::decode_utf16(units)
            .collect::<Result<String, _>>()
            .map_err(|_| error())?
    } else {
        bytes
            .chunks_exact(4)
            .map(|chunk| {
                let unit = [chunk[0], chunk[1], chunk[2], chunk[3]];
                char::from_u32(if little {
                    u32::from_le_bytes(unit)
                } else {
                    u32::from_be_bytes(unit)
                })
            })
            .collect::<Option<String>>()
            .ok_or_else(error)?
    };
    serde_json::from_str(&decoded).map_err(|_| error())
}

fn metadata_path<'a>(manifest: &'a Value, key: &str) -> Result<&'a str, Error> {
    manifest[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            Error::detailed(
                422,
                "invalid_archive_metadata",
                "Archive metadata path is missing",
                json!({"field":key}),
            )
        })
}

fn require_hash(bytes: &[u8], expected: &Value, path: &str) -> Result<(), Error> {
    if *expected == sha256(bytes) {
        Ok(())
    } else {
        Err(hash_error(path))
    }
}

fn hash_error(path: &str) -> Error {
    Error::detailed(
        422,
        "hash_mismatch",
        "Archive entry hash does not match",
        json!({"path":path}),
    )
}
fn size_matches(value: &Value, size: usize) -> bool {
    value.as_u64() == Some(size as u64) || value.as_f64() == Some(size as f64) && value.is_f64()
}
fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}
fn optional_text(value: &str) -> Option<String> {
    let value = strip(value);
    (!value.is_empty()).then(|| value.to_owned())
}
fn decode_token(value: &str) -> String {
    value.replace("~1", "/").replace("~0", "~")
}
