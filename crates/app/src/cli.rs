//! Command line parsing. Pure, so all of it can be tested.
use model::ListeningMode;

pub const HELP: &str = "\
Aerotyne: AirPods on Linux

Usage: aerotyne [options] [command]

Without a command, opens the window (starting Aerotyne if needed).

Commands:
  toggle                      Show or hide the window
  status [--json]             Devices, battery and listening mode
  connect [device]            Connect AirPods
      --anyway                Even if they are held off while charging
  disconnect [device]         Disconnect AirPods
  mode <mode> [device]        off, anc, transparency, adaptive or cycle
  volume <0-100> [device]     Set the volume
  heart-rate <on|off|watch> [device]
                              AirPods Pro 3 only. watch prints readings until Ctrl+C
  popup                       Show the battery popup
  doctor                      Check this system for common problems (changes nothing)
  quit                        Stop Aerotyne

Device is a name, part of a name, or a Bluetooth address. It can be left out
when it is clear which one is meant.

Options:
  --hidden                    Start in the background, for autostart
  --headless                  Start without any window, only tray and commands
  --demo                      Use simulated AirPods, separate from the real app
  -h, --help                  Show this help
  -V, --version               Show the version

For a log to send with a bug report, quit Aerotyne and start it with
AEROTYNE_LOG=debug aerotyne

Exit codes: 0 done, 1 failed, 2 wrong usage, 3 Aerotyne is not running.
";

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub action: Action,
    pub demo: bool,
    pub headless: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Open,
    Hidden,
    Toggle,
    Status { json: bool },
    Connect { device: Option<String>, anyway: bool },
    Disconnect { device: Option<String> },
    Mode { mode: Mode, device: Option<String> },
    Volume { percent: u8, device: Option<String> },
    HeartRate { what: HeartRateAction, device: Option<String> },
    Popup,
    /// Internal: be the popup process, fed over stdin.
    PopupChild,
    Doctor,
    Quit,
    Help,
    Version,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    Set(ListeningMode),
    Cycle,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HeartRateAction {
    On,
    Off,
    Watch,
}

pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let (mut demo, mut headless, mut hidden) = (false, false, false);
    let (mut json, mut anyway, mut stdin) = (false, false, false);
    let mut words = Vec::new();
    let mut only_words = false;
    for arg in args {
        if only_words || !arg.starts_with('-') {
            words.push(arg);
            continue;
        }
        match arg.as_str() {
            "--" => only_words = true,
            "-h" | "--help" => return Ok(Args { action: Action::Help, demo, headless }),
            "-V" | "--version" => return Ok(Args { action: Action::Version, demo, headless }),
            "--demo" => demo = true,
            "--headless" => headless = true,
            // The C++ version wrote `--hide` into autostart files.
            "--hidden" | "--hide" => hidden = true,
            "--json" => json = true,
            "--anyway" => anyway = true,
            "--stdin" => stdin = true,
            _ => return Err(format!("unknown option '{arg}'")),
        }
    }

    let mut words = words.into_iter();
    let command = words.next();
    let name = command.clone().unwrap_or_default();
    let mut rest: Vec<String> = words.collect();
    // Unquoted names with spaces ("connect AirPods Max") just work.
    let device = |rest: Vec<String>| (!rest.is_empty()).then(|| rest.join(" "));

    let action = match name.as_str() {
        "" if hidden || headless => Action::Hidden,
        "" => Action::Open,
        "status" => no_more(&rest, Action::Status { json })?,
        "toggle" => no_more(&rest, Action::Toggle)?,
        "popup" if stdin => Action::PopupChild,
        "popup" => no_more(&rest, Action::Popup)?,
        "doctor" => no_more(&rest, Action::Doctor)?,
        "quit" => no_more(&rest, Action::Quit)?,
        "help" => Action::Help,
        "connect" => Action::Connect { device: device(rest), anyway },
        "disconnect" => Action::Disconnect { device: device(rest) },
        "mode" => {
            let mode = parse_mode(&take(&mut rest, "mode needs one of: off, anc, transparency, adaptive, cycle")?)?;
            Action::Mode { mode, device: device(rest) }
        }
        "volume" => {
            let v = take(&mut rest, "volume needs a number from 0 to 100")?;
            let percent = v
                .trim_end_matches('%')
                .parse()
                .ok()
                .filter(|p| *p <= 100)
                .ok_or_else(|| format!("'{v}' is not a volume from 0 to 100"))?;
            Action::Volume { percent, device: device(rest) }
        }
        "heart-rate" => {
            let what = match take(&mut rest, "heart-rate needs one of: on, off, watch")?.as_str() {
                "on" => HeartRateAction::On,
                "off" => HeartRateAction::Off,
                "watch" => HeartRateAction::Watch,
                other => return Err(format!("'{other}' is not one of: on, off, watch")),
            };
            Action::HeartRate { what, device: device(rest) }
        }
        // librepods-ctl compatibility.
        s if s.starts_with("noise:") => {
            no_more(&rest, Action::Mode { mode: parse_mode(&s["noise:".len()..])?, device: None })?
        }
        other => return Err(format!("unknown command '{other}'")),
    };

    // An option that would silently do nothing is a mistake worth telling.
    let misplaced = [
        (json && !matches!(action, Action::Status { .. }), "--json"),
        (anyway && !matches!(action, Action::Connect { .. }), "--anyway"),
        (stdin && action != Action::PopupChild, "--stdin"),
        (hidden && action != Action::Hidden, "--hidden"),
        (headless && action != Action::Hidden, "--headless"),
    ];
    if let Some((_, option)) = misplaced.iter().find(|(bad, _)| *bad) {
        return Err(format!("{option} does not go with '{name}'"));
    }
    Ok(Args { action, demo, headless })
}

fn no_more(rest: &[String], action: Action) -> Result<Action, String> {
    match rest.first() {
        Some(extra) => Err(format!("unexpected argument '{extra}'")),
        None => Ok(action),
    }
}

fn take(rest: &mut Vec<String>, missing: &str) -> Result<String, String> {
    if rest.is_empty() { Err(missing.into()) } else { Ok(rest.remove(0)) }
}

fn parse_mode(s: &str) -> Result<Mode, String> {
    Ok(match s {
        "off" => Mode::Set(ListeningMode::Off),
        "anc" => Mode::Set(ListeningMode::NoiseCancelling),
        "transparency" => Mode::Set(ListeningMode::Transparency),
        "adaptive" => Mode::Set(ListeningMode::Adaptive),
        "cycle" => Mode::Cycle,
        _ => return Err(format!("'{s}' is not one of: off, anc, transparency, adaptive, cycle")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Args, String> {
        parse(s.split_whitespace().map(String::from))
    }
    fn action(s: &str) -> Action {
        p(s).unwrap().action
    }

    #[test]
    fn starting() {
        assert_eq!(action(""), Action::Open);
        assert_eq!(action("--hide"), Action::Hidden);
        assert_eq!(action("--hidden"), Action::Hidden);
        assert_eq!(p("--demo").unwrap(), Args { action: Action::Open, demo: true, headless: false });
        assert_eq!(p("--headless").unwrap(), Args { action: Action::Hidden, demo: false, headless: true });
    }

    #[test]
    fn devices_and_values() {
        assert_eq!(
            action("connect AirPods Max --anyway"),
            Action::Connect { device: Some("AirPods Max".into()), anyway: true }
        );
        assert_eq!(action("connect"), Action::Connect { device: None, anyway: false });
        assert_eq!(action("connect -- --odd"), Action::Connect { device: Some("--odd".into()), anyway: false });
        assert_eq!(action("volume 40% Max"), Action::Volume { percent: 40, device: Some("Max".into()) });
        assert_eq!(
            action("mode anc"),
            Action::Mode { mode: Mode::Set(ListeningMode::NoiseCancelling), device: None }
        );
        assert_eq!(action("heart-rate watch"), Action::HeartRate { what: HeartRateAction::Watch, device: None });
        assert_eq!(action("popup"), Action::Popup);
        assert_eq!(action("popup --stdin"), Action::PopupChild);
    }

    #[test]
    fn old_ctl_forms() {
        for (old, new) in [("off", "off"), ("anc", "anc"), ("transparency", "transparency"), ("adaptive", "adaptive")] {
            assert_eq!(action(&format!("noise:{old}")), action(&format!("mode {new}")));
        }
    }

    #[test]
    fn mistakes() {
        for bad in [
            "mode", "mode loud", "noise:loud", "volume", "volume 101", "volume -1", "volume x", "heart-rate",
            "heart-rate maybe", "frobnicate", "--frob", "status extra", "quit --json", "connect --hidden",
        ] {
            assert!(p(bad).is_err(), "{bad} should be rejected");
        }
    }
}
