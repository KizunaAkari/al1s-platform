use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{self, Read, Seek, Write},
};

use serde::{Deserialize, Serialize};
use serde_json::{
    Value, json,
    ser::{Formatter, Serializer},
};
use uuid::Uuid;

use super::{
    input::{Intake, MALFORMED},
    reader::Archive,
    wire::sha256,
};
use crate::quick_tests::Error;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/maa_archive_prepare.rs"]
mod tests;

const INVALID_SELECTION: Error =
    Error::maa(422, "archive_selection_invalid", "Invalid import selection");

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Selection {
    pub target_applications: BTreeMap<String, Uuid>,
    pub confirmed_overwrites: BTreeMap<Uuid, i64>,
}

impl Selection {
    pub(super) fn from_header(header: Option<&str>) -> Result<Self, Error> {
        let Some(header) = header else {
            return Ok(Self::default());
        };
        if header.chars().count() > 65_536 {
            return Err(Error::maa(
                422,
                "archive_selection_invalid",
                "Selection is too large",
            ));
        }
        let selection = serde_json::from_str::<Self>(header).map_err(|_| INVALID_SELECTION)?;
        selection.validate()?;
        Ok(selection)
    }

    pub(super) fn validate(&self) -> Result<(), Error> {
        if self.target_applications.len() > 1000
            || self.confirmed_overwrites.len() > 1000
            || self
                .confirmed_overwrites
                .values()
                .any(|version| *version < 1)
        {
            return Err(INVALID_SELECTION);
        }
        Ok(())
    }

    fn identity(&self, logical_sha256: &str) -> Result<String, Error> {
        // Existing imports hash Python json.dumps(sort_keys=True), including its spaces and ASCII escapes.
        let value = json!({"applications":self.target_applications,"archive":logical_sha256,
            "contract":"confirmed-import-v1","overwrites":self.confirmed_overwrites});
        let mut bytes = Vec::new();
        value
            .serialize(&mut Serializer::with_formatter(&mut bytes, SelectionJson))
            .map_err(|_| MALFORMED)?;
        Ok(sha256(&bytes))
    }
}

struct SelectionJson;

impl Formatter for SelectionJson {
    fn begin_object_key<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if !first {
            writer.write_all(b", ")?;
        }
        Ok(())
    }

    fn begin_object_value<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }

    fn write_string_fragment<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        if fragment.bytes().all(|byte| byte <= 0x7e) {
            return writer.write_all(fragment.as_bytes());
        }
        for character in fragment.chars() {
            if character <= '~' {
                writer.write_all(&[character as u8])?;
            } else {
                for unit in character.encode_utf16(&mut [0; 2]) {
                    write!(writer, "\\u{unit:04x}")?;
                }
            }
        }
        Ok(())
    }
}

pub(super) struct PreparedArchive<R> {
    pub archive: Archive<R>,
    pub selection: Selection,
    pub logical_sha256: String,
    by_source: HashMap<Uuid, usize>,
    category_packages: HashSet<String>,
}

pub(super) struct PreparedScript {
    pub document: Value,
    pub target_rebound: bool,
}

impl<R: Read + Seek> PreparedArchive<R> {
    pub(super) fn open(reader: R, intake: Intake, selection: Selection) -> Result<Self, Error> {
        selection.validate()?;
        let archive = Archive::open(reader, intake)?;
        let logical_sha256 = selection.identity(&archive.logical_sha256)?;
        let by_source = archive
            .scripts
            .iter()
            .enumerate()
            .filter_map(|(index, script)| script.source_script_id.map(|id| (id, index)))
            .collect();
        let category_packages = archive
            .categories
            .iter()
            .map(|(package, _)| package.clone())
            .collect();
        let mut prepared = Self {
            archive,
            selection,
            logical_sha256,
            by_source,
            category_packages,
        };
        for index in 0..prepared.archive.scripts.len() {
            prepared.script(index)?;
        }
        Ok(prepared)
    }

    pub(super) fn script(&mut self, index: usize) -> Result<PreparedScript, Error> {
        let mut document = self.archive.document(index)?;
        let archived = self.archive.scripts.get(index).ok_or(MALFORMED)?;
        let context = || json!({"archive_ordinal":archived.ordinal,"script_name":archived.name,"application_package":archived.application_package});
        let package = archived
            .application_package
            .as_deref()
            .filter(|package| self.category_packages.contains(*package))
            .ok_or_else(|| {
                Error::detailed(
                    422,
                    "archive_category_missing",
                    "Archived script has no declared application category",
                    context(),
                )
            })?;
        if archived.source_script_id.is_some() {
            for step in document
                .get_mut("steps")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                let Some(value) = step
                    .get_mut("failure_retry")
                    .and_then(|retry| retry.get_mut("process_script_id"))
                else {
                    continue;
                };
                if value.is_null() || value == "" {
                    continue;
                }
                let source = value
                    .as_str()
                    .and_then(|value| value.parse::<Uuid>().ok())
                    .ok_or(Error::maa(
                        422,
                        "archive_recovery_invalid",
                        "Recovery identity is invalid",
                    ))?;
                let dependency = self
                    .by_source
                    .get(&source)
                    .map(|index| &self.archive.scripts[*index]);
                if dependency.is_none_or(|script| {
                    script.application_package.as_deref() != Some(package)
                        || script.kind != "module_process"
                }) {
                    return Err(Error::maa(
                        422,
                        "archive_recovery_missing",
                        "Recovery must be a process script in this archive and application",
                    ));
                }
                *value = json!(source);
            }
        }
        let mut target = json!({"application_package":package});
        if let Some(size) = document["target"].get("screen_size") {
            target["screen_size"] = size.clone();
        }
        let target_rebound = document["target"] != target;
        document["target"] = target;
        let validation = al1s_maa::validate_script_document(&document, true);
        if let Some(issue) = validation.issues.first() {
            let mut context = context();
            context["pointer"] = json!(issue.pointer);
            return Err(Error::detailed(
                422,
                issue.code,
                format!(
                    "Archived script failed static validation at {}",
                    issue.pointer
                ),
                context,
            ));
        }
        if validation.script_type != Some(archived.kind.as_str()) {
            return Err(Error::maa(
                422,
                "archive_script_type_mismatch",
                "Archive and document types differ",
            ));
        }
        Ok(PreparedScript {
            document,
            target_rebound,
        })
    }
}
