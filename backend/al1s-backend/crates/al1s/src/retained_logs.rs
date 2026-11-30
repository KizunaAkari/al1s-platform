mod message;
mod writer;

pub use writer::{LocalLog, RetainedWriter, run_receiver};

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

pub const SCAN_BYTES: usize = 8 * 1024 * 1024;
pub const PAGE_ITEMS: usize = 100;
pub const RETENTION: chrono::Duration = chrono::Duration::days(7);
const SCAN_CHUNK: usize = 64 * 1024;
const APP_TAG: &str = "al1s/al1s-platform-app";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bot {
    Qq,
    Discord,
}

impl Bot {
    fn tag(self) -> &'static str {
        match self {
            Self::Qq => "al1s/al1s-bot-qq",
            Self::Discord => "al1s/al1s-bot-discord",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    All,
    Bot,
    Backend,
    Gateway,
    Ops,
    Postgres,
    Mqtt,
    Storage,
    Qq,
    Discord,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogScope {
    Bot(Bot),
    Platform,
}

impl LogScope {
    fn source(self, tag: &str) -> Option<Source> {
        match tag {
            APP_TAG => Some(Source::Backend),
            "al1s/al1s-platform-gateway" => Some(Source::Gateway),
            "al1s/al1s-platform-ops" => Some(Source::Ops),
            _ => match self {
                Self::Bot(bot) if tag == bot.tag() => Some(Source::Bot),
                Self::Platform => match tag {
                    "al1s/al1s-platform-db" => Some(Source::Postgres),
                    "al1s/al1s-platform-mqtt" => Some(Source::Mqtt),
                    "al1s/al1s-platform-storage" => Some(Source::Storage),
                    tag if tag == Bot::Qq.tag() => Some(Source::Qq),
                    tag if tag == Bot::Discord.tag() => Some(Source::Discord),
                    _ => None,
                },
                _ => None,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Filter {
    All,
    Important,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LogEntry {
    pub occurred_at: String,
    pub source: Source,
    pub level: Level,
    pub message: String,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LogPage {
    pub observed_at: String,
    pub items: Vec<LogEntry>,
    pub scan_limited: bool,
}

#[derive(Deserialize, Serialize)]
struct SegmentRecord {
    occurred_at: String,
    syslog_b64: String,
}

fn timestamp(s: &str) -> Option<DateTime<chrono::FixedOffset>> {
    DateTime::parse_from_rfc3339(s)
        .or_else(|_| DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f%z"))
        .ok()
}

fn iso_time<T: chrono::TimeZone>(time: DateTime<T>) -> String {
    let precision = if time.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    time.to_rfc3339_opts(precision, false)
}

fn segment_hour(filename: &str) -> Option<NaiveDateTime> {
    let hour = filename.strip_suffix(".jsonl")?;
    if hour.len() != 10 || !hour.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    NaiveDateTime::parse_from_str(&format!("{hour}00"), "%Y%m%d%H%M").ok()
}

fn split_syslog(line: &str) -> Option<(u16, &str, &str)> {
    let mut parts = line.splitn(8, ' ');
    let priority = parts.next()?.strip_prefix('<')?.strip_suffix(">1")?;
    if priority.is_empty() || priority.len() > 3 || !priority.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let tag = parts.nth(2)?;
    let message = parts.nth(3)?;
    Some((priority.parse().ok()?, tag, message))
}

struct Selection {
    scope: LogScope,
    source: Source,
    filter: Filter,
    now: DateTime<Utc>,
}

impl Selection {
    fn entry(&self, line: &[u8]) -> Option<LogEntry> {
        let record: SegmentRecord = serde_json::from_slice(line).ok()?;
        let occurred = timestamp(&record.occurred_at)?;
        if occurred < self.now - RETENTION || occurred > self.now {
            return None;
        }
        let raw = STANDARD.decode(record.syslog_b64).ok()?;
        let text = String::from_utf8_lossy(&raw);
        let (priority, tag, body) = split_syslog(&text)?;
        let source = self.scope.source(tag)?;
        if self.source != Source::All && self.source != source {
            return None;
        }
        let (level, message, important) = message::describe(body, priority);
        if message.is_empty() || (self.filter == Filter::Important && !important) {
            return None;
        }
        Some(LogEntry {
            occurred_at: iso_time(occurred),
            source,
            level,
            message,
        })
    }

    fn collect(&self, contents: &[u8], items: &mut Vec<LogEntry>) {
        for line in contents.rsplit(|&c| c == b'\n' || c == b'\r') {
            if let Some(entry) = self.entry(line) {
                items.push(entry);
                if items.len() == PAGE_ITEMS {
                    break;
                }
            }
        }
    }

    fn collect_segment(
        &self,
        file: &mut File,
        start: u64,
        mut end: u64,
        items: &mut Vec<LogEntry>,
    ) -> io::Result<()> {
        let mut chunk = Vec::with_capacity(SCAN_CHUNK);
        // Keep the partial oldest line reversed so that each earlier chunk can append to it.
        let mut partial = Vec::new();
        while end > start {
            let offset = start.max(end.saturating_sub(SCAN_CHUNK as u64));
            chunk.clear();
            file.seek(SeekFrom::Start(offset))?;
            file.take(end - offset).read_to_end(&mut chunk)?;
            end = offset;

            let Some(first) = chunk.iter().position(|&byte| byte == b'\n') else {
                partial.extend(chunk.iter().rev());
                continue;
            };
            let last = chunk
                .iter()
                .rposition(|&byte| byte == b'\n')
                .unwrap_or(first);
            partial.extend(chunk[last + 1..].iter().rev());
            partial.reverse();
            self.collect(&partial, items);
            if items.len() == PAGE_ITEMS {
                return Ok(());
            }
            self.collect(&chunk[first..last], items);
            if items.len() == PAGE_ITEMS {
                return Ok(());
            }
            partial.clear();
            partial.extend(chunk[..first].iter().rev());
        }
        // A clipped scan discards its first line, just as the legacy reader does.
        if start == 0 {
            partial.reverse();
            self.collect(&partial, items);
        }
        Ok(())
    }
}

fn segments(dir: &Path) -> io::Result<Vec<(NaiveDateTime, PathBuf)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(hour) = segment_hour(&entry.file_name().to_string_lossy()) {
            files.push((hour, entry.path()));
        }
    }
    files.sort_unstable_by_key(|(hour, _)| std::cmp::Reverse(*hour));
    Ok(files)
}

pub fn read_page(
    directory: &Path,
    scope: LogScope,
    source: Source,
    filter: Filter,
    now: DateTime<Utc>,
) -> io::Result<LogPage> {
    let allowed = match scope {
        LogScope::Bot(_) => matches!(
            source,
            Source::All | Source::Bot | Source::Backend | Source::Gateway | Source::Ops
        ),
        LogScope::Platform => source != Source::Bot,
    };
    if !allowed {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid log source",
        ));
    }

    let selection = Selection {
        scope,
        source,
        filter,
        now,
    };
    let files = segments(directory)?;
    let mut items = Vec::new();
    let mut remaining = SCAN_BYTES;
    let mut limited = false;
    for (index, (hour, path)) in files.iter().enumerate() {
        if hour.and_utc() + chrono::Duration::hours(1) <= now - RETENTION {
            break;
        }
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let end = file.metadata()?.len();
        let start = end.saturating_sub(remaining as u64);
        limited |= start > 0;
        selection.collect_segment(&mut file, start, end, &mut items)?;
        remaining -= (end - start) as usize;
        if items.len() == PAGE_ITEMS {
            limited = true;
            break;
        }
        if remaining == 0 {
            limited |= index + 1 < files.len();
            break;
        }
    }
    items.sort_by(|a, b| b.occurred_at.cmp(&a.occurred_at));
    Ok(LogPage {
        observed_at: iso_time(now),
        items,
        scan_limited: limited,
    })
}
