//! Handy's side of the phone connection, driven by lines on stdin:
//! `pair`, `confirm`, `cancel`, `unpair`, `start <age_ms>`, `stop`, `status`,
//! `recorded`. Every line is answered with one line of JSON. The first line
//! printed is `{"port": …}`.
//! Usage: `remote-mic-test-server <folder for the pairing file>`

use remote_mic_test_server::audio_buffer::FRAME_SAMPLES_48K;
use remote_mic_test_server::hub::{Host, RemoteMicConfig, RemoteMicHub, Trigger, PAIRING_WINDOW};
use remote_mic_test_server::server;
use serde_json::json;
use std::io::BufRead;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

static HUB: OnceLock<Arc<RemoteMicHub>> = OnceLock::new();

/// Records whenever it's asked to, like Handy does: a second start changes
/// nothing, and neither does a stop when there is nothing to stop.
#[derive(Clone, Default)]
struct TestHost {
    triggers: Arc<Mutex<Vec<String>>>,
}

impl Host for TestHost {
    fn trigger(&self, trigger: Trigger) {
        // Locked until it's done, so that a test that sees the trigger also
        // finds what it did.
        let mut triggers = self.triggers.lock().unwrap();
        triggers.push(format!("{trigger:?}"));
        let Some(hub) = HUB.get() else { return };
        match trigger {
            Trigger::Start => start(hub, Instant::now()),
            Trigger::Stop | Trigger::Finish => finish(hub),
            Trigger::Toggle => {}
        }
    }

    fn status_changed(&self, _: &RemoteMicHub) {}
}

/// The first 16-bit sample of each 20 ms frame.
type Frames = Vec<i64>;

/// The recording that is running, if there is one.
static RECORDING: Mutex<Option<Frames>> = Mutex::new(None);
/// The last one that has ended.
static RECORDED: Mutex<Frames> = Mutex::new(Vec::new());

fn start(hub: &RemoteMicHub, pressed_at: Instant) {
    let mut recording = RECORDING.lock().unwrap();
    if recording.is_none() {
        hub.recording_started(pressed_at);
        *recording = Some(Vec::new());
    }
}

fn finish(hub: &RemoteMicHub) {
    let Some(mut frames) = RECORDING.lock().unwrap().take() else {
        return;
    };
    collect(hub, &mut frames);
    *RECORDED.lock().unwrap() = frames;
    hub.recording_stopped();
}

fn collect(hub: &RemoteMicHub, frames: &mut Frames) {
    let mut frame = [0.0; FRAME_SAMPLES_48K];
    while hub.audio_buffer.try_pop_frame(&mut frame) {
        frames.push((frame[0] * 32768.0) as i64);
    }
}

/// Takes the audio out as it arrives, like Handy does. The buffer only holds
/// the last few seconds.
fn collect_forever(hub: &RemoteMicHub) {
    loop {
        if let Some(frames) = RECORDING.lock().unwrap().as_mut() {
            collect(hub, frames);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn main() {
    let folder = PathBuf::from(std::env::args().nth(1).expect("a folder"));
    let host = TestHost::default();
    let hub = RemoteMicHub::new(
        RemoteMicConfig::default(),
        folder.join("pairing.json"),
        Box::new(host.clone()),
    );
    let _ = HUB.set(Arc::clone(&hub));
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    println!("{}", json!({"port": listener.local_addr().unwrap().port()}));
    let serving = Arc::clone(&hub);
    thread::spawn(move || server::serve(&serving, &listener));
    let recording = Arc::clone(&hub);
    thread::spawn(move || collect_forever(&recording));

    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let mut words = line.split_whitespace();
        match words.next() {
            Some("pair") => hub.start_pairing(PAIRING_WINDOW).unwrap(),
            Some("confirm") => hub.confirm_pairing(),
            Some("cancel") => hub.cancel_pairing(),
            Some("unpair") => hub.unpair().unwrap(),
            Some("start") => {
                let age = words.next().and_then(|w| w.parse().ok()).unwrap_or(0);
                start(&hub, Instant::now() - Duration::from_millis(age));
            }
            Some("stop") => finish(&hub),
            Some("status") => {}
            Some("recorded") => {
                println!("{}", json!({"recorded": *RECORDED.lock().unwrap()}));
                continue;
            }
            _ => panic!("unknown command: {line}"),
        }
        println!(
            "{}",
            json!({
                "status": hub.status(),
                "triggers": *host.triggers.lock().unwrap(),
                "muted": hub.is_muted(),
            })
        );
    }
}
