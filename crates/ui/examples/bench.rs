//! Runs the real event loop through a fixed scenario and reports CPU time and memory per phase.
//! Times are printed like libwayland's WAYLAND_DEBUG=1 does, so the first `wl_surface.commit` with
//! a buffer after a "show" line is the time to a painted window. Run it in a nested compositor:
//! `kwin_wayland --virtual --scale 1.25 --socket bench-0 -- target/release/examples/bench`
#[path = "fake/mod.rs"]
#[allow(dead_code)]
mod fake;

use aerotyne_ui::{Ports, UiRequest, run};
use model::{AppState, Command};
use std::{fs, sync::Arc, thread::sleep, time::{Duration, SystemTime}};
use tokio::sync::{mpsc, watch};

fn log(what: &str) {
    let us = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_micros() % 86_400_000_000;
    let stat = fs::read_to_string("/proc/self/stat").unwrap();
    let ticks: u64 = stat.rsplit(')').next().unwrap().split_whitespace().skip(11).take(2)
        .map(|n| n.parse::<u64>().unwrap()).sum();
    let rollup = fs::read_to_string("/proc/self/smaps_rollup").unwrap_or_default();
    let kb = |key: &str| rollup.lines().find(|l| l.starts_with(key))
        .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok()).unwrap_or(0) / 1024;
    let s = us / 1_000_000;
    eprintln!("[{:02}:{:02}:{:02}.{:06}] BENCH {what}: cpu {} ms, rss {} MB, pss {} MB",
        s / 3600, s / 60 % 60, s % 60, us % 1_000_000, ticks * 10, kb("Rss:"), kb("Pss:"));
}

fn main() -> anyhow::Result<()> {
    log("start");
    let (state_tx, state) = watch::channel(Arc::new(fake::app(vec![fake::pro(), fake::max()])));
    let (commands, mut command_rx) = mpsc::unbounded_channel::<Command>();
    let (request, requests) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let ms = |n| sleep(Duration::from_millis(n));
        let show_with = |token| {
            log("show");
            request.send(UiRequest::Show { token }).unwrap();
        };
        let show = || show_with(None);
        let hide = || request.send(UiRequest::Toggle { token: None }).unwrap();
        let beat = |i: usize| {
            state_tx.send_modify(|s| {
                let s: &mut AppState = Arc::make_mut(s);
                let hr = &mut s.devices[0].heart_rate;
                hr.bpm = Some(60 + (i % 9) as u8);
                hr.history.push(60 + (i % 9) as u8);
            });
        };
        ms(1500);
        log("resident, hidden");
        for _ in 0..4 {
            show();
            ms(1000);
            hide();
            ms(500);
        }
        log("hidden again");
        (0..200).for_each(|i| { beat(i); ms(10); });
        log("hidden, after 200 state updates in 2 s");
        show_with(Some("made-up-token".into()));
        ms(1500);
        log("visible, idle begins");
        ms(5000);
        log("visible, idle 5 s");
        (0..5).for_each(|i| { beat(i); ms(1000); });
        log("visible, 5 s of heart rate at 1 Hz");
        request.send(UiRequest::Show { token: Some("not-a-token".into()) }).unwrap();
        ms(300);
        log("raised");
        request.send(UiRequest::Quit).unwrap();
        while let Ok(c) = command_rx.try_recv() {
            log(&format!("{c:?}"));
        }
    });
    run(Ports { state, commands, requests }, false)?;
    log("quit");
    Ok(())
}
