//! What Handy knows about the phone: who it's paired with, whether it's
//! connected, and which dictation is running. Free of Tauri, so the tests can
//! run the real thing; [`Host`] is the way out to the rest of Handy.

use super::audio_buffer::AudioRingBuffer;
use super::nearby::Nearby;
use super::protocol::{
    pc_hostname, ControlPayload, DictationInfo, HelloAckPayload, PairMessage, DEFAULT_TCP_PORT,
    DEFAULT_UDP_PORT, ERROR_NOT_PAIRED, FRAME_CONTROL, FRAME_HELLO_ACK, FRAME_PAIR, FRAME_PING,
    FRAME_PONG,
};
use super::secure::{Fingerprint, SecureChannel};
use super::store::{PairingStore, Partner};
use log::{debug, info, warn};
use rustls::ServerConfig;
use serde::{Deserialize, Serialize};
use specta::Type;
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long **Pair a phone** waits for the phone, and then for the user.
pub const PAIRING_WINDOW: Duration = Duration::from_secs(120);
const PAIRING_TICK: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Usb,
    Wifi,
}

impl Transport {
    pub fn parse(s: &str) -> Self {
        if s.eq_ignore_ascii_case("usb") {
            Self::Usb
        } else {
            Self::Wifi
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Usb => "usb",
            Self::Wifi => "wifi",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RemoteMicConfig {
    pub tcp_port: u16,
    pub udp_port: u16,
}

impl Default for RemoteMicConfig {
    fn default() -> Self {
        Self {
            tcp_port: DEFAULT_TCP_PORT,
            udp_port: DEFAULT_UDP_PORT,
        }
    }
}

/// What the phone's button asks Handy to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Toggle,
    Start,
    Stop,
    /// End the running dictation, however it was started.
    Finish,
}

/// The rest of Handy, as far as the phone mic needs it.
pub trait Host: Send + Sync {
    fn trigger(&self, trigger: Trigger);
    /// [`RemoteMicHub::status`] changed. Called without any lock held.
    fn status_changed(&self, hub: &RemoteMicHub);
}

/// Which of the two apps has to be updated before they can connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum OutdatedApp {
    Phone,
    Handy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum PairingFailure {
    TimedOut,
    CancelledOnPhone,
    ConnectionLost,
    NotSaved,
}

/// What Handy's pairing dialog shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PairingStatus {
    Idle,
    /// Waiting for a phone to ask.
    Waiting,
    /// Both screens show `code`. `confirmed` once the user accepted it here.
    Comparing {
        phone_name: String,
        code: String,
        confirmed: bool,
    },
    Failed {
        reason: PairingFailure,
    },
}

/// What Handy's settings show about the phone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PhoneMicStatus {
    /// The paired phone, connected or not.
    pub phone_name: Option<String>,
    pub connected_via: Option<Transport>,
    pub outdated_app: Option<OutdatedApp>,
    /// A phone that wants to pair and waits for a click on **Pair a phone**.
    pub pair_request: Option<String>,
    /// A phone is looking for this PC, but Handy's answers don't reach it.
    pub phone_unreachable: bool,
    pub pairing: PairingStatus,
}

#[derive(Debug, Clone, Copy)]
struct Dictation {
    id: u64,
    pressed_at: Instant,
    /// The phone has already asked to end it.
    finishing: bool,
}

impl Dictation {
    fn info(self) -> DictationInfo {
        DictationInfo {
            id: self.id,
            age_ms: u64::try_from(self.pressed_at.elapsed().as_millis()).unwrap_or(u64::MAX),
        }
    }
}

/// A message for the connected phone, written by the session's own thread so
/// that neither recording nor receiving ever waits for the network.
enum Outgoing {
    Welcome(Option<Dictation>),
    DictationStart(Dictation),
    DictationStop(u64),
    SwitchToUsb,
    Ping,
    Pong(Vec<u8>),
}

impl Outgoing {
    fn send(self, channel: &SecureChannel) -> io::Result<()> {
        let control = |cmd: &str, id: Option<u64>, age_ms: Option<u64>| {
            channel.send_json(
                FRAME_CONTROL,
                &ControlPayload {
                    cmd: cmd.to_string(),
                    id,
                    age_ms,
                },
            )
        };
        match self {
            Self::Welcome(dictation) => channel.send_json(
                FRAME_HELLO_ACK,
                &HelloAckPayload {
                    ok: true,
                    host_name: pc_hostname(),
                    error: None,
                    dictation: dictation.map(Dictation::info),
                },
            ),
            Self::DictationStart(dictation) => {
                let info = dictation.info();
                control("dictation_start", Some(info.id), Some(info.age_ms))
            }
            Self::DictationStop(id) => control("dictation_stop", Some(id), None),
            Self::SwitchToUsb => control("switch_to_usb", None, None),
            Self::Ping => channel.send(FRAME_PING, &epoch_ms().to_be_bytes()),
            Self::Pong(timestamp) => channel.send(FRAME_PONG, &timestamp),
        }
    }
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct ActiveSession {
    id: u64,
    device_name: String,
    transport: Transport,
    muted: bool,
    channel: Arc<SecureChannel>,
    outbox: Sender<Outgoing>,
}

enum Pairing {
    Idle,
    Waiting,
    /// A phone asked and the numbers are being exchanged. It can still go
    /// away without using up the attempt.
    Exchanging,
    Comparing {
        channel: Arc<SecureChannel>,
        phone: Partner,
        code: String,
        pc_confirmed: bool,
        phone_confirmed: bool,
    },
    Failed(PairingFailure),
}

impl Pairing {
    fn is_running(&self) -> bool {
        !matches!(self, Self::Idle | Self::Failed(_))
    }
}

struct State {
    store: Option<(PairingStore, Arc<ServerConfig>)>,
    session: Option<ActiveSession>,
    next_session_id: u64,
    dictation: Option<Dictation>,
    next_dictation_id: u64,
    pairing: Pairing,
    /// Tells attempts apart, so a late event can't touch a newer one.
    pairing_attempt: u64,
    pairing_deadline: Instant,
    outdated_app: Option<OutdatedApp>,
    nearby: Nearby,
}

impl State {
    fn send(&self, message: Outgoing) {
        if let Some(session) = &self.session {
            // Fails only if the connection is already going down.
            let _ = session.outbox.send(message);
        }
    }

    fn partner(&self) -> Option<&Partner> {
        self.store.as_ref().and_then(|(store, _)| store.partner())
    }

    /// `None` while the paired phone is connected: then it's someone else's.
    fn pair_request(&self) -> Option<&str> {
        match self.session {
            Some(_) => None,
            None => self.nearby.pair_request(),
        }
    }

    fn phone_unreachable(&self) -> bool {
        self.session.is_none() && self.nearby.has_unreachable()
    }

    /// Ends the phone's connection, if there is one.
    fn drop_session(&mut self) {
        if let Some(session) = self.session.take() {
            session.channel.shutdown();
        }
    }

    /// Ends the attempt and disconnects the phone that was pairing.
    fn end_pairing(&mut self, next: Pairing) {
        if let Pairing::Comparing { channel, .. } = std::mem::replace(&mut self.pairing, next) {
            channel.shutdown();
        }
    }

    /// Saves the new partner once both sides have confirmed.
    fn finish_pairing_if_confirmed(&mut self) {
        let phone = match &self.pairing {
            Pairing::Comparing {
                phone,
                pc_confirmed: true,
                phone_confirmed: true,
                ..
            } => phone.clone(),
            _ => return,
        };
        let name = phone.name.clone();
        let saved = match self.store.as_mut() {
            Some((store, _)) => store.set_partner(Some(phone)),
            None => Err(io::Error::other("the pairing file isn't open")),
        };
        match saved {
            Ok(()) => {
                info!("remote_mic: paired with '{name}'");
                self.outdated_app = None;
                self.drop_session();
                // The connection's thread closes it, after our `confirm` is out.
                self.pairing = Pairing::Idle;
            }
            Err(e) => {
                warn!("remote_mic: couldn't save the pairing: {e}");
                self.end_pairing(Pairing::Failed(PairingFailure::NotSaved));
            }
        }
    }
}

/// Shared state of the phone mic: pairing, the phone's connection, and the
/// audio on its way to the virtual microphone.
pub struct RemoteMicHub {
    pub config: RemoteMicConfig,
    pub audio_buffer: AudioRingBuffer,
    pairing_file: PathBuf,
    host: Box<dyn Host>,
    state: Mutex<State>,
}

impl RemoteMicHub {
    pub fn new(config: RemoteMicConfig, pairing_file: PathBuf, host: Box<dyn Host>) -> Arc<Self> {
        let hub = Arc::new(Self {
            config,
            audio_buffer: AudioRingBuffer::new(),
            pairing_file,
            host,
            state: Mutex::new(State {
                store: None,
                session: None,
                next_session_id: 1,
                dictation: None,
                // Never repeats, even if Handy restarts while the phone still
                // holds audio for an earlier dictation.
                next_dictation_id: epoch_ms(),
                pairing: Pairing::Idle,
                pairing_attempt: 0,
                pairing_deadline: Instant::now(),
                outdated_app: None,
                nearby: Nearby::default(),
            }),
        });
        if let Err(e) = hub.tls_config() {
            warn!("remote_mic: couldn't open the saved pairing: {e}");
        }
        hub
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// This PC's identity, opening the pairing file if that hasn't worked yet.
    pub fn tls_config(&self) -> io::Result<(Fingerprint, Arc<ServerConfig>)> {
        self.tls_config_locked(&mut self.lock())
    }

    fn tls_config_locked(&self, state: &mut State) -> io::Result<(Fingerprint, Arc<ServerConfig>)> {
        if state.store.is_none() {
            let store = PairingStore::open(self.pairing_file.clone())?;
            let config = store.identity().server_config().map_err(io::Error::other)?;
            state.store = Some((store, config));
        }
        match &state.store {
            Some((store, config)) => Ok((store.identity().fingerprint(), Arc::clone(config))),
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }

    pub fn status(&self) -> PhoneMicStatus {
        let state = self.lock();
        PhoneMicStatus {
            phone_name: state
                .session
                .as_ref()
                .map(|s| s.device_name.clone())
                .or_else(|| state.partner().map(|p| p.name.clone())),
            connected_via: state.session.as_ref().map(|s| s.transport),
            outdated_app: state.outdated_app,
            pair_request: state.pair_request().map(str::to_string),
            phone_unreachable: state.phone_unreachable(),
            pairing: match &state.pairing {
                Pairing::Idle => PairingStatus::Idle,
                Pairing::Waiting | Pairing::Exchanging => PairingStatus::Waiting,
                Pairing::Comparing {
                    phone,
                    code,
                    pc_confirmed,
                    ..
                } => PairingStatus::Comparing {
                    phone_name: phone.name.clone(),
                    code: code.clone(),
                    confirmed: *pc_confirmed,
                },
                Pairing::Failed(reason) => PairingStatus::Failed { reason: *reason },
            },
        }
    }

    fn notify(&self) {
        self.host.status_changed(self);
    }

    pub fn trigger(&self, trigger: Trigger) {
        match trigger {
            Trigger::Toggle if !self.audio_buffer.is_burst_mode() => self.audio_buffer.arm(),
            Trigger::Start => self.audio_buffer.arm(),
            Trigger::Stop => self.audio_buffer.arm_briefly(),
            Trigger::Toggle | Trigger::Finish => {}
        }
        self.host.trigger(trigger);
    }

    // --- Phones that don't get any further --------------------------------

    /// Changes what is known about them, and reports it if the user should see
    /// something else now.
    fn update_nearby<T>(&self, update: impl FnOnce(&mut Nearby) -> T) -> T {
        let shown = |state: &State| {
            let name = state.pair_request().map(str::to_string);
            (name, state.phone_unreachable())
        };
        let (result, changed) = {
            let mut state = self.lock();
            let before = shown(&state);
            let result = update(&mut state.nearby);
            (result, shown(&state) != before)
        };
        if changed {
            self.notify();
        }
        result
    }

    /// A phone asked where this PC is. Returns whether it has just become clear
    /// that it doesn't hear the answers.
    pub fn phone_searched(&self, from: IpAddr, at: Instant) -> bool {
        self.update_nearby(|nearby| nearby.searched(from, at))
    }

    /// A phone got through to this PC, whatever comes of it.
    pub fn phone_reached(&self, from: IpAddr) {
        self.update_nearby(|nearby| nearby.connected(from));
    }

    pub fn forget_silent_phones(&self, now: Instant) {
        self.update_nearby(|nearby| nearby.expire(now));
    }

    // --- Connection -------------------------------------------------------

    /// Remembers that an app has to be updated, unless the paired phone is
    /// connected: then it's someone else's phone that is behind.
    pub fn report_outdated(&self, app: OutdatedApp) {
        {
            let mut state = self.lock();
            if state.session.is_some() || state.outdated_app == Some(app) {
                return;
            }
            state.outdated_app = Some(app);
        }
        warn!("remote_mic: refused a phone; this app has to be updated first: {app:?}");
        self.notify();
    }

    /// Makes `channel` the phone's connection, replacing any previous one
    /// without dropping queued audio, and answers its `HELLO`. Refuses every
    /// phone but the paired one.
    pub fn open_session(
        &self,
        device_name: String,
        transport: Transport,
        channel: &Arc<SecureChannel>,
    ) -> Result<u64, &'static str> {
        let (outbox, messages) = mpsc::channel();
        let id = {
            let mut state = self.lock();
            if state.partner().map(|p| p.fingerprint) != Some(channel.peer()) {
                return Err(ERROR_NOT_PAIRED);
            }
            let id = state.next_session_id;
            state.next_session_id += 1;
            state.drop_session();
            state.outdated_app = None;
            // First in the queue: a dictation that starts right now is
            // announced after it, and one running already is part of it.
            let _ = outbox.send(Outgoing::Welcome(state.dictation));
            state.session = Some(ActiveSession {
                id,
                device_name,
                transport,
                muted: false,
                channel: Arc::clone(channel),
                outbox,
            });
            id
        };

        let writer_channel = Arc::clone(channel);
        let spawned = thread::Builder::new()
            .name("remote-mic-send".to_string())
            .spawn(move || write_messages(&writer_channel, messages));
        if let Err(e) = spawned {
            warn!("remote_mic: failed to spawn send thread: {e}");
            channel.shutdown();
        }
        self.notify();
        Ok(id)
    }

    pub fn is_session_active(&self, session_id: u64) -> bool {
        self.lock()
            .session
            .as_ref()
            .is_some_and(|s| s.id == session_id)
    }

    pub fn close_session(&self, session_id: u64) -> bool {
        {
            let mut state = self.lock();
            if state.session.as_ref().is_none_or(|s| s.id != session_id) {
                return false;
            }
            state.session = None;
            // Keep what arrived right before a disconnect if a recording is
            // running or about to.
            self.audio_buffer.clear_if_idle();
        }
        self.notify();
        true
    }

    pub fn receive_audio(&self, session_id: u64, pcm: &[u8]) {
        let accept = self
            .lock()
            .session
            .as_ref()
            .is_some_and(|s| s.id == session_id && !s.muted);
        if accept {
            self.audio_buffer.push_pcm_i16le(pcm);
        }
    }

    pub fn set_muted(&self, session_id: u64, muted: bool) {
        let mut state = self.lock();
        if let Some(session) = state.session.as_mut().filter(|s| s.id == session_id) {
            session.muted = muted;
            if muted {
                self.audio_buffer.clear();
            }
        }
    }

    pub fn is_muted(&self) -> bool {
        self.lock().session.as_ref().is_some_and(|s| s.muted)
    }

    pub fn is_wifi_session_active(&self) -> bool {
        self.lock()
            .session
            .as_ref()
            .is_some_and(|s| s.transport == Transport::Wifi)
    }

    pub fn send_ping(&self) {
        self.lock().send(Outgoing::Ping);
    }

    pub fn send_pong(&self, timestamp: Vec<u8>) {
        self.lock().send(Outgoing::Pong(timestamp));
    }

    /// Asks a phone on Wi-Fi to upgrade to USB once `adb reverse` is ready.
    pub fn send_switch_to_usb(&self) {
        let state = self.lock();
        if state
            .session
            .as_ref()
            .is_some_and(|s| s.transport == Transport::Wifi)
        {
            state.send(Outgoing::SwitchToUsb);
        }
    }

    // --- Dictation --------------------------------------------------------

    /// Handy started recording from the phone mic. `pressed_at` is when the
    /// user asked for it, so the phone can include what they said since.
    pub fn recording_started(&self, pressed_at: Instant) {
        self.audio_buffer.set_recording(true);
        let mut state = self.lock();
        let dictation = Dictation {
            id: state.next_dictation_id,
            pressed_at,
            finishing: false,
        };
        state.next_dictation_id += 1;
        state.dictation = Some(dictation);
        state.send(Outgoing::DictationStart(dictation));
    }

    pub fn recording_stopped(&self) {
        self.audio_buffer.set_recording(false);
        let mut state = self.lock();
        if let Some(dictation) = state.dictation.take() {
            state.send(Outgoing::DictationStop(dictation.id));
        }
    }

    /// The phone wants to end the dictation it calls `id`. Ignored unless that
    /// one is running. Repeats are ignored too: to Handy a second request looks
    /// like the start of the next dictation.
    pub fn finish_dictation(&self, id: u64) {
        {
            let mut state = self.lock();
            match &mut state.dictation {
                Some(dictation) if dictation.id == id && !dictation.finishing => {
                    dictation.finishing = true;
                }
                _ => return,
            }
        }
        self.trigger(Trigger::Finish);
    }

    // --- Pairing ----------------------------------------------------------

    /// The user clicked **Pair a phone**.
    pub fn start_pairing(self: &Arc<Self>, window: Duration) -> io::Result<()> {
        let attempt = {
            let mut state = self.lock();
            self.tls_config_locked(&mut state)?;
            state.end_pairing(Pairing::Waiting);
            state.nearby.forget_pair_request();
            state.pairing_attempt += 1;
            state.pairing_deadline = Instant::now() + window;
            state.pairing_attempt
        };
        let hub = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name("remote-mic-pairing".to_string())
            .spawn(move || {
                while hub.is_pairing(attempt) {
                    thread::sleep(PAIRING_TICK);
                    hub.expire_pairing(attempt);
                }
            });
        if let Err(e) = spawned {
            self.cancel_pairing();
            return Err(e);
        }
        info!("remote_mic: waiting for a phone to pair");
        self.notify();
        Ok(())
    }

    /// Whether this attempt is still going.
    pub fn is_pairing(&self, attempt: u64) -> bool {
        let state = self.lock();
        state.pairing_attempt == attempt && state.pairing.is_running()
    }

    fn expire_pairing(&self, attempt: u64) {
        let expired = {
            let state = self.lock();
            state.pairing_attempt == attempt && Instant::now() >= state.pairing_deadline
        };
        if expired {
            self.fail_pairing(attempt, PairingFailure::TimedOut);
        }
    }

    /// Reserves the open pairing window for one phone. Without one, the user
    /// gets to know that a phone is asking.
    pub fn claim_pairing(&self, phone_name: &str) -> Option<u64> {
        {
            let mut state = self.lock();
            if matches!(state.pairing, Pairing::Waiting) {
                state.pairing = Pairing::Exchanging;
                return Some(state.pairing_attempt);
            }
            if state.pairing.is_running() {
                return None;
            }
            if state.nearby.pair_request() != Some(phone_name) {
                info!(
                    "remote_mic: '{phone_name}' asks to pair; waiting for a click on Pair a phone"
                );
            }
        }
        self.update_nearby(|nearby| nearby.asked_to_pair(phone_name, Instant::now()));
        None
    }

    /// The phone went away before this PC revealed its number, so nothing was
    /// given away and another may try.
    pub fn release_pairing(&self, attempt: u64) {
        let mut state = self.lock();
        if state.pairing_attempt == attempt && matches!(state.pairing, Pairing::Exchanging) {
            state.pairing = Pairing::Waiting;
        }
    }

    /// Shows the code. Returns `false` if the user has cancelled meanwhile.
    pub fn compare_codes(
        &self,
        attempt: u64,
        phone: Partner,
        code: String,
        channel: &Arc<SecureChannel>,
    ) -> bool {
        {
            let mut state = self.lock();
            if state.pairing_attempt != attempt || !matches!(state.pairing, Pairing::Exchanging) {
                return false;
            }
            info!("remote_mic: comparing codes with '{}'", phone.name);
            state.pairing_deadline = Instant::now() + PAIRING_WINDOW;
            state.pairing = Pairing::Comparing {
                channel: Arc::clone(channel),
                phone,
                code,
                pc_confirmed: false,
                phone_confirmed: false,
            };
        }
        self.notify();
        true
    }

    /// The user clicked **Codes match** on the PC.
    pub fn confirm_pairing(&self) {
        let (attempt, channel) = {
            let state = self.lock();
            match &state.pairing {
                Pairing::Comparing {
                    channel,
                    pc_confirmed: false,
                    ..
                } => (state.pairing_attempt, Arc::clone(channel)),
                _ => return,
            }
        };
        // Sent before it counts, so the connection can't close without it.
        if let Err(e) = channel.send_json(FRAME_PAIR, &PairMessage::Confirm) {
            debug!("remote_mic: couldn't send the confirmation: {e}");
            self.fail_pairing(attempt, PairingFailure::ConnectionLost);
            return;
        }
        self.confirm(attempt, |pc, _| *pc = true);
    }

    /// The user tapped **Codes match** on the phone.
    pub fn phone_confirmed(&self, attempt: u64) {
        self.confirm(attempt, |_, phone| *phone = true);
    }

    fn confirm(&self, attempt: u64, mark: impl FnOnce(&mut bool, &mut bool)) {
        {
            let mut state = self.lock();
            if state.pairing_attempt != attempt {
                return;
            }
            let Pairing::Comparing {
                pc_confirmed,
                phone_confirmed,
                ..
            } = &mut state.pairing
            else {
                return;
            };
            mark(pc_confirmed, phone_confirmed);
            state.finish_pairing_if_confirmed();
        }
        self.notify();
    }

    pub fn fail_pairing(&self, attempt: u64, reason: PairingFailure) {
        {
            let mut state = self.lock();
            if state.pairing_attempt != attempt || !state.pairing.is_running() {
                return;
            }
            state.end_pairing(Pairing::Failed(reason));
        }
        info!("remote_mic: pairing failed: {reason:?}");
        self.notify();
    }

    /// The user clicked **Cancel**, or closed the message about a failure.
    pub fn cancel_pairing(&self) {
        {
            let mut state = self.lock();
            match &state.pairing {
                Pairing::Idle => return,
                // Sent with the lock held: the connection's thread closes it as
                // soon as it sees that the attempt is over.
                Pairing::Comparing { channel, .. } => {
                    let _ = channel.send_json(FRAME_PAIR, &PairMessage::Cancel);
                }
                _ => {}
            }
            state.pairing = Pairing::Idle;
        }
        info!("remote_mic: stopped pairing");
        self.notify();
    }

    /// Forgets the phone and disconnects it.
    pub fn unpair(&self) -> io::Result<()> {
        {
            let mut state = self.lock();
            if let Some((store, _)) = state.store.as_mut() {
                store.set_partner(None)?;
            }
            state.drop_session();
        }
        info!("remote_mic: unpaired the phone");
        self.notify();
        Ok(())
    }
}

fn write_messages(channel: &SecureChannel, messages: Receiver<Outgoing>) {
    for message in messages {
        if let Err(e) = message.send(channel) {
            debug!("remote_mic: sending to the phone failed: {e}");
            break;
        }
    }
    channel.shutdown();
}
