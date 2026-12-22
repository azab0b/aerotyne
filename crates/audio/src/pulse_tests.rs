//! Needs a sound server that nobody listens to: run with `tests/sandbox/run.sh`.
use super::*;
use std::process::Command;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const A: &str = "02:00:00:00:00:01";
const SINK: &str = "bluez_output.02_00_00_00_00_01.1";

fn pactl(args: &[&str]) -> String {
    let out = Command::new("pactl").args(args).output().unwrap();
    assert!(out.status.success(), "pactl {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn add_sink() -> String {
    let id = pactl(&["load-module", "module-null-sink", &format!("sink_name={SINK}"), "channels=2",
        &format!("sink_properties=api.bluez5.address={A}")]);
    // WirePlumber sets the volume it remembers a moment after the sink appears.
    std::thread::sleep(Duration::from_secs(1));
    pactl(&["set-sink-volume", SINK, "80%", "40%"]);
    id
}

/// Reads events until the state looks right.
async fn until(events: &mut UnboundedReceiver<AudioEvent>, what: &str, ok: impl Fn(&AudioState) -> bool) {
    let mut last = None;
    let found = async {
        while let Some(event) = events.recv().await {
            if let AudioEvent::Card(addr, state) = event {
                assert_eq!(addr, A);
                if ok(&state) {
                    return;
                }
                last = Some(state);
            }
        }
        panic!("events ended before: {what}");
    };
    if tokio::time::timeout(Duration::from_secs(8), found).await.is_err() {
        panic!("no event for: {what}; last {last:?}");
    }
}

fn volumes() -> Vec<String> {
    let text = pactl(&["get-sink-volume", SINK]);
    text.split_whitespace().filter(|w| w.ends_with('%')).map(str::to_owned).collect()
}

#[tokio::test]
#[ignore = "run with tests/sandbox/run.sh"]
async fn private_sound_server() {
    // Set by the script only, inside its namespaces.
    let server = std::env::var("AEROTYNE_SANDBOX").expect("use tests/sandbox/run.sh");
    let module = add_sink();
    let (event_tx, mut events) = unbounded_channel();
    let handle = spawn(Some(server.clone()), event_tx).unwrap();

    // WirePlumber picks the profile with the highest priority.
    until(&mut events, "initial state", |s| {
        s.volume == Some(80) && s.active_profile == "a2dp-sink" && s.profiles.len() == 2
            && s.profiles.iter().any(|p| p.id == "a2dp-sink" && p.codec == Codec::Aac)
    }).await;

    handle.send(AudioCommand::SetProfile(A.into(), "a2dp-sink-sbc".into()));
    until(&mut events, "SBC profile", |s| s.active_profile == "a2dp-sink-sbc").await;

    for volume in [10, 90, 30, 60] {
        handle.send(AudioCommand::SetVolume(A.into(), volume));
    }
    until(&mut events, "volume 60", |s| s.volume == Some(60)).await;
    assert_eq!(volumes(), ["60%", "30%"]);

    handle.send(AudioCommand::MakeDefault(A.into()));
    until(&mut events, "default", |s| s.is_default_output).await;
    pactl(&["set-default-sink", "other"]);
    until(&mut events, "not default", |s| !s.is_default_output).await;

    let duck = |on| AudioCommand::Duck(A.into(), on);
    handle.send(duck(true));
    until(&mut events, "ducked", |s| s.volume == Some(25)).await;
    handle.send(duck(false));
    until(&mut events, "restored", |s| s.volume == Some(60)).await;
    assert_eq!(volumes(), ["60%", "30%"]);
    handle.send(duck(true));
    until(&mut events, "ducked again", |s| s.volume == Some(25)).await;
    pactl(&["set-sink-volume", SINK, "50%"]);
    until(&mut events, "changed by the user", |s| s.volume == Some(50)).await;
    handle.send(duck(false));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(volumes(), ["50%", "50%"]);

    // Sink vanishes while ducked, then a default is asked for before it is back.
    handle.send(duck(true));
    until(&mut events, "ducked before vanishing", |s| s.volume == Some(25)).await;
    pactl(&["unload-module", &module]);
    until(&mut events, "sink gone", |s| s.volume.is_none()).await;
    handle.send(AudioCommand::MakeDefault(A.into()));
    pactl(&["load-module", "module-null-sink", &format!("sink_name={SINK}"), "channels=2",
        &format!("sink_properties=api.bluez5.address={A}")]);
    pactl(&["set-sink-volume", SINK, "25%"]);
    until(&mut events, "restored after return", |s| s.volume == Some(50) && s.is_default_output).await;

    handle.send(AudioCommand::Release(A.into()));
    until(&mut events, "released", |s| s.active_profile == "off").await;

    // Server restart; the null sinks lived in it, the card did not.
    let pid = std::fs::read_to_string("/run/x/pulse.pid").unwrap();
    assert!(Command::new("kill").arg(pid.trim()).status().unwrap().success());
    let removed = tokio::time::timeout(Duration::from_secs(5), async {
        while events.recv().await.unwrap() != AudioEvent::CardRemoved(A.into()) {}
    });
    removed.await.expect("no CardRemoved");
    until(&mut events, "reconnected", |s| s.active_profile == "off").await;

    // Quitting while ducked.
    add_sink();
    until(&mut events, "sink back", |s| s.volume == Some(80)).await;
    handle.send(duck(true));
    until(&mut events, "ducked before quitting", |s| s.volume == Some(25)).await;
    drop(handle);
    tokio::time::timeout(Duration::from_secs(2), async { while events.recv().await.is_some() {} }).await.expect("did not quit");
    assert_eq!(volumes(), ["80%", "40%"]);
}

#[tokio::test]
async fn no_server_is_no_problem() {
    let (event_tx, mut events) = unbounded_channel();
    let handle = spawn(Some("unix:/nonexistent/aerotyne-test".into()), event_tx).unwrap();
    handle.send(AudioCommand::Duck(A.into(), true));
    tokio::time::sleep(Duration::from_millis(600)).await;
    handle.send(AudioCommand::SetVolume(A.into(), 5));
    assert!(events.try_recv().is_err());
    drop(handle);
    assert_eq!(tokio::time::timeout(Duration::from_secs(2), events.recv()).await.unwrap(), None);
}
