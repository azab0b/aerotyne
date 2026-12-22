//! What the card says for a notice. Pure, so every state can be checked without a screen.
use crate::art::Art;
use model::{Battery, Command, DeviceState, Model, Notice};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub title: String,
    pub detail: String,
    pub art: Vec<Art>,
    /// The device cannot be used right now.
    pub dim: bool,
    pub accent: Accent,
    pub bars: Vec<Bar>,
    pub action: Option<Action>,
}

/// Colour of the panel behind the artwork and of the main button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accent {
    InEar,
    Headset,
    Hold,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Bar {
    pub percent: u8,
    pub label: String,
    pub tone: Tone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Good,
    Charging,
    Low,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Action {
    pub dismiss: &'static str,
    pub accept: &'static str,
    pub command: Command,
}

/// Highest level drawn as low, unless the notice itself warns about a higher one.
const LOW: u8 = 20;

impl View {
    pub fn new(notice: &Notice, device: &DeviceState) -> Self {
        let name = match device.name.trim() {
            "" => device.model.label().to_owned(),
            n => n.to_owned(),
        };
        let addr = || notice.addr().to_owned();
        let guard = device.config.charge_guard_level;
        let mut low = LOW;
        let mut dim = false;
        let mut action = None;
        let (title, detail) = match notice {
            Notice::Connected(_) => (name, "Connected".into()),
            Notice::Disconnected(_) => {
                dim = true;
                (name, "Disconnected".into())
            }
            Notice::Nearby(_) => {
                action = Some(Action {
                    dismiss: "Not now",
                    accept: "Connect",
                    command: Command::Connect(addr()),
                });
                (name, "Nearby".into())
            }
            Notice::OnHold(_) => {
                action = Some(Action {
                    dismiss: "Keep waiting",
                    accept: "Connect anyway",
                    command: Command::ConnectAnyway(addr()),
                });
                let detail = format!(
                    "{name} kept reconnecting, so they are on hold until they reach {guard}%."
                );
                ("Waiting for charge".into(), detail)
            }
            Notice::Charged(_) => (
                "Ready to connect".into(),
                format!("{name} reached {guard}% and are off hold."),
            ),
            Notice::LowBattery(_, level) => {
                low = low.max(*level);
                ("Low battery".into(), name)
            }
            Notice::FullyCharged(_) => ("Fully charged".into(), name),
            Notice::Error(_, message) => (name, message.clone()),
        };
        Self {
            title,
            detail,
            art: art(device, matches!(notice, Notice::LowBattery(..))),
            dim,
            accent: match notice {
                Notice::OnHold(_) => Accent::Hold,
                _ if is_headset(device) => Accent::Headset,
                _ => Accent::InEar,
            },
            bars: bars(device, low),
            action,
        }
    }

    /// How long the card stays when nobody touches it.
    pub fn linger(&self) -> Duration {
        Duration::from_secs(if self.action.is_some() { 12 } else { 5 })
    }
}

fn is_headset(device: &DeviceState) -> bool {
    device.model.is_headset()
        || device.model == Model::Unknown && device.batteries.headset.is_some()
}

fn art(device: &DeviceState, buds_only: bool) -> Vec<Art> {
    if is_headset(device) {
        return vec![Art::Max];
    }
    let mut art = vec![Art::Buds(device.model)];
    if !buds_only {
        art.push(Art::Case(device.model));
    }
    art
}

fn bars(device: &DeviceState, low: u8) -> Vec<Bar> {
    let b = &device.batteries;
    let parts = if is_headset(device) {
        vec![(b.headset, "Headphones")]
    } else {
        vec![(b.left, "Left"), (b.right, "Right"), (b.case, "Case")]
    };
    let bar = |(battery, label): (Option<Battery>, &str)| {
        let Battery { level, charging } = battery?;
        let tone = match charging {
            true => Tone::Charging,
            false if level <= low => Tone::Low,
            false => Tone::Good,
        };
        // In words too: colour alone does not reach everyone.
        let label = match tone {
            Tone::Charging => format!("{label}, charging"),
            Tone::Low => format!("{label}, low"),
            Tone::Good => label.into(),
        };
        Some(Bar {
            percent: level.min(100),
            label,
            tone,
        })
    };
    parts.into_iter().filter_map(bar).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::Batteries;

    fn battery(level: u8, charging: bool) -> Option<Battery> {
        Some(Battery { level, charging })
    }

    #[test]
    fn hold_offers_to_connect_anyway() {
        let mut d = DeviceState {
            model: Model::AirPodsMax,
            ..Default::default()
        };
        d.batteries.headset = battery(4, true);
        let v = View::new(&Notice::OnHold("A".into()), &d);
        assert_eq!(
            v.detail,
            "AirPods Max kept reconnecting, so they are on hold until they reach 10%."
        );
        assert_eq!(
            v.action.as_ref().unwrap().command,
            Command::ConnectAnyway("A".into())
        );
        assert_eq!(
            v.bars,
            [Bar {
                percent: 4,
                label: "Headphones, charging".into(),
                tone: Tone::Charging
            }]
        );
        assert_eq!((v.art.as_slice(), v.accent), ([Art::Max].as_slice(), Accent::Hold));
        assert_eq!(View::new(&Notice::Connected("A".into()), &d).accent, Accent::Headset);
        assert_eq!(v.linger(), Duration::from_secs(12));
    }

    #[test]
    fn unknown_parts_are_left_out() {
        let batteries = Batteries {
            left: battery(130, false),
            right: battery(12, false),
            ..Default::default()
        };
        let d = DeviceState {
            model: Model::AirPodsPro3,
            batteries,
            ..Default::default()
        };
        let v = View::new(&Notice::Connected("A".into()), &d);
        let got: Vec<_> = v
            .bars
            .iter()
            .map(|b| (b.percent, b.label.as_str(), b.tone))
            .collect();
        assert_eq!(got, [(100, "Left", Tone::Good), (12, "Right, low", Tone::Low)]);
        assert_eq!(v.linger(), Duration::from_secs(5));
    }

    #[test]
    fn warning_level_above_default_is_drawn_low() {
        let batteries = Batteries {
            left: battery(30, false),
            case: battery(60, false),
            ..Default::default()
        };
        let d = DeviceState {
            batteries,
            ..Default::default()
        };
        let v = View::new(&Notice::LowBattery("A".into(), 30), &d);
        assert_eq!((v.bars[0].tone, v.bars[1].tone), (Tone::Low, Tone::Good));
    }
}
