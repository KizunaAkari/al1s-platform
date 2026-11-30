use std::collections::{BTreeSet, HashSet};
use std::io::{Read, Seek, SeekFrom};

use serde_json::json;
use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::quick_tests::Error;

pub(super) const MAX_UPLOAD: u64 = 32 * 1024 * 1024;
pub(super) const MAX_UPLOAD_EXPANDED: u64 = 128 * 1024 * 1024;
pub(super) const MAX_UPLOAD_ENTRIES: u64 = 4096;
pub(super) const MAX_STORED: u64 = 512 * 1024 * 1024;
const MAX_STORED_EXPANDED: u64 = 4 * 1024 * 1024 * 1024;
const MAX_STORED_ENTRIES: u64 = 20_000;
const INVALID_ZIP: Error = Error::maa(422, "invalid_zip", "Archive is not a valid ZIP file");
pub(super) const MALFORMED: Error = Error::maa(
    422,
    "malformed_archive",
    "Archive metadata or compressed content is malformed",
);

#[derive(Clone, Copy)]
pub(super) enum Intake {
    Upload,
    Stored,
}

impl Intake {
    fn limits(self) -> (u64, u64, u64) {
        match self {
            Self::Upload => (MAX_UPLOAD, MAX_UPLOAD_EXPANDED, MAX_UPLOAD_ENTRIES),
            Self::Stored => (MAX_STORED, MAX_STORED_EXPANDED, MAX_STORED_ENTRIES),
        }
    }

    fn check_entries(self, count: u64) -> Result<(), Error> {
        if count <= self.limits().2 {
            return Ok(());
        }
        Err(match self {
            Self::Upload => upload_expansion(),
            Self::Stored => Error::detailed(
                422,
                "too_many_archive_entries",
                "Archive contains too many entries",
                json!({"count":count}),
            ),
        })
    }
}

fn upload_expansion() -> Error {
    Error::maa(
        422,
        "archive_upload_expansion",
        "Archive exceeds 4096 entries or 128 MiB expanded",
    )
}

pub(super) struct Input<R> {
    pub zip: ZipArchive<R>,
    pub names: BTreeSet<String>,
}

pub(super) fn open<R: Read + Seek>(mut reader: R, mode: Intake) -> Result<Input<R>, Error> {
    let size = check_size(&mut reader, mode)?;
    let (_, max_expanded, _) = mode.limits();
    let (start, end, count) = directory(&mut reader, size)?;
    mode.check_entries(count)?;
    if count > (end - start) / 46 {
        return Err(INVALID_ZIP);
    }
    // Bound the crate's allocation before it loads the central directory.
    check_directory(&mut reader, start, end, count)?;
    reader.seek(SeekFrom::Start(0)).map_err(|_| INVALID_ZIP)?;
    let mut zip = ZipArchive::new(reader).map_err(|_| INVALID_ZIP)?;
    if start != zip.central_directory_start() || zip.len() as u64 != count {
        return Err(INVALID_ZIP);
    }
    let mut names = BTreeSet::new();
    let mut total = 0u64;
    for index in 0..zip.len() {
        let entry = zip.by_index_raw(index).map_err(|_| MALFORMED)?;
        total = total.checked_add(entry.size()).ok_or(MALFORMED)?;
        let name = entry.name();
        if name.is_empty()
            || name.starts_with('/')
            || name.contains(['\\', '\0'])
            || name.split('/').any(|part| part == "..")
            || entry.is_symlink()
        {
            return Err(Error::detailed(
                422,
                "unsafe_archive_path",
                "Archive contains an unsafe path",
                json!({"path":name}),
            ));
        }
        if !names.insert(name.to_owned()) {
            return Err(Error::detailed(
                422,
                "duplicate_archive_entry",
                "Archive contains duplicate paths",
                json!({"path":name}),
            ));
        }
    }
    if total > max_expanded {
        return Err(match mode {
            Intake::Upload => upload_expansion(),
            Intake::Stored => Error::detailed(
                422,
                "archive_too_large",
                "Archive uncompressed size exceeds the limit",
                json!({"size":total}),
            ),
        });
    }
    Ok(Input { zip, names })
}

pub(super) fn check_size(reader: &mut impl Seek, mode: Intake) -> Result<u64, Error> {
    let size = reader.seek(SeekFrom::End(0)).map_err(|_| INVALID_ZIP)?;
    let (max, _, _) = mode.limits();
    if size > 0 && size <= max {
        return Ok(size);
    }
    Err(match mode {
        Intake::Upload => Error::maa(
            422,
            "archive_upload_size",
            "Archive must be between 1 byte and 32 MiB",
        ),
        Intake::Stored => Error::detailed(
            422,
            "invalid_archive_blob_size",
            "Archive Blob size is outside the controlled import limit",
            json!({"size_bytes":size,"maximum_bytes":max}),
        ),
    })
}

// Read only the count and actual directory position. zip-rs owns file decoding.
fn directory(reader: &mut (impl Read + Seek), size: u64) -> Result<(u64, u64, u64), Error> {
    let tail_size = size.min(22 + 65535);
    let mut tail = vec![0; tail_size as usize];
    read_at(reader, size - tail_size, &mut tail)?;
    let footer_at = |offset: usize, entry: &[u8]| {
        entry.starts_with(b"PK\x05\x06")
            && offset + 22 + usize::from(u16_at(entry, 20)) <= tail.len()
    };
    let offset = tail
        .windows(22)
        .enumerate()
        .rev()
        .find_map(|(offset, entry)| {
            (footer_at(offset, entry) && offset + 22 + usize::from(u16_at(entry, 20)) == tail.len())
                .then_some(offset)
        })
        .or_else(|| {
            tail.windows(22)
                .enumerate()
                .rev()
                .find_map(|(offset, entry)| footer_at(offset, entry).then_some(offset))
        })
        .ok_or(INVALID_ZIP)?;
    let footer = &tail[offset..offset + 22];
    if offset + 22 + usize::from(u16_at(footer, 20)) > tail.len() {
        return Err(INVALID_ZIP);
    }
    let position = size - tail_size + offset as u64;
    let count = u16_at(footer, 10);
    let length = u32_at(footer, 12);
    if position >= 20 {
        let mut locator = [0; 20];
        read_at(reader, position - 20, &mut locator)?;
        if locator.starts_with(b"PK\x06\x07") {
            let offset = u64_at(&locator, 8);
            let located = zip64_directory(reader, offset, position - 20);
            return located.or_else(|_| {
                position
                    .checked_sub(76)
                    .ok_or(INVALID_ZIP)
                    .and_then(|adjacent| zip64_directory(reader, adjacent, position - 20))
            });
        }
    }
    if u16_at(footer, 4) != 0 || u16_at(footer, 6) != 0 || u16_at(footer, 8) != count {
        return Err(INVALID_ZIP);
    }
    Ok((
        position.checked_sub(u64::from(length)).ok_or(INVALID_ZIP)?,
        position,
        u64::from(count),
    ))
}

fn zip64_directory(
    reader: &mut (impl Read + Seek),
    offset: u64,
    locator: u64,
) -> Result<(u64, u64, u64), Error> {
    let mut footer = [0; 56];
    read_at(reader, offset, &mut footer)?;
    let length = u64_at(&footer, 4);
    if !footer.starts_with(b"PK\x06\x06")
        || length < 44
        || offset.checked_add(12).and_then(|n| n.checked_add(length)) != Some(locator)
        || u32_at(&footer, 16) != 0
        || u32_at(&footer, 20) != 0
        || u64_at(&footer, 24) != u64_at(&footer, 32)
    {
        return Err(INVALID_ZIP);
    }
    Ok((
        offset.checked_sub(u64_at(&footer, 40)).ok_or(INVALID_ZIP)?,
        offset,
        u64_at(&footer, 32),
    ))
}

fn check_directory(
    reader: &mut (impl Read + Seek),
    mut position: u64,
    end: u64,
    count: u64,
) -> Result<(), Error> {
    reader
        .seek(SeekFrom::Start(position))
        .map_err(|_| MALFORMED)?;
    let mut seen = HashSet::new();
    let mut header = [0; 46];
    for _ in 0..count {
        if end - position < 46 {
            return Err(INVALID_ZIP);
        }
        reader.read_exact(&mut header).map_err(|_| MALFORMED)?;
        if !header.starts_with(b"PK\x01\x02") {
            return Err(MALFORMED);
        }
        let name_size = usize::from(u16_at(&header, 28));
        let skip = i64::from(u16_at(&header, 30)) + i64::from(u16_at(&header, 32));
        position += 46 + name_size as u64 + skip as u64;
        if position > end {
            return Err(INVALID_ZIP);
        }
        let mut name = vec![0; name_size];
        reader.read_exact(&mut name).map_err(|_| MALFORMED)?;
        if !seen.insert(Sha256::digest(&name)) {
            return Err(Error::detailed(
                422,
                "duplicate_archive_entry",
                "Archive contains duplicate paths",
                json!({"path":String::from_utf8_lossy(&name)}),
            ));
        }
        reader
            .seek(SeekFrom::Current(skip))
            .map_err(|_| MALFORMED)?;
    }
    if position == end {
        Ok(())
    } else {
        Err(INVALID_ZIP)
    }
}

fn read_at(reader: &mut (impl Read + Seek), position: u64, buffer: &mut [u8]) -> Result<(), Error> {
    reader
        .seek(SeekFrom::Start(position))
        .and_then(|_| reader.read_exact(buffer))
        .map_err(|_| INVALID_ZIP)
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}
fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(
        bytes[offset..offset + 4]
            .try_into()
            .expect("32-bit ZIP field"),
    )
}
fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(
        bytes[offset..offset + 8]
            .try_into()
            .expect("64-bit ZIP field"),
    )
}
