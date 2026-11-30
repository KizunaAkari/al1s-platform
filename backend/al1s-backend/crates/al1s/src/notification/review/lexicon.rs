use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use aho_corasick::AhoCorasick;
use chrono::{DateTime, Utc};
use reqwest::{Client, redirect::Policy};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Mutex;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

pub(super) const REVISION: &str = "nfkc-opencc1.4.2-t2s-casefold-nfkc-v1";
const MAX_LEXICON: usize = 2 * 1024 * 1024;
const COMMIT_URL: &str = "https://api.github.com/repos/konsheng/Sensitive-lexicon/commits/main";
const RAW_ROOT: &str = "https://raw.githubusercontent.com/konsheng/Sensitive-lexicon";
const SOURCE_PATH: &str = "ThirdPartyCompatibleFormats/TrChat/SensitiveLexicon.json";
const SOURCE_URL: &str = "https://github.com/konsheng/Sensitive-lexicon/blob/main/ThirdPartyCompatibleFormats/TrChat/SensitiveLexicon.json";

#[cfg(test)]
#[path = "../../../../../../../automation-tests/rust/review_lexicon.rs"]
mod review_lexicon_contract;

#[derive(Default)]
pub(crate) struct Service(Mutex<Engine>);

pub(super) struct Classification {
    pub commit: String,
    pub matches: Vec<String>,
}

impl Service {
    pub(super) async fn classify(&self, pool: &PgPool, body: &str) -> Option<Classification> {
        let mut engine = self.0.lock().await;
        engine.prepare(pool).await.ok()?;
        let lexicon = engine.cache.as_ref()?;
        let normalized = engine.normalize(&[body]).await.ok()?;
        Some(Classification {
            commit: lexicon.commit.clone(),
            matches: lexicon
                .matches(normalized.first()?)
                .into_iter()
                .map(str::to_owned)
                .collect(),
        })
    }

    pub(crate) async fn current(&self, pool: &PgPool) -> Result<Value, ()> {
        let mut engine = self.0.lock().await;
        engine.prepare(pool).await?;
        let active = engine.cache.as_ref();
        Ok(json!({"available":active.is_some(),"source":SOURCE_URL,
            "commit":active.map(|row|&row.commit),"sha256":active.map(|row|&row.hash),
            "normalization_version":active.map(|_|REVISION),"word_count":active.map_or(0,|row|row.words.len()),
            "updated_at":active.and_then(|row|row.created_at).map(|at|crate::package::time(at.fixed_offset()))}))
    }

    pub(crate) async fn update(&self, pool: &PgPool) -> Result<bool, ()> {
        let client = download_client()?;
        let candidate = fetch(&client, COMMIT_URL, RAW_ROOT).await?;
        self.validate_and_activate(pool, candidate).await
    }

    async fn validate_and_activate(&self, pool: &PgPool, candidate: Candidate) -> Result<bool, ()> {
        {
            let engine = self.0.lock().await;
            Lexicon::parse(
                &engine.normalizer,
                candidate.commit.clone(),
                candidate.hash.clone(),
                &candidate.raw,
                &candidate.license,
            )
            .await?;
        }
        activate(pool, &candidate).await
    }
}

struct Candidate {
    commit: String,
    hash: String,
    raw: String,
    license: String,
}

fn download_client() -> Result<Client, ()> {
    Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(20))
        .user_agent("AL1S-lexicon-updater")
        .build()
        .map_err(|_| ())
}

async fn download(client: &Client, url: &str, limit: usize) -> Result<Vec<u8>, ()> {
    let mut response = client.get(url).send().await.map_err(|_| ())?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|length| length > limit as u64)
    {
        return Err(());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if chunk.len() > limit - body.len() {
            return Err(());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn valid_commit(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

async fn fetch(client: &Client, commit_url: &str, raw_root: &str) -> Result<Candidate, ()> {
    let data = download(client, commit_url, 512 * 1024).await?;
    let metadata: Value = serde_json::from_slice(&data).map_err(|_| ())?;
    let commit = metadata["sha"]
        .as_str()
        .filter(|value| valid_commit(value))
        .ok_or(())?
        .to_owned();
    let base = format!("{raw_root}/{commit}");
    let license = String::from_utf8(download(client, &format!("{base}/LICENSE"), 16_384).await?)
        .map_err(|_| ())?;
    let raw =
        String::from_utf8(download(client, &format!("{base}/{SOURCE_PATH}"), MAX_LEXICON).await?)
            .map_err(|_| ())?;
    let hash = format!("{:x}", Sha256::digest(raw.as_bytes()));
    Ok(Candidate {
        commit,
        hash,
        raw,
        license,
    })
}

async fn activate(pool: &PgPool, candidate: &Candidate) -> Result<bool, ()> {
    let mut tx = pool.begin().await.map_err(|_| ())?;
    sqlx::query("SELECT pg_advisory_xact_lock(7142028)")
        .execute(&mut *tx)
        .await
        .map_err(|_| ())?;
    let existing = sqlx::query_as::<_, (Uuid, String, bool)>(
        r#"SELECT id,sha256,active FROM information_lexicon_versions
        WHERE "commit"=$1 AND normalization_version=$2"#,
    )
    .bind(&candidate.commit)
    .bind(REVISION)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| ())?;
    if let Some((_, hash, active)) = &existing {
        if hash != &candidate.hash {
            return Err(());
        }
        if *active {
            tx.commit().await.map_err(|_| ())?;
            return Ok(false);
        }
    }
    sqlx::query("UPDATE information_lexicon_versions SET active=false WHERE active")
        .execute(&mut *tx)
        .await
        .map_err(|_| ())?;
    if let Some((id, _, _)) = existing {
        sqlx::query("UPDATE information_lexicon_versions SET active=true WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(|_| ())?;
    } else {
        sqlx::query(r#"INSERT INTO information_lexicon_versions(id,"commit",sha256,normalization_version,license_text,raw,active,created_at)
            VALUES(gen_random_uuid(),$1,$2,$3,$4,$5,true,$6)"#)
            .bind(&candidate.commit).bind(&candidate.hash).bind(REVISION).bind(&candidate.license).bind(&candidate.raw)
            .bind(Utc::now()).execute(&mut *tx).await.map_err(|_|())?;
    }
    tx.commit().await.map_err(|_| ())?;
    Ok(true)
}

pub(super) struct Engine {
    normalizer: Normalizer,
    pub cache: Option<Lexicon>,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            normalizer: Normalizer {
                program: "/opt/al1s-opencc/bin/opencc".into(),
                config: "/opt/al1s-opencc/share/opencc/t2s.json".into(),
            },
            cache: None,
        }
    }
}

impl Engine {
    pub async fn prepare(&mut self, pool: &PgPool) -> Result<(), ()> {
        let metadata=sqlx::query_as::<_,(Uuid,String,String,String,DateTime<Utc>)>(
            r#"SELECT id,"commit",sha256,normalization_version,created_at FROM information_lexicon_versions WHERE active"#,
        ).fetch_optional(pool).await.map_err(|_| ())?;
        let Some((id, commit, hash, version, created_at)) = metadata else {
            self.cache = None;
            return Ok(());
        };
        if version != REVISION {
            self.cache = None;
            return Err(());
        }
        if self
            .cache
            .as_ref()
            .is_some_and(|item| item.hash == hash && item.commit == commit)
        {
            return Ok(());
        }
        self.cache = None;
        let (raw, license) = sqlx::query_as::<_, (String, String)>(
            "SELECT raw,license_text FROM information_lexicon_versions WHERE id=$1 AND active",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .map_err(|_| ())?;
        let mut lexicon = Lexicon::parse(&self.normalizer, commit, hash, &raw, &license).await?;
        lexicon.created_at = Some(created_at);
        self.cache = Some(lexicon);
        Ok(())
    }

    pub async fn normalize(&self, texts: &[&str]) -> Result<Vec<String>, ()> {
        self.normalizer.normalize(texts).await
    }
}

struct Normalizer {
    program: PathBuf,
    config: PathBuf,
}

impl Normalizer {
    async fn normalize(&self, texts: &[&str]) -> Result<Vec<String>, ()> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        // The bundled CLI cannot represent embedded NUL. Keep such a record
        // held instead of matching a truncated message.
        if texts.iter().any(|text| text.contains('\0')) {
            return Err(());
        }
        let marker = format!("\u{e000}{}\u{e001}", Uuid::new_v4().simple());
        let input = texts
            .iter()
            .map(|text| text.nfkc().collect::<String>())
            .collect::<Vec<_>>()
            .join(&marker);
        let budget = input.len().saturating_mul(8).saturating_add(1024);
        let mut child = Command::new(&self.program)
            .arg("-c")
            .arg(&self.config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| ())?;
        let mut stdin = child.stdin.take().ok_or(())?;
        let stdout = child.stdout.take().ok_or(())?;
        let mut out = Vec::new();
        let write = async {
            stdin.write_all(input.as_bytes()).await?;
            stdin.shutdown().await?;
            drop(stdin);
            Ok::<(), std::io::Error>(())
        };
        let read = async { stdout.take(budget as u64 + 1).read_to_end(&mut out).await };
        tokio::time::timeout(Duration::from_secs(5), async {
            let (_, _, result) = tokio::try_join!(write, read, child.wait())?;
            Ok::<_, std::io::Error>(result)
        })
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?
        .success()
        .then_some(())
        .ok_or(())?;
        if out.len() > budget {
            return Err(());
        }
        let out = String::from_utf8(out).map_err(|_| ())?;
        let values = out.split(&marker).map(casefold).collect::<Vec<_>>();
        if values.len() != texts.len() {
            return Err(());
        }
        Ok(values)
    }
}

fn casefold(text: &str) -> String {
    crate::unicode::casefold(text).nfkc().collect()
}

pub(super) struct Lexicon {
    pub commit: String,
    hash: String,
    words: Vec<String>,
    matcher: AhoCorasick,
    created_at: Option<DateTime<Utc>>,
}

impl Lexicon {
    async fn parse(
        normalizer: &Normalizer,
        commit: String,
        hash: String,
        raw: &str,
        license: &str,
    ) -> Result<Self, ()> {
        if !valid_commit(&commit)
            || raw.is_empty()
            || raw.len() > MAX_LEXICON
            || !license.starts_with("MIT License")
            || format!("{:x}", Sha256::digest(raw.as_bytes())) != hash
        {
            return Err(());
        }
        let data =
            serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')).map_err(|_| ())?;
        let items = data["words"]
            .as_array()
            .filter(|items| (1..=100_000).contains(&items.len()))
            .ok_or(())?;
        let words = items
            .iter()
            .map(|item| {
                let raw = item.as_str().ok_or(())?;
                let trimmed = raw.trim_matches(|c: char| {
                    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
                });
                if trimmed.is_empty() || raw.chars().count() > 128 {
                    return Err(());
                }
                Ok(trimmed)
            })
            .collect::<Result<Vec<_>, ()>>()?;
        let words = normalizer
            .normalize(&words)
            .await?
            .into_iter()
            .collect::<BTreeSet<_>>();
        if words.first().is_some_and(String::is_empty) {
            return Err(());
        }
        let words = words.into_iter().collect::<Vec<_>>();
        let matcher = AhoCorasick::new(&words).map_err(|_| ())?;
        Ok(Self {
            commit,
            hash,
            words,
            matcher,
            created_at: None,
        })
    }

    pub fn matches(&self, normalized: &str) -> Vec<&str> {
        self.matcher
            .find_overlapping_iter(normalized)
            .map(|item| item.pattern().as_usize())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|index| self.words[index].as_str())
            .collect()
    }
}
