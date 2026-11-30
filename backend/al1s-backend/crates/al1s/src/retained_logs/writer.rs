use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::time::MissedTickBehavior;

use super::{
    APP_TAG, Level, RETENTION, SegmentRecord, iso_time, segment_hour, split_syslog, timestamp,
};

pub struct LocalLog {
    pub occurred_at: DateTime<Utc>,
    pub level: Level,
    pub message: String,
}

pub struct RetainedWriter {
    directory: PathBuf,
    open: Option<(PathBuf, BufWriter<File>)>,
}

impl RetainedWriter {
    pub fn open(directory: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&directory)?;
        Ok(Self {
            directory,
            open: None,
        })
    }

    pub fn receive(&mut self, raw: &[u8], received: DateTime<Utc>) -> io::Result<()> {
        let prefix = raw.split(|&byte| byte == b' ').next().unwrap_or_default();
        let priority = prefix
            .strip_prefix(b"<")
            .and_then(|rest| rest.strip_suffix(b">1"))
            .is_some_and(|p| (1..=3).contains(&p.len()) && p.iter().all(u8::is_ascii_digit));
        let occurred = if priority {
            raw.split(|&byte| byte == b' ')
                .nth(1)
                .and_then(|time| std::str::from_utf8(time).ok())
                .and_then(timestamp)
                .map_or(received, |time| time.with_timezone(&Utc).min(received))
        } else {
            received
        };
        self.append(raw, occurred, received)
    }

    pub fn log(&mut self, entry: LocalLog, received: DateTime<Utc>) -> io::Result<()> {
        let occurred = entry.occurred_at.min(received);
        let priority = match entry.level {
            Level::Info => 14,
            Level::Warning => 12,
            Level::Error => 11,
        };
        let line = format!(
            "<{priority}>1 {} - {APP_TAG} - - - {}",
            iso_time(occurred),
            entry.message
        );
        debug_assert!(split_syslog(&line).is_some());
        self.append(line.as_bytes(), occurred, received)
    }

    pub(crate) fn prepare_segment(&mut self, occurred: DateTime<Utc>) -> io::Result<()> {
        let path = self
            .directory
            .join(occurred.format("%Y%m%d%H.jsonl").to_string());
        if self
            .open
            .as_ref()
            .is_none_or(|(current, _)| *current != path)
        {
            self.flush_and_close()?;
            let file = OpenOptions::new().create(true).append(true).open(&path)?;
            self.open = Some((path, BufWriter::new(file)));
        }
        Ok(())
    }

    fn append(
        &mut self,
        raw: &[u8],
        occurred: DateTime<Utc>,
        received: DateTime<Utc>,
    ) -> io::Result<()> {
        if occurred < received - RETENTION {
            return Ok(());
        }
        self.prepare_segment(occurred)?;
        let (_, output) = self.open.as_mut().expect("active segment");
        serde_json::to_writer(
            &mut *output,
            &SegmentRecord {
                occurred_at: iso_time(occurred),
                syslog_b64: STANDARD.encode(raw),
            },
        )?;
        output.write_all(b"\n")?;
        output.flush()
    }

    pub fn flush_and_close(&mut self) -> io::Result<()> {
        if let Some((_, mut output)) = self.open.take() {
            output.flush()?;
            output.get_ref().sync_all()?;
        }
        Ok(())
    }

    pub fn prune(&mut self, now: DateTime<Utc>) -> io::Result<()> {
        let cutoff = now - RETENTION;
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if let Some(hour) = name.strip_suffix(".tmp") {
                if segment_hour(&format!("{hour}.jsonl")).is_some() {
                    fs::remove_file(&path)?;
                }
                continue;
            }
            let Some(hour) = segment_hour(&name).map(|h| h.and_utc()) else {
                continue;
            };
            if hour >= cutoff {
                continue;
            }
            if self
                .open
                .as_ref()
                .is_some_and(|(current, _)| *current == path)
            {
                self.flush_and_close()?;
            }
            if hour + chrono::Duration::hours(1) <= cutoff {
                fs::remove_file(&path)?;
            } else {
                rewrite_boundary(&path, cutoff)?;
            }
        }
        Ok(())
    }
}

fn rewrite_boundary(path: &Path, cutoff: DateTime<Utc>) -> io::Result<()> {
    let temporary = path.with_extension("tmp");
    {
        let input = BufReader::new(File::open(path)?);
        let mut output = BufWriter::new(File::create(&temporary)?);
        for bytes in input.split(b'\n') {
            let bytes = bytes?;
            let record = serde_json::from_slice::<SegmentRecord>(&bytes).ok();
            let recorded_at = record
                .as_ref()
                .and_then(|record| timestamp(&record.occurred_at));
            if recorded_at.is_some_and(|time| time >= cutoff) {
                output.write_all(&bytes)?;
                output.write_all(b"\n")?;
            }
        }
        output.flush()?;
        output.get_ref().sync_all()?;
    }
    fs::rename(temporary, path)
}

enum Command {
    Udp(Vec<u8>, DateTime<Utc>),
    Local(LocalLog),
    Prune,
}

/// Run the sole writer until shutdown, then flush already accepted events.
pub async fn run_receiver(
    socket: UdpSocket,
    mut writer: RetainedWriter,
    mut local: mpsc::Receiver<LocalLog>,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let (send, mut queue) = mpsc::channel(64);
    let mut disk = tokio::task::spawn_blocking(move || -> io::Result<()> {
        while let Some(command) = queue.blocking_recv() {
            match command {
                Command::Udp(raw, received) => writer.receive(&raw, received)?,
                Command::Local(entry) => writer.log(entry, Utc::now())?,
                Command::Prune => writer.prune(Utc::now())?,
            }
        }
        writer.flush_and_close()
    });
    let mut buffer = vec![0; 65_535];
    let mut prune = tokio::time::interval(Duration::from_secs(30));
    prune.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut local_open = true;
    let receive_result = loop {
        if *shutdown.borrow_and_update() {
            break Ok(());
        }
        let command = tokio::select! {
            // The request to stop intake takes precedence over queued datagrams.
            biased;
            _ = shutdown.changed() => break Ok(()),
            result = &mut disk => return result.map_err(io::Error::other)?,
            _ = prune.tick() => Command::Prune,
            event = local.recv(), if local_open => match event {
                Some(event) => Command::Local(event),
                None => {
                    local_open = false;
                    continue;
                }
            },
            result = socket.recv(&mut buffer) => match result {
                Ok(length) => Command::Udp(buffer[..length].to_vec(), Utc::now()),
                Err(error) => break Err(error),
            },
        };
        if send.send(command).await.is_err() {
            break Ok(());
        }
    };
    drop(socket);
    local.close();
    while let Some(entry) = local.recv().await {
        if send.send(Command::Local(entry)).await.is_err() {
            break;
        }
    }
    drop(send);
    disk.await.map_err(io::Error::other)??;
    receive_result
}
