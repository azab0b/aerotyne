//! Every state as pixels, for the `shots` example.
use crate::{card::Card, view::View};
use model::*;

pub struct Shot {
    pub name: &'static str,
    pub size: (u32, u32),
    /// Premultiplied RGBA.
    pub pixels: Vec<u8>,
}

pub fn samples() -> Vec<(&'static str, Notice, DeviceState)> {
    let b = |level, charging| Some(Battery { level, charging });
    let device = |name: &str, model, batteries| DeviceState {
        addr: "AA:BB:CC:DD:EE:FF".into(),
        name: name.into(),
        model,
        batteries,
        ..Default::default()
    };
    let pro = |l, r, c| {
        let batteries = Batteries {
            left: l,
            right: r,
            case: c,
            headset: None,
        };
        device("AirPods Pro 3", Model::AirPodsPro3, batteries)
    };
    let max = |h| {
        let batteries = Batteries {
            headset: h,
            ..Default::default()
        };
        device("AirPods Max", Model::AirPodsMax, batteries)
    };
    let a = || "AA:BB:CC:DD:EE:FF".to_owned();
    let mut long = pro(b(84, true), b(100, true), b(7, true));
    long.name = "Somebody's rather long AirPods Pro name with Ünïcödé 日本".into();
    long.model = Model::AirPods4;
    vec![
        (
            "connected",
            Notice::Connected(a()),
            pro(b(84, false), b(81, false), b(60, false)),
        ),
        ("connected-max", Notice::Connected(a()), max(b(72, false))),
        (
            "connected-no-battery",
            Notice::Connected(a()),
            pro(None, None, None),
        ),
        ("nearby", Notice::Nearby(a()), max(b(72, false))),
        (
            "nearby-pro",
            Notice::Nearby(a()),
            pro(b(90, true), b(90, true), b(50, false)),
        ),
        ("on-hold", Notice::OnHold(a()), max(b(4, true))),
        ("charged", Notice::Charged(a()), max(b(10, true))),
        (
            "low-battery",
            Notice::LowBattery(a(), 10),
            pro(b(10, false), b(12, false), b(40, false)),
        ),
        (
            "low-battery-max",
            Notice::LowBattery(a(), 20),
            max(b(20, false)),
        ),
        (
            "fully-charged",
            Notice::FullyCharged(a()),
            pro(b(100, false), b(100, false), b(64, false)),
        ),
        (
            "disconnected",
            Notice::Disconnected(a()),
            pro(b(84, false), b(81, false), None),
        ),
        (
            "error",
            Notice::Error(a(), "Could not connect. Is the case open?".into()),
            max(None),
        ),
        ("long", Notice::Nearby(a()), long),
    ]
}

/// Renders every sample at an output scale. Call once per thread.
pub fn render(scale: f32) -> anyhow::Result<Vec<Shot>> {
    let mut card = Card::new(scale)?;
    let shot = |(name, notice, device): (_, Notice, DeviceState)| {
        card.set_view(&View::new(&notice, &device));
        card.render();
        let pixels = card
            .pixels
            .iter()
            .flat_map(|p| [p.red, p.green, p.blue, p.alpha])
            .collect();
        Shot {
            name,
            size: card.size,
            pixels,
        }
    };
    Ok(samples().into_iter().map(shot).collect())
}
