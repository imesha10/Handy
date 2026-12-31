//! The parts of `src-tauri/src/remote_mic` that don't need Tauri.

#[path = "../../../src-tauri/src/remote_mic/audio_buffer.rs"]
pub mod audio_buffer;
#[cfg(test)]
#[path = "../../../src-tauri/src/remote_mic/connection_tests.rs"]
mod connection_tests;
#[path = "../../../src-tauri/src/remote_mic/discovery.rs"]
pub mod discovery;
#[path = "../../../src-tauri/src/remote_mic/hub.rs"]
pub mod hub;
#[path = "../../../src-tauri/src/remote_mic/nearby.rs"]
pub mod nearby;
#[path = "../../../src-tauri/src/remote_mic/pairing.rs"]
pub mod pairing;
#[path = "../../../src-tauri/src/remote_mic/protocol.rs"]
pub mod protocol;
#[path = "../../../src-tauri/src/remote_mic/secure.rs"]
pub mod secure;
#[path = "../../../src-tauri/src/remote_mic/server.rs"]
pub mod server;
#[path = "../../../src-tauri/src/remote_mic/store.rs"]
pub mod store;
