//! # aokie-plugin
//!
//! Aokie packaged as a **FormLogic Desktop plugin**: a standalone
//! process speaking JSON-RPC 2.0, newline-delimited, over stdio, per
//! `docs/FORMLOGIC_PLUGIN_CONTRACT.md` and the host-side
//! `DESKTOP_PLUGIN_SDK.md` contract (formlogic-app repo).
//!
//! Module map (fixed by the contract's extraction rules):
//!
//! * [`rpc`] — JSON-RPC framing: line parse (1 MiB cap), response /
//!   notification serialisation, error codes.
//! * [`contract`] — the canonical event/command/error-code constants;
//!   manifest.json + every emit site are test-locked to it.
//! * [`connector`] — plugin state + `connector.request` command
//!   dispatch (the `dongle.* / phone.* / call.* / sms.* / settings.*`
//!   MVP surface, incl. the dev-mode scripted call lifecycle).
//! * [`event_bridge`] — `event.emit` / `log.emit` notifications and
//!   the write-before-emit outbox coupling for essential events.
//! * [`outbox`] — the local SQLite `aokie_outbox` table (UNIQUE
//!   idempotency_key; pending → sent | failed → dead).
//! * [`config`] — JSON settings persisted under
//!   `FORMLOGIC_PLUGIN_DATA_DIR`.
//! * [`radio`] — the live Bluetooth radio: runs the real `aokie_radio`
//!   runtime on a background thread and bridges its call/SMS events +
//!   control onto the same contract as the mock (Windows-only).
//!
//! Hard rule from the SDK: **never write non-protocol output to
//! stdout** — diagnostics go to stderr or `log.emit`.
//!
//! Aokie has no speech of its own. With the `voice` feature it streams each
//! call to OAIY's voice gateway (the OAIY route), where OAIY Voice hears and
//! speaks, and cancels OAIY's voice out of the caller's audio; there are no
//! speech engines, no ONNX Runtime and no speech models to download.

#[cfg(feature = "voice")]
pub mod aec;
#[cfg(feature = "voice")]
pub mod agent;
pub mod assistance;
pub mod backend;
pub mod call_session;
pub mod command_journal;
pub mod companion_gateway;
/// The FormLogic-hosted relay carrier for [`companion_gateway`]. Voice-gated
/// because it rides `reqwest`, which only the voice build pulls in; the
/// gateway itself compiles unconditionally and falls back to the WebSocket
/// transport when this module is absent.
#[cfg(feature = "voice")]
pub mod companion_relay;
pub mod config;
pub mod connector;
pub mod consent;
pub mod contract;
pub mod duplex;
#[cfg(feature = "voice")]
pub mod endpoint_http;
pub mod event_bridge;
pub mod host_rpc;
pub mod manager_auth;
pub mod manager_pin;
pub mod outbox;
pub mod radio;
pub mod realtime;
pub mod realtime_appointment;
pub mod realtime_voice;
pub mod remote_media;
pub mod rpc;
pub mod screen;
pub mod speech_plan;
pub mod speech_wire;
pub mod conversation_policy;
mod calendar;
pub mod transfer;
#[cfg(feature = "voice")]
pub mod synth;
#[cfg(feature = "voice")]
pub mod voice;
