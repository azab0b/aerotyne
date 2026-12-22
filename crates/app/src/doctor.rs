//! `aerotyne doctor`: looks, prints, changes nothing. Meant to be pasted into bug reports, so it
//! shows neither keys nor full addresses.
use crate::client;
use crate::instance::Endpoint;
use anyhow::{Context, Result};
use model::{AudioEvent, AudioState, Codec, Model};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
use zbus::OwnedVariant;

struct Report {
    problems: u32,
}

impl Report {
    fn section(&self, title: &str) {
        println!("\n{title}");
    }
    fn ok(&self, text: impl AsRef<str>) {
        println!("  ok    {}", text.as_ref());
    }
    fn info(&self, text: impl AsRef<str>) {
        println!("        {}", text.as_ref());
    }
    fn problem(&mut self, text: impl AsRef<str>) {
        self.problems += 1;
        println!("  !!    {}", text.as_ref());
    }
}

pub fn run(demo: bool) -> Result<u8> {
    let mut report = Report { problems: 0 };
    println!("Aerotyne {}", env!("CARGO_PKG_VERSION"));

    report.section("App");
    match client::ping(&Endpoint::new(demo)?) {
        Some(pid) => report.ok(format!("running (pid {pid})")),
        None => report.info("not running"),
    }
    match old_app_pid() {
        Some(pid) => report.problem(format!(
            "LibrePods is running (pid {pid}). Quit it, or the two will fight over your AirPods"
        )),
        None => report.ok("LibrePods is not running"),
    }

    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    runtime.block_on(async {
        report.section("Bluetooth");
        if let Err(e) = bluetooth(&mut report).await {
            report.problem(format!("cannot ask BlueZ: {e:#}"));
        }
        report.section("Audio");
        audio(&mut report).await;
    });
    runtime.shutdown_timeout(Duration::from_millis(200));
    wireplumber(&mut report);

    report.section("Desktop");
    match wayland_globals() {
        Ok(globals) if globals.iter().any(|g| g == "zwlr_layer_shell_v1") => {
            report.ok("layer-shell is available, so popups can sit in the corner");
        }
        Ok(_) => report.info("no layer-shell here, popups are shown as notifications instead"),
        Err(e) => report.info(format!("no Wayland session ({e:#}), popups are shown as notifications instead")),
    }

    match report.problems {
        0 => println!("\nNo problems found."),
        1 => println!("\n1 problem found."),
        n => println!("\n{n} problems found."),
    }
    Ok(0)
}

// ───────────────────────────── bluetooth ─────────────────────────────

type Properties = HashMap<String, OwnedVariant>;

async fn bluetooth(report: &mut Report) -> Result<()> {
    let version = tokio::process::Command::new("bluetoothctl").arg("--version").kill_on_drop(true).output();
    if let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(2), version).await {
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(version) = text.split_whitespace().last() {
            report.ok(format!("BlueZ {version}"));
        }
    }
    let bus = zbus::Connection::system().await.context("no system bus")?;
    let dbus = zbus::fdo::DBusProxy::new(&bus).await?;
    // Asking a stopped bluetoothd anything would start it.
    if !dbus.name_has_owner("org.bluez".try_into()?).await? {
        report.problem("the Bluetooth service is not running (systemctl status bluetooth)");
        return Ok(());
    }
    let manager = zbus::fdo::ObjectManagerProxy::builder(&bus).destination("org.bluez").path("/").build().await?;
    let objects = tokio::time::timeout(Duration::from_secs(5), manager.get_managed_objects()).await??;

    let (mut adapters, mut airpods) = (0, 0);
    for interfaces in objects.values() {
        let get = |name: &str| interfaces.iter().find(|(k, _)| k.as_str() == name).map(|(_, v)| v);
        if let Some(adapter) = get("org.bluez.Adapter1") {
            adapters += 1;
            if flag(adapter, "Powered") {
                report.ok("the adapter is on");
            } else {
                report.problem("the adapter is off");
            }
        }
        let Some(device) = get("org.bluez.Device1") else { continue };
        let Some(model) = airpods_model(device).filter(|_| flag(device, "Paired")) else { continue };
        airpods += 1;
        report.ok(format!(
            "{} ({}, {}): {}",
            text(device, "Alias").unwrap_or_default(),
            model.label(),
            mask(&text(device, "Address").unwrap_or_default()),
            if flag(device, "Connected") { "connected" } else { "not connected" },
        ));
        if flag(device, "Blocked") {
            report.problem(
                "it is blocked, so it cannot connect. Aerotyne does this while charge guard holds a device \
                 or when automatic connection is off. Connect it from Aerotyne to unblock it",
            );
        }
    }
    if adapters == 0 {
        report.problem("no Bluetooth adapter found");
    } else if airpods == 0 {
        report.problem("no AirPods are paired. Pair them in your Bluetooth settings first");
    }
    Ok(())
}

fn flag(p: &Properties, key: &str) -> bool {
    p.get(key).and_then(|v| bool::try_from(v).ok()).unwrap_or(false)
}

fn text(p: &Properties, key: &str) -> Option<String> {
    p.get(key).and_then(|v| <&str>::try_from(v).ok()).map(String::from)
}

fn airpods_model(device: &Properties) -> Option<Model> {
    let product = text(device, "Modalias")?.strip_prefix("bluetooth:v004Cp")?.get(..4).map(String::from)?;
    let model = Model::from_product_id(u16::from_str_radix(&product, 16).ok()?);
    (model != Model::Unknown).then_some(model)
}

/// Enough to tell two devices apart, not enough to track one.
fn mask(addr: &str) -> String {
    match addr.get(addr.len().saturating_sub(5)..) {
        Some(tail) if addr.len() == 17 => format!("..:{tail}"),
        _ => "?".into(),
    }
}

// ─────────────────────────────── audio ───────────────────────────────

async fn audio(report: &mut Report) {
    // The same view the app has. No command is ever sent, so nothing changes.
    let listening = tokio::spawn(async {
        let (_commands, mut events) = audio::spawn();
        let mut cards: HashMap<String, AudioState> = HashMap::new();
        let _ = tokio::time::timeout(Duration::from_millis(1500), async {
            while let Some(event) = events.recv().await {
                if let AudioEvent::Card(addr, state) = event {
                    cards.insert(addr, state);
                }
            }
        })
        .await;
        cards
    });
    match listening.await {
        Ok(cards) if cards.is_empty() => report.info("no Bluetooth headphones on the sound server right now"),
        Ok(cards) => {
            for (addr, card) in cards {
                let codec = |p: &model::AudioProfile| p.codec.label();
                let active = card.profiles.iter().find(|p| p.id == card.active_profile).map(codec);
                let name = mask(&addr);
                if card.profiles.iter().any(|p| p.codec == Codec::Aac) {
                    report.ok(format!("{name} offers AAC, now using {}", active.as_deref().unwrap_or("nothing")));
                } else {
                    report.problem(format!("{name} is connected without AAC on offer"));
                }
            }
        }
        Err(_) => report.problem("cannot read the sound server"),
    }

    let plugins: Vec<PathBuf> = ["/usr/lib", "/usr/lib64", "/usr/lib/x86_64-linux-gnu", "/usr/lib/aarch64-linux-gnu"]
        .iter()
        .map(|lib| Path::new(lib).join("spa-0.2/bluez5"))
        .filter(|dir| dir.is_dir())
        .collect();
    if plugins.iter().any(|dir| dir.join("libspa-codec-bluez5-aac.so").exists()) {
        report.ok("PipeWire has its AAC plugin");
    } else if plugins.is_empty() {
        report.info("PipeWire's Bluetooth plugins were not found in the usual places");
    } else {
        report.problem("PipeWire's AAC plugin is missing (libspa-codec-bluez5-aac.so)");
    }
}

fn wireplumber(report: &mut Report) {
    let mut findings = 0;
    for dir in wireplumber_dirs() {
        for file in config_files(&dir) {
            let Ok(content) = fs::read_to_string(&file) else { continue };
            for finding in check_config(&content, file.extension().is_some_and(|e| e == "lua")) {
                findings += 1;
                let text = format!("{}: {}", file.display(), finding.text());
                if finding.matters() { report.problem(text) } else { report.info(text) }
            }
        }
    }
    if findings == 0 {
        report.ok("no WirePlumber setting gets in the way");
    }
}

fn wireplumber_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or(home.map(|h| h.join(".config")));
    config
        .into_iter()
        .chain(["/etc", "/usr/share"].map(PathBuf::from))
        .map(|d| d.join("wireplumber"))
        .collect()
}

/// `wireplumber.conf` and everything in the `*.conf.d` and `*.lua.d` directories next to it.
fn config_files(dir: &Path) -> Vec<PathBuf> {
    let list = |d: &Path| -> Vec<PathBuf> {
        let mut all: Vec<_> = fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()).collect();
        all.sort();
        all
    };
    let is_config = |p: &PathBuf| p.extension().is_some_and(|e| e == "conf" || e == "lua") && p.is_file();
    list(dir)
        .into_iter()
        .flat_map(|p| if p.extension().is_some_and(|e| e == "d") { list(&p) } else { vec![p] })
        .filter(is_config)
        .collect()
}

#[derive(Debug, PartialEq)]
enum Finding {
    NoAac,
    NoHeadsetRole,
    NoA2dpRole,
    NoAutoSwitch,
}

impl Finding {
    fn text(&self) -> &'static str {
        match self {
            Self::NoAac => "bluez5.codecs leaves out aac, so AirPods fall back to SBC",
            Self::NoA2dpRole => "bluez5.roles leaves out a2dp_sink, so AirPods cannot play music",
            Self::NoHeadsetRole => "the headset roles are turned off, so the AirPods microphone cannot be used",
            Self::NoAutoSwitch => "switching to the microphone profile for calls is turned off",
        }
    }
    /// Going without a microphone is often a choice; bad sound is not.
    fn matters(&self) -> bool {
        matches!(self, Self::NoAac | Self::NoA2dpRole)
    }
}

/// Reads just enough of SPA-JSON and the old Lua configs to find the few keys that matter.
fn check_config(content: &str, lua: bool) -> Vec<Finding> {
    let comment = if lua { "--" } else { "#" };
    let text: String = content
        .lines()
        .map(|l| l.split(comment).next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join(" ");
    let mut found = Vec::new();
    if let Some(codecs) = list_value(&text, "bluez5.codecs")
        && !codecs.iter().any(|c| c == "aac")
    {
        found.push(Finding::NoAac);
    }
    if let Some(roles) = list_value(&text, "bluez5.roles") {
        if !roles.iter().any(|r| r == "a2dp_sink") {
            found.push(Finding::NoA2dpRole);
        }
        // The headset end is in the AirPods, so this side needs a gateway role.
        if !roles.iter().any(|r| r == "hfp_ag" || r == "hsp_ag") {
            found.push(Finding::NoHeadsetRole);
        }
    }
    if let Some(rest) = after_key(&text, "bluetooth.autoswitch-to-headset-profile")
        && rest.starts_with("false")
    {
        found.push(Finding::NoAutoSwitch);
    }
    found
}

/// What follows `key =`, `key:` or `["key"] =`.
fn after_key<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let rest = &text[text.find(key)? + key.len()..];
    let value = rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ']'));
    Some(value.strip_prefix(['=', ':'])?.trim_start())
}

fn list_value(text: &str, key: &str) -> Option<Vec<String>> {
    let value = after_key(text, key)?;
    // Lua configs hold the list in a string: "[ sbc aac ]".
    let value = value.trim_start_matches(['"', '\'']).trim_start().strip_prefix(['[', '{'])?;
    let list = &value[..value.find([']', '}'])?];
    let separator = |c: char| c.is_whitespace() || matches!(c, ',' | '"' | '\'');
    Some(list.split(separator).filter(|s| !s.is_empty()).map(str::to_lowercase).collect())
}

// ────────────────────────────── old app ──────────────────────────────

/// LibrePods, which steers the same AirPods.
pub fn old_app_pid() -> Option<u32> {
    let me = std::process::id();
    fs::read_dir("/proc")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| *pid != me)
        .find(|pid| {
            fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() == "librepods")
        })
}

// ────────────────────────────── wayland ──────────────────────────────

/// Lists the compositor's globals. Two requests and one event do not justify a client library.
fn wayland_globals() -> Result<Vec<String>> {
    let display = std::env::var_os("WAYLAND_DISPLAY").context("WAYLAND_DISPLAY is not set")?;
    let path = crate::instance::runtime_dir()?.join(display); // an absolute display replaces the directory
    let mut socket = UnixStream::connect(&path).context("cannot reach the compositor")?;
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;

    let mut request = Vec::new();
    // wl_display.get_registry(id 2), then wl_display.sync(id 3).
    for word in [1u32, 12 << 16 | 1, 2, 1, 12 << 16, 3] {
        request.extend(word.to_ne_bytes());
    }
    socket.write_all(&request)?;

    let mut globals = Vec::new();
    loop {
        let mut head = [0; 8];
        socket.read_exact(&mut head)?;
        let word = |b: &[u8]| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]);
        let (object, size_and_opcode) = (word(&head), word(&head[4..]));
        let size = (size_and_opcode >> 16) as usize;
        let mut body = vec![0; size.checked_sub(8).context("bad message")?];
        socket.read_exact(&mut body)?;
        match (object, size_and_opcode & 0xffff) {
            // wl_registry.global(name, interface, version)
            (2, 0) if body.len() >= 8 => {
                let length = word(&body[4..]) as usize;
                let name = body.get(8..8 + length.saturating_sub(1)).context("bad message")?;
                globals.push(String::from_utf8_lossy(name).into_owned());
            }
            (3, 0) => return Ok(globals),
            (1, 0) => anyhow::bail!("the compositor refused"),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wireplumber_configs() {
        let conf = |s: &str| check_config(s, false);
        assert_eq!(conf("monitor.bluez.properties = {\n bluez5.codecs = [ sbc sbc_xq ]\n}"), [Finding::NoAac]);
        assert_eq!(conf("bluez5.codecs = [ sbc\n  aac ] # comment"), []);
        assert_eq!(conf("# bluez5.codecs = [ sbc ]"), []);
        assert_eq!(conf(r#""bluez5.roles": [ "a2dp_sink", "a2dp_source" ]"#), [Finding::NoHeadsetRole]);
        assert_eq!(conf("bluez5.roles = [ a2dp_sink hfp_ag ]"), []);
        assert_eq!(conf("bluez5.roles = [ hsp_hs hfp_hf ]"), [Finding::NoA2dpRole, Finding::NoHeadsetRole]);
        assert_eq!(
            conf("wireplumber.settings = { bluetooth.autoswitch-to-headset-profile = false }"),
            [Finding::NoAutoSwitch]
        );
        assert_eq!(conf("bluetooth.autoswitch-to-headset-profile = { type = \"bool\" }"), []);
        let lua = r#"bluez_monitor.properties = { ["bluez5.codecs"] = "[ sbc ]", -- ["bluez5.roles"] = "[ ]"
        }"#;
        assert_eq!(check_config(lua, true), [Finding::NoAac]);
        assert_eq!(conf("bluez5.codecs = [ sbc"), []);
    }

    #[test]
    fn addresses_are_masked() {
        assert_eq!(mask("AA:BB:CC:DD:EE:FF"), "..:EE:FF");
        assert_eq!(mask("x"), "?");
    }
}
