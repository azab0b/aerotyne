//! Start at login, as a plain XDG autostart file.
use crate::APP_ID;
use anyhow::{Context, Result};
use model::Command;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Keeps file and setting in step.
pub async fn run(engine: engine::Handle) {
    let Some(files) = Files::locate() else {
        log::warn!("no config directory, so start at login is not available");
        return;
    };
    if let Err(e) = files.adopt() {
        log::warn!("start at login: {e:#}");
    }
    let mut state = engine.state.clone();
    // Desktop settings can remove or disable the file behind our back. What is there is the truth.
    let mut applied = {
        let there = files.enabled();
        let settings = state.borrow_and_update().settings.clone();
        if settings.start_at_login != there {
            let _ = engine.commands.send(Command::SetSettings(model::Settings { start_at_login: there, ..settings }));
        }
        there
    };
    // Until the correction above has come back, the old value is not a wish of the user.
    let mut settled = state.borrow().settings.start_at_login == applied;
    while state.changed().await.is_ok() {
        let wanted = state.borrow_and_update().settings.start_at_login;
        if !settled {
            settled = wanted == applied;
            continue;
        }
        if wanted != applied {
            match files.apply(wanted) {
                Ok(()) => applied = wanted,
                Err(e) => log::warn!("start at login: {e:#}"),
            }
        }
    }
}

struct Files {
    ours: PathBuf,
    /// Written by LibrePods, which this app replaces.
    old: PathBuf,
}

impl Files {
    fn locate() -> Option<Self> {
        let absolute = |k| std::env::var_os(k).map(PathBuf::from).filter(|p| p.is_absolute());
        let config = absolute("XDG_CONFIG_HOME").or_else(|| absolute("HOME").map(|h| h.join(".config")))?;
        Some(Self::within(&config.join("autostart")))
    }

    fn within(dir: &Path) -> Self {
        Self { ours: dir.join(format!("{APP_ID}.desktop")), old: dir.join("librepods.desktop") }
    }

    fn enabled(&self) -> bool {
        fs::read_to_string(&self.ours).is_ok_and(|text| is_enabled(&text))
    }

    /// LibrePods has been uninstalled but its autostart file is still there: take its place.
    fn adopt(&self) -> Result<()> {
        let Ok(text) = fs::read_to_string(&self.old) else { return Ok(()) };
        if starts_something(&text) {
            return Ok(());
        }
        if is_enabled(&text) && !self.ours.exists() {
            write(&self.ours)?;
        }
        remove(&self.old)
    }

    /// Starting both at login would have them fight over the AirPods.
    fn apply(&self, on: bool) -> Result<()> {
        if !on {
            return remove(&self.ours);
        }
        write(&self.ours)?;
        remove(&self.old)
    }
}

fn is_enabled(text: &str) -> bool {
    !text.lines().any(|l| {
        let l = l.replace(' ', "").to_ascii_lowercase();
        l == "hidden=true" || l == "x-gnome-autostart-enabled=false"
    })
}

/// Whether the program of a desktop entry is installed. When in doubt it is.
fn starts_something(text: &str) -> bool {
    let Some(exec) = text.lines().find_map(|l| l.strip_prefix("Exec=")) else { return true };
    let program = Path::new(exec.trim_start_matches('"').split(['"', ' ']).next().unwrap_or_default());
    if program.is_absolute() {
        return program.exists();
    }
    std::env::var_os("PATH").is_none_or(|path| std::env::split_paths(&path).any(|d| d.join(program).is_file()))
}

fn remove(file: &Path) -> Result<()> {
    match fs::remove_file(file) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e).context("cannot remove the autostart file"),
        _ => Ok(()),
    }
}

fn write(file: &Path) -> Result<()> {
    fs::create_dir_all(file.parent().context("bad path")?)?;
    let tmp = file.with_extension("tmp");
    fs::write(&tmp, entry(&program()))?;
    fs::rename(&tmp, file).context("cannot write the autostart file")
}

fn entry(program: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Aerotyne\nComment=AirPods on Linux\n\
         Exec={program} --hidden\nIcon={APP_ID}\nTerminal=false\nNoDisplay=true\n"
    )
}

/// Plain `aerotyne` when that is us, so the entry survives a move from ~/.local to a package.
fn program() -> String {
    let Ok(me) = std::env::current_exe().map(installed) else { return "aerotyne".into() };
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path).map(|d| d.join("aerotyne")).find(|p| p.is_file())
    });
    if on_path.and_then(|p| p.canonicalize().ok()) == me.canonicalize().ok() {
        return "aerotyne".into();
    }
    quote(&me.to_string_lossy())
}

/// Linux adds a note to the path of a running program whose file was replaced, as every update does.
fn installed(exe: PathBuf) -> PathBuf {
    let path = exe.as_os_str().as_bytes().strip_suffix(b" (deleted)").map(|p| PathBuf::from(OsStr::from_bytes(p)));
    path.filter(|p| p.is_file() && !exe.exists()).unwrap_or(exe)
}

/// Quoting of the desktop entry specification: once for Exec, once more for the string value.
fn quote(path: &str) -> String {
    let mut out = String::from("\"");
    for c in path.chars() {
        match c {
            '"' | '`' | '$' => out.extend(['\\', '\\', c]),
            '\\' => out.push_str("\\\\\\\\"),
            '%' => out.push_str("%%"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_removes() {
        let dir = std::env::temp_dir().join(format!("lp-auto-{}", std::process::id()));
        let files = Files::within(&dir.join("autostart"));
        assert!(!files.enabled());
        files.apply(true).unwrap();
        let text = fs::read_to_string(&files.ours).unwrap();
        assert!(text.contains(" --hidden\n") && files.enabled());
        assert!(!is_enabled(&format!("{text}Hidden=true\n")));
        files.apply(false).unwrap();
        files.apply(false).unwrap();
        assert!(!files.ours.exists());

        // LibrePods is still installed: its file is its own business until we start at login.
        let old = |exec: &str| fs::write(&files.old, format!("[Desktop Entry]\nExec={exec} --hide\n")).unwrap();
        old("/bin/sh");
        files.adopt().unwrap();
        files.apply(false).unwrap();
        assert!(files.old.exists() && !files.enabled());
        files.apply(true).unwrap();
        assert!(!files.old.exists() && files.enabled());
        files.apply(false).unwrap();

        // It is gone and left its file behind.
        old("/nonexistent/librepods");
        files.adopt().unwrap();
        assert!(!files.old.exists() && files.enabled());
        files.apply(false).unwrap();
        old("/nonexistent/librepods\nHidden=true\n#");
        files.adopt().unwrap();
        assert!(!files.old.exists() && !files.enabled());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replaced_binary_is_found_again() {
        let dir = std::env::temp_dir().join(format!("lp-exe-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (exe, gone) = (dir.join("aerotyne"), dir.join("aerotyne (deleted)"));
        assert_eq!(installed(gone.clone()), gone, "nothing took its place");
        fs::write(&exe, "").unwrap();
        assert_eq!(installed(gone.clone()), exe);
        assert_eq!(installed(exe.clone()), exe);
        fs::write(&gone, "").unwrap();
        assert_eq!(installed(gone.clone()), gone, "really called that");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn odd_paths_are_quoted() {
        assert_eq!(quote("/a b/100%/$x"), r#""/a b/100%%/\\$x""#);
    }
}
