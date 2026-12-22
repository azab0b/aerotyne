//! Small stateless decisions.
use model::*;
use std::time::Duration;

pub const OFF: &str = "off";
pub const SCAN_PERIOD: Duration = Duration::from_secs(60);
pub const SCAN_ON: Duration = Duration::from_secs(8);

pub fn is_call(a: &AudioState) -> bool {
    codec_of(a, &a.active_profile).is_some_and(|c| matches!(c, Codec::Call(_)))
}

pub fn codec_of<'a>(a: &'a AudioState, id: &str) -> Option<&'a Codec> {
    a.profiles.iter().find(|p| p.id == id).map(|p| &p.codec)
}

/// Identity of a profile list. PipeWire renames profiles when the codec changes, so names do not count.
pub fn codec_set(a: &AudioState) -> Vec<String> {
    let mut v: Vec<_> = a.profiles.iter().filter(|p| p.id != OFF).map(|p| p.codec.label()).collect();
    v.sort();
    v.dedup();
    v
}

pub fn best_a2dp(profiles: &[AudioProfile]) -> Option<&str> {
    profiles
        .iter()
        .filter(|p| p.id.starts_with("a2dp") && !matches!(p.codec, Codec::Call(_)))
        .max_by_key(|p| p.priority)
        .map(|p| p.id.as_str())
}

/// Profile to activate for a preference; None means leave it alone.
pub fn choose_profile(pref: CodecPreference, profiles: &[AudioProfile]) -> Option<&str> {
    let with = |c: Codec| profiles.iter().filter(|p| p.codec == c).max_by_key(|p| p.priority).map(|p| p.id.as_str());
    match pref {
        CodecPreference::Aac => with(Codec::Aac).or_else(|| best_a2dp(profiles)),
        CodecPreference::Sbc => with(Codec::Sbc),
        CodecPreference::System => None,
    }
}

/// How many pods are worn; None when the device has not said. A headset counts as one.
pub fn worn((primary, secondary): (PodPlace, PodPlace), headset: bool) -> Option<u8> {
    if primary == PodPlace::Unknown && (headset || secondary == PodPlace::Unknown) {
        return None;
    }
    let one = |p| (p == PodPlace::InEar) as u8;
    Some(one(primary) + if headset { 0 } else { one(secondary) })
}

pub fn wear((primary, secondary): (PodPlace, PodPlace), side: Side, headset: bool) -> Wear {
    match side {
        _ if headset => Wear { left: primary, right: primary },
        Side::Headset => Wear { left: primary, right: primary },
        Side::Left => Wear { left: primary, right: secondary },
        Side::Right => Wear { left: secondary, right: primary },
    }
}

pub fn next_mode(model: Model, current: Option<ListeningMode>, allow_off: Option<u8>) -> Option<ListeningMode> {
    // Where the "allow off" switch exists, the device refuses Off unless it is on.
    let off_ok = !model.supports(Control::AllowOff) || allow_off == Some(Control::ON);
    let modes: Vec<_> =
        model.listening_modes().iter().copied().filter(|m| off_ok || *m != ListeningMode::Off).collect();
    let next = modes.iter().position(|m| Some(*m) == current).map_or(0, |i| i + 1);
    modes.get(next % modes.len().max(1)).copied()
}

/// Is a duty-cycled scan on, and how long until that changes?
pub fn duty(elapsed: Duration) -> (bool, Duration) {
    let phase = Duration::from_millis((elapsed.as_millis() % SCAN_PERIOD.as_millis()) as u64);
    if phase < SCAN_ON { (true, SCAN_ON - phase) } else { (false, SCAN_PERIOD - phase) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PodPlace::*;

    fn p(id: &str, codec: Codec, priority: u32) -> AudioProfile {
        AudioProfile { id: id.into(), codec, priority }
    }

    #[test]
    fn codec_choice_ignores_profile_names() {
        let mut list = vec![
            p("off", Codec::Other("off".into()), 0),
            p("a2dp-sink", Codec::SbcXq, 30),
            p("a2dp-sink-sbc", Codec::Sbc, 18),
            p("a2dp-sink-x", Codec::Aac, 16),
            p("headset-head-unit", Codec::Call("mSBC".into()), 99),
        ];
        assert_eq!(choose_profile(CodecPreference::Aac, &list), Some("a2dp-sink-x"));
        assert_eq!(choose_profile(CodecPreference::Sbc, &list), Some("a2dp-sink-sbc"));
        assert_eq!(choose_profile(CodecPreference::System, &list), None);
        list.remove(3);
        assert_eq!(choose_profile(CodecPreference::Aac, &list), Some("a2dp-sink"));
        assert_eq!(choose_profile(CodecPreference::Aac, &list[3..]), None, "never a call profile");
    }

    #[test]
    fn wear_mapping() {
        assert_eq!(wear((InEar, InCase), Side::Right, false), Wear { left: InCase, right: InEar });
        assert_eq!(wear((InEar, InCase), Side::Left, false), Wear { left: InEar, right: InCase });
        assert_eq!(wear((InEar, Unknown), Side::Left, true), Wear { left: InEar, right: InEar });
        assert_eq!(worn((InEar, Unknown), false), Some(1));
        assert_eq!(worn((InEar, InEar), true), Some(1));
        assert_eq!(worn((Unknown, Unknown), false), None);
    }

    #[test]
    fn mode_cycle_skips_off_unless_allowed() {
        use ListeningMode::*;
        let pro3 = Model::AirPodsPro3;
        assert_eq!(next_mode(pro3, Some(NoiseCancelling), None), Some(Transparency));
        assert_eq!(next_mode(pro3, Some(NoiseCancelling), Some(Control::ON)), Some(Off));
        assert_eq!(next_mode(Model::AirPodsMax, Some(NoiseCancelling), None), Some(Off));
        assert_eq!(next_mode(Model::AirPods2, None, None), None);
    }
}
