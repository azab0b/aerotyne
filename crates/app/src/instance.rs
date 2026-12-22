//! Exactly one resident per user session.
//!
//! The *lock file* decides who is resident: it is held for the life of the process and the kernel
//! drops it on any kind of death. The *socket* is only how to reach the resident. So a socket may
//! be replaced only by whoever holds the lock, which means it can never belong to someone alive.
use anyhow::{Context, Result, bail};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Longer than a shutdown may take (5 s), so a click during shutdown starts a fresh instance.
const TAKEOVER: Duration = Duration::from_secs(7);

#[derive(Debug, Clone)]
pub struct Endpoint {
    pub socket: PathBuf,
    lock: PathBuf,
}

impl Endpoint {
    pub fn new(demo: bool) -> Result<Self> {
        Ok(Self::within(&runtime_dir()?, if demo { "aerotyne-demo" } else { "aerotyne" }))
    }

    pub fn within(dir: &Path, name: &str) -> Self {
        Self { socket: dir.join(format!("{name}.sock")), lock: dir.join(format!("{name}.lock")) }
    }

    /// None when no instance is listening.
    pub fn connect(&self) -> Result<Option<UnixStream>> {
        match UnixStream::connect(&self.socket) {
            Ok(s) => Ok(Some(s)),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => Ok(None),
            Err(e) => Err(e).with_context(|| format!("cannot reach {}", self.socket.display())),
        }
    }
}

pub fn runtime_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|d| d.is_absolute()) {
        return Ok(dir);
    }
    let uid = fs::metadata("/proc/self").context("no XDG_RUNTIME_DIR and no /proc")?.uid();
    let dir = PathBuf::from(format!("/run/user/{uid}"));
    if !dir.is_dir() {
        bail!("XDG_RUNTIME_DIR is not set");
    }
    Ok(dir)
}

pub enum Role {
    /// Someone else is resident; this is the line to them.
    Client(UnixStream),
    Resident(Instance),
}

#[derive(Debug)]
pub struct Instance {
    pub listener: UnixListener,
    pub socket: PathBuf,
    /// Held until the process ends.
    pub lock: File,
}

pub fn claim(ep: &Endpoint) -> Result<Role> {
    claim_within(ep, TAKEOVER)
}

fn claim_within(ep: &Endpoint, patience: Duration) -> Result<Role> {
    if let Some(stream) = ep.connect()? {
        return Ok(Role::Client(stream));
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&ep.lock)
        .with_context(|| format!("cannot open {}", ep.lock.display()))?;
    let started = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e).context("cannot lock the instance file"),
        }
        // The holder is either about to listen or about to exit. Wait for whichever comes first.
        std::thread::sleep(Duration::from_millis(5));
        if let Some(stream) = ep.connect()? {
            return Ok(Role::Client(stream));
        }
        if started.elapsed() > patience {
            bail!("another Aerotyne is starting or stopping but does not answer");
        }
    }
    // Someone may have come up between our first look and the lock, or lost their lock file.
    if let Some(stream) = ep.connect()? {
        return Ok(Role::Client(stream));
    }
    let listener = listen(&ep.socket)?;
    Ok(Role::Resident(Instance { listener, socket: ep.socket.clone(), lock }))
}

/// Binds under a private name and renames into place: nobody ever sees a socket that is not yet
/// listening or has loose permissions, and a stale one is replaced atomically.
fn listen(path: &Path) -> Result<UnixListener> {
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let bind = || -> std::io::Result<UnixListener> {
        let listener = UnixListener::bind(&tmp)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        fs::rename(&tmp, path)?;
        Ok(listener)
    };
    bind().map_err(|e| {
        let _ = fs::remove_file(&tmp);
        anyhow::Error::new(e).context(format!("cannot listen on {}", path.display()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp() -> (PathBuf, Endpoint) {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir()
            .join(format!("lp-inst-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&dir).unwrap();
        let ep = Endpoint::within(&dir, "aerotyne");
        (dir, ep)
    }

    fn resident(ep: &Endpoint) -> Instance {
        match claim_within(ep, Duration::from_millis(200)).unwrap() {
            Role::Resident(i) => i,
            Role::Client(_) => panic!("expected to be resident"),
        }
    }

    #[test]
    fn second_is_client_and_leaves_the_socket_alone() {
        let (dir, ep) = temp();
        let first = resident(&ep);
        let ino = fs::metadata(&ep.socket).unwrap().ino();
        assert_eq!(fs::metadata(&ep.socket).unwrap().mode() & 0o777, 0o600);
        for _ in 0..3 {
            assert!(matches!(claim(&ep).unwrap(), Role::Client(_)));
        }
        assert_eq!(fs::metadata(&ep.socket).unwrap().ino(), ino);
        drop(first);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stale_socket_is_replaced() {
        let (dir, ep) = temp();
        drop(UnixListener::bind(&ep.socket).unwrap()); // as left by a crash
        assert!(ep.connect().unwrap().is_none());
        let _first = resident(&ep);
        assert!(ep.connect().unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn live_instance_survives_a_deleted_lock_file() {
        let (dir, ep) = temp();
        let _first = resident(&ep);
        fs::remove_file(&ep.lock).unwrap();
        assert!(matches!(claim(&ep).unwrap(), Role::Client(_)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn waits_for_one_that_is_stopping() {
        let (dir, ep) = temp();
        let old = resident(&ep);
        fs::remove_file(&ep.socket).unwrap();
        assert!(claim_within(&ep, Duration::from_millis(30)).is_err());
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(old);
        });
        assert!(matches!(claim(&ep).unwrap(), Role::Resident(_)));
        t.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_race_has_one_winner() {
        for _ in 0..20 {
            let (dir, ep) = temp();
            drop(UnixListener::bind(&ep.socket).unwrap());
            let gate = std::sync::Barrier::new(8);
            let roles: Vec<Role> = std::thread::scope(|s| {
                let all: Vec<_> = (0..8)
                    .map(|_| {
                        s.spawn(|| {
                            gate.wait();
                            claim(&ep).unwrap()
                        })
                    })
                    .collect();
                all.into_iter().map(|t| t.join().unwrap()).collect()
            });
            assert_eq!(roles.iter().filter(|r| matches!(r, Role::Resident(_))).count(), 1);
            fs::remove_dir_all(dir).unwrap();
        }
    }
}
