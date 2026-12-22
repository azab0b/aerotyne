use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Model {
    #[default]
    Unknown,
    AirPods1,
    AirPods2,
    AirPods3,
    AirPods4,
    AirPods4Anc,
    AirPodsPro,
    AirPodsPro2,
    AirPodsPro2UsbC,
    AirPodsPro3,
    AirPodsMax,
    AirPodsMaxUsbC,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ListeningMode {
    Off,
    NoiseCancelling,
    Transparency,
    Adaptive,
}

impl ListeningMode {
    /// Wire value of control 0x0D.
    pub fn to_wire(self) -> u8 {
        match self {
            Self::Off => 1,
            Self::NoiseCancelling => 2,
            Self::Transparency => 3,
            Self::Adaptive => 4,
        }
    }
    pub fn from_wire(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::Off,
            2 => Self::NoiseCancelling,
            3 => Self::Transparency,
            4 => Self::Adaptive,
            _ => return None,
        })
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::NoiseCancelling => "Noise cancelling",
            Self::Transparency => "Transparency",
            Self::Adaptive => "Adaptive",
        }
    }
}

/// AAP control commands we understand. Discriminant is the wire identifier.
/// Booleans on the wire are 1 = on, 2 = off (see `ON`/`OFF`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum Control {
    /// 0 automatic, 1 right, 2 left.
    MicMode = 0x01,
    ListeningMode = 0x0D,
    /// 0 default, 1 slower, 2 slowest.
    PressSpeed = 0x17,
    /// 0 default, 1 shorter, 2 shortest.
    PressAndHoldDuration = 0x18,
    OneBudAnc = 0x1B,
    /// 1 reversed, 2 default (Max only).
    CrownDirection = 0x1C,
    /// 0..=100.
    ToneVolume = 0x1F,
    /// 0 default, 1 longer, 2 longest.
    VolumeSwipeInterval = 0x23,
    VolumeSwipe = 0x25,
    PersonalizedVolume = 0x26,
    ConversationAwareness = 0x28,
    /// 0..=100, how much noise Adaptive lets in/blocks.
    AdaptiveStrength = 0x2E,
    CaseSounds = 0x31,
    /// Whether "Off" is offered as a listening mode.
    AllowOff = 0x34,
    PauseOnSleep = 0x35,
}

impl Control {
    pub const ON: u8 = 1;
    pub const OFF: u8 = 2;
    pub const ALL: [Control; 15] = [
        Self::MicMode, Self::ListeningMode, Self::PressSpeed, Self::PressAndHoldDuration,
        Self::OneBudAnc, Self::CrownDirection, Self::ToneVolume, Self::VolumeSwipeInterval,
        Self::VolumeSwipe, Self::PersonalizedVolume, Self::ConversationAwareness,
        Self::AdaptiveStrength, Self::CaseSounds, Self::AllowOff, Self::PauseOnSleep,
    ];
    pub fn from_wire(id: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|c| *c as u8 == id)
    }
}

impl Model {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "AirPods",
            Self::AirPods1 => "AirPods",
            Self::AirPods2 => "AirPods 2",
            Self::AirPods3 => "AirPods 3",
            Self::AirPods4 => "AirPods 4",
            Self::AirPods4Anc => "AirPods 4 (ANC)",
            Self::AirPodsPro => "AirPods Pro",
            Self::AirPodsPro2 | Self::AirPodsPro2UsbC => "AirPods Pro 2",
            Self::AirPodsPro3 => "AirPods Pro 3",
            Self::AirPodsMax => "AirPods Max",
            Self::AirPodsMaxUsbC => "AirPods Max (USB-C)",
        }
    }
    /// Bluetooth/BLE product id, e.g. 0x2027.
    pub fn from_product_id(id: u16) -> Self {
        match id {
            0x2002 => Self::AirPods1,
            0x200F => Self::AirPods2,
            0x2013 => Self::AirPods3,
            0x2019 => Self::AirPods4,
            0x201B => Self::AirPods4Anc,
            0x200A => Self::AirPodsMax,
            0x201F => Self::AirPodsMaxUsbC,
            0x200E => Self::AirPodsPro,
            0x2014 => Self::AirPodsPro2,
            0x2024 => Self::AirPodsPro2UsbC,
            0x2027 => Self::AirPodsPro3,
            _ => Self::Unknown,
        }
    }
    pub fn from_model_number(n: &str) -> Self {
        match n {
            "A1523" | "A1722" => Self::AirPods1,
            "A2031" | "A2032" => Self::AirPods2,
            "A2564" | "A2565" => Self::AirPods3,
            "A3050" | "A3053" | "A3054" => Self::AirPods4,
            "A3055" | "A3056" | "A3057" => Self::AirPods4Anc,
            "A2083" | "A2084" => Self::AirPodsPro,
            "A2698" | "A2699" | "A2931" => Self::AirPodsPro2,
            "A3047" | "A3048" | "A3049" => Self::AirPodsPro2UsbC,
            "A3063" | "A3064" | "A3065" => Self::AirPodsPro3,
            "A2096" => Self::AirPodsMax,
            "A3184" => Self::AirPodsMaxUsbC,
            _ => Self::Unknown,
        }
    }
    pub fn is_headset(self) -> bool {
        matches!(self, Self::AirPodsMax | Self::AirPodsMaxUsbC)
    }
    pub fn has_heart_rate(self) -> bool {
        self == Self::AirPodsPro3
    }
    pub fn has_anc(self) -> bool {
        !matches!(self, Self::AirPods1 | Self::AirPods2 | Self::AirPods3 | Self::AirPods4)
    }
    /// Listening modes in the order the UI shows them; empty when there is no ANC.
    pub fn listening_modes(self) -> &'static [ListeningMode] {
        use ListeningMode::*;
        match self {
            Self::AirPodsPro | Self::AirPodsMax => &[Off, Transparency, NoiseCancelling],
            m if m.has_anc() => &[Off, Transparency, Adaptive, NoiseCancelling],
            _ => &[],
        }
    }
    /// Whether the UI should offer this control for the model.
    /// A control the device has reported a value for may still be hidden here.
    pub fn supports(self, c: Control) -> bool {
        let adaptive = self.listening_modes().contains(&ListeningMode::Adaptive);
        match c {
            Control::ListeningMode => self.has_anc(),
            Control::CrownDirection => self.is_headset(),
            Control::OneBudAnc => self.has_anc() && !self.is_headset(),
            Control::ConversationAwareness | Control::AdaptiveStrength
            | Control::PersonalizedVolume => adaptive,
            Control::AllowOff => adaptive,
            Control::VolumeSwipe | Control::VolumeSwipeInterval => {
                matches!(self, Self::AirPodsPro2 | Self::AirPodsPro2UsbC | Self::AirPodsPro3)
            }
            Control::MicMode => !self.is_headset(),
            Control::CaseSounds => {
                matches!(self, Self::AirPodsPro2 | Self::AirPodsPro2UsbC | Self::AirPodsPro3 | Self::AirPods4Anc)
            }
            Control::PauseOnSleep => matches!(self, Self::AirPodsPro3 | Self::AirPods4Anc | Self::AirPodsPro2UsbC),
            Control::PressSpeed | Control::PressAndHoldDuration | Control::ToneVolume => {
                !matches!(self, Self::AirPods1 | Self::AirPods2)
            }
        }
    }
}
