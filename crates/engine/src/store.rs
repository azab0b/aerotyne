//! config.toml and state.json: lenient loading, atomic writing.
use model::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigFile {
    pub settings: Settings,
    pub devices: BTreeMap<Addr, DeviceConfig>,
}

/// Holds secrets, so no `Debug`. Heart rate must never be added here.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StateFile {
    /// Devices whose BlueZ `Blocked` flag was set by us and must be cleared by us.
    pub blocked: BTreeSet<Addr>,
    pub devices: BTreeMap<Addr, KnownDevice>,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KnownDevice {
    pub name: String,
    /// Name BlueZ reported last; tells a real rename there from a stale one after we renamed.
    pub bt_name: String,
    pub model: Model,
    pub info: DeviceInfo,
    pub batteries: Batteries,
    pub battery_updated: Option<u64>,
    pub last_seen: Option<u64>,
    pub keys: Option<ProximityKeys>,
    /// Profile to go back to: we switched the card off and it has not been back since.
    pub left_off: Option<String>,
}

pub fn load_config(path: &Path) -> ConfigFile {
    let Some(text) = read(path) else { return ConfigFile::default() };
    toml::from_str(&text).unwrap_or_else(|e| {
        // `message` leaves out the offending line, which is all we want in a log.
        log::warn!("config is not valid ({}), using defaults", e.message());
        set_aside(path);
        ConfigFile::default()
    })
}

pub fn load_state(path: &Path) -> StateFile {
    let Some(text) = read(path) else { return StateFile::default() };
    if let Ok(s) = serde_json::from_str(&text) {
        return s;
    }
    log::warn!("saved state is not valid, starting afresh");
    set_aside(path);
    // Losing the block list would leave devices blocked for good, so save it if at all possible.
    let blocked = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| serde_json::from_value(v.get("blocked")?.clone()).ok())
        .unwrap_or_default();
    StateFile { blocked, ..Default::default() }
}

fn read(path: &Path) -> Option<String> {
    match fs::read(path) {
        // Invalid UTF-8 turns into a parse error, which sets the file aside.
        Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            log::warn!("cannot read {}: {e}", path.display());
            None
        }
    }
}

fn set_aside(path: &Path) {
    let mut to = path.as_os_str().to_owned();
    to.push(".corrupt");
    if let Err(e) = fs::rename(path, &to) {
        log::warn!("cannot keep a copy of {}: {e}", path.display());
    }
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    // Follow a symlinked config (dotfile managers) instead of replacing the link.
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let mut tmp = path.clone().into_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    // A leftover would keep its old mode.
    let _ = fs::remove_file(&tmp);
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    fs::rename(&tmp, &path)?;
    // Until the directory is written too, a power cut can bring the old file back.
    match fs::File::open(dir)?.sync_all() {
        // Not every filesystem can do this.
        Err(e) if matches!(e.kind(), io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported) => Ok(()),
        r => r,
    }
}

struct Job {
    path: PathBuf,
    bytes: Vec<u8>,
    mode: u32,
    ack: Option<oneshot::Sender<bool>>,
}

/// Writes in order on the blocking pool, so the engine never waits for the disk unless it asks to.
pub struct Writer {
    paths: crate::Paths,
    jobs: mpsc::UnboundedSender<Job>,
}

impl Writer {
    pub fn spawn(paths: crate::Paths) -> (Self, tokio::task::JoinHandle<()>) {
        let (jobs, mut rx) = mpsc::unbounded_channel::<Job>();
        let task = tokio::spawn(async move {
            while let Some(job) = rx.recv().await {
                let done = tokio::task::spawn_blocking(move || {
                    let r = write_atomic(&job.path, &job.bytes, job.mode);
                    if let Err(e) = &r {
                        log::error!("cannot write {}: {e}", job.path.display());
                    }
                    (r.is_ok(), job.ack)
                });
                if let Ok((ok, Some(ack))) = done.await {
                    let _ = ack.send(ok);
                }
            }
        });
        (Self { paths, jobs }, task)
    }

    pub fn config(&self, c: ConfigFile) {
        match toml::to_string_pretty(&c) {
            Ok(s) => self.push(self.paths.config.clone(), s.into_bytes(), 0o644, None),
            Err(e) => log::error!("cannot encode config: {e}"),
        }
    }

    pub fn state(&self, s: StateFile) {
        self.push_state(s, None);
    }

    /// True once the file is on disk.
    pub async fn state_durable(&self, s: StateFile) -> bool {
        let (tx, rx) = oneshot::channel();
        self.push_state(s, Some(tx));
        rx.await.unwrap_or(false)
    }

    fn push_state(&self, s: StateFile, ack: Option<oneshot::Sender<bool>>) {
        match serde_json::to_vec_pretty(&s) {
            Ok(b) => self.push(self.paths.state.clone(), b, 0o600, ack),
            Err(_) => log::error!("cannot encode state"),
        }
    }

    fn push(&self, path: PathBuf, bytes: Vec<u8>, mode: u32, ack: Option<oneshot::Sender<bool>>) {
        let _ = self.jobs.send(Job { path, bytes, mode, ack });
    }
}
