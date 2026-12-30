//! Handy's side of the phone connection, driven by lines on stdin:
//! `pair`, `confirm`, `cancel`, `unpair`, `start <age_ms>`, `stop`, `status`.
//! Every line is answered with one line of JSON. The first line printed is
//! `{"port": …}`. Usage: `remote-mic-test-server <folder for the pairing file>`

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

/// Records whenever it's asked to, like Handy does.
#[derive(Clone, Default)]
struct TestHost {
    triggers: Arc<Mutex<Vec<String>>>,
}

impl Host for TestHost {
    fn trigger(&self, trigger: Trigger) {
        self.triggers.lock().unwrap().push(format!("{trigger:?}"));
        let Some(hub) = HUB.get() else { return };
        match trigger {
            Trigger::Start => hub.recording_started(Instant::now()),
            Trigger::Stop | Trigger::Finish => finish(hub),
            Trigger::Toggle => {}
        }
    }

    fn status_changed(&self, _: &RemoteMicHub) {}
}

/// What the last recording contained, as 16-bit samples.
static RECORDED: Mutex<Vec<i64>> = Mutex::new(Vec::new());

fn finish(hub: &RemoteMicHub) {
    let samples = hub.audio_buffer.drain_remaining_samples();
    hub.recording_stopped();
    *RECORDED.lock().unwrap() = samples.iter().map(|s| (s * 32768.0) as i64).collect();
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
                hub.recording_started(Instant::now() - Duration::from_millis(age));
            }
            Some("stop") => finish(&hub),
            Some("status") => {}
            _ => panic!("unknown command: {line}"),
        }
        println!(
            "{}",
            json!({
                "status": hub.status(),
                "triggers": *host.triggers.lock().unwrap(),
                "recorded": *RECORDED.lock().unwrap(),
            })
        );
    }
}
