//! Connects the phone mic to the rest of Handy: dictation triggers, and the
//! commands and event behind the phone row in Settings.

use super::hub::{Host, PairingStatus, PhoneMicStatus, RemoteMicHub, Trigger, PAIRING_WINDOW};
use crate::managers::audio::AudioRecordingManager;
use crate::settings::ShortcutActivation;
use crate::signal_handle::send_transcription_input;
use crate::TranscriptionCoordinator;
use log::warn;
use serde::{Deserialize, Serialize};
use specta::Type;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tauri_specta::Event;

const BINDING: &str = "transcribe";
const SOURCE: &str = "RemotePhoneMic";

/// Sent whenever something the phone row shows has changed.
#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct PhoneMicStatusChanged {
    pub status: PhoneMicStatus,
}

pub struct HandyHost {
    app: AppHandle,
    /// Held while reading and sending the status, so the last event the
    /// settings window gets is always the newest.
    emitting: Mutex<()>,
}

impl HandyHost {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            emitting: Mutex::new(()),
        }
    }

    fn hold(&self, is_pressed: bool) {
        match self.app.try_state::<TranscriptionCoordinator>() {
            Some(coordinator) => coordinator.send_input(
                BINDING,
                SOURCE,
                is_pressed,
                ShortcutActivation::PushToTalk,
                Duration::ZERO,
            ),
            None => warn!("remote_mic: Handy isn't ready for the phone's trigger yet"),
        }
    }
}

impl Host for HandyHost {
    fn trigger(&self, trigger: Trigger) {
        match trigger {
            Trigger::Toggle => send_transcription_input(&self.app, BINDING, SOURCE),
            Trigger::Start => self.hold(true),
            Trigger::Stop => self.hold(false),
            Trigger::Finish => {
                let binding = self
                    .app
                    .try_state::<Arc<AudioRecordingManager>>()
                    .and_then(|recorder| recorder.recording_binding());
                if let Some(binding) = binding {
                    send_transcription_input(&self.app, &binding, SOURCE);
                }
            }
        }
    }

    fn status_changed(&self, hub: &RemoteMicHub) {
        let _newest_last = self.emitting.lock().unwrap_or_else(PoisonError::into_inner);
        let event = PhoneMicStatusChanged {
            status: hub.status(),
        };
        if let Err(e) = event.emit(&self.app) {
            warn!("remote_mic: failed to send the phone's status to the window: {e}");
        }
    }
}

fn hub() -> Result<Arc<RemoteMicHub>, String> {
    super::hub()
        .cloned()
        .ok_or_else(|| "The phone microphone isn't available".to_string())
}

/// Runs `f` off the main thread: these write a file or to the network.
async fn with_hub<T: Send + 'static>(
    f: impl FnOnce(&Arc<RemoteMicHub>) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let hub = hub()?;
    tokio::task::spawn_blocking(move || f(&hub))
        .await
        .map_err(|e| format!("phone mic task failed: {e}"))?
}

#[tauri::command]
#[specta::specta]
pub fn get_phone_mic_status() -> PhoneMicStatus {
    match hub() {
        Ok(hub) => hub.status(),
        Err(_) => PhoneMicStatus {
            phone_name: None,
            connected_via: None,
            outdated_app: None,
            pair_request: None,
            phone_unreachable: false,
            pairing: PairingStatus::Idle,
        },
    }
}

/// Waits for a phone to pair. Progress arrives as `PhoneMicStatusChanged`.
#[tauri::command]
#[specta::specta]
pub async fn start_phone_pairing() -> Result<(), String> {
    with_hub(|hub| hub.start_pairing(PAIRING_WINDOW).map_err(|e| e.to_string())).await
}

/// The user saw the same code on both screens.
#[tauri::command]
#[specta::specta]
pub async fn confirm_phone_pairing() -> Result<(), String> {
    with_hub(|hub| {
        hub.confirm_pairing();
        Ok(())
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn cancel_phone_pairing() -> Result<(), String> {
    with_hub(|hub| {
        hub.cancel_pairing();
        Ok(())
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn unpair_phone() -> Result<(), String> {
    with_hub(|hub| hub.unpair().map_err(|e| e.to_string())).await
}
