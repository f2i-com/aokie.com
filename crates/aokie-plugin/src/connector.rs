//! Plugin state + protocol/command dispatch.
//!
//! Owns the four host-facing methods (`plugin.init`, `plugin.health`,
//! `plugin.shutdown`, `connector.request`) and the MVP connector
//! command surface from AOKIE_PLUGIN_CONTRACT.md §2. Hardware-backed
//! commands return a typed `command_failed` ("not yet wired to
//! hardware") rather than faking success; the dev/mock mode
//! (`FORMLOGIC_DEV_MODE=1`) provides a scripted call lifecycle so
//! FormLogic integration tests can run without a dongle.

use std::path::PathBuf;

use aokie_core::dongle_catalog;
use aokie_core::events::{aokie_event, aokie_turn_event, now_iso8601};
use aokie_core::redact::{validate_sms_body, validate_sms_recipient};
use serde_json::{json, Map, Value};

use crate::command_journal::{CommandJournal, Prepare as JournalPrepare};
use crate::config::{ConfigStore, PluginConfig, PreferredDongle};
use crate::event_bridge::{emit_event, Sink};
use crate::outbox::{self, Outbox};
use crate::rpc::{self, RpcMessage};

/// The only connector this plugin serves.
pub const CONNECTOR_ID: &str = "aokie";

/// Outbox DB file name inside the plugin data dir.
pub const OUTBOX_FILE: &str = "outbox.sqlite";
pub const COMMAND_JOURNAL_FILE: &str = "command-journal.sqlite3";

/// The longest `sms.send` body, in UTF-8 bytes. A text goes to the phone in
/// one Bluetooth packet (one OBEX PUT, one RFCOMM frame, one ACL packet),
/// and a dongle's ACL buffer is about 1,000 bytes of which the bMessage
/// envelope takes some 300: a longer body stalled and never went. The radio
/// also measures each text against its own dongle before it queues it.
const SMS_BODY_MAX_BYTES: usize = 600;

/// `maxDailyTexts` when unset: room for a busy day's replies and reminders,
/// a stop for a runaway loop. (The key is read at dispatch time, 1-2000; it
/// is not in SETTING_SPECS, whose list is a contract shared with FormLogic.)
const DEFAULT_MAX_DAILY_TEXTS: i64 = 200;
const RECEPTIONIST_CONFIG_KEYS: [&str; 4] = ["persona", "greeting", "aiModel", "aiEndpoint"];

/// Settings that only ever shaped Aokie's own speech (its engines, voices
/// and speech endpoints). Aokie has none now: OAIY Voice hears and speaks.
/// A saved settings file or an app may still carry them, so `settings.set`
/// accepts any value for them and they are kept, but nothing reads them.
const OWN_SPEECH_KEYS: [&str; 5] = ["ttsVoice", "ttsEngine", "ttsModelDir", "sttEndpoint", "ttsEndpoint"];

/// Settings whose values are URLs that will receive caller audio/transcripts —
/// classified via `aokie_core::url_classification` before persisting
/// (audit PRIV-001/C-16).
/// Typed connector-level error, surfaced as a JSON-RPC error with
/// `error.data = {code, message}` (connector-response.schema.json
/// codes; the plugin produces `command_failed`, `stale_call` and — for
/// a mis-routed connector id — `connector_missing`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdError {
    pub code: &'static str,
    pub message: String,
}

impl CmdError {
    pub fn failed(message: impl Into<String>) -> Self {
        CmdError {
            code: crate::contract::errors::COMMAND_FAILED,
            message: message.into(),
        }
    }

    /// A call-control command named a `callId` that is not the current
    /// call — the phone was NOT touched (contract `stale_call`; audit
    /// C-01: a stale browser tab must never control a newer call).
    pub fn stale_call(message: impl Into<String>) -> Self {
        CmdError {
            code: crate::contract::errors::STALE_CALL,
            message: message.into(),
        }
    }

    /// §9.2: the speech answers an OLDER caller turn in the SAME call — the
    /// conversation moved on. Benign skip, never a fallback trigger.
    pub fn stale_turn(message: impl Into<String>) -> Self {
        CmdError {
            code: crate::contract::errors::STALE_TURN,
            message: message.into(),
        }
    }
}

/// Mock call lifecycle state (dev mode / simulated calls only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockCallState {
    Incoming,
    Active,
    Ended,
}

impl MockCallState {
    fn as_str(self) -> &'static str {
        match self {
            MockCallState::Incoming => "incoming",
            MockCallState::Active => "active",
            MockCallState::Ended => "ended",
        }
    }

    /// The canonical wire state (`contract::call_state`): the mock's
    /// internal "incoming" is the contract's "ringing".
    fn canonical(self) -> &'static str {
        match self {
            MockCallState::Incoming => crate::contract::call_state::RINGING,
            MockCallState::Active => crate::contract::call_state::ACTIVE,
            MockCallState::Ended => crate::contract::call_state::ENDED,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MockCall {
    pub correlation_id: String,
    pub caller: String,
    pub state: MockCallState,
    pub started_at: String,
    pub turns: u32,
}

#[derive(Debug, Clone)]
pub struct MockSmsMessage {
    pub id: String,
    pub direction: &'static str, // "in" | "out"
    pub body: String,
    pub at: String,
}

#[derive(Debug, Clone)]
pub struct MockSmsThread {
    pub id: String,
    pub phone: String,
    pub messages: Vec<MockSmsMessage>,
}

/// In-memory mock stores backing the phone/call/sms commands until
/// the real radio stack lands in aokie-core.
#[derive(Default)]
pub struct MockState {
    pub current_call: Option<MockCall>,
    pub sms_threads: Vec<MockSmsThread>,
}

impl MockState {
    fn thread_for(&mut self, phone: &str) -> &mut MockSmsThread {
        if let Some(idx) = self.sms_threads.iter().position(|t| t.phone == phone) {
            return &mut self.sms_threads[idx];
        }
        self.sms_threads.push(MockSmsThread {
            id: format!("thread_{}", self.sms_threads.len() + 1),
            phone: phone.to_string(),
            messages: Vec::new(),
        });
        self.sms_threads.last_mut().unwrap()
    }
}

/// The whole plugin process state.
pub struct Plugin {
    pub dev_mode: bool,
    pub data_dir: PathBuf,
    pub store: ConfigStore,
    pub outbox: Outbox,
    /// Durable acceptance/result ledger for commands that can touch the
    /// phone. A Desktop retry must not produce another physical effect.
    pub command_journal: CommandJournal,
    pub mock: MockState,
    /// The live Bluetooth radio, present in real (non-dev) mode once a
    /// dongle is available. `None` = dev/mock mode or no radio (e.g. a
    /// non-Windows build). When `Some`, the `call.* / phone.* / sms.*`
    /// handlers drive the real radio instead of the scripted mock.
    pub radio: Option<crate::radio::RadioHandle>,
    // Policy captured when this radio was started; repeated Bluetooth-only
    // setup must not be mistaken for revoking an active transcription grant.
    radio_transcription_disabled: bool,
    /// Why the last real-mode radio start failed (FL-CONN-001) — surfaced in
    /// command errors, phone.status and plugin.health so an outage is
    /// diagnosable instead of silently degrading to mock behaviour.
    pub radio_start_error: Option<String>,
    pub initialized: bool,
    pub shutdown_requested: bool,
    /// The host advertised `eventAck` at init: outboxed events await an
    /// `event.ack` before counting as delivered (audit INT-003).
    pub ack_mode: bool,
    /// Replay-thread heartbeat (audit AOK-OUTBOX-002) — None until ack mode
    /// starts the thread; 0 = failed to start; stale = stalled/dead thread.
    pub replay_heartbeat: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    /// AOK-CONSENT-001: set when the radio was NOT started because consent
    /// enforcement denied the `bluetooth` scope. Surfaced in phone.status,
    /// plugin.health and command errors so an operator sees WHY the phone is
    /// offline (vs a hardware fault). Cleared once consent is satisfied.
    pub consent_blocked: Option<String>,
    /// Plugin → Desktop request corridor (guide P1-14): shared with the
    /// stdio loop (which routes responses back) and the radio (which makes
    /// mid-call `flow.run` lookups through it).
    pub host_rpc: std::sync::Arc<crate::host_rpc::HostRpc>,
    /// Direct authenticated v2 signalling socket. It owns no PCM; native
    /// WebRTC peers bridge the radio and Companion independently.
    pub companion_gateway: Option<crate::companion_gateway::CompanionGatewayHandle>,
    /// Latest host-proofed Companion endpoint identity + approved roster.
    /// Short-lived gateway bearer/ICE material is stripped before this
    /// in-memory retry snapshot is retained. It lets an init received while
    /// consent gates the radio finish successfully and broker fresh admission
    /// once renewed consent brings the media endpoint back.
    companion_bootstrap: Option<crate::companion_gateway::CompanionBootstrap>,
    /// The host announced `ringPlan` at init: it answers `oaiy.ring.plan`, so
    /// the owner's ring policy exists and the OAIY route may offer a call
    /// `transfer_to_owner`. Replaced by every `plugin.init`.
    host_ring_plan: bool,
    /// The host announced `companionMedia` at init: it brokers the private
    /// `_companion.media.*` adapter. Without it those commands are refused.
    /// Replaced by every `plugin.init`.
    host_companion_media: bool,
    /// Databases found corrupt at start and set aside (renamed `.corrupt-…`)
    /// for fresh ones: said in plugin.health, so the reset is never silent.
    storage_quarantined: Vec<String>,
    /// Approved Companion devices in the roster the host handed over at init.
    companion_roster_devices: usize,
    /// How long a radio stopped for consent is waited for before its stop is
    /// unconfirmed ([`crate::radio::SHUTDOWN_WAIT`]; a test shortens it).
    radio_shutdown_wait: std::time::Duration,
    /// A radio that was told to stop for consent and did not confirm it, with
    /// why. Its thread may still be running, and a call may still be on it, so
    /// while it is (`initialized` stays set until the thread exits) the plugin
    /// cannot say that no call is live: see [`Plugin::unconfirmed_radio`].
    radio_left_running: Option<(crate::radio::RadioHandle, String)>,
    /// The radio's starts that did not come up (it could not open the dongle,
    /// or its thread ended) since it last did, and when the next is due: the
    /// radio is started again by [`Plugin::revive_radio`], at growing gaps.
    radio_restarts: u32,
    radio_restart_at: Option<std::time::Instant>,
    /// When the running radio was first seen initialised: the restart count
    /// starts over only once it has stayed up `RADIO_STEADY_UPTIME` (review 3
    /// #20: a radio that crashed after it initialised was restarted every
    /// 5 s).
    radio_up_since: Option<std::time::Instant>,
    /// A shutdown has begun ([`Plugin::shutdown`]): the radio is not started
    /// again behind it.
    stopping: bool,
}

impl Plugin {
    /// Build from the env Desktop provides at spawn. The outbox opens
    /// eagerly — a plugin that can't persist essential events must
    /// fail the handshake, not lose records later.
    pub fn new(dev_mode: bool, data_dir: PathBuf) -> Result<Self, String> {
        // (host_rpc is initialized in the struct literal below via Default-ish
        // construction — see the `host_rpc` field.)
        std::fs::create_dir_all(&data_dir)
            .map_err(|e| format!("cannot create data dir {}: {e}", data_dir.display()))?;
        let mut store = ConfigStore::load(&data_dir);
        // AOK-304A: seal a legacy PLAINTEXT managerPin at rest and scrub the
        // plaintext copies the recovery ladder may have left behind.
        migrate_manager_pin_at_rest(&mut store);
        // A damaged file is set aside for a fresh one (said in health) rather
        // than failing every start; a busy or unreadable one still fails it.
        let mut storage_quarantined = Vec::new();
        let (outbox, moved) = Outbox::open_or_quarantine(&data_dir.join(OUTBOX_FILE))
            .map_err(|e| format!("cannot open outbox: {e}"))?;
        storage_quarantined.extend(moved.map(|p| format!("outbox (set aside as {})", p.display())));
        let (command_journal, moved) =
            CommandJournal::open_or_quarantine(&data_dir.join(COMMAND_JOURNAL_FILE))
                .map_err(|e| format!("cannot open command journal: {e}"))?;
        storage_quarantined
            .extend(moved.map(|p| format!("command journal (set aside as {})", p.display())));
        let mut plugin = Plugin {
            dev_mode,
            data_dir,
            store,
            outbox,
            command_journal,
            mock: MockState::default(),
            radio: None,
            radio_transcription_disabled: false,
            radio_start_error: None,
            initialized: false,
            shutdown_requested: false,
            ack_mode: false,
            replay_heartbeat: None,
            consent_blocked: None,
            host_rpc: crate::host_rpc::HostRpc::new(),
            companion_gateway: None,
            companion_bootstrap: None,
            host_ring_plan: false,
            host_companion_media: false,
            storage_quarantined: Vec::new(),
            companion_roster_devices: 0,
            radio_shutdown_wait: crate::radio::SHUTDOWN_WAIT,
            radio_left_running: None,
            radio_restarts: 0,
            radio_restart_at: None,
            radio_up_since: None,
            stopping: false,
        };
        plugin.storage_quarantined = storage_quarantined;
        Ok(plugin)
    }

    /// Ephemeral instance: unique temp data dir + in-memory outbox.
    /// For unit/contract tests only — the production loop always
    /// goes through [`Plugin::new`] with the Desktop-provided dir.
    pub fn ephemeral(dev_mode: bool) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "aokie-plugin-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create ephemeral data dir");
        Plugin {
            dev_mode,
            data_dir: dir.clone(),
            store: ConfigStore::load(&dir),
            outbox: Outbox::open_in_memory().expect("in-memory outbox"),
            command_journal: CommandJournal::open_in_memory().expect("in-memory command journal"),
            mock: MockState::default(),
            radio: None,
            radio_transcription_disabled: false,
            radio_start_error: None,
            initialized: false,
            shutdown_requested: false,
            ack_mode: false,
            replay_heartbeat: None,
            consent_blocked: None,
            host_rpc: crate::host_rpc::HostRpc::new(),
            companion_gateway: None,
            companion_bootstrap: None,
            host_ring_plan: false,
            host_companion_media: false,
            storage_quarantined: Vec::new(),
            companion_roster_devices: 0,
            radio_shutdown_wait: crate::radio::SHUTDOWN_WAIT,
            radio_left_running: None,
            radio_restarts: 0,
            radio_restart_at: None,
            radio_up_since: None,
            stopping: false,
        }
    }

    /// Best-effort: bring the live radio up in real (non-dev) mode so the
    /// dongle broadcasts "Aokie AI Assistant" and incoming calls flow
    /// through. Idempotent — a running radio is left alone; dev mode keeps
    /// the scripted mock path; a start failure (no dongle / driver not
    /// bound / non-Windows) is logged and simply leaves `radio = None`.
    /// A radio whose thread has ended is no radio: it is let go first and a
    /// new one started ([`Plugin::revive_radio`] calls this again, at growing
    /// gaps, while the radio does not come up).
    pub fn ensure_radio_started(&mut self) {
        self.reap_finished_radio();
        // Realtime voice always exports raw caller/assistant PCM to the
        // configured upstream destination. Selecting it is never itself an
        // authorization: require a current verified transcription grant and
        // its exact canonical destination even when the legacy global
        // consentMode is warn/off.
        let loaded_consent = self.consent_loaded();
        if let Err(reason) = validate_realtime_voice_consent(
            &self.store.config.settings,
            loaded_consent.grant.as_ref(),
            &aokie_core::events::now_iso8601(),
        ) {
            eprintln!(
                "[aokie-plugin] radio NOT started — realtime voice consent required: {reason}"
            );
            self.block_radio_for_consent(reason);
            return;
        }
        // A loopback Desktop broker can still delegate caller data to a
        // remote processor. Recheck the COMPLETE persisted configuration at
        // every start (and even when a radio is already present): an old file,
        // an incomplete signed grant, or a restart must not bypass the same
        // effective-destination gate enforced by settings.set.
        if self.consent_mode() == crate::consent::ConsentMode::Enforce {
            let grant = loaded_consent.grant;
            if let Err(reason) =
                validate_effective_destinations(&self.store.config.settings, grant.as_ref())
            {
                eprintln!("[aokie-plugin] radio NOT started — consent required: {reason}");
                self.block_radio_for_consent(reason);
                return;
            }
        }
        let radio_was_running = self.radio.is_some();

        // AOK-CONSENT-001: the radio is the entry point to ALL sensitive
        // processing (pairing, call audio, STT, MAP/PBAP). Gate its start on
        // the `bluetooth` consent scope. In `enforce` a missing / stale /
        // unscoped grant blocks bring-up (recorded in `consent_blocked`, so
        // the phone reads "offline: consent required", not a hardware fault);
        // in the default `warn` posture it only logs + degrades health so an
        // already-deployed receptionist keeps working through the upgrade.
        match self.consent_gate(crate::consent::Scope::Bluetooth) {
            crate::consent::ConsentDecision::Deny(reason) => {
                eprintln!("[aokie-plugin] radio NOT started — consent required: {reason}");
                self.block_radio_for_consent(reason);
                return;
            }
            crate::consent::ConsentDecision::Warn(reason) => {
                eprintln!(
                    "[aokie-plugin] ⚠ consent not recorded: {reason} (consentMode=warn; set \
                     consentMode=enforce to block sensitive processing until consent is given)"
                );
                self.consent_blocked = None;
            }
            crate::consent::ConsentDecision::Allow => {
                self.consent_blocked = None;
            }
        }
        // CONSENT-001 transcription gate: `bluetooth` may be granted while
        // `transcription` is denied — calls still connect, but NO caller
        // audio may reach an STT engine. The radio's STT worker honours
        // AOKIE_STT_DISABLED at startup and drops every frame before an
        // engine (in-process or HTTP) could see it.
        match self.consent_gate(crate::consent::Scope::Transcription) {
            crate::consent::ConsentDecision::Deny(reason) => {
                std::env::set_var("AOKIE_STT_DISABLED", "1");
                eprintln!("[aokie-plugin] transcription consent denied — STT disabled: {reason}");
                if radio_was_running && !self.radio_transcription_disabled {
                    // A running worker read its STT policy at spawn. Taking it
                    // is the only fail-closed response to a re-consent grant
                    // that removes transcription while calls may be live.
                    self.block_radio_for_consent(reason);
                    return;
                }
            }
            _ => {
                std::env::set_var("AOKIE_STT_DISABLED", "0");
            }
        }
        // Unit tests run on developer/CI machines that may have a real dongle
        // attached; never grab hardware from a `cargo test` process. This
        // hardware fast path intentionally comes AFTER all policy
        // reconciliation above so tests and already-live radios cannot bypass
        // a newly narrowed grant.
        if cfg!(test) || self.dev_mode || self.radio.is_some() {
            return;
        }
        // HFP-codec override (settings.hfpCodec: "auto" | "cvsd" | "wbs").
        // Some dongles (e.g. Broadcom BCM20702) need CVSD-only — mSBC's SCO
        // path is non-functional on them. The aokie_radio runtime reads the
        // AOKIE_HFP_CODEC env var; set it (in-process, before the radio thread
        // spawns) from the setting so the desktop-spawned plugin honours it
        // without the operator having to set an env var.
        // (the environment OAIY started the process with is noted before
        // any setting writes over it)
        let _ = launch_env("AOKIE_HFP_CODEC");
        let codec = self
            .store
            .config
            .settings
            .get("hfpCodec")
            .and_then(|v| v.as_str())
            .map(|codec| codec.trim().to_ascii_lowercase())
            .filter(|codec| !codec.is_empty() && codec != "auto");
        if let Some(codec) = codec {
            std::env::set_var("AOKIE_HFP_CODEC", &codec);
            eprintln!("[aokie-plugin] hfpCodec setting → AOKIE_HFP_CODEC={codec}");
        } else {
            // Back to auto: a codec an earlier start forced must not stay
            // (the radio restarts in this process for consent and revival).
            restore_launch_env("AOKIE_HFP_CODEC");
        }

        // End-of-utterance silence (ms) the STT waits before treating the caller's
        // turn as finished — lower = snappier replies. Tunable via the
        // `sttEndpointMs` setting (150–2000; default 450). The radio reads
        // AOKIE_STT_ENDPOINT_MS at startup.
        if let Some(ms) = self
            .store
            .config
            .settings
            .get("sttEndpointMs")
            .and_then(|v| v.as_u64())
        {
            std::env::set_var("AOKIE_STT_ENDPOINT_MS", ms.to_string());
            eprintln!("[aokie-plugin] sttEndpointMs setting → AOKIE_STT_ENDPOINT_MS={ms}");
        } else {
            restore_launch_env("AOKIE_STT_ENDPOINT_MS");
        }

        // AOK-CTRL-001: call-level max-silence window (seconds of MUTUAL
        // silence before the agent checks in, then hangs up after a second
        // silent window). 0 disables; the radio clamps non-zero values to
        // 10–600 and defaults to 30 when unset.
        if let Some(secs) = self
            .store
            .config
            .settings
            .get("maxSilenceSecs")
            .and_then(|v| v.as_u64())
        {
            std::env::set_var("AOKIE_MAX_SILENCE_SECS", secs.to_string());
            eprintln!("[aokie-plugin] maxSilenceSecs setting → AOKIE_MAX_SILENCE_SECS={secs}");
        } else {
            restore_launch_env("AOKIE_MAX_SILENCE_SECS");
        }

        // Speech pacing: per-call baseline + detail speaking rates (percent)
        // and the protected-span overlap cap. The radio reads these at spawn
        // (speech_plan::PaceState::from_env / protected_max_ms_from_env).
        for (key, var) in [
            ("defaultSpeechRate", "AOKIE_SPEECH_RATE_PCT"),
            ("detailSpeechRate", "AOKIE_DETAIL_RATE_PCT"),
            ("protectedSpeechMaxMs", "AOKIE_PROTECTED_MAX_MS"),
        ] {
            if let Some(v) = self.store.config.settings.get(key).and_then(|v| v.as_u64()) {
                std::env::set_var(var, v.to_string());
                eprintln!("[aokie-plugin] {key} setting → {var}={v}");
            } else {
                restore_launch_env(var);
            }
        }

        // In-plugin real-time voice agent: when `aiReceptionist` is truthy, the
        // plugin streams the local LLM + speaks the reply itself (low latency)
        // instead of routing through a flow. `aiEndpoint` pins the LLM URL (else
        // it probes llama.cpp :8080 then ollama :11434); `persona` is the system
        // prompt. The radio reads these envs at startup.
        let ai_receptionist = self
            .store
            .config
            .settings
            .get("aiReceptionist")
            .map(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
            .unwrap_or(false);
        if ai_receptionist {
            std::env::set_var("AOKIE_AI_RECEPTIONIST", "1");
            eprintln!("[aokie-plugin] aiReceptionist ON → in-plugin streaming agent");
        } else {
            restore_launch_env("AOKIE_AI_RECEPTIONIST");
        }
        let codex_live_call_model = self
            .store
            .config
            .settings
            .get("aiEndpoint")
            .and_then(Value::as_str)
            .and_then(codex_live_call_model_for_endpoint);
        let codex_live_call_endpoint = codex_live_call_model.is_some();
        apply_endpoint_env_from_settings(
            &self.store.config.settings,
            "aiEndpoint",
            "AOKIE_AI_ENDPOINT",
        );
        let realtime_mode = self
            .store
            .config
            .settings
            .get("realtimeVoiceMode")
            .and_then(Value::as_str)
            .unwrap_or("legacy");
        if realtime_mode == "desktop_realtime" {
            std::env::set_var("AOKIE_REALTIME_VOICE_MODE", "desktop_realtime");
        } else {
            std::env::remove_var("AOKIE_REALTIME_VOICE_MODE");
        }
        apply_endpoint_env_from_settings(
            &self.store.config.settings,
            "realtimeVoiceEndpoint",
            "AOKIE_REALTIME_VOICE_ENDPOINT",
        );
        apply_endpoint_env_from_settings(
            &self.store.config.settings,
            "realtimeVoiceDestination",
            "AOKIE_REALTIME_VOICE_DESTINATION",
        );
        for (setting, env, fallback) in [
            ("realtimeVoice", "AOKIE_REALTIME_VOICE", "marin"),
            (
                "realtimeTurnDetection",
                "AOKIE_REALTIME_TURN_DETECTION",
                "server_vad",
            ),
        ] {
            let value = self
                .store
                .config
                .settings
                .get(setting)
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .unwrap_or(fallback);
            std::env::set_var(env, value);
        }
        let realtime_max_tokens = self
            .store
            .config
            .settings
            .get("realtimeMaxOutputTokens")
            .and_then(Value::as_i64)
            // 4096 is a runaway ceiling, not a length target. The old 384
            // default was proven live to truncate ordinary answers:
            // audio+text output tokens hit exactly 384 mid-reply
            // (incomplete/max_output_tokens) and the call went silent.
            .unwrap_or(4096)
            .clamp(64, 4096);
        std::env::set_var(
            "AOKIE_REALTIME_MAX_OUTPUT_TOKENS",
            realtime_max_tokens.to_string(),
        );
        // LLM model (`aiModel`); empty = auto-detect the desktop's loaded model.
        if let Some(codex_live_call_model) = codex_live_call_model {
            // The Desktop's reserved Codex live-call adapters accept the
            // ordinary OpenAI-compatible request shape, but the raw upstream
            // model is fixed. Never pass through an old local-model name.
            std::env::set_var("AOKIE_AI_MODEL", codex_live_call_model);
            eprintln!(
                "[aokie-plugin] ChatGPT via Codex selected → AOKIE_AI_MODEL={codex_live_call_model}"
            );
        } else if let Some(m) = self
            .store
            .config
            .settings
            .get("aiModel")
            .and_then(|v| v.as_str())
        {
            if !m.trim().is_empty() {
                std::env::set_var("AOKIE_AI_MODEL", m.trim());
                eprintln!(
                    "[aokie-plugin] aiModel setting → AOKIE_AI_MODEL={}",
                    m.trim()
                );
            } else {
                restore_launch_env("AOKIE_AI_MODEL");
            }
        } else {
            restore_launch_env("AOKIE_AI_MODEL");
        }
        if let Some(p) = self
            .store
            .config
            .settings
            .get("persona")
            .and_then(|v| v.as_str())
        {
            if !p.trim().is_empty() {
                std::env::set_var("AOKIE_AI_PERSONA", p.trim());
            } else {
                restore_launch_env("AOKIE_AI_PERSONA");
            }
        } else {
            restore_launch_env("AOKIE_AI_PERSONA");
        }
        // Full-duplex / barge-in: when `bargeIn` is truthy AND the agent is on,
        // Aokie keeps listening while it speaks (speexdsp echo-cancels its own
        // TTS from the mic) so the caller can talk over it and cut it short.
        // Off by default → the proven half-duplex mute path stays the norm.
        // `bargeSensitivity` tunes the cleaned-mic RMS above which the caller
        // counts as interrupting (lower = easier to interrupt; default 650).
        let barge_in = self
            .store
            .config
            .settings
            .get("bargeIn")
            .map(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
            .unwrap_or(false);
        if barge_in {
            std::env::set_var("AOKIE_BARGE_IN", "1");
            eprintln!("[aokie-plugin] bargeIn ON → full-duplex (caller can talk over Aokie)");
        } else {
            std::env::remove_var("AOKIE_BARGE_IN");
        }
        if barge_in && self.store.config.settings.get("conversationAcknowledgements")
            .and_then(serde_json::Value::as_bool).unwrap_or(false) {
            std::env::set_var("AOKIE_CONVERSATION_ACKS", "1");
        } else {
            std::env::remove_var("AOKIE_CONVERSATION_ACKS");
        }
        // sendAudio: attach the caller turn's AUDIO (base64 WAV content part)
        // to the LLM request alongside the transcript — for audio-capable
        // models (Gemma 3n / Qwen2-Audio class) served by llama-server.
        // Text-only models ignore or reject the part, so it defaults OFF.
        let send_audio_requested = self
            .store
            .config
            .settings
            .get("sendAudio")
            .map(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
            .unwrap_or(false);
        let (send_audio, _) = codex_text_only_audio_policy(
            codex_live_call_endpoint,
            send_audio_requested,
            false,
            false,
        );
        if send_audio {
            std::env::set_var("AOKIE_SEND_AUDIO", "1");
            eprintln!("[aokie-plugin] sendAudio ON → caller-turn audio rides the LLM request");
        } else {
            // A radio can be restarted in the same process, so clear a stale
            // env stamp as well as refusing the text-only Codex routes.
            std::env::remove_var("AOKIE_SEND_AUDIO");
            if send_audio_requested && codex_live_call_endpoint {
                eprintln!(
                    "[aokie-plugin] sendAudio ignored: ChatGPT via Codex live-call adapters are text-only"
                );
            }
        }
        // audioTranscript: after each caller turn, a small DETACHED request
        // asks the audio-capable model to correct the on-device STT from the
        // turn's actual audio; the corrected text rides
        // aokie.call.turn.corrected and updates the transcript record.
        // INDEPENDENT of sendAudio (2026-07-17): the radio runs the per-turn
        // audio capture whenever EITHER feature is on, so "corrections only"
        // (text-only reply model) works without attaching audio to replies.
        let audio_transcript_requested = self
            .store
            .config
            .settings
            .get("audioTranscript")
            .map(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
            .unwrap_or(false);
        let separate_audio_transcript_endpoint = self
            .store
            .config
            .settings
            .get("audioTranscriptEndpoint")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty() && !is_codex_live_call_endpoint(value));
        let (_, audio_transcript) = codex_text_only_audio_policy(
            codex_live_call_endpoint,
            false,
            audio_transcript_requested,
            separate_audio_transcript_endpoint,
        );
        if audio_transcript {
            std::env::set_var("AOKIE_AUDIO_TRANSCRIPT", "1");
            eprintln!(
                "[aokie-plugin] audioTranscript ON → the audio model corrects each caller turn's transcript"
            );
        } else {
            std::env::remove_var("AOKIE_AUDIO_TRANSCRIPT");
            if audio_transcript_requested
                && codex_live_call_endpoint
                && !separate_audio_transcript_endpoint
            {
                eprintln!(
                    "[aokie-plugin] audioTranscript ignored: the ChatGPT via Codex reply endpoint is text-only; configure a separate audio correction endpoint"
                );
            }
        }
        // Correction-lane overrides (2026-07-17 latency round): an optional
        // SEPARATE endpoint and/or model for the transcript-correction
        // requests, so a lighter audio model can own corrections while the
        // main model owns replies. Empty = the agent's own client/model.
        apply_endpoint_env_from_settings(
            &self.store.config.settings,
            "audioTranscriptEndpoint",
            "AOKIE_AUDIO_TRANSCRIPT_ENDPOINT",
        );
        match self
            .store
            .config
            .settings
            .get("audioTranscriptModel")
            .and_then(|v| v.as_str())
            .map(str::trim)
        {
            Some(m) if !m.is_empty() => {
                std::env::set_var("AOKIE_AUDIO_TRANSCRIPT_MODEL", m);
                eprintln!("[aokie-plugin] audioTranscriptModel → {m}");
            }
            _ => std::env::remove_var("AOKIE_AUDIO_TRANSCRIPT_MODEL"),
        }
        // autoConnectPhone (2026-07-17): on radio start, page the last
        // connected/bonded phone from OUR side so the receptionist line comes
        // up when the desktop app starts — no manual "Reconnect" click. The
        // page can stall if the phone's stack is mid-teardown (HARD-001), so
        // run_loop retries a few times with spacing. Default ON; env "0"
        // disables. The setting default is true (see SETTING_SPECS).
        let auto_connect = self
            .store
            .config
            .settings
            .get("autoConnectPhone")
            .map(|v| v.as_bool().unwrap_or_else(|| v.as_str() != Some("false")))
            .unwrap_or(true);
        std::env::set_var(
            "AOKIE_AUTO_CONNECT_PHONE",
            if auto_connect { "1" } else { "0" },
        );
        if auto_connect {
            eprintln!(
                "[aokie-plugin] autoConnectPhone ON → will page the last phone at radio start"
            );
        }
        // holdAndCallWaiting (Phase 4): the radio advertises HFP three-way
        // calling in BRSF and negotiates AT+CHLD=? / AT+CCWA=1 at SLC time,
        // so a second caller during an active call surfaces as a waiting
        // episode (aokie.call.waiting) instead of tearing the live session
        // down. Observe-only: no hold/switch commands are ever sent yet.
        let call_waiting = self
            .store
            .config
            .settings
            .get("holdAndCallWaiting")
            .map(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
            .unwrap_or(false);
        if call_waiting {
            std::env::set_var("AOKIE_CALL_WAITING", "1");
            eprintln!(
                "[aokie-plugin] holdAndCallWaiting ON → negotiating call waiting at the next connect (observe-only)"
            );
        } else {
            // A radio restart inside the same process must not inherit a
            // previously-armed flag once the setting is off.
            std::env::remove_var("AOKIE_CALL_WAITING");
        }
        // autoHoldQueue (Phase 4 slice 6): the automatic spoken hold juggle —
        // a second caller knocking mid-call is answered ("please hold, you're
        // next in the queue"), parked, and the first caller resumed; parked
        // callers are retrieved FIFO as calls end. Every AT+CHLD=2 outcome is
        // verified against the phone's own reporting before session state
        // moves (the raw double-swap wedged the live Pixel — z49 incident).
        // Requires holdAndCallWaiting: without the negotiated capability no
        // knock is ever seen, so the flag would be inert — refuse to arm it
        // half-configured rather than look enabled while doing nothing.
        let auto_hold_queue = self
            .store
            .config
            .settings
            .get("autoHoldQueue")
            .map(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
            .unwrap_or(false);
        if auto_hold_queue && call_waiting {
            std::env::set_var("AOKIE_AUTO_HOLD", "1");
            eprintln!(
                "[aokie-plugin] autoHoldQueue ON → automatic hold + queue juggle armed (verified swaps)"
            );
        } else {
            if auto_hold_queue {
                eprintln!(
                    "[aokie-plugin] autoHoldQueue is set but holdAndCallWaiting is OFF — the queue stays disarmed (enable call waiting first)"
                );
            }
            std::env::remove_var("AOKIE_AUTO_HOLD");
        }
        // Call screening (spec Phase 0): number rules → env, read into a
        // ScreenPolicy at radio start and on live settings.set (see below).
        apply_screening_env(&self.store.config.settings);
        // Agent-initiated hangup: when `agentHangup` is truthy AND the agent is on,
        // the receptionist ends the call itself after a completed conversation
        // (says goodbye, then AT+CHUP) so the caller doesn't have to hang up first.
        let agent_hangup = self
            .store
            .config
            .settings
            .get("agentHangup")
            .map(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
            .unwrap_or(false);
        if agent_hangup {
            std::env::set_var("AOKIE_AGENT_HANGUP", "1");
            eprintln!("[aokie-plugin] agentHangup ON → the agent hangs up when the call is done");
        } else {
            restore_launch_env("AOKIE_AGENT_HANGUP");
        }
        if let Some(rms) = self
            .store
            .config
            .settings
            .get("bargeSensitivity")
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .filter(|&v| v > 0.0)
        {
            std::env::set_var("AOKIE_BARGE_RMS", (rms as f32).to_string());
            eprintln!("[aokie-plugin] bargeSensitivity setting → AOKIE_BARGE_RMS={rms}");
        } else {
            restore_launch_env("AOKIE_BARGE_RMS");
        }
        // PAIR-001: legacy fixed-PIN ("0000") pairing is OFF unless the
        // operator deliberately enabled the compat setting. The radio warns
        // loudly whenever it's on — a fixed PIN authenticates nothing.
        let legacy_pin = self
            .store
            .config
            .settings
            .get("legacyPairingPin")
            .map(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
            .unwrap_or(false);
        std::env::set_var(
            "AOKIE_LEGACY_PAIRING_PIN",
            if legacy_pin { "1" } else { "0" },
        );
        if legacy_pin {
            eprintln!(
                "[aokie-plugin] ⚠️ legacyPairingPin ON — fixed-PIN (0000) pairing enabled for \
                 pre-SSP devices; turn it back off once the device is bonded"
            );
        }

        // Auto-answer defaults OFF (audit INT-006/C-15): a receptionist must
        // be explicitly enabled (settings.autoAnswer: true — the pack's
        // Receptionist Settings/configure flow sets it), never assumed. A
        // build with no voice output can never auto-answer — it would answer
        // the caller into silence.
        let mut auto_answer = auto_answer_from_settings(&self.store.config.settings);
        if auto_answer && !cfg!(feature = "voice") {
            eprintln!(
                "[aokie-plugin] autoAnswer disabled: this build has no voice output (voice feature not compiled)"
            );
            auto_answer = false;
        }
        if !auto_answer {
            eprintln!("[aokie-plugin] autoAnswer is OFF — calls ring through to the operator");
        }
        // Stage-2 outbound-audio diagnostic: play a chime to the caller on
        // answer to verify the SCO-OUT path reaches the phone on this dongle
        // (settings.answerTone, default off; superseded by real TTS speech).
        let answer_tone = self
            .store
            .config
            .settings
            .get("answerTone")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // Software virtual-replug at startup to fix the post-boot dead-SCO-iso
        // state (some dongles' iso endpoint is dead until re-enumerated). Set
        // settings.reenumerateHwid to the dongle's hardware id
        // (e.g. "USB\\VID_0A5C&PID_21EC"); unset = skip (safe default).
        let reenumerate_hwid = self
            .store
            .config
            .settings
            .get("reenumerateHwid")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string());
        // Spoken greeting the receptionist plays on answer (voice build).
        let greeting = greeting_from_settings(&self.store.config.settings);
        // transportMode (2026-07-19 native-Bluetooth arc): which phone-link
        // backend the radio starts — `dongle` (default, today's WinUSB stack),
        // `native` (built-in Windows Bluetooth, no driver install), `auto`
        // (the dongle whenever one is plugged in, else native).
        let transport_mode = crate::backend::TransportMode::from_setting(
            self.store.config.settings.get("transportMode"),
        );
        // Which dongle. On Windows only a dongle bound to Aokie's driver can be opened, so the first one found is
        // Aokie's. On Linux and macOS no driver marks a dongle and every USB Bluetooth controller is a candidate, a
        // laptop's own included: where one has been chosen (dongle.setPreferred), that one is opened, and if it is
        // not plugged in the radio does not start on another one instead.
        let preferred_path = match self.preferred_dongle_path() {
            Ok(path) => path,
            Err(e) => {
                eprintln!("[aokie-plugin] live radio unavailable: {e}");
                self.radio_start_error = Some(e);
                return;
            }
        };
        match crate::radio::spawn(
            self.data_dir.clone(),
            preferred_path,
            auto_answer,
            answer_tone,
            reenumerate_hwid,
            greeting,
            self.ack_mode,
            self.host_rpc.clone(),
            transport_mode,
            self.radio_start_error.clone(),
        ) {
            Ok(handle) => {
                eprintln!(
                    "[aokie-plugin] live radio starting (real mode, auto_answer={auto_answer})"
                );
                // Initial config revision for call records (AOK-CONFIG-002).
                handle.status.config_version.store(
                    self.store.config.config_version,
                    std::sync::atomic::Ordering::Relaxed,
                );
                handle
                    .remote_media()
                    .inspect(|media| media.set_remote_consent(self.remote_consent_gate()));
                self.radio_transcription_disabled = std::env::var("AOKIE_STT_DISABLED").as_deref() == Ok("1");
                self.radio = Some(handle);
                self.radio_start_error = None;
                self.apply_transfer_readiness();
                // A Companion the host approved waits for the radio's media
                // endpoint (it was deferred at init, or its gateway went with
                // a radio whose thread ended): it starts once this radio has
                // opened its dongle ([`Plugin::revive_radio`]). Started here,
                // with a dongle held or absent, it was stopped again with the
                // radio and started with the next try, for ever: admissions
                // and relay connections churned (review 3 #20).
            }
            Err(e) => {
                eprintln!("[aokie-plugin] live radio unavailable: {e}");
                self.radio_start_error = Some(e.to_string());
            }
        }
    }

    /// Let go of a radio whose thread has ended: it could not open the dongle
    /// (none plugged in yet, or the last process still held it), its outbox
    /// did not open, or its loop stopped. Its handle still answers, but no
    /// one is behind it, so the plugin must not read as having a radio. Why
    /// it ended stays in `radio_start_error`; the Companion gateway, which
    /// rode on that radio, is stopped and waits for the next one (its
    /// host-given snapshot is kept).
    fn reap_finished_radio(&mut self) {
        let Some(radio) = self.radio.as_ref() else {
            return;
        };
        if !radio
            .status
            .thread_finished
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let why = radio
            .last_error()
            .unwrap_or_else(|| "the radio thread ended".to_string());
        // It had opened its dongle, so calls and texts may have been on it.
        let ran = radio
            .status
            .dongle_ready_epoch
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0;
        eprintln!("[aokie-plugin] the radio has stopped ({why}); it will be started again");
        if let Some(gateway) = self.companion_gateway.take() {
            gateway.stop();
        }
        self.radio = None;
        self.radio_start_error = Some(why);
        // Review 3 #5 / #7: a radio thread that died (a panic, say) said
        // nothing of the call it had up, or of the texts it still held: the
        // call's record stayed open, and the texts "queued", for the life of
        // the process. They are closed now, before the next radio starts.
        if ran {
            self.close_calls_left_open("radio_restarted");
            self.fail_texts_left_open("radio_restarted");
        }
    }

    /// Start the radio again when it is not running for a reason that may
    /// pass: its thread ended (see [`Plugin::reap_finished_radio`]) or its
    /// start failed (no dongle plugged in yet, the chosen one missing). Run
    /// on every host request (the desktop's health poll comes every few
    /// seconds); a start is tried at most once per gap, the gap doubling from
    /// 5 s to 2 min while the radio does not come up, and back to the start
    /// once it has stayed up `RADIO_STEADY_UPTIME`. Not while consent holds
    /// the radio back, a stop is unconfirmed or a shutdown has begun, a driver
    /// step runs (it may be rebinding the very dongle, review 3 #20), before
    /// `plugin.init`, or in dev mode (no hardware). A radio that is up, and
    /// has opened its dongle, starts the Companion gateway the host approved.
    pub fn revive_radio(&mut self) {
        // (a helper an earlier process started is a driver step too, review 4 #19)
        self.adopt_running_driver_helper();
        let driver_step = aokie_dongle::driver_job::current().is_some_and(|job| job.is_running());
        self.revive_radio_unless(driver_step);
    }

    /// The radio's start at `plugin.init`, held back while a driver step runs
    /// (review 4 #19): it may be rebinding the very dongle. Held back, the
    /// start reads as one that may pass, so [`Plugin::revive_radio`] makes it
    /// once the step is over.
    fn start_radio_unless(&mut self, driver_step_running: bool) {
        if driver_step_running && self.radio.is_none() && !self.dev_mode {
            eprintln!("[aokie-plugin] radio start waits for the driver step that is running");
            self.radio_start_error =
                Some("waiting for the driver step that is running (it may be rebinding the dongle)".into());
            return;
        }
        self.ensure_radio_started();
    }

    /// [`Plugin::revive_radio`], told whether a driver step is running.
    fn revive_radio_unless(&mut self, driver_step_running: bool) {
        if self.dev_mode || !self.initialized || self.stopping || self.consent_blocked.is_some() {
            return;
        }
        if self.unconfirmed_radio().is_some() {
            return;
        }
        if let Some(radio) = self.radio.as_ref() {
            let finished = radio
                .status
                .thread_finished
                .load(std::sync::atomic::Ordering::Acquire);
            if !finished {
                if radio.is_initialized() {
                    let up_since = *self.radio_up_since.get_or_insert_with(std::time::Instant::now);
                    if up_since.elapsed() >= RADIO_STEADY_UPTIME {
                        self.radio_restarts = 0;
                        self.radio_restart_at = None;
                    }
                    self.try_start_configured_companion_gateway();
                }
                return;
            }
        } else if self.radio_start_error.is_none() {
            // Never asked to start (or deliberately stopped): nothing to revive.
            return;
        }
        if driver_step_running {
            return;
        }
        let now = std::time::Instant::now();
        if self.radio_restart_at.is_some_and(|at| now < at) {
            return;
        }
        self.radio_up_since = None;
        self.radio_restarts = self.radio_restarts.saturating_add(1);
        self.radio_restart_at = Some(now + radio_restart_gap(self.radio_restarts));
        eprintln!(
            "[aokie-plugin] starting the radio again (try {})",
            self.radio_restarts
        );
        self.ensure_radio_started();
    }

    /// Close the calls a previous process of this plugin left open. One that
    /// was killed or crashed with a call up never sent that call's
    /// `call.ended`, and the host's record of the call stays open with nothing
    /// to close it. The outbox says which: a `call.incoming` or
    /// `call.answered` row with no `call.ended` row under the same call id.
    /// Each gets a `call.ended` with reason `plugin_restarted`, written to
    /// the outbox for the replay to deliver once the host is ready, under the
    /// key the real one has (so the host takes one `call.ended` per call).
    /// What the outbox keeps of a call in the clear is its id and which steps
    /// it reached: the caller's number and the times are sealed in the
    /// payloads and are not opened for this, so `from` is empty and the
    /// duration unknown. (The empty number also keeps a missed-call ring-back
    /// from dialling anyone on the strength of it.) No
    /// `call.transcript.settled` follows: after-call flows read it, and
    /// without the number a manager's call could not be told from a
    /// customer's. Run once, at the first `plugin.init`, before this
    /// process's radio can start a call of its own.
    ///
    /// Nothing is written while the sealing key is not to be had: not even a
    /// quarantine row, which would hide the call from the next start's look.
    /// The calls then stay open in the outbox, and a later start closes them.
    /// Where a seal may wait on the Keychain's prompt (a Mac, Linux), longer
    /// than the host waits for this handshake, the rows are written from a
    /// thread of their own, on its own connection; which calls they close is
    /// read here, before this process's radio starts.
    /// `reason` is `plugin_restarted` at the first `plugin.init`, and
    /// `radio_restarted` when this process's radio thread died (review 3 #5).
    fn close_calls_left_open(&self, reason: &'static str) {
        let path = self.data_dir.join(OUTBOX_FILE);
        let open = match calls_left_open(&path) {
            Ok(open) => open,
            Err(e) => {
                eprintln!("[aokie-plugin] could not look for calls a previous run left open: {e}");
                return;
            }
        };
        if open.is_empty() {
            return;
        }
        let mut closes = Vec::with_capacity(open.len());
        for call in open {
            let outcome = if call.answered { "completed" } else { "missed" };
            let event = aokie_event(
                crate::contract::events::CALL_ENDED,
                &call.id,
                json!({
                    "at": now_iso8601(),
                    "reason": reason,
                    "callId": call.id,
                    "from": "",
                    "callerPhone": "",
                    "durationSeconds": 0,
                    "durationMs": 0,
                    "durationUnknown": true,
                    "outcome": outcome,
                    "direction": if call.inbound { "inbound" } else { "outbound" },
                    "configVersion": self.store.config.config_version,
                }),
            );
            closes.push((call.id, outcome, event));
        }
        if !self.outbox.seal_may_wait() {
            write_calls_left_open(&self.outbox, closes);
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("aokie-close-calls-left-open".into())
            .spawn(move || match Outbox::open(&path) {
                Ok(outbox) => write_calls_left_open(&outbox, closes),
                Err(e) => eprintln!(
                    "[aokie-plugin] the calls a previous run left open are closed at a later start: the outbox did not open ({e})"
                ),
            });
        if let Err(e) = spawned {
            eprintln!("[aokie-plugin] the calls a previous run left open are closed at a later start: {e}");
        }
    }

    /// Answer the texts a run handed to the radio that never got their
    /// outcome (review 3 #7): the process was killed or the radio thread
    /// died with them in it, and they stayed "queued" for good. The command
    /// journal says which texts went to the radio (`sms.send`, answered
    /// `queued` `via` the radio); the outbox says which have their sent or
    /// failed (the text's own, or its last attempt's definite one, review 4
    /// #4), and this process remembers what went to the host live when the
    /// outbox could not take it (review 4 #33). Each other one gets
    /// `aokie.sms.failed` with `reason` (and `outcomeUnknown`: the phone may
    /// have sent it), under the key the radio's own would have had, so the
    /// host takes one outcome a text. Written, as the calls are, only while
    /// the sealing key is to be had.
    fn fail_texts_left_open(&self, reason: &'static str) {
        let sends = match self
            .command_journal
            .completed_results("sms.send", (outbox::SENT_RETENTION_DAYS - 1) as u32)
        {
            Ok(sends) => sends,
            Err(e) => {
                eprintln!("[aokie-plugin] could not look for texts left without an outcome: {e}");
                return;
            }
        };
        let fails = texts_left_open(
            &sends,
            |id, attempt| {
                self.text_outcome(id).is_some()
                    || attempt.is_some_and(|attempt| {
                        self.outbox_or_live_has(&crate::radio::sms_attempt_failed_key(id, attempt))
                    })
            },
            reason,
        );
        if fails.is_empty() {
            return;
        }
        let path = self.data_dir.join(OUTBOX_FILE);
        if !self.outbox.seal_may_wait() {
            write_texts_left_open(&self.outbox, fails);
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("aokie-fail-texts-left-open".into())
            .spawn(move || match Outbox::open(&path) {
                Ok(outbox) => write_texts_left_open(&outbox, fails),
                Err(e) => eprintln!(
                    "[aokie-plugin] the texts left without an outcome are answered at a later start: the outbox did not open ({e})"
                ),
            });
        if let Err(e) = spawned {
            eprintln!("[aokie-plugin] the texts left without an outcome are answered at a later start: {e}");
        }
    }

    /// The path of the dongle chosen with `dongle.setPreferred`, on the systems where the radio has to be told
    /// which controller is the dongle (Linux, macOS). `Ok(None)`: none was chosen (or this is Windows, where the
    /// driver binding says which), so the first controller found is opened.
    #[cfg(all(aokie_radio, not(target_os = "windows")))]
    fn preferred_dongle_path(&self) -> Result<Option<String>, String> {
        let Some(chosen) = self.store.config.preferred_dongle.as_ref() else {
            return Ok(None);
        };
        let listed = aokie_dongle::list_usb_radios()
            .map_err(|e| format!("the USB devices could not be listed to find the chosen dongle: {e}"))?;
        match listed
            .into_iter()
            .find(|d| d.vid == chosen.vid && d.pid == chosen.pid)
        {
            Some(dongle) => Ok(Some(dongle.path)),
            None => Err(format!(
                "the chosen dongle ({:04x}:{:04x}) is not plugged in; Aokie does not open another Bluetooth controller in its place",
                chosen.vid, chosen.pid
            )),
        }
    }

    #[cfg(not(all(aokie_radio, not(target_os = "windows"))))]
    fn preferred_dongle_path(&self) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// Tell the radio whether the OAIY route may offer a call the transfer
    /// tool: the host announced `ringPlan` and at least one Companion device
    /// is approved. The radio adds the rest per call (the OAIY route, an
    /// inbound call, current consent for both scopes).
    fn apply_transfer_readiness(&self) {
        if let Some(radio) = self.radio.as_ref() {
            radio.status.transfer_ready.store(
                self.host_ring_plan && self.companion_roster_devices > 0,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    /// FL-CONN-001: in real (non-dev) mode a missing radio is an OUTAGE — the
    /// dev-mode mock twin must never answer for it. Every `call.* / phone.* /
    /// sms.*` handler calls this before its mock fallthrough, so an
    /// unavailable radio is a typed failure ("command not performed"), not a
    /// fabricated success the browser/flows would record as real.
    fn require_radio_or_dev(&self, command: &str) -> Result<(), CmdError> {
        if self.dev_mode || self.radio.is_some() {
            return Ok(());
        }
        // Consent enforcement intentionally prevents radio construction. It
        // still blocks every mutating command, but report that policy gate as
        // the cause instead of falsely diagnosing the dongle/driver. A real
        // startup failure retains the hardware error below.
        let cause = self
            .consent_blocked
            .as_deref()
            .map(|reason| format!("consent required: {reason}"))
            .unwrap_or_else(|| {
                self.radio_start_error
                    .as_deref()
                    .unwrap_or("no dongle / driver not bound / startup failed")
                    .to_string()
            });
        Err(CmdError::failed(format!(
            "{command}: the radio is not running ({cause}) — command not performed"
        )))
    }

    /// CONSENT-001: the enforcement posture from the `consentMode` setting.
    /// Production DEFAULT is `enforce`; `warn` is the explicit developer/
    /// beta override. Dev mode never enforces — it never touches real
    /// hardware or a real caller.
    fn consent_mode(&self) -> crate::consent::ConsentMode {
        self.consent_mode_for_settings(&self.store.config.settings)
    }

    /// Resolve the mode from an arbitrary complete settings bag. `settings.set`
    /// uses this on its merged prospective bag so `{aiEndpoint, consentMode:
    /// "enforce"}` cannot be evaluated under the old `warn` posture.
    fn consent_mode_for_settings(
        &self,
        settings: &Map<String, Value>,
    ) -> crate::consent::ConsentMode {
        if self.dev_mode {
            return crate::consent::ConsentMode::Off;
        }
        crate::consent::ConsentMode::from_setting(
            settings.get("consentMode").and_then(Value::as_str),
        )
    }

    /// Fail closed on a live consent-policy violation. Taking the handle and
    /// sending Shutdown prevents a running call from retaining the old LLM
    /// route while an enforce-mode configuration waits for renewed consent.
    fn block_radio_for_consent(&mut self, reason: String) -> bool {
        if let Some(gateway) = self.companion_gateway.take() {
            gateway.stop();
        }
        let stopped = if let Some(radio) = self.radio.take() {
            self.retire_radio(radio, "consent shutdown");
            true
        } else {
            false
        };
        self.consent_blocked = Some(reason);
        stopped
    }

    /// A grant's expiry is checked when the radio starts; a radio that has
    /// run past it would go on sending call audio to OAIY on a grant that no
    /// longer stands. Checked on every command (the host and the screen ask
    /// every few seconds), and acted on between calls: a call already on the
    /// line is not cut off, and the next one is not taken. Stops the radio
    /// when the expiry decides (enforce mode, or the realtime route, whose
    /// audio export is always enforced). Returns whether it stopped it.
    fn stop_radio_if_consent_expired(&mut self) -> bool {
        let Some(radio) = self.radio.as_ref() else {
            return false;
        };
        let enforced = self.consent_mode() == crate::consent::ConsentMode::Enforce
            || realtime_voice_selected(&self.store.config.settings);
        let grant = if enforced { self.consent_loaded().grant } else { None };
        // Review 3 #6: the radio is told the expiry too, and takes no new
        // call past it, whether or not anything asks the plugin anything.
        // 0 is "never expires": an expiry that cannot be read is stored as
        // passed (review 4 #20: it was stored as 0, failing open), as
        // `consent::expired` reads it.
        let expires_at = grant
            .as_ref()
            .and_then(|grant| grant.expires_at.as_deref())
            .map_or(0, |expiry| {
                crate::consent::parse_instant(expiry).map_or(1, |at| at.timestamp().max(1))
            });
        radio
            .status
            .consent_expires_at
            .store(expires_at, std::sync::atomic::Ordering::Relaxed);
        if radio.current_call_id().is_some() || radio.is_call_active() {
            return false;
        }
        let Some(grant) = grant else {
            return false;
        };
        if !crate::consent::expired(&grant, &aokie_core::events::now_iso8601()) {
            return false;
        }
        let reason = format!(
            "consent expired at {} — re-consent needed",
            grant.expires_at.as_deref().unwrap_or("")
        );
        eprintln!("[aokie-plugin] radio stopped between calls: {reason}");
        self.block_radio_for_consent(reason)
    }

    /// Stop a radio taken out of service for consent and wait for it to say it
    /// has. A radio that does not say so within the wait may still be running,
    /// and a call may still be on it: it is remembered, so the reads that say
    /// whether a call is live do not answer "none" for it.
    fn retire_radio(&mut self, radio: crate::radio::RadioHandle, what: &str) {
        if let Err(error) = radio.shutdown_within(self.radio_shutdown_wait) {
            eprintln!("[aokie-plugin] {what} did not confirm cleanly: {error}");
            self.radio_left_running = Some((radio, error));
        }
    }

    /// Why this plugin cannot say that no call is live, when a radio it stopped
    /// for consent never confirmed it stopped and has not exited since (its
    /// thread clears `initialized` as it ends; a radio that was never
    /// initialised holds no call, as `plugin.shutdown` already reasons).
    fn unconfirmed_radio(&self) -> Option<&str> {
        self.radio_left_running
            .as_ref()
            .filter(|(radio, _)| radio.is_initialized())
            .map(|(_, why)| why.as_str())
    }

    /// The typed answer of a read that asks whether a call is live while the
    /// radio's stop is unconfirmed: it cannot tell, and says so, as an error.
    /// OAIY's update check reads that as "cannot tell" and holds the update
    /// back (it names stopping this plugin as the way out); an empty answer
    /// would read as "no call" and let it restart the desktop, or install,
    /// over a call that may still be on the radio.
    fn unconfirmed_radio_error(&self, command: &str) -> Option<CmdError> {
        self.unconfirmed_radio().map(|why| {
            CmdError::failed(format!(
                "{command}: cannot say whether a call is live: the radio was stopped for consent and has not confirmed it stopped ({why}), so a call may still be on it"
            ))
        })
    }

    /// Human re-consent can take far longer than the admission bearer/ICE
    /// lifetime. Retain only durable endpoint identity + approved roster;
    /// identity-only gateway startup brokers fresh short-lived admission
    /// material through host_rpc instead of replaying stale credentials.
    fn identity_only_companion_bootstrap(
        mut bootstrap: crate::companion_gateway::CompanionBootstrap,
    ) -> crate::companion_gateway::CompanionBootstrap {
        bootstrap.gateway_url = None;
        bootstrap.access_token = None;
        bootstrap.app_id = None;
        bootstrap.ice_servers.clear();
        bootstrap.relay_only = false;
        bootstrap
    }

    /// Start the most recently host-provided Companion trust snapshot once a
    /// consent-gated radio/media endpoint becomes available. The bootstrap is
    /// never persisted and a failed attempt leaves no signalling authority;
    /// keeping the validated in-memory snapshot permits a later safe retry.
    fn try_start_configured_companion_gateway(&mut self) {
        if self.companion_gateway.is_some() {
            return;
        }
        let (Some(bootstrap), Some(radio)) = (
            self.companion_bootstrap.clone(),
            self.radio.as_ref().cloned(),
        ) else {
            return;
        };
        match crate::companion_gateway::CompanionGatewayHandle::spawn(
            bootstrap,
            radio,
            self.host_rpc.clone(),
        ) {
            Ok(gateway) => self.companion_gateway = Some(gateway),
            Err(error) => {
                eprintln!("[aokie-plugin] deferred Companion gateway could not start: {error}")
            }
        }
    }

    /// CONSENT-001: the Desktop-provided Ed25519 verify key for consent
    /// grants (set by the parent Desktop at spawn). Present ⇒ ONLY grants
    /// signed by THIS Desktop install satisfy the gate — the per-install key
    /// is the device binding. Absent (legacy host) ⇒ plain grants accepted.
    fn consent_verify_key(&self) -> Option<String> {
        std::env::var("FORMLOGIC_CONSENT_VERIFY_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty())
    }

    /// The verified consent record (grant is `None` when nothing VALID is
    /// recorded — missing, unsigned-under-a-signing-desktop, or tampered).
    fn consent_loaded(&self) -> crate::consent::LoadedConsent {
        let key = self.consent_verify_key();
        crate::consent::load_verified(&self.data_dir, key.as_deref())
    }

    /// AOK-CONSENT-001: run the pure consent gate for `scope` against the
    /// verified grant + current mode.
    fn consent_gate(&self, scope: crate::consent::Scope) -> crate::consent::ConsentDecision {
        crate::consent::evaluate(
            self.consent_loaded().grant.as_ref(),
            crate::consent::CURRENT_CONSENT_VERSION,
            self.consent_mode(),
            scope,
            &aokie_core::events::now_iso8601(),
        )
    }

    /// AOK-CONSENT-001: refuse a sensitive command when consent enforcement
    /// denies its scope. A `Deny` (enforce mode) is a typed command failure;
    /// a `Warn` is logged but allowed. Used by the `sms.*` and pairing
    /// handlers (calls/STT are already gated by the radio not starting).
    fn check_consent(&self, command: &str, scope: crate::consent::Scope) -> Result<(), CmdError> {
        match self.consent_gate(scope) {
            crate::consent::ConsentDecision::Deny(reason) => Err(CmdError::failed(format!(
                "{command}: {reason} — enable it in FormLogic (consent required)"
            ))),
            crate::consent::ConsentDecision::Warn(reason) => {
                eprintln!("[aokie-plugin] ⚠ {command}: {reason} (consentMode=warn)");
                Ok(())
            }
            crate::consent::ConsentDecision::Allow => Ok(()),
        }
    }

    /// Whether `number` is on the block list (`blockedNumbers`): a number the
    /// line does not deal with. Read from the store, which is what the
    /// screening policy is built from.
    fn is_blocked_number(&self, number: &str) -> bool {
        self.store
            .config
            .settings
            .get("blockedNumbers")
            .and_then(Value::as_str)
            .is_some_and(|list| crate::screen::list_has(list, number))
    }

    /// Why the allowed list keeps `number` from being dealt with by `key`
    /// (`textsAllowedOnly` for texts, `callsAllowedOnly` for calls): None
    /// while that switch is off, or the number is on `allowedNumbers`.
    fn not_allowed_by(&self, key: &str, number: &str) -> Option<String> {
        let settings = &self.store.config.settings;
        let allowed = settings.get("allowedNumbers").and_then(Value::as_str).unwrap_or("");
        (setting_on(settings, key) && !crate::screen::list_has(allowed, number)).then(|| {
            format!("the number is not on the allowed list (allowedNumbers), and {key} is on")
        })
    }

    /// `sms.send` proper. Every refusal before the text reaches the radio (or
    /// before the dev simulator journals its `aokie.sms.sent`) is
    /// [`SmsSendError::Refused`]: the phone was never touched, so no radio
    /// event can follow. A failure after the simulated `aokie.sms.sent` was
    /// handed to the outbox is [`SmsSendError::AfterSent`]: that event may
    /// still be delivered, so it must not also be reported failed.
    fn sms_send(&mut self, payload: &Value, sink: &mut dyn Sink) -> Result<Value, SmsSendError> {
        let obj = expect_fields(payload, &["to", "body", "messageId"])?;
        let to = require_str(&obj, "to")?;
        let body = require_str(&obj, "body")?;
        let to = validate_sms_recipient(&to).map_err(CmdError::failed)?;
        let body = validate_sms_body(&body).map_err(CmdError::failed)?;
        // The dongle sends a text as one Bluetooth packet; a longer one never
        // reaches the phone (the radio refuses what does not fit its dongle,
        // this is the bound every dongle fits).
        if body.len() > SMS_BODY_MAX_BYTES {
            return Err(CmdError::failed(format!(
                "sms.send refused: the text is {} bytes and at most {SMS_BODY_MAX_BYTES} go in one message through the dongle (about {SMS_BODY_MAX_BYTES} letters, or a third of that in Chinese, Japanese or emoji) — shorten it or send it in parts",
                body.len()
            ))
            .into());
        }
        let message_id = payload
            .get("messageId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("sms_{}", uuid::Uuid::new_v4().simple()));
        if !is_safe_sms_message_id(&message_id) {
            return Err(CmdError::failed(
                "sms.send messageId must be 1..=128 safe identifier characters",
            )
            .into());
        }
        // A number on the block list is never texted, whoever asks: a flow's
        // follow-up, the calendar, an agent's reply, the website. The list is
        // who the line does not deal with, and screening only ever hung up on
        // their calls: every text of theirs could still be answered, and a
        // missed call of theirs texted back.
        if self.is_blocked_number(&to) {
            return Err(CmdError::failed(
                "sms.send refused: the recipient is on the blocked list (blockedNumbers), and a blocked number is not texted",
            )
            .into());
        }
        // While texts are kept to the allowed list, only its numbers are
        // texted: an answer to anyone else's text, a follow-up, a call back.
        if let Some(why) = self.not_allowed_by("textsAllowedOnly", &to) {
            return Err(CmdError::failed(format!("sms.send refused: {why}")).into());
        }
        // Nor a short code or a service number: only a person's number is
        // texted. A flow or an agent that answers every incoming text would
        // otherwise write back to a bank's code or a carrier's notice. (A
        // sender id of letters is refused above: it is not a number at all.)
        if sms_service_number(&to) {
            return Err(CmdError::failed(
                "sms.send refused: the recipient is a short code or a service number, and only a person's phone number is texted",
            )
            .into());
        }
        // AOK-CONSENT-001: sending SMS (MAP) needs the `sms` scope.
        self.check_consent("sms.send", crate::consent::Scope::Sms)?;
        if let Some(radio) = self.radio.as_ref() {
            // Review 3 #8: a text this messageId already has an outcome for
            // (a host's retry after its 30 s timeout, under a new requestId)
            // is not sent again: it is answered with that outcome, which the
            // host has, or will have, as its sent or failed event.
            if let Some(outcome) = self.text_outcome(&message_id) {
                eprintln!(
                    "[aokie-plugin] sms.send {message_id} was already {outcome} — answered with that, not sent twice"
                );
                let mut answer = json!({
                    "messageId": message_id,
                    "to": to,
                    "status": outcome,
                    "duplicate": true,
                    "via": "radio",
                });
                // A failure that is replayed is one in doubt (review 4 #4).
                if outcome == "failed" {
                    answer["outcomeUnknown"] = json!(true);
                }
                return Ok(answer);
            }
            // Nor while it is on its way (review 4 #17): the retry is the
            // same text, answered by the first one's outcome, and neither
            // sent nor counted against the daily cap. On both backends.
            if radio
                .status
                .texts_in_flight
                .lock()
                .unwrap()
                .contains_key(&message_id)
            {
                eprintln!(
                    "[aokie-plugin] sms.send {message_id} is already on its way — not sent twice"
                );
                return Ok(json!({
                    "messageId": message_id,
                    "to": to,
                    "status": "queued",
                    "duplicate": true,
                    "via": "radio",
                }));
            }
            // No phone, no text: the radio would only hold it until its
            // time ran out. Refused now, so the sender hears it at once. On
            // Windows' own stack the phone is the bonded one, known also
            // while its idle hands-free line is down (review 3 #10).
            let phone_known = radio
                .status
                .connected
                .load(std::sync::atomic::Ordering::Relaxed)
                || radio
                    .status
                    .texts_phone_known
                    .load(std::sync::atomic::Ordering::Relaxed);
            if !phone_known {
                return Err(CmdError::failed(
                    "sms.send refused: no phone is connected — the text was not sent; reconnect the phone and send it again",
                )
                .into());
            }
            // A daily cap, as call.dial has: an agent or a flow caught in a
            // loop (answering an automated sender's every text, say) stops
            // at it instead of texting all day from the owner's number.
            let max_daily = self
                .store
                .config
                .settings
                .get("maxDailyTexts")
                .and_then(Value::as_i64)
                .unwrap_or(DEFAULT_MAX_DAILY_TEXTS)
                .clamp(1, 2000) as u32;
            let (used, today) = daily_use(
                self.store.config.sms_ledger.as_ref(),
                &aokie_core::events::today_local_ymd(),
            );
            if used >= max_daily {
                return Err(CmdError::failed(format!(
                    "sms.send refused: daily text cap reached ({used}/{max_daily} today) — raise maxDailyTexts or try tomorrow"
                ))
                .into());
            }
            // Counted before it reaches the radio, as a dial is: a crash in
            // between must never under-count the cap.
            self.store.config.sms_ledger = Some(crate::config::DialLedger {
                date: today,
                count: used + 1,
            });
            self.save_config()?;
            // The runtime builds the bMessage + PushMessage; the
            // aokie.sms.sent event (with its handle) is emitted by the
            // radio thread when the AG acks the PUT. A send error means
            // the radio thread is gone and never received the control, so
            // its own `aokie.sms.failed` (radio/controls.rs) cannot follow.
            // The attempt names this try's definite failure (review 4 #4),
            // and the result keeps it for the next start's sweep.
            let attempt = aokie_core::events::occurrence_id();
            radio
                .status
                .texts_in_flight
                .lock()
                .unwrap()
                .insert(message_id.clone(), attempt.clone());
            if let Err(e) = radio.send(crate::radio::RadioControl::SendSms {
                message_id: message_id.clone(),
                to: to.clone(),
                body,
            }) {
                radio.status.texts_in_flight.lock().unwrap().remove(&message_id);
                return Err(CmdError::failed(e).into());
            }
            return Ok(json!({
                "messageId": message_id,
                "to": to,
                "status": "queued",
                "via": "radio",
                "attempt": attempt,
            }));
        }
        // Real mode with no radio: the message can NOT be sent — a
        // fabricated "queued" here is the audit's canonical fake
        // success (a caller was promised an SMS that never existed).
        self.require_radio_or_dev("sms.send")?;
        let at = now_iso8601();
        // Essential event: outboxed before emission. The
        // correlation id is the SMS handle (contract §3).
        let ev = aokie_event(
            crate::contract::events::SMS_SENT,
            &message_id,
            json!({"messageId": message_id, "to": to, "at": at, "simulated": true}),
        );
        emit_event(
            sink,
            &self.outbox,
            &ev,
            false,
            crate::event_bridge::EmitMode::for_host(
                self.ack_mode,
                self.dev_mode || crate::event_bridge::legacy_host_allowed(),
            ),
        )
        .map_err(|e| SmsSendError::AfterSent(CmdError::failed(e)))?;
        let thread = self.mock.thread_for(&to);
        thread.messages.push(MockSmsMessage {
            id: message_id.clone(),
            direction: "out",
            body,
            at,
        });
        Ok(json!({"messageId": message_id, "status": "queued", "simulated": true}))
    }

    /// The outcome a text already has, by its messageId: `"sent"` or
    /// `"failed"` when the radio's `aokie.sms.sent`, or its `aokie.sms.failed`
    /// in doubt (`outcomeUnknown`), is in the outbox (review 3 #8), or went
    /// to the host live when the outbox could not take it (review 4 #33). A
    /// definite failure is not one (review 4 #4): it is keyed per attempt,
    /// as a refusal is per refusal, and the text may be sent again under its
    /// id.
    fn text_outcome(&self, message_id: &str) -> Option<&'static str> {
        [
            (crate::contract::events::SMS_SENT, "sent"),
            (crate::contract::events::SMS_FAILED, "failed"),
        ]
        .into_iter()
        .find(|(name, _)| {
            let key = aokie_core::events::aokie_idempotency_key(
                message_id,
                aokie_core::events::step_for_event_name(name),
            );
            self.outbox_or_live_has(&key)
        })
        .map(|(_, outcome)| outcome)
    }

    /// Whether the event keyed `key` is in the outbox, or went to the host
    /// live without a row ([`crate::event_bridge::emitted_live_only`]).
    fn outbox_or_live_has(&self, key: &str) -> bool {
        matches!(self.outbox.status_of(key), Ok(Some(_)))
            || crate::event_bridge::emitted_live_only(key)
    }

    /// The acknowledgement of a REFUSED `sms.send`: `aokie.sms.failed` with
    /// the radio failure's data shape (`messageId`, `to`, `reason`, `at`) plus
    /// `refused: true`, through the same essential outbox path. Its key is a
    /// per-refusal occurrence (`aokie:<messageId>:sms.failed.<occ>:v1`): a
    /// refused send can be retried under the same messageId (the command
    /// journal abandons a refusal), and neither a second refusal nor a later
    /// radio failure of an accepted retry may collide with it. An emission
    /// problem is logged, never allowed to replace the refusal itself.
    fn emit_sms_refused(
        &self,
        message_id: &str,
        payload: &Value,
        err: &CmdError,
        sink: &mut dyn Sink,
    ) {
        let to = sms_recipient_as_given(payload);
        let ev = aokie_core::events::aokie_event_occurrence(
            crate::contract::events::SMS_FAILED,
            message_id,
            &aokie_core::events::occurrence_id(),
            json!({
                "messageId": message_id,
                "to": to,
                "reason": err.message,
                "at": now_iso8601(),
                "refused": true,
            }),
        );
        if let Err(e) = emit_event(
            sink,
            &self.outbox,
            &ev,
            false,
            crate::event_bridge::EmitMode::for_host(
                self.ack_mode,
                self.dev_mode || crate::event_bridge::legacy_host_allowed(),
            ),
        ) {
            eprintln!("[aokie-plugin] sms.send refusal acknowledgement for {message_id}: {e}");
        }
    }

    /// AOK-CONSENT-001 `consent.get`: the recorded grant (or null), the
    /// required version, the current enforcement mode, and the live gate
    /// decision for the bluetooth scope — so FormLogic can show consent
    /// status and whether sensitive processing is currently permitted.
    fn consent_get(&self) -> Result<Value, CmdError> {
        let loaded = self.consent_loaded();
        let mode = self.consent_mode();
        let decision = crate::consent::evaluate(
            loaded.grant.as_ref(),
            crate::consent::CURRENT_CONSENT_VERSION,
            mode,
            crate::consent::Scope::Bluetooth,
            &aokie_core::events::now_iso8601(),
        );
        Ok(json!({
            "grant": loaded.grant,
            "signed": loaded.signed,
            "note": loaded.note,
            "requiredVersion": crate::consent::CURRENT_CONSENT_VERSION,
            "mode": mode.as_str(),
            "signatureRequired": self.consent_verify_key().is_some(),
            "bluetooth": { "allowed": !decision.is_denied(), "reason": decision.reason() },
            "remotePolicy": self.remote_consent_gate(),
            "blocked": self.consent_blocked,
            // Where the saved settings send call data, as this plugin reads
            // them (the screen's own reading once missed two of the four
            // Codex routes and one of the two Desktop ports), and whether the
            // recorded grant covers them: the Consent screen shows and grants
            // exactly these.
            "destinations": effective_destinations(&self.store.config.settings),
            "destinationsCovered": validate_effective_destinations(
                &self.store.config.settings,
                loaded.grant.as_ref(),
            )
            .is_ok(),
        }))
    }

    fn validate_candidate_consent_destinations(
        &mut self,
        grant: &crate::consent::ConsentGrant,
        signed: bool,
    ) -> Result<(), CmdError> {
        let Err(reason) = validate_effective_destinations(&self.store.config.settings, Some(grant))
        else {
            return Ok(());
        };

        // Rejecting a narrower candidate leaves the prior durable grant in
        // place. If that prior grant already fails the current enforce-mode
        // configuration (for example after upgrading an old unsafe file), do
        // not let a live radio survive merely because consent.set returned an
        // error before ensure_radio_started was reached.
        if self.consent_mode() == crate::consent::ConsentMode::Enforce {
            let current = self.consent_loaded().grant;
            if let Err(current_reason) =
                validate_effective_destinations(&self.store.config.settings, current.as_ref())
            {
                self.block_radio_for_consent(current_reason);
            }
        }
        Err(CmdError::failed(format!(
            "consent.set: {}grant does not cover the current configuration — {reason}",
            if signed { "signed " } else { "" }
        )))
    }

    /// AOK-CONSENT-001 `consent.set`: record a consent grant issued by
    /// FormLogic (the operator accepted the wizard). `accepted_at` is stamped
    /// by the plugin, not trusted from the wire. Once recorded, the radio is
    /// (re)started if consent had blocked it.
    fn consent_set(&mut self, payload: &Value) -> Result<Value, CmdError> {
        let obj = payload
            .as_object()
            .ok_or_else(|| CmdError::failed("consent.set requires an object body"))?;

        // CONSENT-001 signed path: a Desktop that provisioned a verify key
        // REQUIRES a signed envelope — verify it, then persist the signed
        // bytes VERBATIM (the gate re-verifies from disk on every check, so
        // file tampering breaks the signature).
        if let Some(key) = self.consent_verify_key() {
            let envelope_val = obj.get("envelope").ok_or_else(|| {
                CmdError::failed(
                    "consent.set: this Desktop signs consent grants — send {envelope: <signed grant>} \
                     (issued by the Desktop consent wizard), not a plain grant",
                )
            })?;
            let envelope: crate::consent::SignedConsent =
                serde_json::from_value(envelope_val.clone())
                    .map_err(|e| CmdError::failed(format!("consent.set invalid envelope: {e}")))?;
            let grant = crate::consent::verify_envelope(&envelope, &key)
                .map_err(|e| CmdError::failed(format!("consent.set: {e}")))?;
            // A signature proves who issued a grant, not that it is the
            // newest: an older envelope sent again (a wider grant the
            // operator has since narrowed, or one from before a revoke) must
            // not replace the one on record.
            let stored = self.consent_loaded().grant;
            if let Some(why) = crate::consent::replay_refusal(
                &grant,
                stored.as_ref(),
                crate::consent::floor(&self.data_dir),
            ) {
                return Err(CmdError::failed(format!("consent.set refused: {why}")));
            }
            self.validate_candidate_consent_destinations(&grant, true)?;
            crate::consent::save_signed(&self.data_dir, &envelope).map_err(CmdError::failed)?;
            self.enforce_recorded_consent_saved();
            self.consent_blocked = None;
            self.ensure_radio_started();
            self.try_start_configured_companion_gateway();
            self.sync_remote_consent();
            return Ok(json!({
                "recorded": true,
                "signed": true,
                "version": grant.version,
                "acceptedAt": grant.accepted_at,
                "expiresAt": grant.expires_at,
                "mode": self.consent_mode().as_str(),
                "radioStarted": self.radio.is_some(),
                "blocked": self.consent_blocked,
            }));
        }

        // Legacy unsigned path (host without a signing key).
        let scopes: crate::consent::ConsentScopes =
            serde_json::from_value(obj.get("scopes").cloned().unwrap_or_else(|| json!({})))
                .map_err(|e| CmdError::failed(format!("consent.set invalid scopes: {e}")))?;
        let version = obj
            .get("version")
            .and_then(Value::as_u64)
            .map(|v| v as u32)
            .unwrap_or(crate::consent::CURRENT_CONSENT_VERSION);
        let accepted_by = obj
            .get("acceptedBy")
            .and_then(Value::as_str)
            .map(str::to_string);
        let signature = obj
            .get("signature")
            .and_then(Value::as_str)
            .map(str::to_string);
        let grant = crate::consent::ConsentGrant {
            version,
            scopes,
            accepted_at: String::new(), // stamped by save()
            accepted_by,
            expires_at: None,
            signature,
        };
        self.validate_candidate_consent_destinations(&grant, false)?;
        let saved = crate::consent::save(&self.data_dir, grant).map_err(CmdError::failed)?;
        self.enforce_recorded_consent_saved();
        // Consent may now be satisfied — clear the block and try to bring the
        // radio up (idempotent; a no-op if it's already running or unavailable).
        self.consent_blocked = None;
        self.ensure_radio_started();
        self.try_start_configured_companion_gateway();
        self.sync_remote_consent();
        Ok(json!({
            "recorded": true,
            "version": saved.version,
            "acceptedAt": saved.accepted_at,
            "expiresAt": saved.expires_at,
            "mode": self.consent_mode().as_str(),
            "radioStarted": self.radio.is_some(),
            "blocked": self.consent_blocked,
        }))
    }

    /// Consent recorded or revoked on this computer is enforced from then on
    /// (review 4 #22): a `warn` or `off` set before any was recorded (the
    /// pre-consent override `settings.set` allows) outlived both, and set the
    /// operator's recorded choices aside. Dev mode never enforces. Changes
    /// the setting only; whether it changed it.
    fn enforce_recorded_consent(&mut self) -> bool {
        let set = crate::consent::ConsentMode::from_setting(
            self.store.config.settings.get("consentMode").and_then(Value::as_str),
        );
        if self.dev_mode || set == crate::consent::ConsentMode::Enforce {
            return false;
        }
        eprintln!(
            "[aokie-plugin] consent recorded on this computer — consentMode {} is set back to enforce",
            set.as_str()
        );
        self.store
            .config
            .settings
            .insert("consentMode".to_string(), json!("enforce"));
        self.store.config.config_version += 1;
        true
    }

    /// [`Plugin::enforce_recorded_consent`], saved (best-effort: the setting
    /// holds for this process either way).
    fn enforce_recorded_consent_saved(&mut self) {
        if self.enforce_recorded_consent() {
            if let Err(e) = self.save_config() {
                eprintln!("[aokie-plugin] consentMode enforce was not saved: {}", e.message);
            }
        }
    }

    /// AOK-CONSENT-001 `consent.revoke`: delete the grant and IMMEDIATELY
    /// stop sensitive work — disable auto-answer and stop the radio — without
    /// a plugin restart. Applies regardless of mode (revoking is an explicit
    /// operator action, not a policy toggle).
    fn consent_revoke(&mut self) -> Result<Value, CmdError> {
        // Stop first, then forget: the Companion gateway and the radio go
        // (and the block is set) before anything is written, so a write that
        // fails below can never leave the grant gone while calls, captions
        // or a takeover still run on it.
        if let Some(gateway) = self.companion_gateway.take() {
            gateway.stop();
        }
        let radio_stopped = if let Some(radio) = self.radio.take() {
            self.retire_radio(radio, "consent-revoke shutdown");
            true
        } else {
            false
        };
        self.consent_blocked = Some("consent was revoked".to_string());
        crate::consent::revoke(&self.data_dir).map_err(CmdError::failed)?;
        // Auto-answer off so a phone that reconnects is not answered after a
        // restart; persisted best-effort (the radio is already stopped and
        // the grant gone, which is what the revoke is). Consent is enforced
        // from here on (review 4 #22).
        self.enforce_recorded_consent();
        self.store
            .config
            .settings
            .insert("autoAnswer".to_string(), json!(false));
        self.store.config.config_version += 1;
        let auto_answer_saved = match self.save_config() {
            Ok(()) => true,
            Err(e) => {
                eprintln!(
                    "[aokie-plugin] consent revoked, but auto-answer off was not saved: {}",
                    e.message
                );
                false
            }
        };
        eprintln!("[aokie-plugin] consent revoked — auto-answer disabled, radio stopped");
        Ok(json!({
            "revoked": true,
            "radioStopped": radio_stopped,
            "autoAnswerDisabled": true,
            "autoAnswerSaved": auto_answer_saved,
        }))
    }

    /// Stop what a shutdown stops: the Companion gateway, then the radio,
    /// which settles what it holds (every pending transcript barrier is
    /// forced and written to the outbox) and closes the dongle, and then,
    /// off Windows, the radio thread is waited for: the dongle goes back to
    /// the system's own Bluetooth driver only when its USB transport has
    /// closed, and a process that exits first leaves it with no driver until
    /// it is replugged. Every way the process ends comes here: the
    /// `plugin.shutdown` request or notification, stdin closing, stdout
    /// breaking, SIGTERM (`main.rs`). `Err` when a radio that was up did not
    /// confirm within `radio_wait`: it may still hold a settlement, and the
    /// caller says so (a never-initialised radio holds none and does not
    /// count). The next start closes any call left open
    /// ([`Plugin::close_calls_left_open`]).
    pub fn shutdown(
        &mut self,
        radio_wait: std::time::Duration,
        thread_wait: std::time::Duration,
    ) -> Result<(), String> {
        let _ = &thread_wait;
        self.stopping = true;
        if let Some(gateway) = self.companion_gateway.take() {
            gateway.stop();
        }
        if let Some(radio) = self.radio.as_ref() {
            if let Err(error) = radio.shutdown_within(radio_wait) {
                if radio.is_initialized() {
                    return Err(error);
                }
            }
            #[cfg(all(aokie_radio, not(target_os = "windows")))]
            if !radio.wait_thread_finished(thread_wait) {
                eprintln!(
                    "[aokie-plugin] the radio thread had not finished closing the dongle after {:.1} s; exiting all the same",
                    thread_wait.as_secs_f64()
                );
            }
        }
        self.shutdown_requested = true;
        Ok(())
    }

    /// Handle one parsed protocol message. Returns the response line
    /// for requests, `None` for notifications (which get no answer).
    pub fn handle_rpc(&mut self, msg: RpcMessage, sink: &mut dyn Sink) -> Option<String> {
        let Some(id) = msg.id.clone() else {
            // Notifications get no answer, but `event.ack` IS processed: the
            // host durably received an outboxed event — mark it delivered
            // (audit INT-003; until then the replay thread keeps re-sending).
            //
            // Audit AK-05: an ack only means something on an INITIALIZED
            // session that NEGOTIATED ack mode — a stray pre-init line, or a
            // session that never enabled acks, must not rewrite outbox state.
            // Keys are shape-checked, and refused/unknown acks (terminal
            // dead/quarantined rows, keys we never emitted) change zero rows
            // and are logged instead of silently masking undelivered events.
            if msg.method == "event.ack" {
                if !self.initialized || !self.ack_mode {
                    eprintln!(
                        "[aokie-plugin] event.ack ignored: session {} (audit AK-05)",
                        if self.initialized { "did not negotiate ack mode" } else { "is not initialized" }
                    );
                    return None;
                }
                if let Some(key) = msg.params.get("idempotencyKey").and_then(Value::as_str) {
                    if key.is_empty() || key.len() > 256 || key.chars().any(char::is_control) {
                        eprintln!("[aokie-plugin] event.ack ignored: malformed idempotency key");
                        return None;
                    }
                    match self.outbox.mark_sent(key) {
                        Ok(outbox::AckOutcome::Marked) | Ok(outbox::AckOutcome::AlreadySent) => {}
                        Ok(outbox::AckOutcome::RefusedTerminal) => eprintln!(
                            "[aokie-plugin] event.ack for {key} refused: the row is terminal (dead/quarantined) — not rewritten (audit AK-05)"
                        ),
                        Ok(outbox::AckOutcome::Unknown) => eprintln!(
                            "[aokie-plugin] event.ack for {key} ignored: no such outbox row (audit AK-05)"
                        ),
                        Err(e) => {
                            eprintln!("[aokie-plugin] event.ack for {key} failed to persist: {e}");
                        }
                    }
                }
            }
            // OAIY Desktop sends `plugin.shutdown` as a notification, gives
            // the plugin its grace (5 s), then closes stdin and kills it.
            // There is no one to answer, so the plugin stops within that
            // grace and exits whether or not the radio confirmed.
            if msg.method == "plugin.shutdown" {
                if let Err(error) = self.shutdown(HOST_GRACE_RADIO_WAIT, HOST_GRACE_THREAD_WAIT) {
                    eprintln!("[aokie-plugin] plugin.shutdown: {error}; exiting all the same");
                }
                self.shutdown_requested = true;
            }
            return None;
        };
        match msg.method.as_str() {
            "plugin.init" => Some(self.handle_init(&id, &msg.params)),
            "plugin.health" => {
                // Review 3 #6: OAIY's health poll is what comes when no
                // screen is open: an expired consent grant stops the radio
                // here too (between calls), as on every command.
                self.stop_radio_if_consent_expired();
                self.revive_radio();
                Some(rpc::success_line(&id, self.build_health()))
            }
            "plugin.shutdown" => {
                // Do not tell `main` to exit while a live radio still owns an
                // unflushed transcript settlement: the host hears so and may
                // ask again.
                if let Err(error) =
                    self.shutdown(crate::radio::SHUTDOWN_WAIT, std::time::Duration::from_secs(5))
                {
                    return Some(rpc::error_line(
                        Some(&id),
                        rpc::COMMAND_ERROR,
                        "the radio could not complete graceful shutdown",
                        Some(json!({
                            "code": "shutdown_timeout",
                            "message": error,
                        })),
                    ));
                }
                Some(rpc::success_line(&id, json!({"ok": true})))
            }
            "connector.request" => Some(self.handle_connector_request(&id, &msg.params, sink)),
            _ => Some(rpc::error_line(
                Some(&id),
                rpc::METHOD_NOT_FOUND,
                &format!("method not found: {}", msg.method),
                None,
            )),
        }
    }

    fn handle_init(&mut self, id: &Value, params: &Value) -> String {
        // Re-init replaces (or removes) the complete host-provided trust
        // snapshot. Stop the old gateway before parsing anything so a
        // malformed, revoked or otherwise unusable replacement can never
        // leave a previously-authorised remote path running.
        if let Some(existing) = self.companion_gateway.take() {
            existing.stop();
        }
        self.companion_bootstrap = None;
        let mut companion_bootstrap = None;
        // Re-init replaces what the host said about itself and its roster.
        let mut ring_plan = false;
        let mut companion_media = false;
        let mut roster_devices = 0usize;
        // {desktopVersion, pluginApiVersion, dataDir, devMode} — all
        // advisory except dataDir (re-roots storage) and devMode.
        if let Some(obj) = params.as_object() {
            if let Some(api) = obj.get("pluginApiVersion").and_then(Value::as_i64) {
                if api != 1 {
                    return rpc::error_line(
                        Some(id),
                        rpc::INVALID_PARAMS,
                        &format!("unsupported pluginApiVersion {api} (plugin speaks 1)"),
                        None,
                    );
                }
            }
            if let Some(dir) = obj.get("dataDir").and_then(Value::as_str) {
                let dir = PathBuf::from(dir);
                if dir != self.data_dir {
                    match Self::new(self.dev_mode, dir) {
                        Ok(rerooted) => {
                            self.data_dir = rerooted.data_dir;
                            self.store = rerooted.store;
                            self.outbox = rerooted.outbox;
                            self.command_journal = rerooted.command_journal;
                        }
                        Err(e) => {
                            return rpc::error_line(
                                Some(id),
                                rpc::INVALID_PARAMS,
                                &format!("dataDir unusable: {e}"),
                                None,
                            )
                        }
                    }
                }
            }
            if let Some(dev) = obj.get("devMode").and_then(Value::as_bool) {
                self.dev_mode = self.dev_mode || dev;
            }
            if let Some(value) = obj.get("privateBootstrap") {
                if !value.is_null() {
                    match crate::companion_gateway::CompanionBootstrap::parse(value) {
                        Ok(bootstrap) => {
                            roster_devices = bootstrap.approved_mobile_roster.keys.len();
                            companion_bootstrap = Some(bootstrap)
                        }
                        Err(error) => {
                            return rpc::error_line(Some(id), rpc::INVALID_PARAMS, &error, None)
                        }
                    }
                }
            }
            // Host feature negotiation (audit INT-003): `eventAck` = the host
            // durably journals every event.emit and confirms with an
            // `event.ack` notification. Outboxed events then stay pending
            // until acknowledged, and a replay thread re-delivers anything
            // unacknowledged — crash-safe, at-least-once, deduped by the
            // host on idempotencyKey. Hosts without the feature keep the
            // legacy write-marks-sent behaviour.
            let ack = obj
                .get("features")
                .and_then(Value::as_array)
                .is_some_and(|f| f.iter().any(|v| v.as_str() == Some("eventAck")));
            // `ringPlan`: the host answers `oaiy.ring.plan` and `oaiy.ring.opened`
            // (the owner's ring policy). Without it the OAIY route is never
            // offered the transfer tool.
            ring_plan = obj
                .get("features")
                .and_then(Value::as_array)
                .is_some_and(|f| f.iter().any(|v| v.as_str() == Some("ringPlan")));
            // `companionMedia`: the host brokers the private `_companion.media.*`
            // adapter (connector.request refuses it otherwise).
            companion_media = obj
                .get("features")
                .and_then(Value::as_array)
                .is_some_and(|f| f.iter().any(|v| v.as_str() == Some("companionMedia")));
            if ack && !self.ack_mode {
                self.ack_mode = true;
                // The replay thread writes real protocol lines to stdout —
                // unit tests exercise `replay_once` directly instead.
                if !cfg!(test) {
                    self.replay_heartbeat = Some(crate::event_bridge::spawn_replay_thread(
                        self.data_dir.join(OUTBOX_FILE),
                    ));
                }
                eprintln!("[aokie-plugin] host supports eventAck — durable delivery on");
            }
        }
        let first_init = !self.initialized;
        self.initialized = true;
        self.host_ring_plan = ring_plan;
        self.host_companion_media = companion_media;
        self.companion_roster_devices = roster_devices;
        // Calls the last process left open (it was killed, or crashed, with a
        // call up) are closed now, before this process's radio can start one.
        if first_init && self.radio.is_none() {
            self.close_calls_left_open("plugin_restarted");
            // And the texts it handed to the radio that never got their sent
            // or failed (review 3 #7).
            self.fail_texts_left_open("plugin_restarted");
        }
        // Arm the live radio at handshake time (real mode) so a call ringing
        // before any command still reaches the flow. Non-blocking: init
        // status surfaces asynchronously via aokie.dongle.ready / hardware.error.
        // A driver helper the last process started may still be rebinding the
        // dongle (review 4 #19): it is taken up as the driver step first, and
        // the radio waits for it.
        self.adopt_running_driver_helper();
        let driver_step = aokie_dongle::driver_job::current().is_some_and(|job| job.is_running());
        self.start_radio_unless(driver_step);
        self.apply_transfer_readiness();
        // The Desktop deliberately omits this private, host-proofed material
        // until at least one Companion is approved. Absence is therefore a
        // valid local-radio configuration, not permission to discover or
        // fabricate a weaker endpoint identity. A later plugin restart after
        // enrollment supplies the complete bootstrap and takes this explicit
        // start path.
        let companion_status = match companion_bootstrap {
            None => Value::Null,
            Some(bootstrap) => {
                // Retain only the validated, host-provided in-memory snapshot.
                // A consent block is an expected inert configuration, not a
                // malformed bootstrap and therefore not a protocol-fatal init
                // error. Once consent starts the radio, consent.set consumes
                // this snapshot through try_start_configured_companion_gateway.
                self.companion_bootstrap =
                    Some(Self::identity_only_companion_bootstrap(bootstrap.clone()));
                if let Some(radio) = self.radio.as_ref().cloned() {
                    match crate::companion_gateway::CompanionGatewayHandle::spawn(
                        bootstrap,
                        radio,
                        self.host_rpc.clone(),
                    ) {
                        Ok(gateway) => {
                            let status = gateway.status();
                            self.companion_gateway = Some(gateway);
                            serde_json::to_value(status).unwrap_or(Value::Null)
                        }
                        Err(error) => {
                            self.companion_bootstrap = None;
                            return rpc::error_line(
                                Some(id),
                                rpc::INVALID_PARAMS,
                                &format!("Companion gateway could not start: {error}"),
                                None,
                            );
                        }
                    }
                } else if let Some(reason) = self.consent_blocked.clone() {
                    json!({
                        "configured": true,
                        "connected": false,
                        "phase": "stopped",
                        "reconnectAttempt": 0,
                        "lastError": "deferred until consent permits the Aokie radio/media endpoint",
                        "changedAt": aokie_core::events::now_iso8601(),
                        "deferred": true,
                        "blocked": reason,
                    })
                } else {
                    // No radio yet (no dongle plugged in, the last process
                    // still holding it, a start that failed): the rest of the
                    // plugin works without it, so the init succeeds and the
                    // Companion waits, its snapshot kept, for the radio's
                    // media endpoint: the radio's next start (revive_radio)
                    // starts it.
                    let cause = self
                        .radio_start_error
                        .clone()
                        .unwrap_or_else(|| "the Aokie radio is not running yet".to_string());
                    json!({
                        "configured": true,
                        "connected": false,
                        "phase": "stopped",
                        "reconnectAttempt": 0,
                        "lastError": format!("deferred until the Aokie radio/media endpoint runs: {cause}"),
                        "changedAt": aokie_core::events::now_iso8601(),
                        "deferred": true,
                        "radioUnavailable": cause,
                    })
                }
            }
        };
        rpc::success_line(
            id,
            json!({"ok": true, "companionGateway": companion_status}),
        )
    }

    /// Remote access never inherits the warn/off compatibility posture used
    /// for legacy local radio operation. Every capability requires an actual,
    /// current acknowledgement of its exact versioned scope.
    fn remote_consent_gate(&self) -> crate::remote_media::RemoteConsentGate {
        let loaded = self.consent_loaded();
        let now = aokie_core::events::now_iso8601();
        let current = loaded.grant.as_ref().is_some_and(|grant| {
            grant.version == crate::consent::CURRENT_CONSENT_VERSION
                && grant
                    .expires_at
                    .as_deref()
                    .is_none_or(|expiry| expiry > now.as_str())
        });
        let scopes = loaded.grant.as_ref().map(|grant| &grant.scopes);
        let captions_enabled = current && scopes.is_some_and(|scope| scope.remote_captions);
        let assistance_enabled = current && scopes.is_some_and(|scope| scope.remote_assistance);
        let monitor_enabled = current && scopes.is_some_and(|scope| scope.remote_monitoring);
        let consult_enabled = current && scopes.is_some_and(|scope| scope.remote_consult);
        let takeover_enabled = current && scopes.is_some_and(|scope| scope.remote_takeover);
        crate::remote_media::RemoteConsentGate {
            policy_id: crate::consent::REMOTE_POLICY_ID.into(),
            policy_version: crate::consent::CURRENT_CONSENT_VERSION,
            enabled: captions_enabled
                || assistance_enabled
                || monitor_enabled
                || consult_enabled
                || takeover_enabled,
            acknowledged: current,
            acknowledged_at: loaded
                .grant
                .as_ref()
                .filter(|_| current)
                .map(|grant| grant.accepted_at.clone()),
            expires_at: loaded
                .grant
                .as_ref()
                .and_then(|grant| grant.expires_at.clone()),
            captions_enabled,
            assistance_enabled,
            monitor_enabled,
            consult_enabled,
            takeover_enabled,
        }
    }

    fn sync_remote_consent(&self) {
        if let Some(media) = self
            .radio
            .as_ref()
            .and_then(crate::radio::RadioHandle::remote_media)
        {
            media.set_remote_consent(self.remote_consent_gate());
        }
    }

    fn handle_connector_request(
        &mut self,
        id: &Value,
        params: &Value,
        sink: &mut dyn Sink,
    ) -> String {
        // Validate the connector-request.schema.json shape defensively
        // even though Desktop validates first.
        let obj = match params.as_object() {
            Some(o) => o,
            None => {
                return rpc::error_line(
                    Some(id),
                    rpc::INVALID_PARAMS,
                    "connector.request params must be an object",
                    None,
                )
            }
        };
        for key in obj.keys() {
            if !matches!(
                key.as_str(),
                "connectorId" | "command" | "payload" | "timeoutMs" | "requestId"
            ) {
                return rpc::error_line(
                    Some(id),
                    rpc::INVALID_PARAMS,
                    &format!("unknown connector.request field: {key}"),
                    None,
                );
            }
        }
        let connector_id = obj.get("connectorId").and_then(Value::as_str).unwrap_or("");
        let command = obj.get("command").and_then(Value::as_str).unwrap_or("");
        if command.is_empty() {
            return rpc::error_line(
                Some(id),
                rpc::INVALID_PARAMS,
                "connector.request requires a string command",
                None,
            );
        }
        let request_id = obj.get("requestId").and_then(Value::as_str);
        if let Some(rid) = request_id {
            if rid.is_empty()
                || rid.len() > 128
                || !rid
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
            {
                return connector_error_line(
                    id,
                    &CmdError::failed("requestId must be 1..=128 safe identifier characters"),
                );
            }
        }
        if connector_id != CONNECTOR_ID {
            let err = CmdError {
                code: "connector_missing",
                message: format!(
                    "unknown connector: {connector_id:?} (this plugin serves \"aokie\")"
                ),
            };
            return connector_error_line(id, &err);
        }
        // The private Companion media adapter is not in the manifest, so OAIY
        // (which forwards only declared commands) never sends it, and the
        // in-process Companion gateway drives the media endpoint directly.
        // It carries leases and takeover bindings with no proof of its own:
        // only a host that announced at init that it brokers them
        // (`companionMedia`) may use it.
        if crate::contract::commands::PRIVATE_COMPANION_MEDIA.contains(&command)
            && !self.host_companion_media
        {
            return connector_error_line(
                id,
                &CmdError::failed(format!(
                    "{command} refused: the host did not announce the Companion media adapter (companionMedia) at plugin.init"
                )),
            );
        }
        let payload = obj.get("payload").cloned().unwrap_or(Value::Null);
        let outcome = if is_journalled_command(command) {
            let Some(rid) = request_id else {
                return connector_error_line(
                    id,
                    &CmdError::failed(format!(
                        "{command} requires requestId for durable idempotency"
                    )),
                );
            };
            match self.command_journal.prepare(rid, command, &payload) {
                Ok(JournalPrepare::Replay(result)) => Ok(result),
                Ok(JournalPrepare::Collision) => Err(CmdError::failed(format!(
                    "requestId {rid:?} was already used for a different command or payload"
                ))),
                Ok(JournalPrepare::Pending) => Err(CmdError::failed(format!(
                    "requestId {rid:?} was accepted previously but completion is unknown; refusing to repeat a physical action"
                ))),
                Ok(JournalPrepare::New) => {
                    let outcome = self.dispatch_command(command, &payload, sink);
                    settle_journalled(&mut self.command_journal, rid, command, outcome)
                }
                Err(e) => Err(CmdError::failed(format!(
                    "command idempotency journal unavailable; phone was not touched: {e}"
                ))),
            }
        } else {
            self.dispatch_command(command, &payload, sink)
        };
        match outcome {
            Ok(data) => {
                let mut body = json!({"ok": true, "data": data});
                if let Some(rid) = request_id {
                    body["requestId"] = json!(rid);
                }
                rpc::success_line(id, body)
            }
            Err(err) => connector_error_line(id, &err),
        }
    }

    /// Phase 1 abuse auto-block persistence: the RADIO thread pushed numbers
    /// it already blocked live (policy + env) onto the shared status queue —
    /// merge them into the persisted `blockedNumbers` setting here, on the
    /// main RPC thread that owns the store. Called on every dispatch, so the
    /// desktop's periodic health poll bounds the persistence lag; the block
    /// itself was live the moment the radio applied it. Deduped by the same
    /// digits-only last-9 suffix the policy matches with.
    fn drain_pending_blocks(&mut self) {
        let pending: Vec<String> = match self.radio.as_ref() {
            Some(radio) => {
                let mut q = radio.status.pending_blocked_numbers.lock().unwrap();
                if q.is_empty() {
                    return;
                }
                q.drain(..).collect()
            }
            None => return,
        };
        let mut list = self
            .store
            .config
            .settings
            .get("blockedNumbers")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let existing: Vec<String> = list
            .split([',', '\n', ';'])
            .map(crate::screen::digit_suffix)
            .filter(|s| !s.is_empty())
            .collect();
        let mut added = 0usize;
        for num in pending {
            let suffix = crate::screen::digit_suffix(&num);
            if suffix.len() < 6 || existing.iter().any(|e| *e == suffix) {
                continue;
            }
            if !list.is_empty() {
                list.push('\n');
            }
            list.push_str(num.trim());
            added += 1;
        }
        if added == 0 {
            return;
        }
        self.store
            .config
            .settings
            .insert("blockedNumbers".to_string(), json!(list));
        self.store.config.config_version += 1;
        match self.save_config() {
            Ok(()) => {
                if let Some(radio) = self.radio.as_ref() {
                    radio.status.config_version.store(
                        self.store.config.config_version,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                // Env follows the store so any later policy rebuild keeps the
                // block; the running radio already applied it in-thread.
                apply_screening_env(&self.store.config.settings);
                eprintln!(
                    "[aokie-plugin] abuse auto-block persisted ({added} number(s) appended to blockedNumbers, configVersion {})",
                    self.store.config.config_version
                );
            }
            Err(e) => {
                eprintln!(
                    "[aokie-plugin] abuse auto-block persist FAILED ({e:?}) — the live policy still holds the block until restart"
                );
            }
        }
    }

    /// The MVP command surface. Every handler validates its payload
    /// (unknown fields rejected) before acting.
    pub fn dispatch_command(
        &mut self,
        command: &str,
        payload: &Value,
        sink: &mut dyn Sink,
    ) -> Result<Value, CmdError> {
        // Any host interaction is a persistence opportunity for radio-side
        // abuse auto-blocks (the desktop health poll guarantees a bounded lag).
        self.drain_pending_blocks();
        // ...a moment to see whether the consent grant has expired since the
        // radio started (it is otherwise checked only at start)...
        self.stop_radio_if_consent_expired();
        // ...and a chance to start again a radio that is not running.
        self.revive_radio();
        match command {
            // Private Desktop/gateway adapter surface for Companion media.
            // It carries authenticated signalling and leases, never PCM.
            "_companion.media.snapshot" => {
                expect_fields(payload, &[])?;
                let media = self
                    .radio
                    .as_ref()
                    .and_then(crate::radio::RadioHandle::remote_media)
                    .ok_or_else(|| {
                        CmdError::failed("the native Companion media endpoint is unavailable")
                    })?;
                serde_json::to_value(media.snapshot())
                    .map_err(|error| CmdError::failed(format!("serialize media snapshot: {error}")))
            }
            "_companion.media.offer" => {
                let request: crate::remote_media::OpenPeerRequest =
                    serde_json::from_value(payload.clone()).map_err(|error| {
                        CmdError::failed(format!("invalid Companion media offer: {error}"))
                    })?;
                let media = self
                    .radio
                    .as_ref()
                    .and_then(crate::radio::RadioHandle::remote_media)
                    .ok_or_else(|| {
                        CmdError::failed("the native Companion media endpoint is unavailable")
                    })?;
                let accepted = media.open_peer(request).map_err(CmdError::failed)?;
                // SDP answer and trickle ICE are delivered asynchronously by
                // _companion.media.events.
                serde_json::to_value(accepted).map_err(|error| {
                    CmdError::failed(format!("serialize media acceptance: {error}"))
                })
            }
            "_companion.media.ice" => {
                let obj = expect_fields(payload, &["rtcSessionId", "candidate"])?;
                let rtc_session_id = require_str(&obj, "rtcSessionId")?;
                let candidate: aokie_media::IceCandidateSignal = serde_json::from_value(
                    obj.get("candidate")
                        .cloned()
                        .ok_or_else(|| CmdError::failed("candidate is required"))?,
                )
                .map_err(|error| CmdError::failed(format!("invalid ICE candidate: {error}")))?;
                let media = self
                    .radio
                    .as_ref()
                    .and_then(crate::radio::RadioHandle::remote_media)
                    .ok_or_else(|| {
                        CmdError::failed("the native Companion media endpoint is unavailable")
                    })?;
                media
                    .add_remote_ice(&rtc_session_id, candidate)
                    .map_err(CmdError::failed)?;
                Ok(json!({"accepted": true, "rtcSessionId": rtc_session_id}))
            }
            "_companion.media.takeover" => {
                let obj = expect_fields(payload, &["binding", "leaseTtlMs"])?;
                let binding: aokie_media::SessionBinding = serde_json::from_value(
                    obj.get("binding")
                        .cloned()
                        .ok_or_else(|| CmdError::failed("binding is required"))?,
                )
                .map_err(|error| CmdError::failed(format!("invalid media binding: {error}")))?;
                let ttl = obj
                    .get("leaseTtlMs")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| CmdError::failed("leaseTtlMs must be a positive integer"))?;
                let media = self
                    .radio
                    .as_ref()
                    .and_then(crate::radio::RadioHandle::remote_media)
                    .ok_or_else(|| {
                        CmdError::failed("the native Companion media endpoint is unavailable")
                    })?;
                media
                    .request_takeover(binding.clone(), ttl)
                    .map_err(CmdError::failed)?;
                Ok(json!({
                    "accepted": true,
                    "pendingPhysicalAck": true,
                    "rtcSessionId": binding.rtc_session_id,
                }))
            }
            "_companion.media.renew" => {
                let obj = expect_fields(payload, &["binding", "leaseTtlMs"])?;
                let binding: aokie_media::SessionBinding = serde_json::from_value(
                    obj.get("binding")
                        .cloned()
                        .ok_or_else(|| CmdError::failed("binding is required"))?,
                )
                .map_err(|error| CmdError::failed(format!("invalid media binding: {error}")))?;
                let ttl = obj
                    .get("leaseTtlMs")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| CmdError::failed("leaseTtlMs must be a positive integer"))?;
                let media = self
                    .radio
                    .as_ref()
                    .and_then(crate::radio::RadioHandle::remote_media)
                    .ok_or_else(|| {
                        CmdError::failed("the native Companion media endpoint is unavailable")
                    })?;
                media.renew_lease(binding, ttl).map_err(CmdError::failed)?;
                Ok(json!({"accepted": true}))
            }
            "_companion.media.revoke" => {
                let obj = expect_fields(payload, &["binding", "reason"])?;
                let binding: aokie_media::SessionBinding = serde_json::from_value(
                    obj.get("binding")
                        .cloned()
                        .ok_or_else(|| CmdError::failed("binding is required"))?,
                )
                .map_err(|error| CmdError::failed(format!("invalid media binding: {error}")))?;
                let reason = obj
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("gateway_revoke");
                let media = self
                    .radio
                    .as_ref()
                    .and_then(crate::radio::RadioHandle::remote_media)
                    .ok_or_else(|| {
                        CmdError::failed("the native Companion media endpoint is unavailable")
                    })?;
                media.revoke(&binding, reason).map_err(CmdError::failed)?;
                Ok(json!({"accepted": true, "returnPending": true}))
            }
            "_companion.media.close" => {
                let obj = expect_fields(payload, &["rtcSessionId", "reason"])?;
                let rtc_session_id = require_str(&obj, "rtcSessionId")?;
                let reason = obj
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("peer_closed");
                let media = self
                    .radio
                    .as_ref()
                    .and_then(crate::radio::RadioHandle::remote_media)
                    .ok_or_else(|| {
                        CmdError::failed("the native Companion media endpoint is unavailable")
                    })?;
                media
                    .close_peer(&rtc_session_id, reason)
                    .map_err(CmdError::failed)?;
                Ok(json!({"closed": true, "rtcSessionId": rtc_session_id}))
            }
            "_companion.media.events" => {
                let obj = expect_fields(payload, &["max"])?;
                let max = obj.get("max").and_then(Value::as_u64).unwrap_or(64);
                if !(1..=128).contains(&max) {
                    return Err(CmdError::failed("max must be between 1 and 128"));
                }
                let media = self
                    .radio
                    .as_ref()
                    .and_then(crate::radio::RadioHandle::remote_media)
                    .ok_or_else(|| {
                        CmdError::failed("the native Companion media endpoint is unavailable")
                    })?;
                Ok(json!({"events": media.drain_events(max as usize)}))
            }
            "dongle.list" => {
                expect_fields(payload, &[])?;
                // The compatibility catalog: dongles Aokie is known to support (back-compat `dongles`).
                let dongles: Vec<Value> = dongle_catalog::list_known_dongles()
                    .into_iter()
                    .map(|d| {
                        let mut v = serde_json::to_value(d).expect("DongleId serialises");
                        v["source"] = json!("catalog");
                        v
                    })
                    .collect();
                // Live: actually plugged-in dongles, each flagged matchesCatalog (supported) and
                // driverBound (WinUSB attached = ready for Aokie). Lets the UI show "your dongle is
                // plugged in — install its driver" vs "ready".
                let (connected, live_err) = self.list_connected_dongles();
                // Whether a driver has to be installed for the dongle at all: `winusb` on Windows, `none` on
                // Linux and macOS, where the radio opens the dongle as it is (the setup screen then has no
                // driver step, and every connected dongle is driverBound).
                let driver_model = if cfg!(target_os = "windows") { "winusb" } else { "none" };
                // What the user needs to open a dongle on a no-driver system: on Linux the udev rule
                // dongle.installDriver puts in place (each connected dongle's `access` says whether it is needed).
                let access_model = if cfg!(target_os = "linux") { "udev" } else { "none" };
                self.adopt_running_driver_helper();
                let driver_job = aokie_dongle::driver_job::current();
                let note = if cfg!(target_os = "windows") {
                    "connected[] are live USB devices; driverBound=true means the WinUSB driver is attached and the dongle is ready to pair."
                } else {
                    "connected[] are live USB devices; this system installs no driver for the dongle, so driverBound is true for each: Aokie opens it as it is."
                };
                Ok(json!({
                    "dongles": dongles,
                    "connected": connected,
                    // The dongle chosen with dongle.setPreferred, if any. Where no driver marks a dongle as
                    // Aokie's, this is what says which controller the radio opens.
                    "preferred": self.store.config.preferred_dongle,
                    "driverModel": driver_model,
                    "accessModel": access_model,
                    "driverSigning": driver_signing(),
                    // The driver step running or last run (dongle.installDriver, restoreDriver, removeCerts answer
                    // `accepted` and run it off the command loop): the screen polls this until it is done or failed.
                    // A helper an earlier run started is reported as running too.
                    "driverJob": driver_job,
                    // A Realtek dongle's firmware at the radio's last start: `missing` or `failed` leaves it on its
                    // ROM, which phones do not see.
                    "firmware": realtek_firmware(),
                    "liveEnumeration": live_err.is_none(),
                    "note": live_err.unwrap_or_else(|| note.to_string()),
                }))
            }
            "dongle.getPreferred" => {
                expect_fields(payload, &[])?;
                Ok(json!({"preferred": self.store.config.preferred_dongle}))
            }
            "dongle.setPreferred" => {
                let obj = expect_fields(payload, &["vid", "pid"])?;
                let vid = require_u16(&obj, "vid")?;
                let pid = require_u16(&obj, "pid")?;
                self.store.config.preferred_dongle = Some(PreferredDongle { vid, pid });
                self.save_config()?;
                Ok(json!({"preferred": {"vid": vid, "pid": pid}}))
            }
            "dongle.installDriver" => self.install_driver(payload),
            "dongle.restoreDriver" => self.restore_driver(payload),
            "dongle.removeCerts" => self.remove_certs(payload),
            "consent.get" => self.consent_get(),
            "consent.set" => self.consent_set(payload),
            "consent.revoke" => self.consent_revoke(),
            "dongle.diagnostics" => {
                let obj = expect_fields(payload, &["simulate"])?;
                match obj.get("simulate").and_then(Value::as_str) {
                    Some("call") if self.dev_mode => self.run_simulated_call(sink),
                    Some("call") => Err(CmdError::failed(
                        "dongle.diagnostics {simulate:\"call\"} requires dev mode (FORMLOGIC_DEV_MODE=1)",
                    )),
                    Some(other) => Err(CmdError::failed(format!(
                        "unknown simulate mode {other:?} (supported: \"call\")"
                    ))),
                    None => {
                        let c = self.outbox_counts()?;
                        if let Some(radio) = self.radio.as_ref() {
                            return Ok(json!({
                                "radio": {
                                    "initialized": radio.is_initialized(),
                                    "connected": radio.is_connected(),
                                    "callActive": radio.is_call_active(),
                                    "localAddress": radio.local_address(),
                                    "connectedPhone": radio.connected_address(),
                                    "deviceName": "Aokie AI Assistant",
                                    "error": radio.last_error(),
                                    // Speech results dropped because their call was
                                    // already over (audit C-05) — non-zero is fine,
                                    // growth per call is worth investigating.
                                    "staleSttResults": radio.stale_stt_results(),
                                    // Round 4: how often each full-duplex
                                    // mechanism fired (content-free tuning data).
                                    "duplex": radio.duplex_counters(),
                                    // AOK-VOICE-001: known voice-pipeline failures
                                    // (None = no known failure; set = auto-answer
                                    // is blocked + health degraded).
                                    "voiceSttError": radio.stt_error(),
                                    "voiceTtsError": radio.tts_error(),
                                },
                                // keyCollisions non-zero = a key-derivation bug
                                // rejected an event (audit AOK-EVENT-001).
                                "outbox": {
                                    "pending": c.pending,
                                    "failed": c.failed,
                                    "dead": c.dead,
                                    "keyCollisions": self.outbox.collision_count().unwrap_or(0),
                                },
                            }));
                        }
                        // A consent-enforced destination change deliberately
                        // pauses the entire radio before any caller data can
                        // leave the machine. Diagnostics is read-only, so keep
                        // it available during that pause: the operator needs
                        // the outbox counts and an actionable consent status in
                        // order to recover. This is intentionally narrower than
                        // the ordinary no-radio path below, which still fails
                        // typed for missing/broken hardware.
                        if !self.dev_mode {
                            if let Some(reason) = self.consent_blocked.as_deref() {
                                return Ok(json!({
                                    "radio": {
                                        "running": false,
                                        "status": "paused",
                                        "paused": true,
                                        "blockedBy": "consent",
                                        "reason": reason,
                                        "initialized": false,
                                        "connected": false,
                                        "callActive": false,
                                        "localAddress": null,
                                        "connectedPhone": null,
                                        "deviceName": "Aokie AI Assistant",
                                        "error": format!("consent required: {reason}"),
                                        "staleSttResults": 0,
                                        "duplex": null,
                                        "voiceSttError": null,
                                        "voiceTtsError": null,
                                    },
                                    "outbox": {
                                        "pending": c.pending,
                                        "failed": c.failed,
                                        "dead": c.dead,
                                        "keyCollisions": self.outbox.collision_count().unwrap_or(0),
                                    },
                                }));
                            }
                        }
                        Err(CmdError::failed(format!(
                            "dongle.diagnostics is not yet wired to hardware (outbox: {} pending, {} failed, {} dead)",
                            c.pending, c.failed, c.dead
                        )))
                    }
                }
            }
            "dongle.reset" => {
                // The software recovery for a dongle that stopped answering:
                // close and reopen the USB connection, HCI_Reset, page the
                // phone back (AokieRuntime::reset_transport). Never during a
                // call — the reset drops the link and the call with it.
                expect_fields(payload, &[])?;
                self.check_consent("dongle.reset", crate::consent::Scope::Bluetooth)?;
                self.require_radio_or_dev("dongle.reset")?;
                if let Some(radio) = self.radio.as_ref() {
                    if radio.current_call_id().is_some() || radio.is_call_active() {
                        return Err(CmdError::failed(
                            crate::contract::commands::DONGLE_RESET_DURING_CALL,
                        ));
                    }
                    let phone_was_connected = radio.is_connected();
                    let ready_epoch = radio.dongle_ready_epoch();
                    // Bounded well inside the 20 s the receptionist screen
                    // waits for an answer (and Desktop's 30 s): requests
                    // queue behind this one on the stdio loop meanwhile.
                    let deadline = std::time::Instant::now() + DONGLE_RESET_WAIT;
                    radio.reset_dongle().map_err(CmdError::failed)?;
                    let phone_reconnected =
                        radio.wait_after_dongle_reset(ready_epoch, phone_was_connected, deadline);
                    eprintln!(
                        "[aokie-plugin] dongle reset done: controller {}, phone {}",
                        if radio.dongle_ready_epoch() != ready_epoch {
                            "ready again"
                        } else {
                            "not ready yet"
                        },
                        if phone_reconnected {
                            "reconnected"
                        } else if phone_was_connected {
                            "not reconnected yet"
                        } else {
                            "was not connected"
                        }
                    );
                    return Ok(json!({
                        "accepted": true,
                        "via": "software",
                        "phoneReconnected": phone_reconnected,
                    }));
                }
                // Dev mock: the same refusal during a mock call, else an
                // immediate simulated success.
                if self
                    .mock
                    .current_call
                    .as_ref()
                    .is_some_and(|call| call.state != MockCallState::Ended)
                {
                    return Err(CmdError::failed(
                        crate::contract::commands::DONGLE_RESET_DURING_CALL,
                    ));
                }
                Ok(json!({
                    "accepted": true,
                    "via": "software",
                    "phoneReconnected": true,
                    "simulated": true,
                }))
            }
            "phone.status" => {
                expect_fields(payload, &[])?;
                if let Some(radio) = self.radio.as_ref() {
                    let addr = radio.connected_address();
                    // AOK-BT-001: surface the bounded pairing window so the UI shows
                    // "discoverable, 95s left" vs the at-rest connectable-only state.
                    let pairing_secs = radio.pairing_window_remaining_secs();
                    // PAIR-001: the held SSP numeric comparison, if the radio is
                    // waiting on the operator (answered via phone.confirmPairing).
                    let pairing_confirm = radio.pending_pairing_confirm().map(|p| {
                        json!({
                            "address": p.address,
                            "numericValue": p.numeric_value,
                            "expiresEpochSecs": p.expires_epoch_secs,
                        })
                    });
                    // The connected phone's real friendly name/model (captured
                    // via HCI Remote Name Request ~1s after connect), falling
                    // back to a generic label until it lands.
                    let device_name = radio
                        .connected_name()
                        .unwrap_or_else(|| "Paired phone".to_string());
                    return Ok(json!({
                        "paired": addr.is_some(),
                        "device": addr.as_ref().map(|a| json!({"address": a, "name": device_name})),
                        "connected": radio.is_connected(),
                        "initialized": radio.is_initialized(),
                        "callActive": radio.is_call_active(),
                        "localAddress": radio.local_address(),
                        "caller": radio.current_caller(),
                        "error": radio.last_error(),
                        // AOK-BT-001: discoverable ONLY inside an open pairing window.
                        "pairingOpen": pairing_secs > 0,
                        "pairingSecondsRemaining": pairing_secs,
                        "discoverable": pairing_secs > 0,
                        "pairingConfirm": pairing_confirm,
                        "source": "radio",
                    }));
                }
                let device = self.store.config.paired_devices.first();
                // No radio: say why (its start failed, its thread ended, or
                // consent holds it back), so a screen does not read "pair a
                // phone" over a dongle that is not running.
                let error = if self.dev_mode {
                    None
                } else {
                    self.consent_blocked
                        .as_deref()
                        .map(|reason| format!("consent required: {reason}"))
                        .or_else(|| self.radio_start_error.clone())
                };
                Ok(json!({
                    "paired": device.is_some(),
                    "device": device,
                    "pairingOpen": false,
                    "connected": false,
                    "error": error,
                    "source": "config",
                }))
            }
            "phone.startPairing" => {
                // Optional {seconds} — how long to stay discoverable (default 120,
                // clamped 30..=300 so a stray value can't leave us open forever).
                let obj = expect_fields(payload, &["seconds"])?;
                let seconds = obj
                    .get("seconds")
                    .and_then(Value::as_u64)
                    .unwrap_or(120)
                    .clamp(30, 300);
                // AOK-CONSENT-001: pairing needs the bluetooth scope. Gives a
                // clear "consent required" error under enforce instead of the
                // generic radio-not-running one (the radio also won't start).
                self.check_consent("phone.startPairing", crate::consent::Scope::Bluetooth)?;
                // Ensure the radio is up, then open the bounded pairing window
                // (AOK-BT-001): the radio is connectable-only at rest, so this is
                // the ONLY way an unknown phone can discover + pair with us.
                self.ensure_radio_started();
                // Real mode with no radio: startup FAILED — a fabricated "pairing"
                // session would leave the operator waiting on a phone that can never
                // see us (FL-CONN-001). Dev mode returns the simulated stub.
                self.require_radio_or_dev("phone.startPairing")?;
                let Some(radio) = self.radio.as_ref() else {
                    let session_id = format!("pair_{}", uuid::Uuid::new_v4().simple());
                    let ev = aokie_event(
                        crate::contract::events::PHONE_PAIRING_STARTED,
                        &session_id,
                        json!({"at": now_iso8601(), "simulated": true}),
                    );
                    emit_event(
                        sink,
                        &self.outbox,
                        &ev,
                        false,
                        crate::event_bridge::EmitMode::for_host(
                            self.ack_mode,
                            self.dev_mode || crate::event_bridge::legacy_host_allowed(),
                        ),
                    )
                    .map_err(CmdError::failed)?;
                    return Ok(
                        json!({"sessionId": session_id, "status": "pairing", "simulated": true}),
                    );
                };
                radio.start_pairing(seconds).map_err(CmdError::failed)?;
                let session_id = format!("pair_{}", uuid::Uuid::new_v4().simple());
                let ev = aokie_event(
                    crate::contract::events::PHONE_PAIRING_STARTED,
                    &session_id,
                    json!({"at": now_iso8601(), "windowSeconds": seconds}),
                );
                emit_event(
                    sink,
                    &self.outbox,
                    &ev,
                    false,
                    crate::event_bridge::EmitMode::for_host(
                        self.ack_mode,
                        self.dev_mode || crate::event_bridge::legacy_host_allowed(),
                    ),
                )
                .map_err(CmdError::failed)?;
                Ok(json!({
                    "sessionId": session_id,
                    "status": if radio.is_initialized() { "discoverable" } else { "starting" },
                    "deviceName": "Aokie AI Assistant",
                    "windowSeconds": seconds,
                    "initialized": radio.is_initialized(),
                    "localAddress": radio.local_address(),
                    "error": radio.last_error(),
                    "note": "Open your phone's Bluetooth and pair with \"Aokie AI Assistant\" within the window.",
                }))
            }
            "phone.stopPairing" => {
                expect_fields(payload, &["sessionId"])?;
                if self.dev_mode {
                    return Ok(json!({"stopped": true, "simulated": true}));
                }
                // AOK-BT-001: close the discoverable window now (back to
                // connectable-only). Idempotent — closing an already-closed window
                // is fine and still reports stopped.
                self.require_radio_or_dev("phone.stopPairing")?;
                if let Some(radio) = self.radio.as_ref() {
                    radio.stop_pairing().map_err(CmdError::failed)?;
                }
                Ok(json!({"stopped": true}))
            }
            "phone.listPaired" => {
                expect_fields(payload, &[])?;
                if let Some(radio) = self.radio.as_ref() {
                    // AOK-BT-001: the BONDED devices in the pairing store are the
                    // revocable identities (removePaired targets these) — not the
                    // live-session connection view. Each carries its captured
                    // friendly name/model (disambiguates multiple phones) + a
                    // `connected` flag for the one live now.
                    let connected = radio.connected_address();
                    let devices: Vec<Value> = radio
                        .list_bonded()
                        .map_err(CmdError::failed)?
                        .into_iter()
                        .map(|(address, name)| {
                            let is_connected = connected
                                .as_deref()
                                .is_some_and(|c| c.eq_ignore_ascii_case(&address));
                            json!({
                                "address": address,
                                "name": name,
                                "connected": is_connected,
                            })
                        })
                        .collect();
                    return Ok(json!({"devices": devices}));
                }
                Ok(json!({"devices": self.store.config.paired_devices}))
            }
            "phone.removePaired" => {
                // AOK-BT-001: forget a bonded device so it can no longer reconnect
                // without pairing again. PAIR-001: an active session for that
                // device is disconnected first.
                let obj = expect_fields(payload, &["address"])?;
                let address = require_str(&obj, "address")?;
                self.require_radio_or_dev("phone.removePaired")?;
                if let Some(radio) = self.radio.as_ref() {
                    let removed = radio
                        .remove_paired(address.clone())
                        .map_err(CmdError::failed)?;
                    return Ok(json!({"removed": removed, "address": address}));
                }
                // Dev mode: nothing bonded to remove.
                Ok(json!({"removed": false, "address": address, "simulated": true}))
            }
            "phone.disconnect" => {
                // Disconnect the connected phone but KEEP the bond (remote
                // reconnect / unstick a wedged link). The phone — for which we
                // stay connectable — typically re-pages us and reconnects, so
                // this doubles as the remote "reconnect". Bluetooth scope, same
                // as the other phone controls.
                let obj = expect_fields(payload, &["address"])?;
                let address = require_str(&obj, "address")?;
                self.check_consent("phone.disconnect", crate::consent::Scope::Bluetooth)?;
                self.require_radio_or_dev("phone.disconnect")?;
                if let Some(radio) = self.radio.as_ref() {
                    let disconnected = radio
                        .disconnect(address.clone())
                        .map_err(CmdError::failed)?;
                    return Ok(json!({"disconnected": disconnected, "address": address}));
                }
                // Dev mode: nothing connected to drop.
                Ok(json!({"disconnected": false, "address": address, "simulated": true}))
            }
            "phone.connect" => {
                // HARD-001: reconnect a bonded phone from OUR side — the radio
                // pages it and drives the SDP/RFCOMM/HFP setup itself (the
                // phone initiates nothing when it was the paged side).
                // Accepted-only semantics: `accepted:true` means the page
                // started; the authoritative outcome is the phone.connected
                // event (or a hardware.error if the attempt dies). Bluetooth
                // scope, same as the other phone controls.
                let obj = expect_fields(payload, &["address"])?;
                let address = require_str(&obj, "address")?;
                self.check_consent("phone.connect", crate::consent::Scope::Bluetooth)?;
                self.require_radio_or_dev("phone.connect")?;
                if let Some(radio) = self.radio.as_ref() {
                    let accepted = radio.connect(address.clone()).map_err(CmdError::failed)?;
                    return Ok(json!({
                        "accepted": accepted,
                        "alreadyConnected": !accepted,
                        "address": address,
                    }));
                }
                // Dev mode: pretend the attempt started.
                Ok(json!({"accepted": true, "address": address, "simulated": true}))
            }
            "phone.confirmPairing" => {
                // PAIR-001: the operator's answer to the SSP numeric comparison
                // (phone.status.pairingConfirm / the pairing_confirm_required
                // event). Same consent scope as starting the pairing window.
                let obj = expect_fields(payload, &["address", "accept"])?;
                let address = require_str(&obj, "address")?;
                let accept = obj
                    .get("accept")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| CmdError::failed("confirmPairing needs a boolean `accept`"))?;
                self.check_consent("phone.confirmPairing", crate::consent::Scope::Bluetooth)?;
                self.require_radio_or_dev("phone.confirmPairing")?;
                if let Some(radio) = self.radio.as_ref() {
                    radio
                        .confirm_pairing(address.clone(), accept)
                        .map_err(CmdError::failed)?;
                    return Ok(json!({"address": address, "accepted": accept}));
                }
                // Dev mode: nothing is ever pending.
                Err(CmdError::failed(
                    "no pairing confirmation is pending (simulated)",
                ))
            }
            "call.current" => {
                expect_fields(payload, &[])?;
                if let Some(radio) = self.radio.as_ref() {
                    // Canonical shape (audit C-02) — the SAME keys the browser
                    // mock returns and the Live Call screen parses, so a
                    // refreshed page recovers a real in-flight call.
                    let media = radio.remote_media().map(|media| media.snapshot());
                    let call = radio.current_call_id().map(|call_id| {
                        json!({
                            "callId": call_id,
                            "from": radio.current_caller(),
                            "direction": radio.call_direction(&call_id),
                            "state": if radio.is_call_active() {
                                crate::contract::call_state::ACTIVE
                            } else {
                                crate::contract::call_state::RINGING
                            },
                            "startedAt": radio.call_started_at(),
                            "leftToOwner": radio.left_to_owner(&call_id),
                            "callEpoch": media.as_ref().map(|media| media.call_epoch),
                            "ownerEpoch": media.as_ref().map(|media| media.owner_epoch),
                            "serviceMode": media.as_ref().map(|media| media.service_mode),
                        })
                    });
                    return Ok(json!({"call": call, "companionMedia": media}));
                }
                // Consent can intentionally keep the radio absent. Polling the
                // current call is read-only and must remain usable so the UI
                // does not turn that safe pause into a 502 loop. Report both
                // the canonical empty call and why no radio snapshot exists.
                // Ordinary hardware absence still reaches the strict outage
                // gate below, and every call mutation retains that same gate.
                if !self.dev_mode {
                    if let Some(reason) = self.consent_blocked.as_deref() {
                        // Empty only when the radio is known to have stopped.
                        if let Some(unconfirmed) = self.unconfirmed_radio_error("call.current") {
                            return Err(unconfirmed);
                        }
                        return Ok(json!({
                            "call": null,
                            "companionMedia": null,
                            "radio": consent_paused_radio(reason),
                        }));
                    }
                }
                self.require_radio_or_dev("call.current")?;
                Ok(json!({"call": self.mock.current_call.as_ref().map(call_json)}))
            }
            "call.switchboard" => {
                // Phase 4: the authoritative multi-call snapshot — foreground
                // (same shape call.current returns), the waiting knock, the
                // parked caller, the optimistic-concurrency revision and the
                // transition flag. `call.current` stays foreground-only for
                // backward compatibility.
                expect_fields(payload, &[])?;
                if let Some(radio) = self.radio.as_ref() {
                    return Ok(radio.switchboard_view());
                }
                // A radio kept absent by consent holds no call, as for
                // `call.current`: the same empty view, and why, so a reader
                // (OAIY's update check asks this command first) can tell a
                // safe pause from a fault. Only when the radio is known to
                // have stopped: one that was told to stop and never confirmed
                // may still hold a call, and the answer is then that this
                // cannot be said (an error OAIY holds an update back on),
                // never "none". Every call mutation keeps the gate.
                if !self.dev_mode {
                    if let Some(reason) = self.consent_blocked.as_deref() {
                        if let Some(unconfirmed) = self.unconfirmed_radio_error("call.switchboard") {
                            return Err(unconfirmed);
                        }
                        return Ok(json!({
                            "foreground": null,
                            "waiting": null,
                            "parked": null,
                            "revision": 0,
                            "switchInProgress": false,
                            "callHeldState": 0,
                            "radio": consent_paused_radio(reason),
                        }));
                    }
                }
                self.require_radio_or_dev("call.switchboard")?;
                // Dev/mock: one simulated call, never a waiting/parked leg.
                Ok(json!({
                    "foreground": self.mock.current_call.as_ref().map(call_json),
                    "waiting": null,
                    "parked": null,
                    "revision": 0,
                    "switchInProgress": false,
                    "callHeldState": 0,
                }))
            }
            "call.activate" => {
                // Phase 4: make `callId` (the waiting knock or the parked
                // caller) the FOREGROUND call. The plugin picks the safe
                // wire action (plain AT+CHLD=2 — the only mode the live
                // phone advertises); the result reports ACCEPTANCE only,
                // and the radio re-validates against its own state before
                // touching the wire (an async failure emits hardware.error
                // `control_failed` with this operationId).
                let obj = expect_fields(payload, &["callId", "expectedRevision"])?;
                let call_id = require_str(&obj, "callId")?;
                let expected_revision = obj.get("expectedRevision").and_then(|v| v.as_u64());
                let Some(radio) = self.radio.as_ref() else {
                    self.require_radio_or_dev("call.activate")?;
                    return Err(CmdError::failed(
                        "call.activate needs the radio — the dev mock has no switchboard",
                    ));
                };
                if radio.remote_media_reserved() {
                    return Err(CmdError::failed(
                        "Companion remote ownership is pending/active; call.activate is blocked until Aokie owns the radio again",
                    ));
                }
                let revision = radio.switchboard_revision();
                if let Some(expected) = expected_revision {
                    if expected != revision {
                        return Err(CmdError::failed(format!(
                            "stale switchboard view (expectedRevision {expected}, current {revision}) — re-read call.switchboard"
                        )));
                    }
                }
                if radio.switch_in_flight() {
                    return Err(CmdError::failed(
                        "a switch is already in progress — re-read call.switchboard once it settles",
                    ));
                }
                let is_waiting = radio.waiting_call().is_some_and(|w| w.call_id == call_id);
                let is_parked = radio
                    .parked_call_leg()
                    .is_some_and(|p| p.call_id == call_id);
                if !is_waiting && !is_parked {
                    return Err(CmdError::stale_call(format!(
                        "call.activate targeted {call_id}, which is not the waiting or parked caller"
                    )));
                }
                if is_parked && radio.waiting_call().is_some() {
                    return Err(CmdError::failed(
                        "a waiting caller is knocking — CHLD=2 would accept THEM; handle the knock first",
                    ));
                }
                let op = operation_id();
                radio
                    .send(crate::radio::RadioControl::Activate {
                        call_id: call_id.clone(),
                        op: Some(op.clone()),
                    })
                    .map_err(CmdError::failed)?;
                Ok(json!({
                    "accepted": true,
                    "queued": true,
                    "operationId": op,
                    "via": "radio",
                    "callId": call_id,
                    "revision": revision,
                }))
            }
            "call.answer" => {
                let obj = expect_fields(payload, &["callId"])?;
                let call_id = optional_str(&obj, "callId")?;
                if let Some(radio) = self.radio.as_ref() {
                    // The call checked is the call the radio is told it is for:
                    // it refuses the control if another call is on the line by
                    // the time it gets to it (`RadioControl::Answer`).
                    let current = radio.current_call_id();
                    check_call_id(call_id.as_deref(), current.as_deref())?;
                    // AOK-CTRL-001: the result reports ACCEPTANCE, never the
                    // final verb — the phone hasn't acted yet. The authoritative
                    // confirmation is the `aokie.call.answered` event (or a
                    // `hardware.error` code `control_failed` carrying this
                    // operationId if the radio action fails).
                    let op = operation_id();
                    radio
                        .send(crate::radio::RadioControl::Answer {
                            op: Some(op.clone()),
                            call_id: current.clone(),
                        })
                        .map_err(CmdError::failed)?;
                    return Ok(json!({
                        "accepted": true,
                        "queued": true,
                        "operationId": op,
                        "via": "radio",
                        "callId": current,
                    }));
                }
                self.require_radio_or_dev("call.answer")?;
                check_call_id(call_id.as_deref(), self.mock_call_id().as_deref())?;
                let call = self.require_call(&[MockCallState::Incoming], "call.answer")?;
                call.state = MockCallState::Active;
                let (corr, snapshot) = {
                    let c = self.mock.current_call.as_ref().unwrap();
                    (c.correlation_id.clone(), call_json(c))
                };
                let ev = aokie_event(
                    crate::contract::events::CALL_ANSWERED,
                    &corr,
                    json!({"at": now_iso8601()}),
                );
                emit_event(
                    sink,
                    &self.outbox,
                    &ev,
                    false,
                    crate::event_bridge::EmitMode::for_host(
                        self.ack_mode,
                        self.dev_mode || crate::event_bridge::legacy_host_allowed(),
                    ),
                )
                .map_err(CmdError::failed)?;
                Ok(json!({"accepted": true, "answered": true, "call": snapshot}))
            }
            "call.reject" => {
                let obj = expect_fields(payload, &["callId"])?;
                let call_id = optional_str(&obj, "callId")?;
                if let Some(radio) = self.radio.as_ref() {
                    let current = radio.current_call_id();
                    check_call_id(call_id.as_deref(), current.as_deref())?;
                    // AOK-CTRL-001: acceptance only — `aokie.call.ended`
                    // (outcome "rejected") is the authoritative confirmation.
                    let op = operation_id();
                    radio
                        .send(crate::radio::RadioControl::Reject {
                            op: Some(op.clone()),
                            call_id: current.clone(),
                        })
                        .map_err(CmdError::failed)?;
                    return Ok(json!({
                        "accepted": true,
                        "queued": true,
                        "operationId": op,
                        "via": "radio",
                        "callId": current,
                    }));
                }
                self.require_radio_or_dev("call.reject")?;
                check_call_id(call_id.as_deref(), self.mock_call_id().as_deref())?;
                let call = self.require_call(&[MockCallState::Incoming], "call.reject")?;
                call.state = MockCallState::Ended;
                let corr = call.correlation_id.clone();
                let ev = aokie_event(
                    crate::contract::events::CALL_REJECTED,
                    &corr,
                    json!({"at": now_iso8601()}),
                );
                emit_event(
                    sink,
                    &self.outbox,
                    &ev,
                    false,
                    crate::event_bridge::EmitMode::for_host(
                        self.ack_mode,
                        self.dev_mode || crate::event_bridge::legacy_host_allowed(),
                    ),
                )
                .map_err(CmdError::failed)?;
                Ok(json!({"accepted": true, "rejected": true}))
            }
            "call.hangup" => {
                let obj = expect_fields(payload, &["callId"])?;
                let call_id = optional_str(&obj, "callId")?;
                if let Some(radio) = self.radio.as_ref() {
                    let current = radio.current_call_id();
                    check_call_id(call_id.as_deref(), current.as_deref())?;
                    // AOK-CTRL-001: acceptance only — `aokie.call.ended` is the
                    // authoritative confirmation the call actually ended.
                    let op = operation_id();
                    radio
                        .send(crate::radio::RadioControl::Hangup {
                            op: Some(op.clone()),
                            call_id: current.clone(),
                        })
                        .map_err(CmdError::failed)?;
                    return Ok(json!({
                        "accepted": true,
                        "queued": true,
                        "operationId": op,
                        "via": "radio",
                        "callId": current,
                    }));
                }
                self.require_radio_or_dev("call.hangup")?;
                check_call_id(call_id.as_deref(), self.mock_call_id().as_deref())?;
                let call = self.require_call(
                    &[MockCallState::Incoming, MockCallState::Active],
                    "call.hangup",
                )?;
                call.state = MockCallState::Ended;
                let (corr, turns) = (call.correlation_id.clone(), call.turns);
                let call_from = call.caller.clone();
                let ended_data = json!({
                    "at": now_iso8601(),
                    "turns": turns,
                    "reason": "operator_hangup",
                    "callId": corr,
                    "from": call_from,
                    "callerPhone": call_from,
                    "durationSeconds": 30,
                    "outcome": "completed",
                });
                let ev = aokie_event(
                    crate::contract::events::CALL_ENDED,
                    &corr,
                    ended_data.clone(),
                );
                emit_event(
                    sink,
                    &self.outbox,
                    &ev,
                    false,
                    crate::event_bridge::EmitMode::for_host(
                        self.ack_mode,
                        self.dev_mode || crate::event_bridge::legacy_host_allowed(),
                    ),
                )
                .map_err(CmdError::failed)?;
                let mut settled_data = ended_data;
                settled_data["transcriptSettledAt"] = json!(now_iso8601());
                settled_data["transcriptCorrectionTimedOut"] = json!(false);
                let settled = aokie_event(
                    crate::contract::events::CALL_TRANSCRIPT_SETTLED,
                    &corr,
                    settled_data,
                );
                emit_event(
                    sink,
                    &self.outbox,
                    &settled,
                    false,
                    crate::event_bridge::EmitMode::for_host(
                        self.ack_mode,
                        self.dev_mode || crate::event_bridge::legacy_host_allowed(),
                    ),
                )
                .map_err(CmdError::failed)?;
                Ok(json!({"accepted": true, "ended": true}))
            }
            "call.operatorSpeak" => {
                let obj = expect_fields(payload, &["text", "callId", "inResponseTo"])?;
                let text = require_str(&obj, "text")?;
                if text.trim().is_empty() {
                    return Err(CmdError::failed("text is empty"));
                }
                let call_id = optional_str(&obj, "callId")?;
                // §9.2 within-call staleness: the TURN NUMBER of the caller
                // turn this speech answers (`aokie.call.turn.final`'s `turn`
                // field). Optional — an operator typing live has no specific
                // turn; flows replying to a turn event should carry it.
                let in_response_to = match obj.get("inResponseTo") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.as_u64().ok_or_else(|| {
                        CmdError::failed(
                            "inResponseTo must be the caller turn NUMBER this speech answers",
                        )
                    })?),
                };
                if let Some(radio) = self.radio.as_ref() {
                    // Truthfulness gate (audit INT-006/C-15): a build without
                    // voice output can only LOG the text — never claim it was
                    // spoken to the caller. (With it, Aokie still has no voice
                    // of its own: the span produces no audio, and the radio
                    // reports `speak_failed` with this request's operation id.)
                    if !cfg!(feature = "voice") {
                        return Err(CmdError::failed(
                            "this plugin build has no voice output (voice feature not compiled) — operatorSpeak cannot be spoken",
                        ));
                    }
                    if radio.remote_media_reserved() {
                        return Err(CmdError::failed(
                            "a Companion user owns or is taking the caller audio route; operatorSpeak is refused until the caller returns to Aokie",
                        ));
                    }
                    // AOK-CTRL-001: while the RUNNING radio's in-plugin agent
                    // owns replies, the radio drops operatorSpeak (the caller
                    // must not be answered twice) — so accepting it here would
                    // be a lie. Refuse typed instead.
                    if radio
                        .status
                        .agent_enabled
                        .load(std::sync::atomic::Ordering::Relaxed)
                    {
                        return Err(CmdError::failed(
                            "the in-plugin AI receptionist owns replies on this install — operatorSpeak would talk over it and is refused (disable the aiReceptionist setting to speak manually)",
                        ));
                    }
                    check_call_id(call_id.as_deref(), radio.current_call_id().as_deref())?;
                    check_in_response_to(
                        in_response_to,
                        radio
                            .status
                            .last_caller_turn
                            .load(std::sync::atomic::Ordering::Relaxed),
                    )?;
                    // Acceptance only: the bot `call.turn.final` event confirms
                    // the text actually played; a silent synthesis emits
                    // `hardware.error` code `speak_failed` with this id.
                    let op = operation_id();
                    radio
                        .send(crate::radio::RadioControl::Speak {
                            text: text.clone(),
                            op: Some(op.clone()),
                        })
                        .map_err(CmdError::failed)?;
                    return Ok(json!({
                        "accepted": true,
                        "queued": true,
                        "operationId": op,
                        "via": "radio",
                    }));
                }
                self.require_radio_or_dev("call.operatorSpeak")?;
                check_call_id(call_id.as_deref(), self.mock_call_id().as_deref())?;
                let call = self.require_call(&[MockCallState::Active], "call.operatorSpeak")?;
                call.turns += 1;
                // Mock: no audio path yet — acknowledge without faking
                // a TTS round-trip result.
                Ok(json!({"accepted": true, "spoken": true, "mock": true}))
            }
            "call.dogWalkResult" | "call.slotResult" => {
                // No phone action or durable replay. This only resolves a live
                // query issued by this plugin, once, for the exact slot.
                #[cfg(all(aokie_radio, feature = "voice"))]
                {
                    self.host_rpc.booking_replies.deliver(command, payload).map_err(CmdError::failed)
                }
                #[cfg(not(all(aokie_radio, feature = "voice")))]
                Err(CmdError::failed("Live booking requires realtime voice"))
            }
            "call.configureAgent" => {
                // §9.3 call-scoped agent config: caller-specific persona /
                // greeting bound to ONE named call. The radio wipes the
                // overlay at the call boundary, so a failed or raced
                // next-call setup can never leak the previous caller's
                // personalization (unlike the durable settings.set path,
                // which stays for caller-INDEPENDENT config). `callId` is
                // REQUIRED — a new surface gets no legacy-compat window.
                let obj = expect_fields(payload, &["callId", "persona", "greeting"])?;
                let call_id = require_str(&obj, "callId")?;
                let persona = optional_str(&obj, "persona")?;
                let greeting = optional_str(&obj, "greeting")?;
                if persona.as_deref().is_none_or(|p| p.trim().is_empty())
                    && greeting.as_deref().is_none_or(|g| g.trim().is_empty())
                {
                    return Err(CmdError::failed(
                        "call.configureAgent needs a persona and/or greeting to apply",
                    ));
                }
                if let Some(radio) = self.radio.as_ref() {
                    if !cfg!(feature = "voice") {
                        return Err(CmdError::failed(
                            "this plugin build has no voice agent (voice feature not compiled) — call-scoped agent config has nothing to apply to",
                        ));
                    }
                    check_call_id(Some(&call_id), radio.current_call_id().as_deref())?;
                    radio
                        .send(crate::radio::RadioControl::ConfigureCallAgent {
                            call_id: call_id.clone(),
                            persona,
                            greeting,
                        })
                        .map_err(CmdError::failed)?;
                    return Ok(json!({
                        "accepted": true,
                        "queued": true,
                        "via": "radio",
                        "callId": call_id,
                    }));
                }
                self.require_radio_or_dev("call.configureAgent")?;
                check_call_id(Some(&call_id), self.mock_call_id().as_deref())?;
                self.require_call(
                    &[MockCallState::Incoming, MockCallState::Active],
                    "call.configureAgent",
                )?;
                Ok(json!({"accepted": true, "mock": true, "callId": call_id}))
            }
            "call.dial" => {
                // Phase 2 (call-policy spec): place an OUTBOUND call. The
                // agent speaks `openingLine` VERBATIM when the remote party
                // answers (records-compose pattern — never model prose for
                // the first words), and `purpose` grounds its conversation.
                // Guardrails, all typed refusals BEFORE anything reaches the
                // radio: consent recorded (bluetooth scope — placing calls IS
                // phone-line use), the outboundEnabled kill switch (DEFAULT
                // OFF), local quiet hours, and the persisted daily dial cap.
                // A dedicated `outbound` consent scope + wizard checkbox is
                // the documented follow-up before GA; until then the
                // default-off kill switch is the explicit operator opt-in.
                let obj = expect_fields(payload, &["number", "openingLine", "purpose"])?;
                let number = require_str(&obj, "number")?;
                let opening_line = require_str(&obj, "openingLine")?;
                let purpose = optional_str(&obj, "purpose")?;
                let number = validate_sms_recipient(&number)
                    .map_err(|e| CmdError::failed(format!("number: {e}")))?;
                let opening_line = opening_line.trim().to_string();
                if opening_line.is_empty() || opening_line.chars().count() > 500 {
                    return Err(CmdError::failed(
                        "openingLine is required (1-500 chars): the exact first words spoken when they answer",
                    ));
                }
                if purpose.as_deref().is_some_and(|p| p.chars().count() > 1000) {
                    return Err(CmdError::failed("purpose: too long (max 1000 chars)"));
                }
                // Nor rung: a call back or an outreach to a blocked number is
                // refused here, whatever placed it.
                if self.is_blocked_number(&number) {
                    return Err(CmdError::failed(
                        "call.dial refused: the number is on the blocked list (blockedNumbers), and a blocked number is not rung",
                    ));
                }
                // Nor, while calls are kept to the allowed list, a number not
                // on it: a missed call left ringing for the owner is not rung
                // back by the receptionist.
                if let Some(why) = self.not_allowed_by("callsAllowedOnly", &number) {
                    return Err(CmdError::failed(format!("call.dial refused: {why}")));
                }
                self.check_consent("call.dial", crate::consent::Scope::Bluetooth)?;
                let s = &self.store.config.settings;
                let enabled = s
                    .get("outboundEnabled")
                    .map(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
                    .unwrap_or(false);
                if !enabled {
                    return Err(CmdError::failed(
                        "outbound calling is OFF — the operator must set outboundEnabled: true (the kill switch defaults off)",
                    ));
                }
                let int_setting = |key: &str, default: i64| -> i64 {
                    s.get(key).and_then(|v| v.as_i64()).unwrap_or(default)
                };
                let qh_start = int_setting("quietHoursStart", 21);
                let qh_end = int_setting("quietHoursEnd", 8);
                let hour = aokie_core::events::local_hour();
                if quiet_hours_block(qh_start, qh_end, hour) {
                    return Err(CmdError::failed(format!(
                        "quiet hours: automated calls are not placed between {qh_start}:00 and {qh_end}:00 local time (now {hour}:xx) — adjust quietHoursStart/quietHoursEnd if this is wrong"
                    )));
                }
                let max_daily = int_setting("maxDailyDials", 20).max(1) as u32;
                let (used, today) = daily_use(
                    self.store.config.dial_ledger.as_ref(),
                    &aokie_core::events::today_local_ymd(),
                );
                if used >= max_daily {
                    return Err(CmdError::failed(format!(
                        "daily dial cap reached ({used}/{max_daily} today) — raise maxDailyDials or try tomorrow"
                    )));
                }
                let Some(radio) = self.radio.as_ref() else {
                    // No radio, no call — dev mode gets a simulated
                    // acceptance (no events; the browser mock owns demo
                    // parity), real mode a typed refusal.
                    self.require_radio_or_dev("call.dial")?;
                    let call_id = format!("call_{}", uuid::Uuid::new_v4().simple());
                    return Ok(json!({
                        "accepted": true,
                        "queued": true,
                        "simulated": true,
                        "callId": call_id,
                        "to": number,
                    }));
                };
                if radio.current_call_id().is_some() {
                    return Err(CmdError::failed(
                        "a call is already in progress — outbound dialing needs an idle line",
                    ));
                }
                if !radio
                    .status
                    .connected
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    return Err(CmdError::failed(
                        "no phone is connected — reconnect the phone before dialing",
                    ));
                }
                // Count the ATTEMPT before it reaches the radio: a crash
                // between dial and persist must never under-count the cap.
                self.store.config.dial_ledger = Some(crate::config::DialLedger {
                    date: today,
                    count: used + 1,
                });
                self.save_config()?;
                let call_id = format!("call_{}", uuid::Uuid::new_v4().simple());
                let op = operation_id();
                radio
                    .send(crate::radio::RadioControl::Dial {
                        call_id: call_id.clone(),
                        number: number.clone(),
                        purpose,
                        opening_line,
                        op: Some(op.clone()),
                    })
                    .map_err(CmdError::failed)?;
                Ok(json!({
                    "accepted": true,
                    "queued": true,
                    "operationId": op,
                    "via": "radio",
                    "callId": call_id,
                    "to": number,
                    "dialsToday": used + 1,
                    "maxDailyDials": max_daily,
                }))
            }
            "sms.threads" => {
                expect_fields(payload, &[])?;
                // FL-CONN-001: this reads the dev simulator's in-memory threads —
                // it has no real-radio backing yet (AOK-SMS-001), so in real mode
                // it must fail typed instead of presenting fake history.
                self.require_radio_or_dev("sms.threads")?;
                if !self.dev_mode {
                    return Err(CmdError::failed(
                        "sms.threads: Aokie does not read the phone's text history (only the dev simulator has threads) — texts are recorded as they come and go, in the aokie.sms.received and aokie.sms.sent events",
                    ));
                }
                let threads: Vec<Value> = self
                    .mock
                    .sms_threads
                    .iter()
                    .map(|t| {
                        json!({
                            "id": t.id,
                            "phone": t.phone,
                            "messageCount": t.messages.len(),
                            "lastMessageAt": t.messages.last().map(|m| m.at.clone()),
                        })
                    })
                    .collect();
                Ok(json!({"threads": threads}))
            }
            "sms.thread" => {
                let obj = expect_fields(payload, &["threadId"])?;
                let thread_id = require_str(&obj, "threadId")?;
                self.require_radio_or_dev("sms.thread")?;
                if !self.dev_mode {
                    return Err(CmdError::failed(
                        "sms.thread: Aokie does not read the phone's text history (only the dev simulator has threads) — texts are recorded as they come and go, in the aokie.sms.received and aokie.sms.sent events",
                    ));
                }
                let thread = self
                    .mock
                    .sms_threads
                    .iter()
                    .find(|t| t.id == thread_id)
                    .ok_or_else(|| CmdError::failed(format!("unknown thread: {thread_id}")))?;
                let messages: Vec<Value> = thread
                    .messages
                    .iter()
                    .map(|m| {
                        json!({"id": m.id, "direction": m.direction, "body": m.body, "at": m.at})
                    })
                    .collect();
                Ok(json!({"id": thread.id, "phone": thread.phone, "messages": messages}))
            }
            "sms.send" => {
                // The caller's own messageId is read FIRST, before anything
                // can refuse: FormLogic saves the outbound row as `queued`
                // under this id and only an event moves it on. A refused send
                // therefore gets its `aokie.sms.failed` too, or the row would
                // stay queued forever.
                let supplied_id = supplied_sms_message_id(payload);
                match self.sms_send(payload, sink) {
                    Ok(result) => Ok(result),
                    Err(SmsSendError::Refused(err)) => {
                        if let Some(message_id) = supplied_id.as_deref() {
                            self.emit_sms_refused(message_id, payload, &err, sink);
                        }
                        Err(err)
                    }
                    Err(SmsSendError::AfterSent(err)) => Err(err),
                }
            }
            "outbox.redrive" => {
                // Operator redrive (audit OBS-001 / AOK-OUTBOX-001): TARGETED
                // by default — one idempotencyKey revives one row; replaying
                // the whole dead set requires an explicit {"all": true} so a
                // casual redrive can never resurrect an entire historical
                // queue by accident.
                let key = payload.get("idempotencyKey").and_then(Value::as_str);
                let all = payload.get("all").and_then(Value::as_bool) == Some(true);
                if key.is_none() && !all {
                    return Err(CmdError::failed(
                        "outbox.redrive needs {idempotencyKey: \"…\"} for one event, or an explicit {all: true} for the whole dead set",
                    ));
                }
                let revived = self
                    .outbox
                    .redrive_dead(key)
                    .map_err(|e| CmdError::failed(format!("outbox redrive failed: {e}")))?;
                if revived > 0 {
                    eprintln!(
                        "[aokie-plugin] operator redrive revived {revived} dead outbox event(s)"
                    );
                }
                Ok(json!({ "revived": revived }))
            }
            "settings.get" => {
                // AOK-304A: managerPin is WRITE-ONLY. It is never returned here
                // (the desktop console and the cloud relay both read this) — the
                // caller only learns whether one is set, via `managerPinSet`.
                let pin_set = crate::manager_pin::is_set(
                    self.store
                        .config
                        .settings
                        .get("managerPin")
                        .and_then(Value::as_str),
                );
                let obj = expect_fields(payload, &["key"])?;
                match obj.get("key").and_then(Value::as_str) {
                    Some("managerPin") => Ok(json!({
                        "key": "managerPin",
                        "value": Value::Null,
                        "set": pin_set,
                    })),
                    Some(key) => Ok(json!({
                        "key": key,
                        "value": self.store.config.settings.get(key).cloned(),
                    })),
                    None => {
                        let mut public = self.store.config.settings.clone();
                        public.remove("managerPin");
                        Ok(json!({
                            "settings": public,
                            "managerPinSet": pin_set,
                            "configVersion": self.store.config.config_version,
                            "configQuarantined": self.store.quarantined,
                        }))
                    }
                }
            }
            "settings.set" => {
                let obj = payload.as_object().ok_or_else(|| {
                    CmdError::failed("settings.set payload must be an object of key/value pairs")
                })?;
                if obj.is_empty() {
                    return Err(CmdError::failed("settings.set payload is empty"));
                }
                // Typed validation (audit AK-006) — covers the endpoint-URL
                // classification (PRIV-001/C-16) for aiEndpoint/sttEndpoint/
                // ttsEndpoint. ALL keys validate before ANY persist: a batch
                // with one bad key changes nothing.
                for (key, value) in obj {
                    validate_setting(key, value)?;
                }
                // A Desktop that signs consent grants is where consent is
                // decided: a plain settings write cannot turn its enforcement
                // down to warn or off (that would set every signed grant
                // aside). On a host that does not sign (OAIY), the same holds
                // once consent has been recorded on this computer (a grant on
                // record, or one revoked since): warn or off would set the
                // operator's recorded choices aside just the same. Before any
                // was recorded, warn is the explicit pre-consent override.
                // Dev mode never enforces.
                if let Some(mode) = obj.get("consentMode").and_then(Value::as_str) {
                    let lowered = crate::consent::ConsentMode::from_setting(Some(mode));
                    if lowered != crate::consent::ConsentMode::Enforce && !self.dev_mode {
                        if self.consent_verify_key().is_some() {
                            return Err(CmdError::failed(format!(
                                "settings.set refused: consentMode {:?} — this Desktop signs consent grants, so enforcement stays on (revoke consent to stop sensitive processing)",
                                mode
                            )));
                        }
                        if crate::consent::load(&self.data_dir).is_some()
                            || crate::consent::floor(&self.data_dir).is_some()
                        {
                            return Err(CmdError::failed(format!(
                                "settings.set refused: consentMode {:?} — consent has been recorded on this computer, so enforcement stays on (revoke consent to stop sensitive processing, or record it again to change what it allows)",
                                mode
                            )));
                        }
                    }
                }
                // The two reserved Desktop adapters are deliberately narrow:
                // text transcript in, text reply out. Normalize the complete
                // prospective settings bag so every writer (native UI, linked
                // FormLogic app, or direct connector call) gets the same raw
                // model and can never retain/enable caller-audio attachment.
                let mut normalized_obj = obj.clone();
                normalize_codex_live_call_settings(
                    &mut normalized_obj,
                    &self.store.config.settings,
                );
                let obj = &normalized_obj;
                // CONSENT-001 destination enforcement is evaluated against
                // the COMPLETE prospective bag and its prospective mode. An
                // endpoint selected in the same write as `consentMode=enforce`
                // therefore cannot ride the old `warn` posture. An ungranted
                // enforce-mode configuration is persisted as an inert setup
                // (so the wizard can disclose exactly what was selected), but
                // the live radio is stopped and remains gated until a complete
                // grant is recorded.
                let mut prospective_settings = self.store.config.settings.clone();
                for (key, value) in obj {
                    prospective_settings.insert(key.clone(), value.clone());
                }
                validate_realtime_voice_settings(&prospective_settings)?;
                let prospective_mode = self.consent_mode_for_settings(&prospective_settings);
                let loaded_consent = self.consent_loaded();
                let realtime_block = validate_realtime_voice_consent(
                    &prospective_settings,
                    loaded_consent.grant.as_ref(),
                    &aokie_core::events::now_iso8601(),
                )
                .err();
                let destination_block = if realtime_block.is_some() {
                    realtime_block
                } else if prospective_mode == crate::consent::ConsentMode::Enforce {
                    validate_effective_destinations(
                        &prospective_settings,
                        loaded_consent.grant.as_ref(),
                    )
                    .err()
                } else {
                    None
                };
                // AOK-304A: seal the managerPin write BEFORE it touches disk (or
                // the settings.get readback). Done up front so a seal failure
                // changes nothing (all-or-nothing, like validation above).
                let sealed_manager_pin = match obj.get("managerPin") {
                    Some(v) => Some(
                        crate::manager_pin::seal(v.as_str().unwrap_or("")).map_err(|e| {
                            CmdError::failed(format!("cannot secure managerPin: {e}"))
                        })?,
                    ),
                    None => None,
                };
                let destination_blocked = destination_block.is_some();
                if let Some(reason) = destination_block {
                    eprintln!(
                        "[aokie-plugin] enforce-mode configuration blocked pending consent: {reason}"
                    );
                    self.block_radio_for_consent(reason);
                }
                for (key, value) in obj {
                    if key == "managerPin" {
                        // Never persist the plaintext PIN — store the sealed token.
                        self.store.config.settings.insert(
                            key.clone(),
                            json!(sealed_manager_pin.clone().unwrap_or_default()),
                        );
                    } else {
                        self.store
                            .config
                            .settings
                            .insert(key.clone(), value.clone());
                    }
                }
                self.store.config.config_version += 1;
                self.save_config()?;
                // A warn→enforce transition must reconcile the already-live
                // radio against the newly active scope gates too. Destination
                // failures were handled above; Bluetooth/transcription gaps
                // cannot be allowed to keep processing on a warn-started
                // runtime.
                if !destination_blocked
                    && prospective_mode == crate::consent::ConsentMode::Enforce
                    && obj.contains_key("consentMode")
                {
                    for scope in [
                        crate::consent::Scope::Bluetooth,
                        crate::consent::Scope::Transcription,
                    ] {
                        if let crate::consent::ConsentDecision::Deny(reason) =
                            self.consent_gate(scope)
                        {
                            eprintln!(
                                "[aokie-plugin] enforce-mode transition stopped the radio: {reason}"
                            );
                            self.block_radio_for_consent(reason);
                            break;
                        }
                    }
                }
                for (setting, env) in [
                    ("aiEndpoint", "AOKIE_AI_ENDPOINT"),
                    ("realtimeVoiceEndpoint", "AOKIE_REALTIME_VOICE_ENDPOINT"),
                    (
                        "realtimeVoiceDestination",
                        "AOKIE_REALTIME_VOICE_DESTINATION",
                    ),
                ] {
                    if obj.contains_key(setting) {
                        apply_endpoint_env_from_settings(&self.store.config.settings, setting, env);
                    }
                }
                if obj.contains_key("realtimeVoiceMode") {
                    if realtime_voice_selected(&self.store.config.settings) {
                        std::env::set_var("AOKIE_REALTIME_VOICE_MODE", "desktop_realtime");
                    } else {
                        std::env::remove_var("AOKIE_REALTIME_VOICE_MODE");
                    }
                }
                for (setting, env, fallback) in [
                    ("realtimeVoice", "AOKIE_REALTIME_VOICE", "marin"),
                    (
                        "realtimeTurnDetection",
                        "AOKIE_REALTIME_TURN_DETECTION",
                        "server_vad",
                    ),
                ] {
                    if obj.contains_key(setting) {
                        let value = self
                            .store
                            .config
                            .settings
                            .get(setting)
                            .and_then(Value::as_str)
                            .filter(|value| !value.trim().is_empty())
                            .unwrap_or(fallback);
                        std::env::set_var(env, value);
                    }
                }
                if obj.contains_key("realtimeMaxOutputTokens") {
                    let value = self
                        .store
                        .config
                        .settings
                        .get("realtimeMaxOutputTokens")
                        .and_then(Value::as_i64)
                        .unwrap_or(4096)
                        .clamp(64, 4096);
                    std::env::set_var("AOKIE_REALTIME_MAX_OUTPUT_TOKENS", value.to_string());
                }
                // Replacing an inert ungranted endpoint with a destination
                // the current grant already covers (or explicitly returning
                // to warn/off) can safely clear that destination-specific
                // latch and retry normal startup. Scope gates are rechecked by
                // ensure_radio_started before any hardware is touched.
                let consent_relevant_change = obj.contains_key("consentMode")
                    || CONSENT_DESTINATION_SETTING_KEYS
                        .iter()
                        .any(|key| obj.contains_key(*key));
                if !destination_blocked
                    && consent_relevant_change
                    && self
                        .consent_blocked
                        .as_deref()
                        .is_some_and(is_effective_destination_block)
                {
                    self.consent_blocked = None;
                    self.ensure_radio_started();
                    self.try_start_configured_companion_gateway();
                }
                // Stamp the live revision into the radio status so the NEXT
                // call.ended records which configuration it ran under
                // (audit AOK-CONFIG-002).
                if let Some(radio) = self.radio.as_ref() {
                    radio.status.config_version.store(
                        self.store.config.config_version,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                // Live-reconfigure a running receptionist so a flow (or the desktop)
                // can push the Receptionist Settings — persona/greeting/voice/model —
                // and have them take effect on the current call, no reconnect. Only
                // the agent-shaping keys trip this; other settings just persist.
                // Call screening (spec Phase 0) applies LIVE: set env from the
                // merged config, then tell the running radio to reload — a
                // block/unblock takes effect on the NEXT call, no reconnect.
                let screening_key = obj.keys().any(|k| {
                    matches!(
                        k.as_str(),
                        "blockedNumbers"
                            | "acceptPattern"
                            | "rejectPrivate"
                            | "allowedNumbers"
                            | "callsAllowedOnly"
                            | "otherCallers"
                            | "screenMessage"
                            | "blockedMessage"
                            | "managerNumbers"
                            | "managerPin"
                    )
                });
                if screening_key {
                    apply_screening_env(&self.store.config.settings);
                    if let Some(radio) = self.radio.as_ref() {
                        let _ = radio.send(crate::radio::RadioControl::ReloadScreening);
                    }
                }
                let agent_key = has_receptionist_config_key(obj);
                let radio_running = self.radio.is_some();
                if agent_key {
                    if let Some(radio) = self.radio.as_ref() {
                        let _ = radio.send(crate::radio::RadioControl::Configure {
                            persona: string_setting(obj, "persona"),
                            greeting: string_setting(obj, "greeting"),
                            model: string_setting(obj, "aiModel"),
                            endpoint: endpoint_update(obj, "aiEndpoint"),
                        });
                    }
                }
                // Truthful apply-state per key (audit AK-006): live keys only
                // count as applied when a radio is actually running to receive
                // the Configure; everything else waits for the next connect.
                let mut applied_live: Vec<&String> = Vec::new();
                let mut applies_at_reconnect: Vec<&String> = Vec::new();
                for key in obj.keys() {
                    // (Aokie's own speech settings apply nowhere: kept, unread.)
                    if OWN_SPEECH_KEYS.contains(&key.as_str()) {
                        continue;
                    }
                    match setting_spec(key) {
                        Some(spec) if spec.applies_live && radio_running => applied_live.push(key),
                        Some(_) => applies_at_reconnect.push(key),
                        None => {}
                    }
                }
                // AOK-304A: the response is a READ path too — redact managerPin
                // exactly like settings.get (the relay carries this response to
                // the web console on every settings save).
                let mut public = self.store.config.settings.clone();
                public.remove("managerPin");
                Ok(json!({
                    "settings": public,
                    "managerPinSet": crate::manager_pin::is_set(
                        self.store
                            .config
                            .settings
                            .get("managerPin")
                            .and_then(Value::as_str),
                    ),
                    "configVersion": self.store.config.config_version,
                    "appliedLive": applied_live,
                    "appliesAtReconnect": applies_at_reconnect,
                    "radioStarted": self.radio.is_some(),
                    "blocked": self.consent_blocked,
                }))
            }
            other => Err(CmdError::failed(format!("unknown command: {other}"))),
        }
    }

    /// Dev-mode scripted lifecycle (contract §4): one correlation id,
    /// contract-ordered events, every step written to the outbox.
    fn run_simulated_call(&mut self, sink: &mut dyn Sink) -> Result<Value, CmdError> {
        let corr = format!("call_{}", uuid::Uuid::new_v4().simple());
        let caller = "+61412345678";
        let dongle = dongle_catalog::DEFAULT_CATALOG[0];
        let started_at = now_iso8601();

        let mut emitted: Vec<String> = Vec::new();
        let mut emit = |plugin: &mut Plugin, ev: aokie_core::events::DesktopEvent| {
            // The scripted run records EVERY step in the outbox so
            // integration tests can assert write-before-emit.
            emit_event(
                sink,
                &plugin.outbox,
                &ev,
                true,
                crate::event_bridge::EmitMode::for_host(
                    plugin.ack_mode,
                    plugin.dev_mode || crate::event_bridge::legacy_host_allowed(),
                ),
            )
            .map_err(CmdError::failed)?;
            emitted.push(ev.name.clone());
            Ok::<(), CmdError>(())
        };

        emit(
            self,
            aokie_event(
                crate::contract::events::DONGLE_DETECTED,
                &corr,
                json!({"vid": dongle.vid, "pid": dongle.pid, "tier": dongle.tier, "source": "mock"}),
            ),
        )?;
        emit(
            self,
            aokie_event(
                crate::contract::events::DONGLE_READY,
                &corr,
                json!({"vid": dongle.vid, "pid": dongle.pid}),
            ),
        )?;
        emit(
            self,
            aokie_event(
                crate::contract::events::CALL_INCOMING,
                &corr,
                json!({"callId": corr, "from": caller, "at": started_at}),
            ),
        )?;
        self.mock.current_call = Some(MockCall {
            correlation_id: corr.clone(),
            caller: caller.to_string(),
            state: MockCallState::Incoming,
            started_at: started_at.clone(),
            turns: 0,
        });

        emit(
            self,
            aokie_event(
                crate::contract::events::CALL_ANSWERED,
                &corr,
                json!({"at": now_iso8601()}),
            ),
        )?;
        if let Some(call) = self.mock.current_call.as_mut() {
            call.state = MockCallState::Active;
        }

        emit(
            self,
            aokie_turn_event(
                true,
                &corr,
                1,
                json!({
                    "callId": corr, "turn": 1, "at": now_iso8601(), "speaker": "caller",
                    "text": "Hi, I'd like to book an appointment for tomorrow morning.",
                }),
            ),
        )?;
        emit(
            self,
            aokie_turn_event(
                true,
                &corr,
                2,
                json!({
                    "callId": corr, "turn": 2, "at": now_iso8601(), "speaker": "bot",
                    "text": "Sure — we have 9:30 am available. I'll text you a confirmation.",
                    "delivery": "complete",
                }),
            ),
        )?;
        if let Some(call) = self.mock.current_call.as_mut() {
            call.turns = 2;
        }

        let ended_data = json!({
            "at": now_iso8601(),
            "durationMs": 42_000,
            "turns": 2,
            "callId": corr,
            "from": caller,
            "callerPhone": caller,
            "durationSeconds": 42,
            "outcome": "completed",
            "reason": "remote_or_operator",
            "direction": "inbound",
            "manager": false,
            "configVersion": self.store.config.config_version,
        });
        emit(
            self,
            aokie_event(
                crate::contract::events::CALL_ENDED,
                &corr,
                ended_data.clone(),
            ),
        )?;
        let mut settled_data = ended_data;
        settled_data["transcriptSettledAt"] = json!(now_iso8601());
        settled_data["transcriptCorrectionTimedOut"] = json!(false);
        emit(
            self,
            aokie_event(
                crate::contract::events::CALL_TRANSCRIPT_SETTLED,
                &corr,
                settled_data,
            ),
        )?;
        if let Some(call) = self.mock.current_call.as_mut() {
            call.state = MockCallState::Ended;
        }

        let sms_at = now_iso8601();
        let sms_body = "CONFIRM 9:30am";
        emit(
            self,
            aokie_event(
                crate::contract::events::SMS_RECEIVED,
                &corr,
                json!({"from": caller, "body": sms_body, "at": sms_at}),
            ),
        )?;
        let thread = self.mock.thread_for(caller);
        let msg_id = format!("sms_{}", uuid::Uuid::new_v4().simple());
        thread.messages.push(MockSmsMessage {
            id: msg_id,
            direction: "in",
            body: sms_body.to_string(),
            at: sms_at,
        });

        let counts = self.outbox_counts()?;
        Ok(json!({
            "simulated": "call",
            "correlationId": corr,
            "events": emitted,
            "outbox": {
                "pending": counts.pending,
                "sent": counts.sent,
                "failed": counts.failed,
                "dead": counts.dead,
            },
        }))
    }

    /// Truthful health (audit INT-006/C-15): computed from what this build
    /// and process can actually DO, never a constant "ok". `degraded` means
    /// answering/speaking is impaired (no voice output compiled, radio not
    /// up in real mode, dead outbox rows awaiting redrive); components let
    /// the host show WHICH dependency broke.
    fn build_health(&self) -> Value {
        let voice = cfg!(feature = "voice");
        let counts = self.outbox.counts().unwrap_or_default();
        let mut reasons: Vec<String> = Vec::new();
        if !voice {
            reasons.push("voice feature not compiled — the receptionist cannot speak".to_string());
        }
        let radio = match self.radio.as_ref() {
            Some(r) => {
                if let Some(e) = r.last_error() {
                    reasons.push(format!("radio error: {e}"));
                } else if !r.is_initialized() {
                    reasons.push("radio starting (dongle not initialised yet)".to_string());
                } else if !r.is_connected() {
                    // A receptionist line with no phone linked CANNOT take
                    // calls — health must not read "ok" on a dead line
                    // (observed live 2026-07-13: a mid-call Bluetooth
                    // supervision timeout dropped the link and the phone
                    // never reconnected; health stayed green while every
                    // subsequent call rang unanswered). The fix is on the
                    // phone: reconnect to the dongle from Bluetooth settings.
                    reasons.push(
                        "no phone connected — the receptionist cannot take calls; reconnect the phone to 'Aokie AI Assistant' in its Bluetooth settings"
                            .to_string(),
                    );
                }
                // AOK-VOICE-001: a KNOWN voice failure (asset preflight / live
                // engine or synthesis failure) is a concrete degraded state —
                // auto-answer is blocked while either slot is set, so health
                // must say WHY the receptionist isn't picking up.
                let stt_err = r.stt_error();
                let tts_err = r.tts_error();
                let realtime_selected = r.realtime_selected();
                let realtime_error = r.realtime_error();
                if realtime_selected {
                    if let Some(error) = &realtime_error {
                        reasons.push(format!("realtime voice: {error}"));
                    }
                } else {
                    if let Some(e) = &stt_err {
                        reasons.push(format!("voice: {e}"));
                    }
                    if let Some(e) = &tts_err {
                        reasons.push(format!("voice: {e}"));
                    }
                }
                // VOICE-001: the loopback self-test — running (None) or failed
                // both degrade readiness (auto-answer is blocked either way).
                let self_test = r.self_test();
                if !realtime_selected {
                    match &self_test {
                        None => reasons.push(
                            "voice self-test still running — auto-answer arms once it passes"
                                .to_string(),
                        ),
                        Some(st) if !st.ok => {
                            reasons.push(format!("voice self-test failed: {}", st.detail))
                        }
                        Some(_) => {}
                    }
                }
                json!({
                    "present": true,
                    "initialized": r.is_initialized(),
                    "phoneConnected": r.is_connected(),
                    "callActive": r.is_call_active(),
                    "staleSttResults": r.stale_stt_results(),
                    "duplex": r.duplex_counters(),
                    // Phase 4 observe lane: waiting episodes + last callheld
                    // indicator state (soak data for the switchboard slice).
                    "callWaiting": r.call_waiting_diagnostics(),
                    "error": r.last_error(),
                    "voiceRuntime": {
                        "ready": if realtime_selected {
                            realtime_error.is_none()
                        } else {
                            stt_err.is_none() && tts_err.is_none()
                                && self_test.as_ref().is_some_and(|st| st.ok)
                        },
                        "sttError": stt_err,
                        "ttsError": tts_err,
                        "realtime": {
                            "selected": realtime_selected,
                            "ready": r.realtime_ready(),
                            "destination": r.realtime_destination(),
                            "error": realtime_error,
                        },
                        "selfTest": self_test.map(|st| json!({
                            "ok": st.ok,
                            "at": st.at,
                            "durationMs": st.duration_ms,
                            "detail": st.detail,
                        })),
                    },
                })
            }
            None => {
                if !self.dev_mode {
                    if let Some(reason) = self.consent_blocked.as_deref() {
                        reasons.push(format!("consent required: {reason}"));
                    } else {
                        let cause = self
                            .radio_start_error
                            .as_deref()
                            .unwrap_or("no dongle / driver not bound");
                        reasons.push(format!("radio not running ({cause})"));
                    }
                }
                json!({ "present": false, "startError": self.radio_start_error })
            }
        };
        if counts.dead > 0 {
            reasons.push(format!("{} dead outbox event(s) need redrive", counts.dead));
        }
        // AOK-DUR-001 item 3: an ack-incapable PRODUCTION host is UNHEALTHY —
        // essential events are held in the outbox (RequireAck) rather than
        // degraded to write-means-sent; with the explicit override the
        // downgrade is still surfaced. Dev mode (mock host) is exempt.
        if self.initialized && !self.ack_mode && !self.dev_mode {
            reasons.push(if crate::event_bridge::legacy_host_allowed() {
                "host does not support eventAck — legacy write-means-sent delivery in use (explicitly allowed)"
                    .to_string()
            } else {
                "host does not support eventAck — essential events are HELD in the outbox until an ack-capable host connects"
                    .to_string()
            });
        }
        // Replay-thread liveness (audit AOK-OUTBOX-002): durable delivery
        // silently freezing is exactly the failure health must not hide.
        let replay_age = self.replay_heartbeat.as_ref().map(|hb| {
            let v = hb.load(std::sync::atomic::Ordering::Relaxed);
            if v == 0 {
                u64::MAX
            } else {
                crate::event_bridge::unix_now().saturating_sub(v)
            }
        });
        match replay_age {
            Some(u64::MAX) => reasons
                .push("outbox replay thread failed to start — durable delivery halted".to_string()),
            Some(age) if age > 30 => reasons.push(format!(
                "outbox replay thread stalled ({age}s since last tick) — durable delivery frozen"
            )),
            _ => {}
        }
        if self.store.quarantined {
            reasons.push(
                "settings file was corrupt — quarantined; recovered last-known-good backup or safe defaults (auto-answer OFF)"
                    .to_string(),
            );
        }
        for what in &self.storage_quarantined {
            reasons.push(format!(
                "the {what} was corrupt and was started fresh at launch — undelivered events or command results in it are no longer replayed"
            ));
        }
        // AOK-CONSENT-001: consent posture. A hard block (enforce + no valid
        // grant) or an unrecorded-consent warning both degrade readiness so
        // the operator sees WHY the phone is offline / at risk.
        let consent_mode = self.consent_mode();
        let consent_loaded = self.consent_loaded();
        let consent_grant = consent_loaded.grant.clone();
        let consent_decision = crate::consent::evaluate(
            consent_grant.as_ref(),
            crate::consent::CURRENT_CONSENT_VERSION,
            consent_mode,
            crate::consent::Scope::Bluetooth,
            &aokie_core::events::now_iso8601(),
        );
        // Only a DENY (enforce mode, actually blocking the radio) degrades
        // readiness. In `warn` mode the operator can't act on it yet (no
        // wizard) and sensitive work still runs, so it's surfaced in the
        // consent component below — not flagged as degraded, which would be
        // permanent amber noise on every install.
        if let crate::consent::ConsentDecision::Deny(r) = &consent_decision {
            let reason = format!("consent required: {r}");
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
        let consent = json!({
            "mode": consent_mode.as_str(),
            "recorded": consent_grant.is_some(),
            "recordedVersion": consent_grant.as_ref().map(|g| g.version),
            "requiredVersion": crate::consent::CURRENT_CONSENT_VERSION,
            "bluetoothAllowed": !consent_decision.is_denied(),
            "blocked": self.consent_blocked,
        });
        // PROC-001 item 4: the RESPONDER — whatever produces the receptionist's
        // replies — is part of readiness, not just ears (STT) and mouth (TTS).
        //   agent mode (aiReceptionist on): the in-plugin agent needs a live LLM;
        //     the radio's background probe records reachability in llm_error and
        //     auto-answer is blocked while it is set.
        //   flow mode: replies come from HOST flows — the plugin can't probe the
        //     host's flow link from here, so health names where to look instead
        //     of guessing.
        let agent_mode = self
            .store
            .config
            .settings
            .get("aiReceptionist")
            .map(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
            .unwrap_or(false);
        let realtime_mode = self
            .store
            .config
            .settings
            .get("realtimeVoiceMode")
            .and_then(Value::as_str)
            == Some("desktop_realtime");
        let llm_err = self.radio.as_ref().and_then(|r| r.llm_error());
        let realtime_err = self.radio.as_ref().and_then(|r| r.realtime_error());
        if agent_mode && !realtime_mode {
            if let Some(e) = &llm_err {
                reasons.push(format!(
                    "responder: {e} — auto-answer is blocked (calls ring through) until the LLM recovers"
                ));
            }
        }
        let responder = json!({
            "mode": if realtime_mode { "desktop_realtime" } else if agent_mode { "agent" } else { "flow" },
            // Flow mode reads `ready` (the plugin can't disprove it); the note
            // says where the real check lives.
            "ready": if realtime_mode {
                self.radio.is_some() && realtime_err.is_none()
            } else {
                !agent_mode || llm_err.is_none()
            },
            "llmError": if realtime_mode { Value::Null } else { json!(llm_err) },
            "realtimeError": realtime_err,
            "note": if realtime_mode {
                json!("raw call PCM is brokered through FormLogic Desktop to the consented provider; local STT/LLM/TTS readiness does not gate normal Realtime callers")
            } else if agent_mode {
                Value::Null
            } else {
                json!("replies are produced by host flows — check the desktop's FormLogic link and the reply flow binding")
            },
        });
        let companion = self
            .companion_gateway
            .as_ref()
            .map(|gateway| gateway.status());
        if let Some(status) = companion.as_ref().filter(|status| !status.connected) {
            reasons.push(format!(
                "Companion gateway is {:?}{}",
                status.phase,
                status
                    .last_error
                    .as_deref()
                    .map(|error| format!(": {error}"))
                    .unwrap_or_default()
            ));
        }
        json!({
            "status": if reasons.is_empty() { "ok" } else { "degraded" },
            "detail": if reasons.is_empty() { Value::Null } else { json!(reasons.join("; ")) },
            "components": {
                "voice": voice,
                "devMode": self.dev_mode,
                "radio": radio,
                "responder": responder,
                "companionGateway": companion,
                "consent": consent,
                "outbox": {
                    "pending": counts.pending,
                    "failed": counts.failed,
                    "dead": counts.dead,
                    // AOK-DUR-001: whether the host confirms durable receipt.
                    "ackMode": self.ack_mode,
                },
                "config": {
                    "version": self.store.config.config_version,
                    "quarantined": self.store.quarantined,
                },
                // Build provenance (audit CROSS-OBS-001): WHICH build answered.
                "build": {
                    "version": env!("CARGO_PKG_VERSION"),
                    "ref": env!("AOKIE_BUILD_REF"),
                },
            },
        })
    }

    /// The mock's current call id (any state) — the `callId` guard target
    /// when no radio is present.
    fn mock_call_id(&self) -> Option<String> {
        self.mock
            .current_call
            .as_ref()
            .map(|c| c.correlation_id.clone())
    }

    fn require_call(
        &mut self,
        allowed: &[MockCallState],
        command: &str,
    ) -> Result<&mut MockCall, CmdError> {
        match self.mock.current_call.as_mut() {
            Some(call) if allowed.contains(&call.state) => Ok(call),
            Some(call) => Err(CmdError::failed(format!(
                "{command}: call {} is {}, not {}",
                call.correlation_id,
                call.state.as_str(),
                allowed
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join("/")
            ))),
            None => Err(CmdError::failed(format!("{command}: no active call"))),
        }
    }

    fn save_config(&self) -> Result<(), CmdError> {
        self.store
            .save()
            .map_err(|e| CmdError::failed(format!("cannot persist settings: {e}")))
    }

    /// Bind the WinUSB driver to a Bluetooth dongle so the aokie radio stack can claim it. vid/pid
    /// come from the payload (`{vid, pid}`), else the configured preferred dongle. Windows-only
    /// (WinUSB); the elevated `aokie-driver-helper.exe` performs the install, so a UAC prompt appears
    /// on the machine running FormLogic Desktop. A target the installer refuses (absent dongle, one
    /// it does not know, no helper) is a typed command_failed at once; the install itself then runs
    /// as a driver step off this command loop (`aokie_dongle::driver_job`): the answer is
    /// `accepted` with the step, and `dongle.list`'s `driverJob` says when it is done or why it
    /// failed (a declined UAC prompt among them). It used to block here for up to two minutes,
    /// past the host's 20 s, and the screen offered a second elevated install meanwhile.
    #[cfg(target_os = "windows")]
    fn install_driver(&self, payload: &Value) -> Result<Value, CmdError> {
        let obj = payload.as_object().cloned().unwrap_or_default();
        let local_signing = if accepts_local_signing(&obj)? {
            aokie_dongle::installer::LocalSigning::AcceptedForThisInstall
        } else {
            aokie_dongle::installer::LocalSigning::NotAccepted
        };
        let (vid, pid) = if obj.contains_key("vid") || obj.contains_key("pid") {
            (require_u16(&obj, "vid")?, require_u16(&obj, "pid")?)
        } else if let Some(pref) = &self.store.config.preferred_dongle {
            (pref.vid, pref.pid)
        } else {
            return Err(CmdError::failed(
                "dongle.installDriver needs vid + pid (or set a preferred dongle via dongle.setPreferred first)",
            ));
        };
        aokie_dongle::installer::check_target(vid, pid)
            .map_err(|e| CmdError::failed(format!("WinUSB driver install failed: {e}")))?;
        self.adopt_running_driver_helper();
        let work_dir = self.data_dir.join("winusb-install");
        let job = aokie_dongle::driver_job::start("install", vid, pid, move || {
            aokie_dongle::installer::install_winusb(vid, pid, &work_dir, local_signing)
                .map(|_| json!({"installed": true, "backend": "aokie-helper"}))
                .map_err(|e| format!("WinUSB driver install failed: {e}"))
        })
        .map_err(CmdError::failed)?;
        Ok(json!({
            "accepted": true,
            "installed": false,
            "vid": vid,
            "pid": pid,
            "backend": "aokie-helper",
            "job": job,
        }))
    }

    /// Linux: let this user open the dongle. No driver is installed (the radio takes the dongle from `btusb` itself
    /// when it opens it); what stands in the way is the dongle's device node, which is root's. The udev rule
    /// (`aokie_dongle_linux::udev_rule_path`) hands the catalog's dongles, and this one with the unknown-dongle
    /// opt-in, to the user at the console; it is put in place through pkexec (the desktop's own password prompt)
    /// and applied to the dongle plugged in. vid/pid from the payload, else the preferred dongle. A controller the
    /// catalog does not name is refused without the opt-in: a computer's own Bluetooth is one. The password prompt
    /// waits on the person, so the rule goes in as a driver step off this command loop, as Windows' install does:
    /// the answer is `accepted`, and `dongle.list`'s `driverJob` says when it is done.
    #[cfg(target_os = "linux")]
    fn install_driver(&self, payload: &Value) -> Result<Value, CmdError> {
        use aokie_core::dongle_catalog::{DongleCompatTier, DongleId};
        use aokie_dongle::aokie_dongle_linux::{install_rule, render_udev_rule, udev_rule_path};
        let obj = payload.as_object().cloned().unwrap_or_default();
        let (vid, pid) = if obj.contains_key("vid") || obj.contains_key("pid") {
            (require_u16(&obj, "vid")?, require_u16(&obj, "pid")?)
        } else if let Some(pref) = &self.store.config.preferred_dongle {
            (pref.vid, pref.pid)
        } else {
            return Err(CmdError::failed(
                "dongle.installDriver needs vid + pid (or set a preferred dongle via dongle.setPreferred first)",
            ));
        };
        let known = dongle_catalog::dongle_tier(vid, pid).is_some();
        if !known && !dongle_catalog::unknown_dongle_opted_in() {
            return Err(CmdError::failed(format!(
                "{vid:04x}:{pid:04x} is not a dongle Aokie knows, and on Linux a computer's own Bluetooth is a controller \
                 like it: Aokie leaves it to the system. To let Aokie take it anyway, set \
                 AOKIE_INSTALL_UNKNOWN_DONGLE={} before OAIY starts.",
                dongle_catalog::UNKNOWN_DONGLE_OPT_IN
            )));
        }
        let mut ids = dongle_catalog::list_known_dongles();
        if !known {
            ids.push(DongleId { vid, pid, tier: DongleCompatTier::Beta });
        }
        let permissive = std::env::var("AOKIE_UDEV_PERMISSIVE").as_deref() == Ok("1");
        let rule = render_udev_rule(&ids, permissive);
        let job = aokie_dongle::driver_job::start("install", vid, pid, move || {
            install_rule(&rule, vid, pid)
                .map(|()| json!({"installed": true, "backend": "udev", "rule": udev_rule_path()}))
                .map_err(|e| format!("the dongle's access rule was not put in place: {e}"))
        })
        .map_err(CmdError::failed)?;
        Ok(json!({
            "accepted": true,
            "installed": false,
            "vid": vid,
            "pid": pid,
            "backend": "udev",
            "rule": udev_rule_path(),
            "job": job,
        }))
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    fn install_driver(&self, _payload: &Value) -> Result<Value, CmdError> {
        Err(CmdError::failed(
            "dongle.installDriver is a Windows (WinUSB) and Linux (access) step: this system installs nothing, Aokie opens the dongle as it is",
        ))
    }

    /// AOK-DRIVER-001: revert a dongle Aokie bound to WinUSB back to its
    /// in-box driver. Elevated (UAC on the host). vid/pid from the payload
    /// or the configured preferred dongle. A driver step, as the install is:
    /// `accepted` at once, and `dongle.list`'s `driverJob` is `done` only once
    /// the dongle is read back on a driver other than WinUSB (its `result`
    /// names it), `failed` otherwise.
    ///
    /// The target is checked by the restore's own gate (on WinUSB from
    /// Aokie's package), not the install's catalog: Aokie 0.0.2 bound adapters
    /// the catalog no longer names (a laptop's Realtek 0bda:c822), and those
    /// must still be given back (review 3 #19). The radio is stopped first: it
    /// holds the dongle open through WinUSB, and Windows cannot restart an open
    /// device to have it choose its driver again. Never in the middle of a
    /// call, which that would end. It is started again once the step is over
    /// (`revive_radio` waits while a driver step runs).
    #[cfg(target_os = "windows")]
    fn restore_driver(&mut self, payload: &Value) -> Result<Value, CmdError> {
        let obj = payload.as_object().cloned().unwrap_or_default();
        let (vid, pid) = if obj.contains_key("vid") || obj.contains_key("pid") {
            (require_u16(&obj, "vid")?, require_u16(&obj, "pid")?)
        } else if let Some(pref) = &self.store.config.preferred_dongle {
            (pref.vid, pref.pid)
        } else {
            return Err(CmdError::failed(
                "dongle.restoreDriver needs vid + pid (or set a preferred dongle via dongle.setPreferred first)",
            ));
        };
        aokie_dongle::installer::check_restore_target(vid, pid)
            .map_err(|e| CmdError::failed(format!("restore original driver failed: {e}")))?;
        self.adopt_running_driver_helper();
        if let Some(running) = aokie_dongle::driver_job::current().filter(|job| job.is_running()) {
            return Err(CmdError::failed(format!(
                "restore original driver failed: a driver step ({}) is still running, started {}: wait for it to finish",
                running.kind, running.started_at
            )));
        }
        let on_dongle = crate::backend::TransportMode::from_setting(
            self.store.config.settings.get("transportMode"),
        ) != crate::backend::TransportMode::Native;
        if on_dongle {
            if let Some(radio) = self.radio.as_ref() {
                if radio.current_call_id().is_some() || radio.is_call_active() {
                    return Err(CmdError::failed(
                        "restore original driver failed: a call is on the line, and the restore takes the dongle from Aokie's radio, which ends the call: try again once it is over",
                    ));
                }
            }
            if let Some(gateway) = self.companion_gateway.take() {
                gateway.stop();
            }
            if let Some(radio) = self.radio.take() {
                eprintln!("[aokie-plugin] the radio is stopped for the dongle's driver restore");
                self.retire_radio(radio, "driver-restore shutdown");
            }
            // Started again once the restore is over (`revive_radio` waits while a driver step runs): back on the
            // dongle where the restore failed, and saying why it cannot open it where the dongle is Windows' now.
            self.radio_start_error =
                Some("stopped for the dongle's driver restore; started again once it is over".to_string());
        }
        let work_dir = self.data_dir.join("winusb-install");
        let job = aokie_dongle::driver_job::start("restore", vid, pid, move || {
            aokie_dongle::installer::restore_original_driver(vid, pid, &work_dir)
                .map(|driver| json!({"restored": true, "driver": driver}))
                .map_err(|e| format!("restore original driver failed: {e}"))
        })
        .map_err(CmdError::failed)?;
        Ok(json!({"accepted": true, "restored": false, "vid": vid, "pid": pid, "job": job}))
    }

    #[cfg(not(target_os = "windows"))]
    fn restore_driver(&mut self, _payload: &Value) -> Result<Value, CmdError> {
        Err(CmdError::failed(
            "dongle.restoreDriver is a Windows step (WinUSB): this system installed no driver, so there is none to restore",
        ))
    }

    /// AOK-DRIVER-001: remove every Aokie-signed certificate from the
    /// machine trust stores (clean-uninstall path). Elevated (UAC), so a
    /// driver step as the install is: `accepted`, then `dongle.list`'s
    /// `driverJob`.
    #[cfg(target_os = "windows")]
    fn remove_certs(&self, payload: &Value) -> Result<Value, CmdError> {
        expect_fields(payload, &[])?;
        self.adopt_running_driver_helper();
        let work_dir = self.data_dir.join("winusb-install");
        let job = aokie_dongle::driver_job::start("removeCerts", 0, 0, move || {
            aokie_dongle::installer::remove_aokie_certs(&work_dir)
                .map(|()| json!({"removed": true}))
                .map_err(|e| format!("remove Aokie certs failed: {e}"))
        })
        .map_err(CmdError::failed)?;
        Ok(json!({"accepted": true, "removed": false, "job": job}))
    }

    /// A driver helper an earlier run of this plugin started and did not see
    /// to its end (OAIY started Aokie again while it ran) is reported, and
    /// waited for, as the step running (review 3 #18;
    /// `aokie_dongle::installer::adopt_running_helper`): the screen keeps
    /// Install off, and another step is refused meanwhile. Looked for at
    /// `plugin.init` and before each radio revive too (review 4 #19), so the
    /// radio does not start on a dongle the helper is still rebinding.
    #[cfg(target_os = "windows")]
    fn adopt_running_driver_helper(&self) {
        aokie_dongle::installer::adopt_running_helper(&self.data_dir.join("winusb-install"));
    }

    #[cfg(not(target_os = "windows"))]
    fn adopt_running_driver_helper(&self) {}

    #[cfg(not(target_os = "windows"))]
    fn remove_certs(&self, _payload: &Value) -> Result<Value, CmdError> {
        Err(CmdError::failed(
            "dongle.removeCerts is a Windows step: no certificate is installed on this system",
        ))
    }

    /// Enumerate actually-connected USB dongles. Standard builds expose catalogued devices and
    /// already-bound WinUSB radios. The managed-beta flavour additionally exposes plausible
    /// external Bluetooth-class/BTHUSB devices as unverified candidates; the elevated install
    /// policy still requires the explicit unknown-device opt-in and refuses composite/internal or
    /// disallowed-class hardware. Windows-only live enumeration; other targets return an empty list.
    #[cfg(target_os = "windows")]
    fn list_connected_dongles(&self) -> (Vec<Value>, Option<String>) {
        match aokie_dongle::list_devices(true) {
            Ok(devices) => {
                let known: std::collections::HashSet<(u16, u16)> =
                    dongle_catalog::list_known_dongles()
                        .iter()
                        .map(|d| (d.vid, d.pid))
                        .collect();
                let out = devices
                    .into_iter()
                    .filter(|d| {
                        let driver = d.driver.to_ascii_lowercase();
                        let managed_beta_candidate = cfg!(feature = "managed-beta-driver")
                            && !d.is_composite
                            && !aokie_core::dongle_catalog::class_is_denied(&d.class)
                            && (d.class.eq_ignore_ascii_case("Bluetooth")
                                || driver.contains("bthusb")
                                || d.description.to_ascii_lowercase().contains("bluetooth"));
                        known.contains(&(d.vid, d.pid))
                            || driver.contains("winusb")
                            || managed_beta_candidate
                    })
                    .map(|d| {
                        let matches_catalog = known.contains(&(d.vid, d.pid));
                        json!({
                            "vid": d.vid,
                            "pid": d.pid,
                            "vidHex": format!("0x{:04X}", d.vid),
                            "pidHex": format!("0x{:04X}", d.pid),
                            "description": d.description,
                            "driver": d.driver,
                            "hardwareId": d.hardware_id,
                            "matchesCatalog": matches_catalog,
                            "compatibility": if matches_catalog { "catalogued" } else { "unverified" },
                            "driverBound": d.driver.to_lowercase().contains("winusb"),
                        })
                    })
                    .collect();
                (out, None)
            }
            Err(e) => (
                Vec::new(),
                Some(format!("live USB enumeration failed: {e}")),
            ),
        }
    }

    /// Linux and macOS: the USB Bluetooth controllers libusb lists. No driver is installed on these systems (the
    /// radio opens the dongle as it is), so each is `driverBound`: ready, as far as drivers go. Whether the
    /// system's own Bluetooth lets go of it is found when the radio opens it, and `dongle.diagnostics` says so.
    #[cfg(all(aokie_radio, not(target_os = "windows")))]
    fn list_connected_dongles(&self) -> (Vec<Value>, Option<String>) {
        match aokie_dongle::list_usb_radios() {
            Ok(devices) => (
                devices
                    .into_iter()
                    .map(|d| {
                        let matches_catalog = dongle_catalog::dongle_tier(d.vid, d.pid).is_some();
                        #[allow(unused_mut)]
                        let mut device = json!({
                            "vid": d.vid,
                            "pid": d.pid,
                            "vidHex": format!("0x{:04X}", d.vid),
                            "pidHex": format!("0x{:04X}", d.pid),
                            "description": "USB Bluetooth controller",
                            "driver": "none (libusb)",
                            "hardwareId": d.path,
                            "matchesCatalog": matches_catalog,
                            "compatibility": if matches_catalog { "catalogued" } else { "unverified" },
                            "driverBound": true,
                        });
                        // Linux: whether this user can open it (else dongle.installDriver's rule is needed), and
                        // whether the radio may take it at all: a controller the catalog does not name is left to
                        // the system without the unknown-dongle opt-in (a laptop's own Bluetooth is one).
                        #[cfg(target_os = "linux")]
                        {
                            device["access"] = json!(aokie_dongle::aokie_dongle_linux::access(&d.path).as_str());
                            device["usable"] = json!(matches_catalog || dongle_catalog::unknown_dongle_opted_in());
                        }
                        device
                    })
                    .collect(),
                None,
            ),
            Err(e) => (
                Vec::new(),
                Some(format!("live USB enumeration failed: {e}")),
            ),
        }
    }

    #[cfg(not(aokie_radio))]
    fn list_connected_dongles(&self) -> (Vec<Value>, Option<String>) {
        (
            Vec::new(),
            Some("live USB enumeration is not available on this system".to_string()),
        )
    }

    fn outbox_counts(&self) -> Result<crate::outbox::OutboxCounts, CmdError> {
        self.outbox
            .counts()
            .map_err(|e| CmdError::failed(format!("outbox unavailable: {e}")))
    }
}

/// Why a status read that would have needed the radio answers empty instead of
/// failing: consent has paused it (`call.current` and `call.switchboard`).
fn consent_paused_radio(reason: &str) -> Value {
    json!({
        "running": false,
        "status": "paused",
        "paused": true,
        "blockedBy": "consent",
        "reason": reason,
    })
}

/// Canonical `call.current` call object (audit C-02): `callId`/`from`/
/// `state`/`startedAt` — identical keys to the real radio path and the
/// browser mock, so every consumer parses ONE shape.
fn call_json(call: &MockCall) -> Value {
    json!({
        "callId": call.correlation_id,
        "from": call.caller,
        "direction": "inbound",
        "state": call.state.canonical(),
        "startedAt": call.started_at,
        "turns": call.turns,
    })
}

/// Verify an operator-supplied `callId` names the plugin's CURRENT call.
/// An omitted `callId` acts on the current call (compatibility with flow /
/// desktop callers that predate call identity). A mismatch — or a `callId`
/// with no live call behind it — is the typed `stale_call` error and the
/// phone is NOT touched (audit C-01).
/// §9.2 within-call staleness: a reply that names the caller turn it answers
/// is refused (typed `stale_turn`) once a NEWER caller turn exists — the
/// conversation moved on, and speaking the stale answer into the newer turn
/// is worse than staying silent. Omitted = legacy behaviour (speak now).
/// The mock path never simulates caller turns, so only the radio arm checks.
fn check_in_response_to(provided: Option<u64>, last_caller_turn: u32) -> Result<(), CmdError> {
    if let Some(n) = provided {
        if n != u64::from(last_caller_turn) {
            return Err(CmdError::stale_turn(format!(
                "the speech answers caller turn {n}, but the newest caller turn is {last_caller_turn} — the conversation moved on (skip the reply; do NOT speak a fallback)"
            )));
        }
    }
    Ok(())
}

/// Today's use of a daily cap (`maxDailyDials`, `maxDailyTexts`), and the day the
/// ledger is kept under. The ledger's day still counts when the local date is
/// earlier than it (a clock put back, a time zone further west): equality alone
/// gave a fresh allowance then, and another at the next midnight. A ledger more
/// than a day ahead (a clock that was wrong and has been put right, or a damaged
/// file) is not honoured, so it cannot hold the cap shut for days.
fn daily_use(ledger: Option<&crate::config::DialLedger>, today: &str) -> (u32, String) {
    let held = ledger.filter(|l| {
        let (Ok(day), Ok(now)) = (
            chrono::NaiveDate::parse_from_str(&l.date, "%Y-%m-%d"),
            chrono::NaiveDate::parse_from_str(today, "%Y-%m-%d"),
        ) else {
            return l.date == today;
        };
        day >= now && day <= now + chrono::Days::new(1)
    });
    match held {
        Some(l) => (l.count, l.date.clone()),
        None => (0, today.to_owned()),
    }
}
fn check_call_id(provided: Option<&str>, current: Option<&str>) -> Result<(), CmdError> {
    match (provided, current) {
        (None, _) => Ok(()),
        (Some(p), Some(c)) if p == c => Ok(()),
        (Some(p), Some(c)) => Err(CmdError::stale_call(format!(
            "callId {p:?} is not the current call ({c:?})"
        ))),
        (Some(p), None) => Err(CmdError::stale_call(format!(
            "callId {p:?} is stale: there is no current call"
        ))),
    }
}

fn connector_error_line(id: &Value, err: &CmdError) -> String {
    rpc::error_line(
        Some(id),
        rpc::COMMAND_ERROR,
        &err.message,
        Some(json!({"code": err.code, "message": err.message})),
    )
}

/// AOK-CTRL-001: a fresh operation id for an ACCEPTED call control. Returned
/// in the `accepted/queued` command result and carried by the radio thread so
/// an asynchronous failure (`aokie.hardware.error` code `control_failed` /
/// `speak_failed`) correlates back to exactly this request. Completion is
/// confirmed by the call-lifecycle events themselves (answered/ended/turn).
fn operation_id() -> String {
    format!("op_{}", uuid::Uuid::new_v4().simple())
}

/// How long `dongle.reset` waits for the controller and the phone to come
/// back before it answers. The receptionist screen gives a command 20 s.
const DONGLE_RESET_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// A shutdown nobody waits on an answer for (the `plugin.shutdown`
/// notification, stdin closing, stdout breaking): OAIY Desktop gives a plugin
/// 5 s after its notification, then closes stdin and kills it 200 ms later.
/// The radio is given this long to confirm, and its thread this long more to
/// close the dongle, so the steps end inside that grace.
pub const HOST_GRACE_RADIO_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
pub const HOST_GRACE_THREAD_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

/// How long a radio has to stay up before its restart count starts over
/// ([`Plugin::revive_radio`]): one that crashes after it initialised is
/// started again at the growing gaps, not every 5 s.
const RADIO_STEADY_UPTIME: std::time::Duration = std::time::Duration::from_secs(180);

/// The gap before the radio's next start while it does not come up
/// ([`Plugin::revive_radio`]): 5 s after the first try, doubling, at most
/// 2 min.
fn radio_restart_gap(tries: u32) -> std::time::Duration {
    let secs = 5u64.saturating_mul(1u64 << tries.saturating_sub(1).min(5));
    std::time::Duration::from_secs(secs.min(120))
}

/// Commands that can cause an observable phone/radio effect. These require a
/// Desktop-supplied request id and pass through the persistent ledger above.
fn is_journalled_command(command: &str) -> bool {
    matches!(
        command,
        "dongle.reset"
            | "phone.startPairing"
            | "phone.stopPairing"
            | "phone.removePaired"
            | "phone.disconnect"
            | "phone.connect"
            | "phone.confirmPairing"
            | "call.activate"
            | "call.answer"
            | "call.reject"
            | "call.hangup"
            | "call.operatorSpeak"
            | "call.configureAgent"
            | "call.dial"
            | "sms.send"
    )
}

/// Record what a journalled command's run came to, and answer with it.
///
/// * Done: the result is committed, so a retry replays it. When that write
///   fails the action has still happened: the result is answered all the
///   same (a failure here would invite the host to send the text or dial
///   again under a new id), and the reservation stays pending, so a retry
///   under this id is refused rather than repeated.
/// * Refused before anything happened: the reservation is removed, so a
///   corrected retry can use the same id.
/// * Handed to the radio, which did not answer in time
///   ([`crate::radio::outcome_unknown`]): it may still carry it out, so the
///   reservation stays pending and a retry under the id is refused instead
///   of paging, resetting or forgetting twice.
fn settle_journalled(
    journal: &mut CommandJournal,
    rid: &str,
    command: &str,
    outcome: Result<Value, CmdError>,
) -> Result<Value, CmdError> {
    match outcome {
        Ok(result) => {
            if let Err(e) = journal.complete(rid, &result) {
                eprintln!(
                    "[aokie-plugin] {command} was carried out but its result could not be recorded for {rid:?} ({e}); a retry under that id will be refused, not repeated"
                );
            }
            Ok(result)
        }
        Err(err) if crate::radio::outcome_unknown(&err.message) => Err(CmdError {
            code: err.code,
            message: format!(
                "{}; requestId {rid:?} stays reserved: a retry under it is refused, not repeated",
                err.message
            ),
        }),
        Err(err) => {
            if let Err(e) = journal.abandon(rid) {
                eprintln!("[aokie-plugin] command journal cleanup failed for {rid:?}: {e}");
            }
            Err(err)
        }
    }
}

/// A call the outbox shows started and never ended
/// ([`Plugin::close_calls_left_open`]).
#[derive(Debug, PartialEq)]
struct CallLeftOpen {
    id: String,
    /// It has a `call.answered` row.
    answered: bool,
    /// It has a `call.incoming` row: the phone rang. (An outbound call's first
    /// row in the outbox is its `call.answered`.)
    inbound: bool,
}

/// Write the `call.ended` rows [`Plugin::close_calls_left_open`] made, once
/// `store` can seal: when it cannot, none (see there).
fn write_calls_left_open(
    store: &Outbox,
    closes: Vec<(String, &'static str, aokie_core::events::DesktopEvent)>,
) {
    if !store.can_seal() {
        eprintln!(
            "[aokie-plugin] {} call(s) a previous run left open are closed at a later start: the sealing key is not to be had now",
            closes.len()
        );
        return;
    }
    for (id, outcome, event) in closes {
        match store.insert_pending(&event, outbox::TARGET_DESKTOP) {
            Ok(outbox::InsertOutcome::QuarantinedProtectFailed) => eprintln!(
                "[aokie-plugin] call {id} was left open by a previous run: its call.ended waits for the sealing key"
            ),
            Ok(_) => eprintln!(
                "[aokie-plugin] call {id} was left open: closed ({outcome}, {})",
                event.data.get("reason").and_then(Value::as_str).unwrap_or("plugin_restarted")
            ),
            Err(e) => eprintln!(
                "[aokie-plugin] call {id} was left open by a previous run, and its call.ended could not be written: {e}"
            ),
        }
    }
}

/// The `aokie.sms.failed` events owed to the texts in `sends` (completed
/// `sms.send` results, oldest first) that went to the radio and have no
/// outcome (`answered`, given the text's id and its last attempt: a text
/// sent again after a definite failure is owed one for that try, review 4
/// #4) (review 3 #7, [`Plugin::fail_texts_left_open`]). A retry answered as
/// a duplicate was no try of its own.
fn texts_left_open(
    sends: &[Value],
    answered: impl Fn(&str, Option<&str>) -> bool,
    reason: &'static str,
) -> Vec<aokie_core::events::DesktopEvent> {
    // (id, to, last attempt), in the order first handed over.
    let mut tries: Vec<(&str, &str, Option<&str>)> = Vec::new();
    for send in sends {
        if send.get("via").and_then(Value::as_str) != Some("radio")
            || send.get("status").and_then(Value::as_str) != Some("queued")
            || send.get("duplicate").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let Some(id) = send.get("messageId").and_then(Value::as_str) else {
            continue;
        };
        let to = send.get("to").and_then(Value::as_str).unwrap_or("");
        let attempt = send.get("attempt").and_then(Value::as_str);
        match tries.iter_mut().find(|(seen, _, _)| *seen == id) {
            Some(last) => *last = (id, to, attempt),
            None => tries.push((id, to, attempt)),
        }
    }
    let mut fails: Vec<aokie_core::events::DesktopEvent> = Vec::new();
    for (id, to, attempt) in tries {
        if answered(id, attempt) {
            continue;
        }
        fails.push(aokie_event(
            crate::contract::events::SMS_FAILED,
            id,
            json!({
                "messageId": id,
                "to": to,
                "reason": reason,
                "outcomeUnknown": true,
                "at": now_iso8601(),
            }),
        ));
    }
    fails
}

/// Write the `aokie.sms.failed` rows [`Plugin::fail_texts_left_open`] made,
/// once `store` can seal: when it cannot, none (a quarantined row would read
/// as the text's outcome at the next look, and never reach the host).
fn write_texts_left_open(store: &Outbox, fails: Vec<aokie_core::events::DesktopEvent>) {
    if !store.can_seal() {
        eprintln!(
            "[aokie-plugin] {} text(s) left without an outcome are answered at a later start: the sealing key is not to be had now",
            fails.len()
        );
        return;
    }
    for event in fails {
        match store.insert_pending(&event, outbox::TARGET_DESKTOP) {
            Ok(_) => eprintln!(
                "[aokie-plugin] text {} had no outcome: reported failed ({})",
                event.correlation_id,
                event.data.get("reason").and_then(Value::as_str).unwrap_or("")
            ),
            Err(e) => eprintln!(
                "[aokie-plugin] text {} had no outcome, and its sms.failed could not be written: {e}",
                event.correlation_id
            ),
        }
    }
}

/// The calls in the outbox at `path` that have a `call.incoming` or
/// `call.answered` row and no `call.ended` row, oldest first. Read on a
/// connection of its own (it only reads; it is not opened read-only because a
/// WAL database's reader needs its shared-memory file), as the radio and the
/// replay thread have theirs. Only rows from the last `SENT_RETENTION_DAYS - 1` days count:
/// sent rows are deleted after `SENT_RETENTION_DAYS`, and a call's
/// `call.ended` row is never older than its start, so within that window a
/// call that ended still has its `call.ended` row.
fn calls_left_open(path: &std::path::Path) -> Result<Vec<CallLeftOpen>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(2))
        .map_err(|e| e.to_string())?;
    let since =
        aokie_core::events::iso8601_after_secs(-(outbox::SENT_RETENTION_DAYS - 1) * 86_400);
    let mut statement = conn
        .prepare(
            "SELECT correlation_id,
                    MAX(event_name = ?2) AS answered,
                    MAX(event_name = ?1) AS inbound
               FROM aokie_outbox
              WHERE event_name IN (?1, ?2)
                AND created_at >= ?4
                AND correlation_id NOT IN
                    (SELECT correlation_id FROM aokie_outbox WHERE event_name = ?3)
              GROUP BY correlation_id
              ORDER BY MIN(id)",
        )
        .map_err(|e| e.to_string())?;
    let rows = statement
        .query_map(
            rusqlite::params![
                crate::contract::events::CALL_INCOMING,
                crate::contract::events::CALL_ANSWERED,
                crate::contract::events::CALL_ENDED,
                since
            ],
            |row| {
                Ok(CallLeftOpen {
                    id: row.get(0)?,
                    answered: row.get::<_, i64>(1)? != 0,
                    inbound: row.get::<_, i64>(2)? != 0,
                })
            },
        )
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// Payload validation: `null`/missing means "no payload"; objects may
/// only carry the allowed keys. Anything else (arrays, scalars,
/// unknown fields) is rejected — commands must validate defensively.
fn expect_fields(payload: &Value, allowed: &[&str]) -> Result<Map<String, Value>, CmdError> {
    match payload {
        Value::Null => Ok(Map::new()),
        Value::Object(obj) => {
            for key in obj.keys() {
                if !allowed.contains(&key.as_str()) {
                    return Err(CmdError::failed(format!("unknown payload field: {key}")));
                }
            }
            Ok(obj.clone())
        }
        other => Err(CmdError::failed(format!(
            "payload must be an object, got {}",
            json_type_name(other)
        ))),
    }
}

/// §3.11 bounds reconciliation: ONE validated range for `sttEndpointMs`,
/// shared by the settings spec (what `settings.set` accepts) and the radio's
/// env parse (what the runtime honours). They used to disagree (spec
/// 100–5000, runtime 150–2000): an ACCEPTED value like 3000 silently fell
/// back to the 450 ms default — the worst kind of knob.
pub(crate) const STT_ENDPOINT_MS_MIN: u64 = 100;
pub(crate) const STT_ENDPOINT_MS_MAX: u64 = 5000;

/// Settings the running radio applies immediately via `RadioControl::Configure`
/// (audit AK-006 `appliedLive`); everything else known takes effect at the
/// next connect (`appliesAtReconnect` — read once at radio spawn).
/// One known setting's contract (audit AOK-CONFIG-002): THE single source
/// for type, bounds and apply-time. `docs/contracts/aokie-settings-schema.v1
/// .json` is generated from this table and test-locked in BOTH repos, so the
/// plugin, the Desktop panel and the FormLogic pack cannot disagree about
/// defaults, options or what applies live versus at reconnect.
pub struct SettingSpec {
    pub key: &'static str,
    pub kind: SettingKind,
    /// true = a running radio applies it immediately (RadioControl::Configure);
    /// false = read once at radio spawn — takes effect at the next connect.
    pub applies_live: bool,
}

pub enum SettingKind {
    Bool,
    Int { min: i64, max: i64 },
    Enum(&'static [&'static str]),
    Str { max_chars: usize },
    EndpointUrl,
}

/// Every known operational setting. Unknown keys stay allowed (the bag is
/// deliberately extensible) but must be scalar and bounded.
pub const SETTING_SPECS: &[SettingSpec] = &[
    SettingSpec {
        key: "autoAnswer",
        kind: SettingKind::Bool,
        applies_live: false,
    },
    SettingSpec {
        key: "aiReceptionist",
        kind: SettingKind::Bool,
        applies_live: false,
    },
    SettingSpec {
        key: "bargeIn",
        kind: SettingKind::Bool,
        applies_live: false,
    },
    SettingSpec {
        key: "conversationAcknowledgements",
        kind: SettingKind::Bool,
        applies_live: false,
    },
    SettingSpec {
        key: "sendAudio",
        kind: SettingKind::Bool,
        applies_live: false,
    },
    SettingSpec {
        key: "audioTranscript",
        kind: SettingKind::Bool,
        applies_live: false,
    },
    // Correction-lane overrides: route the audioTranscript correction
    // requests to a separate OpenAI-compatible endpoint and/or a different
    // (typically lighter) audio model. Both optional; empty = the agent's
    // own endpoint/model. Endpoint values get the standard classification
    // (public must be https; metadata/link-local refused).
    SettingSpec {
        key: "audioTranscriptEndpoint",
        kind: SettingKind::EndpointUrl,
        applies_live: false,
    },
    SettingSpec {
        key: "audioTranscriptModel",
        kind: SettingKind::Str { max_chars: 200 },
        applies_live: false,
    },
    // Phase 4 (call waiting / hold): advertise HFP three-way calling and
    // negotiate AT+CHLD / AT+CCWA at the next connect. OBSERVE-ONLY for now
    // (a second caller is detected + recorded, never answered/held) —
    // default OFF keeps the legacy wire behaviour byte-for-byte.
    SettingSpec {
        key: "holdAndCallWaiting",
        kind: SettingKind::Bool,
        applies_live: false,
    },
    // Auto-connect the last phone at radio start (default ON, applies at the
    // next radio start). Off leaves the line requiring a manual Reconnect.
    SettingSpec {
        key: "autoConnectPhone",
        kind: SettingKind::Bool,
        applies_live: false,
    },
    SettingSpec {
        key: "autoHoldQueue",
        kind: SettingKind::Bool,
        applies_live: false,
    },
    SettingSpec {
        key: "blockedNumbers",
        kind: SettingKind::Str { max_chars: 4000 },
        applies_live: true,
    },
    SettingSpec {
        key: "acceptPattern",
        kind: SettingKind::Str { max_chars: 200 },
        applies_live: true,
    },
    SettingSpec {
        key: "rejectPrivate",
        kind: SettingKind::Bool,
        applies_live: true,
    },
    // The allowed list: who the receptionist deals with while
    // `callsAllowedOnly` / `textsAllowedOnly` are on (a line of numbers, as
    // blockedNumbers). A call from anyone else is left ringing for the owner
    // (`otherCallers: "ring"`) or rejected while it rings (`"reject"`); a
    // text from anyone else is not answered, and only listed numbers are
    // texted or rung.
    SettingSpec {
        key: "allowedNumbers",
        kind: SettingKind::Str { max_chars: 4000 },
        applies_live: true,
    },
    SettingSpec {
        key: "callsAllowedOnly",
        kind: SettingKind::Bool,
        applies_live: true,
    },
    SettingSpec {
        key: "otherCallers",
        kind: SettingKind::Enum(&["ring", "reject"]),
        applies_live: true,
    },
    SettingSpec {
        key: "textsAllowedOnly",
        kind: SettingKind::Bool,
        applies_live: true,
    },
    SettingSpec {
        key: "screenMessage",
        kind: SettingKind::Str { max_chars: 500 },
        applies_live: true,
    },
    SettingSpec {
        key: "blockedMessage",
        kind: SettingKind::Str { max_chars: 500 },
        applies_live: true,
    },
    // Kept so stores and flows that carry it still load, but it does nothing:
    // when the agent flags an abusive caller ([[ABUSE]]) the notice is spoken
    // and the call ends, and the number is never added to blockedNumbers.
    // Model output cannot make a block that outlives the call (screen.rs keeps
    // `auto_block_abuse` false whatever this says); a manager's spoken block
    // and the blocked list itself still do.
    SettingSpec {
        key: "autoBlockAbuse",
        kind: SettingKind::Bool,
        applies_live: true,
    },
    // Phase 3 manager line: numbers whose callers get the MANAGER persona +
    // name-inclusive lookups (READ-ONLY — caller ID is spoofable; writes will
    // additionally require the spoken PIN). Applies live via the screening
    // reload machinery.
    SettingSpec {
        key: "managerNumbers",
        kind: SettingKind::Str { max_chars: 2000 },
        applies_live: true,
    },
    // Phase 3 slice 2: the spoken PIN that unlocks manager WRITE actions
    // (verified by deterministic digit comparison, never the model). Read at
    // PIN time from env like the other screening-family keys.
    SettingSpec {
        key: "managerPin",
        kind: SettingKind::Str { max_chars: 32 },
        applies_live: true,
    },
    // Phase 2 outbound guardrails — read at DISPATCH time (call.dial), so
    // they apply immediately with no reconnect. outboundEnabled is the kill
    // switch and DEFAULTS OFF: the receptionist can never place a call until
    // the operator explicitly turns outbound on.
    SettingSpec {
        key: "outboundEnabled",
        kind: SettingKind::Bool,
        applies_live: true,
    },
    SettingSpec {
        key: "maxDailyDials",
        kind: SettingKind::Int { min: 1, max: 200 },
        applies_live: true,
    },
    // Local-time do-not-dial window [start, end): 21/8 = no automated calls
    // 9pm–8am. start == end disables the window.
    SettingSpec {
        key: "quietHoursStart",
        kind: SettingKind::Int { min: 0, max: 23 },
        applies_live: true,
    },
    SettingSpec {
        key: "quietHoursEnd",
        kind: SettingKind::Int { min: 0, max: 23 },
        applies_live: true,
    },
    SettingSpec {
        key: "agentHangup",
        kind: SettingKind::Bool,
        applies_live: false,
    },
    // The dongle's hardware id (e.g. `USB\VID_0A5C&PID_21EC`) to
    // re-enumerate at radio start; blank = none. A string: the radio reads
    // it as an id, so a boolean type made every save with an id fail.
    SettingSpec {
        key: "reenumerateHwid",
        kind: SettingKind::Str { max_chars: 200 },
        applies_live: false,
    },
    SettingSpec {
        key: "legacyPairingPin",
        kind: SettingKind::Bool,
        applies_live: false,
    },
    SettingSpec {
        key: "mockCalls",
        kind: SettingKind::Bool,
        applies_live: false,
    },
    SettingSpec {
        key: "bargeSensitivity",
        kind: SettingKind::Int { min: 50, max: 5000 },
        applies_live: false,
    },
    SettingSpec {
        key: "sttEndpointMs",
        kind: SettingKind::Int {
            min: STT_ENDPOINT_MS_MIN as i64,
            max: STT_ENDPOINT_MS_MAX as i64,
        },
        applies_live: false,
    },
    // AOK-CTRL-001: seconds of MUTUAL silence before the agent checks in, then
    // (after a second silent window) says goodbye and hangs up. 0 = disabled.
    SettingSpec {
        key: "maxSilenceSecs",
        kind: SettingKind::Int { min: 0, max: 600 },
        applies_live: false,
    },
    // Speech pacing (percent of normal speed): the call-baseline rate and the
    // rate for detail spans (phone numbers/codes, read digit-by-digit). The
    // caller can still say "slower"/"faster" live; these set each call's start.
    SettingSpec {
        key: "defaultSpeechRate",
        kind: SettingKind::Int { min: 60, max: 140 },
        applies_live: false,
    },
    SettingSpec {
        key: "detailSpeechRate",
        kind: SettingKind::Int { min: 50, max: 100 },
        applies_live: false,
    },
    // Cap on how long an [[important]] span may keep playing once the caller
    // has started talking over it (explicit controls always cut instantly).
    SettingSpec {
        key: "protectedSpeechMaxMs",
        kind: SettingKind::Int {
            min: 500,
            max: 5000,
        },
        applies_live: false,
    },
    SettingSpec {
        key: "hfpCodec",
        kind: SettingKind::Enum(&["auto", "cvsd", "wbs"]),
        applies_live: false,
    },
    // Phone-link transport: `dongle` = the WinUSB dongle runtime (full
    // control, switchboard; default — today's behaviour), `native` = the
    // built-in Windows Bluetooth stack via aokie-winbt (no driver install;
    // phone must be paired in Windows), `auto` = the dongle whenever one
    // bound to WinUSB is plugged in (only it carries call audio), else
    // native when Windows has an adapter. Applies at radio start.
    SettingSpec {
        key: "transportMode",
        kind: SettingKind::Enum(&["dongle", "native", "auto"]),
        applies_live: false,
    },
    SettingSpec {
        key: "persona",
        kind: SettingKind::Str { max_chars: 4000 },
        applies_live: true,
    },
    SettingSpec {
        key: "greeting",
        kind: SettingKind::Str { max_chars: 1000 },
        applies_live: true,
    },
    // (Aokie's own speech: kept in the shared schema, never read; see
    // OWN_SPEECH_KEYS.)
    SettingSpec {
        key: "ttsVoice",
        kind: SettingKind::Str { max_chars: 200 },
        applies_live: true,
    },
    SettingSpec {
        key: "aiModel",
        kind: SettingKind::Str { max_chars: 200 },
        applies_live: true,
    },
    SettingSpec {
        key: "replyMode",
        kind: SettingKind::Str { max_chars: 200 },
        applies_live: false,
    },
    SettingSpec {
        key: "aiEndpoint",
        kind: SettingKind::EndpointUrl,
        applies_live: true,
    },
    SettingSpec {
        key: "realtimeVoiceMode",
        kind: SettingKind::Enum(&["legacy", "desktop_realtime"]),
        applies_live: false,
    },
    SettingSpec {
        key: "realtimeVoiceEndpoint",
        kind: SettingKind::EndpointUrl,
        applies_live: false,
    },
    SettingSpec {
        key: "realtimeVoiceDestination",
        kind: SettingKind::EndpointUrl,
        applies_live: false,
    },
    SettingSpec {
        key: "realtimeVoice",
        kind: SettingKind::Enum(&[
            "marin", "cedar", "alloy", "ash", "ballad", "coral", "echo", "sage", "shimmer", "verse",
        ]),
        applies_live: false,
    },
    SettingSpec {
        key: "realtimeTurnDetection",
        kind: SettingKind::Enum(&["server_vad", "semantic_vad"]),
        applies_live: false,
    },
    SettingSpec {
        key: "realtimeMaxOutputTokens",
        kind: SettingKind::Int { min: 64, max: 4096 },
        applies_live: false,
    },
    // Aokie's own speech engines and speech servers: kept in the shared
    // settings schema (docs/contracts/aokie-settings-schema.v1.json, which
    // FormLogic holds a copy of), never read. validate_setting accepts any
    // value for them (OWN_SPEECH_KEYS).
    SettingSpec {
        key: "sttEndpoint",
        kind: SettingKind::EndpointUrl,
        applies_live: true,
    },
    SettingSpec {
        key: "ttsEndpoint",
        kind: SettingKind::EndpointUrl,
        applies_live: true,
    },
    SettingSpec {
        key: "ttsEngine",
        kind: SettingKind::Enum(&["", "pocket", "sherpa"]),
        applies_live: true,
    },
    SettingSpec {
        key: "ttsModelDir",
        kind: SettingKind::Str { max_chars: 400 },
        applies_live: true,
    },
];

fn setting_spec(key: &str) -> Option<&'static SettingSpec> {
    SETTING_SPECS.iter().find(|s| s.key == key)
}

/// Reserved Desktop provider routes for live-call use of the signed-in Codex
/// agent. Matching uses the effective loopback host/port/path: query,
/// fragment, credentials, IPv6 and localhost aliases cannot turn the same
/// broker route into a "local" provider. Every other provider/path behind the
/// Desktop gateway remains local and keeps its own model/audio policy.
pub(crate) const CODEX_LIVE_CALL_ENDPOINT_NONE: &str =
    "http://127.0.0.1:17872/api/ai/providers/openai-codex-agent-none/v1/chat/completions";
pub(crate) const CODEX_LIVE_CALL_ENDPOINT_LOW: &str =
    "http://127.0.0.1:17872/api/ai/providers/openai-codex-agent-low/v1/chat/completions";
pub(crate) const CODEX_LIVE_CALL_ENDPOINT_LUNA_LOW: &str =
    "http://127.0.0.1:17872/api/ai/providers/openai-codex-agent-luna-low/v1/chat/completions";
pub(crate) const CODEX_LIVE_CALL_ENDPOINT_LUNA_LOW_FAST: &str =
    "http://127.0.0.1:17872/api/ai/providers/openai-codex-agent-luna-low-fast/v1/chat/completions";
/// Loopback ports a Desktop AI gateway is known to listen on: FormLogic
/// Desktop, then OAIY Desktop.
///
/// An allow-list rather than "any loopback port" on purpose. Recognising a URL
/// as a live-call route does more than pick a model — it forces that model and
/// REFUSES to send caller audio. Extending the recognition to any local port
/// would let an unrelated local service inherit a policy written for a
/// specific, known route; failing to recognise a real one is the safer
/// direction, because that route keeps its ordinary local-provider handling.
///
/// Both hosts serve the same four `openai-codex-agent-*` provider ids, so the
/// same configured endpoint works against whichever one the user runs.
const DESKTOP_GATEWAY_PORTS: [u16; 2] = [17872, 17972];

pub(crate) const CODEX_LIVE_CALL_DESTINATION: &str = "OpenAI ChatGPT via Codex";
pub(crate) const CODEX_LIVE_CALL_MODEL: &str = "gpt-5.5";
pub(crate) const CODEX_LIVE_CALL_MODEL_LUNA: &str = "gpt-5.6-luna";
const CODEX_LIVE_CALL_PATH_NONE: &str =
    "/api/ai/providers/openai-codex-agent-none/v1/chat/completions";
const CODEX_LIVE_CALL_PATH_LOW: &str =
    "/api/ai/providers/openai-codex-agent-low/v1/chat/completions";
const CODEX_LIVE_CALL_PATH_LUNA_LOW: &str =
    "/api/ai/providers/openai-codex-agent-luna-low/v1/chat/completions";
const CODEX_LIVE_CALL_PATH_LUNA_LOW_FAST: &str =
    "/api/ai/providers/openai-codex-agent-luna-low-fast/v1/chat/completions";
const CODEX_PROVIDER_ID_NONE: &str = "openai-codex-agent-none";
const CODEX_PROVIDER_ID_LOW: &str = "openai-codex-agent-low";
const CODEX_PROVIDER_ID_LUNA_LOW: &str = "openai-codex-agent-luna-low";
const CODEX_PROVIDER_ID_LUNA_LOW_FAST: &str = "openai-codex-agent-luna-low-fast";

/// Axum percent-decodes a captured `:id` segment before handing it to the
/// provider lookup. Match that routing behaviour exactly so `%2D` (or any
/// other valid one-pass encoding of the reserved ASCII id) cannot turn the
/// same OpenAI-backed handler into an apparently local destination. Encoded
/// path separators and NUL are rejected explicitly: they are never a valid
/// provider id and must not create a path-boundary ambiguity.
fn decoded_codex_provider_id(segment: &str) -> Option<String> {
    fn hex(value: u8) -> Option<u8> {
        match value {
            b'0'..=b'9' => Some(value - b'0'),
            b'a'..=b'f' => Some(value - b'a' + 10),
            b'A'..=b'F' => Some(value - b'A' + 10),
            _ => None,
        }
    }

    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = if bytes[index] == b'%' {
            let high = hex(*bytes.get(index + 1)?)?;
            let low = hex(*bytes.get(index + 2)?)?;
            index += 3;
            (high << 4) | low
        } else {
            let byte = bytes[index];
            index += 1;
            byte
        };
        if matches!(byte, b'/' | b'\\' | b'\0') {
            return None;
        }
        decoded.push(byte);
    }
    String::from_utf8(decoded).ok()
}

fn codex_live_call_model_for_path(path: &str) -> Option<&'static str> {
    let Some(path) = path.strip_prefix('/') else {
        return None;
    };
    let mut segments = path.split('/');
    if segments.next() != Some("api")
        || segments.next() != Some("ai")
        || segments.next() != Some("providers")
    {
        return None;
    }
    let Some(provider_segment) = segments.next() else {
        return None;
    };
    if segments.next() != Some("v1")
        || segments.next() != Some("chat")
        || segments.next() != Some("completions")
        || segments.next().is_some()
    {
        return None;
    }
    match decoded_codex_provider_id(provider_segment).as_deref() {
        Some(CODEX_PROVIDER_ID_NONE | CODEX_PROVIDER_ID_LOW) => Some(CODEX_LIVE_CALL_MODEL),
        Some(CODEX_PROVIDER_ID_LUNA_LOW | CODEX_PROVIDER_ID_LUNA_LOW_FAST) => {
            Some(CODEX_LIVE_CALL_MODEL_LUNA)
        }
        _ => None,
    }
}

pub(crate) fn codex_live_call_model_for_endpoint(url: &str) -> Option<&'static str> {
    use url::Host;
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return None;
    };
    let model = codex_live_call_model_for_path(parsed.path())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed
            .port_or_known_default()
            .is_some_and(|port| DESKTOP_GATEWAY_PORTS.contains(&port))
    {
        return None;
    }
    let loopback = match parsed.host() {
        Some(Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(Host::Ipv6(ip)) => {
            let segments = ip.segments();
            let mapped_v4_loopback_or_unspecified = segments[..5] == [0, 0, 0, 0, 0]
                && segments[5] == 0xffff
                && (((segments[6] >> 8) as u8) == 127 || (segments[6] == 0 && segments[7] == 0));
            ip.is_loopback() || ip.is_unspecified() || mapped_v4_loopback_or_unspecified
        }
        None => false,
    };
    loopback.then_some(model)
}

pub(crate) fn is_codex_live_call_endpoint(url: &str) -> bool {
    codex_live_call_model_for_endpoint(url).is_some()
}

/// Caller audio never rides either reserved Codex route. Transcript
/// correction may remain enabled only when it names its own separate audio
/// endpoint; otherwise it would silently fall back to the main LLM client.
fn codex_text_only_audio_policy(
    codex_endpoint: bool,
    send_audio_requested: bool,
    audio_transcript_requested: bool,
    separate_audio_transcript_endpoint: bool,
) -> (bool, bool) {
    (
        send_audio_requested && !codex_endpoint,
        audio_transcript_requested && (!codex_endpoint || separate_audio_transcript_endpoint),
    )
}

/// Typed validation for settings (audit AK-006/AOK-CONFIG-002): wrong types,
/// out-of-range numbers, bogus enums and unbounded blobs are rejected BEFORE
/// persisting — driven entirely by [`SETTING_SPECS`]. Unknown keys stay
/// allowed but must be scalar and bounded — a typo'd key can't smuggle a
/// megabyte of JSON. `null` always passes: it means "clear this setting".
/// CONSENT-001: true when a speech/AI endpoint URL points at THIS machine
/// (loopback host) — local processing needs no remote-destination consent.
fn is_loopback_endpoint(url: &str) -> bool {
    matches!(
        aokie_core::url_classification::classify_base_url(url),
        aokie_core::url_classification::BaseUrlClassification::Loopback
    )
}

fn canonical_destination(url: &str) -> Result<String, String> {
    aokie_core::url_classification::parse_base_url(url)
        .map(|parsed| parsed.canonical_origin().to_string())
}

/// Resolve where caller data effectively leaves the machine. Most loopback
/// endpoints really are local. The two exact Codex adapters are the narrow
/// exception: Desktop is a local broker for an OpenAI-hosted processor.
fn effective_consent_destination(url: &str) -> Result<Option<String>, String> {
    let url = url.trim();
    if url.is_empty() {
        return Ok(None);
    }
    if is_codex_live_call_endpoint(url) {
        return Ok(Some(CODEX_LIVE_CALL_DESTINATION.to_string()));
    }
    if crate::realtime_voice::validate_endpoint(url).is_ok() {
        // This is only the local Desktop transport. The separate,
        // source-discovered realtimeVoiceDestination setting names the actual
        // upstream processor and is the value bound into signed consent.
        return Ok(None);
    }
    if is_loopback_endpoint(url) {
        return Ok(None);
    }
    canonical_destination(url).map(Some)
}

/// Grants issued by the consent UI store the stable human-readable Codex
/// destination. Also normalize an exact raw reserved URL to the same value so
/// an already-open wizard cannot create a spelling-dependent authorization.
fn normalize_granted_destination(value: &str) -> Result<Option<String>, String> {
    let value = value.trim();
    if value == CODEX_LIVE_CALL_DESTINATION || is_codex_live_call_endpoint(value) {
        return Ok(Some(CODEX_LIVE_CALL_DESTINATION.to_string()));
    }
    effective_consent_destination(value)
}

// (sttEndpoint and ttsEndpoint were Aokie's own speech servers: nothing is
// sent to them now, so they are no destination.)
const CONSENT_DESTINATION_SETTING_KEYS: [&str; 4] = [
    "aiEndpoint",
    "audioTranscriptEndpoint",
    "realtimeVoiceEndpoint",
    "realtimeVoiceDestination",
];

fn validate_realtime_voice_settings(settings: &Map<String, Value>) -> Result<(), CmdError> {
    let mode = settings
        .get("realtimeVoiceMode")
        .and_then(Value::as_str)
        .unwrap_or("legacy");
    if mode != "desktop_realtime" {
        return Ok(());
    }
    let agent_enabled = settings
        .get("aiReceptionist")
        .map(|value| {
            value
                .as_bool()
                .unwrap_or_else(|| value.as_str() == Some("true"))
        })
        .unwrap_or(false);
    if !agent_enabled {
        return Err(CmdError::failed(
            "realtimeVoiceMode=desktop_realtime requires aiReceptionist=true",
        ));
    }
    // `auto` is the dongle whenever one is plugged in (the radio starts it so,
    // since only the dongle carries call audio), as the screens and the setup
    // wizard read it; only `native` has no call audio at all.
    if crate::backend::TransportMode::from_setting(settings.get("transportMode"))
        == crate::backend::TransportMode::Native
    {
        return Err(CmdError::failed(
            "realtimeVoiceMode=desktop_realtime requires the USB dongle (transportMode dongle, or auto with the dongle plugged in) because Realtime still needs the Aokie SCO phone-audio link",
        ));
    }
    let endpoint = settings
        .get("realtimeVoiceEndpoint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|endpoint| !endpoint.is_empty())
        .ok_or_else(|| {
            CmdError::failed(
                "realtimeVoiceEndpoint is required when realtimeVoiceMode=desktop_realtime",
            )
        })?;
    crate::realtime_voice::validate_endpoint(endpoint)
        .map_err(|error| CmdError::failed(format!("realtimeVoiceEndpoint rejected: {error}")))?;
    let destination = settings
        .get("realtimeVoiceDestination")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|destination| !destination.is_empty())
        .ok_or_else(|| {
            CmdError::failed(
                "realtimeVoiceDestination is required when realtimeVoiceMode=desktop_realtime",
            )
        })?;
    let canonical = crate::realtime_voice::validate_destination_origin(destination)
        .map_err(|error| CmdError::failed(format!("realtimeVoiceDestination rejected: {error}")))?;
    if canonical != destination {
        return Err(CmdError::failed(
            "realtimeVoiceDestination must be stored as a canonical HTTPS origin",
        ));
    }
    Ok(())
}

fn realtime_voice_selected(settings: &Map<String, Value>) -> bool {
    settings
        .get("realtimeVoiceMode")
        .and_then(Value::as_str)
        .is_some_and(|mode| mode == "desktop_realtime")
}

/// Realtime's raw audio export is an always-enforced policy boundary. This
/// deliberately does not consult the legacy global consentMode: warn/off may
/// keep local/legacy installations alive, but cannot authorize a new remote
/// PCM destination.
fn validate_realtime_voice_consent(
    settings: &Map<String, Value>,
    grant: Option<&crate::consent::ConsentGrant>,
    now_iso: &str,
) -> Result<(), String> {
    if !realtime_voice_selected(settings) {
        return Ok(());
    }
    validate_realtime_voice_settings(settings).map_err(|error| error.message)?;
    match crate::consent::evaluate(
        grant,
        crate::consent::CURRENT_CONSENT_VERSION,
        crate::consent::ConsentMode::Enforce,
        crate::consent::Scope::Transcription,
        now_iso,
    ) {
        crate::consent::ConsentDecision::Allow => {}
        crate::consent::ConsentDecision::Warn(reason)
        | crate::consent::ConsentDecision::Deny(reason) => {
            return Err(format!(
                "Realtime voice requires explicit transcription consent: {reason}"
            ));
        }
    }
    let destination = settings
        .get("realtimeVoiceDestination")
        .and_then(Value::as_str)
        .ok_or_else(|| "Realtime voice has no upstream destination".to_string())?;
    let destination = crate::realtime_voice::validate_destination_origin(destination)?;
    let granted = grant.is_some_and(|grant| {
        grant.scopes.destinations.iter().any(|candidate| {
            crate::realtime_voice::validate_destination_origin(candidate)
                .ok()
                .as_deref()
                == Some(destination.as_str())
        })
    });
    if !granted {
        return Err(format!(
            "realtimeVoiceDestination: {destination} is not a consented destination — review consent in Aokie's Consent tab"
        ));
    }
    Ok(())
}

/// Every effective remote destination one settings bag sends call data to,
/// in [`CONSENT_DESTINATION_SETTING_KEYS`] order, each once: what a grant
/// must name for [`validate_effective_destinations`] to pass. A URL that
/// does not parse is left out here (that check refuses it).
fn effective_destinations(settings: &Map<String, Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in CONSENT_DESTINATION_SETTING_KEYS {
        let Some(url) = settings.get(key).and_then(Value::as_str) else {
            continue;
        };
        if let Ok(Some(destination)) = effective_consent_destination(url) {
            if !out.contains(&destination) {
                out.push(destination);
            }
        }
    }
    out
}

/// Validate every effective remote destination in one complete settings bag
/// against one verified/candidate grant. A missing grant has an empty
/// destination set; it must never authorize a remote processor merely because
/// the scope gate will also fail later.
fn validate_effective_destinations(
    settings: &Map<String, Value>,
    grant: Option<&crate::consent::ConsentGrant>,
) -> Result<(), String> {
    for key in CONSENT_DESTINATION_SETTING_KEYS {
        let Some(url) = settings.get(key).and_then(Value::as_str) else {
            continue;
        };
        let Some(destination) = effective_consent_destination(url)? else {
            continue;
        };
        let granted = grant.is_some_and(|grant| {
            grant.scopes.destinations.iter().any(|candidate| {
                normalize_granted_destination(candidate)
                    .ok()
                    .flatten()
                    .as_deref()
                    == Some(destination.as_str())
            })
        });
        if !granted {
            return Err(format!(
                "{key}: {destination} is not a consented destination — review consent \
                 in Aokie's Consent tab to add it before use"
            ));
        }
    }
    Ok(())
}

fn is_effective_destination_block(reason: &str) -> bool {
    CONSENT_DESTINATION_SETTING_KEYS
        .iter()
        .any(|key| reason.starts_with(&format!("{key}:")))
}

/// Normalize the prospective merged configuration for the two text-only
/// Codex provider variants. This is intentionally performed inside the
/// connector, not trusted to either UI: all writers get the same invariant.
fn normalize_codex_live_call_settings(
    patch: &mut Map<String, Value>,
    current: &Map<String, Value>,
) -> bool {
    let endpoint = match patch.get("aiEndpoint") {
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.as_str()),
        Some(_) => None, // null / blank clears the endpoint
        None => current.get("aiEndpoint").and_then(Value::as_str),
    };
    let Some(model) = endpoint.and_then(codex_live_call_model_for_endpoint) else {
        return false;
    };
    patch.insert("aiModel".to_string(), json!(model));
    patch.insert("sendAudio".to_string(), json!(false));
    true
}

/// Phase 2 outbound guardrail, pure for tests: is `hour` (local, 0-23)
/// inside the do-not-dial window [start, end)? A wrapping window (21 → 8)
/// blocks the evening AND the early morning; start == end disables the
/// window entirely (there is no "block all day" — that's the kill switch's
/// job, and a mis-set pair of equal hours must not silently disable
/// outbound forever).
fn quiet_hours_block(start: i64, end: i64, hour: u32) -> bool {
    let (start, end, hour) = (start.clamp(0, 23), end.clamp(0, 23), i64::from(hour));
    if start == end {
        return false;
    }
    if start < end {
        hour >= start && hour < end
    } else {
        hour >= start || hour < end
    }
}

/// AOK-304A: at load, seal a legacy PLAINTEXT managerPin in place and scrub the
/// plaintext copies the recovery ladder (`settings.json.bak` / `.corrupt`) may
/// hold. Idempotent — an already-sealed or empty PIN is untouched (siblings are
/// still swept, since a plaintext `.bak` can outlive an already-sealed live
/// file). Only seals where the platform supports DPAPI (dev keeps the readback
/// redaction, which is the surface that leaked; production is Windows).
fn migrate_manager_pin_at_rest(store: &mut ConfigStore) {
    let raw = store
        .config
        .settings
        .get("managerPin")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let needs_seal = !raw.trim().is_empty()
        && !aokie_core::dpapi::is_sealed(&raw)
        && aokie_core::dpapi::platform_supported();
    if needs_seal {
        match crate::manager_pin::seal(raw.trim()) {
            Ok(sealed) => {
                store
                    .config
                    .settings
                    .insert("managerPin".to_string(), json!(sealed));
                match store.save() {
                    Ok(()) => eprintln!(
                        "[aokie-plugin] managerPin sealed at rest (legacy plaintext migrated)"
                    ),
                    Err(e) => {
                        eprintln!("[aokie-plugin] managerPin seal-in-place save failed: {e}");
                        return; // don't scrub siblings if the live file isn't sealed yet
                    }
                }
            }
            Err(e) => {
                eprintln!("[aokie-plugin] managerPin could not be sealed ({e}); left as-is");
                return;
            }
        }
    }
    scrub_manager_pin_siblings(store.path());
}

/// Remove any PLAINTEXT managerPin left in the recovery siblings. `.bak` is
/// re-copied from the (sealed) live file so last-known-good recovery survives
/// but carries no PIN; `.corrupt` is deleted only when it actually contains a
/// plaintext managerPin (its purpose is corruption evidence, but a leaked
/// secret wins).
fn scrub_manager_pin_siblings(live: &std::path::Path) {
    let bak = live.with_extension("json.bak");
    if file_has_plaintext_manager_pin(&bak) {
        if live.is_file() {
            let _ = std::fs::copy(live, &bak);
        } else {
            let _ = std::fs::remove_file(&bak);
        }
    }
    let corrupt = live.with_extension("json.corrupt");
    if file_has_plaintext_manager_pin(&corrupt) {
        let _ = std::fs::remove_file(&corrupt);
    }
}

/// True when `path` holds a NON-sealed, non-empty managerPin (a leak). A file
/// that fails to parse (a `.corrupt` quarantine) falls back to a substring
/// probe so an unparseable-but-leaking file is still scrubbed — but a sealed
/// token marker anywhere in the text reads as already-sealed (post-migration
/// corruption evidence keeps its value; a `dpapi:` blob never leaks the PIN).
fn file_has_plaintext_manager_pin(path: &std::path::Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    match serde_json::from_str::<PluginConfig>(&text) {
        Ok(cfg) => cfg
            .settings
            .get("managerPin")
            .and_then(Value::as_str)
            .map(|v| !v.trim().is_empty() && !aokie_core::dpapi::is_sealed(v))
            .unwrap_or(false),
        Err(_) => {
            // (either system's sealed-token marker: `dpapi:` on Windows, `keychain1:` on a Mac)
            text.contains("\"managerPin\"")
                && !text.contains(aokie_core::dpapi::DPAPI_PREFIX)
                && !text.contains(aokie_core::dpapi::KEYCHAIN_PREFIX)
        }
    }
}

/// The variables a radio start sets from a setting only while the setting
/// asks for something (a forced codec, agent hang-up).
/// Review 3 #35: and every variable a setting writes only when it is set
/// (a speech rate, the model, the persona, the agent itself): a setting taken
/// away left the last value for the next radio start in this process.
const SETTING_OVERRIDE_ENV: [&str; 11] = [
    "AOKIE_HFP_CODEC",
    "AOKIE_AGENT_HANGUP",
    "AOKIE_STT_ENDPOINT_MS",
    "AOKIE_MAX_SILENCE_SECS",
    "AOKIE_SPEECH_RATE_PCT",
    "AOKIE_DETAIL_RATE_PCT",
    "AOKIE_PROTECTED_MAX_MS",
    "AOKIE_AI_RECEPTIONIST",
    "AOKIE_AI_MODEL",
    "AOKIE_AI_PERSONA",
    "AOKIE_BARGE_RMS",
];

/// What OAIY started the process with for one of [`SETTING_OVERRIDE_ENV`]:
/// read once, before a setting first writes over it.
fn launch_env(var: &str) -> Option<String> {
    static LAUNCH: std::sync::OnceLock<Vec<(&'static str, Option<String>)>> =
        std::sync::OnceLock::new();
    LAUNCH
        .get_or_init(|| {
            SETTING_OVERRIDE_ENV
                .iter()
                .map(|var| (*var, std::env::var(var).ok()))
                .collect()
        })
        .iter()
        .find(|(name, _)| *name == var)
        .and_then(|(_, value)| value.clone())
}

/// A setting turned back off: put the variable back as the process was
/// started with it (gone, unless OAIY's environment set it), so the next
/// radio start in this process does not inherit the last one's override.
fn restore_launch_env(var: &str) {
    match launch_env(var) {
        Some(value) => std::env::set_var(var, value),
        None => std::env::remove_var(var),
    }
}

/// Screening settings → process env (spec Phase 0). Called at radio start
/// and from settings.set (followed by a RadioControl::ReloadScreening so the
/// running radio rebuilds its policy). Empty string clears the var.
fn apply_screening_env(settings: &serde_json::Map<String, Value>) {
    for (key, env) in [
        ("blockedNumbers", "AOKIE_BLOCKED_NUMBERS"),
        ("acceptPattern", "AOKIE_ACCEPT_PATTERN"),
        ("allowedNumbers", "AOKIE_ALLOWED_NUMBERS"),
        ("otherCallers", "AOKIE_OTHER_CALLERS"),
        ("screenMessage", "AOKIE_SCREEN_MESSAGE"),
        ("blockedMessage", "AOKIE_BLOCKED_MESSAGE"),
        ("managerNumbers", "AOKIE_MANAGER_NUMBERS"),
        ("managerPin", "AOKIE_MANAGER_PIN"),
    ] {
        let stored = settings
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        // AOK-304A: the stored managerPin is a sealed token — reveal it to the
        // plaintext PIN the radio compares against, only in this process's env.
        let v = if key == "managerPin" {
            crate::manager_pin::reveal(stored)
        } else {
            stored.to_string()
        };
        if v.trim().is_empty() {
            std::env::remove_var(env);
        } else {
            std::env::set_var(env, v);
        }
    }
    let reject_private = settings
        .get("rejectPrivate")
        .map(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
        .unwrap_or(false);
    if reject_private {
        std::env::set_var("AOKIE_REJECT_PRIVATE", "1");
    } else {
        std::env::remove_var("AOKIE_REJECT_PRIVATE");
    }
    if setting_on(settings, "callsAllowedOnly") {
        std::env::set_var("AOKIE_CALLS_ALLOWED_ONLY", "1");
    } else {
        std::env::remove_var("AOKIE_CALLS_ALLOWED_ONLY");
    }
    // (autoBlockAbuse sets nothing: nothing reads it. Its setting says why.)
}

/// A switch in the settings: true, or the string "true" (older stores).
fn setting_on(settings: &serde_json::Map<String, Value>, key: &str) -> bool {
    settings
        .get(key)
        .is_some_and(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
}

fn validate_setting(key: &str, value: &Value) -> Result<(), CmdError> {
    if matches!(value, Value::Null) {
        return Ok(());
    }
    if key == "managerPin" {
        return validate_manager_pin(value);
    }
    // Aokie's own speech is gone: whatever an app or an older settings file
    // still has for its keys is kept and never read, so it is never refused.
    if OWN_SPEECH_KEYS.contains(&key) {
        return Ok(());
    }
    let Some(spec) = setting_spec(key) else {
        return match value {
            Value::Object(_) | Value::Array(_) => Err(CmdError::failed(format!(
                "{key}: objects/arrays are not valid settings values"
            ))),
            Value::String(s) if s.chars().count() > 4000 => Err(CmdError::failed(format!(
                "{key} must be at most 4000 characters"
            ))),
            _ => Ok(()),
        };
    };
    match &spec.kind {
        SettingKind::Bool => match value {
            Value::Bool(_) => Ok(()),
            // Legacy string bools exist in shipped settings.json files.
            Value::String(s) if s == "true" || s == "false" => Ok(()),
            other => Err(CmdError::failed(format!(
                "{key} must be a boolean, got {}",
                json_type_name(other)
            ))),
        },
        SettingKind::Int { min, max } => match value {
            Value::Number(n) => match n.as_i64() {
                Some(n) if (*min..=*max).contains(&n) => Ok(()),
                _ => Err(CmdError::failed(format!(
                    "{key} must be a whole number between {min} and {max}"
                ))),
            },
            other => Err(CmdError::failed(format!(
                "{key} must be a number, got {}",
                json_type_name(other)
            ))),
        },
        SettingKind::Enum(options) => match value {
            Value::String(s) if options.contains(&s.as_str()) => Ok(()),
            _ => Err(CmdError::failed(format!(
                "{key} must be one of: {}",
                options.join(", ")
            ))),
        },
        SettingKind::Str { max_chars } => match value {
            Value::String(s) if s.chars().count() <= *max_chars => Ok(()),
            Value::String(_) => Err(CmdError::failed(format!(
                "{key} must be at most {max_chars} characters"
            ))),
            other => Err(CmdError::failed(format!(
                "{key} must be a string, got {}",
                json_type_name(other)
            ))),
        },
        SettingKind::EndpointUrl => validate_endpoint_setting(key, value),
    }
}

fn validate_manager_pin(value: &Value) -> Result<(), CmdError> {
    let raw = value
        .as_str()
        .ok_or_else(|| CmdError::failed("managerPin must be a string"))?
        .trim();
    if raw.is_empty() {
        return Ok(());
    }
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    let repeated = digits.chars().all(|c| Some(c) == digits.chars().next());
    let sequential =
        "01234567890123456789".contains(&digits) || "98765432109876543210".contains(&digits);
    if digits.len() < 6 || digits.len() > 12 || repeated || sequential {
        return Err(CmdError::failed(
            "managerPin must be a non-repeating, non-sequential 6-12 digit PIN",
        ));
    }
    if raw
        .chars()
        .any(|c| !c.is_ascii_digit() && !c.is_ascii_whitespace() && c != '-')
    {
        return Err(CmdError::failed(
            "managerPin may contain digits, spaces, and hyphens only",
        ));
    }
    Ok(())
}

/// Default-OFF auto-answer (audit INT-006/C-15): only an explicit
/// `autoAnswer: true` (bool or the string "true") arms the receptionist.
fn auto_answer_from_settings(settings: &Map<String, Value>) -> bool {
    settings
        .get("autoAnswer")
        .map(|v| v.as_bool().unwrap_or_else(|| v.as_str() == Some("true")))
        .unwrap_or(false)
}

/// Gate an AI/speech endpoint URL (audit PRIV-001/C-16). Loopback is the
/// design target; a private-LAN endpoint is allowed with a disclosure log;
/// cloud metadata, link-local and unparseable hosts are refused outright;
/// a PUBLIC endpoint must be HTTPS — caller audio/transcripts never leave
/// the machine in cleartext.
fn validate_endpoint_setting(key: &str, value: &Value) -> Result<(), CmdError> {
    use aokie_core::url_classification::{
        classify_base_url, parse_base_url, BaseUrlClassification as C,
    };
    let raw = match value {
        Value::Null => return Ok(()),
        Value::String(s) => s.trim(),
        other => {
            return Err(CmdError::failed(format!(
                "{key} must be a URL string, got {}",
                json_type_name(other)
            )))
        }
    };
    if raw.is_empty() {
        return Ok(()); // clearing the endpoint is always fine
    }
    if key == "realtimeVoiceEndpoint" {
        return crate::realtime_voice::validate_endpoint(raw)
            .map(|_| ())
            .map_err(|error| CmdError::failed(format!("{key} rejected: {error}")));
    }
    if key == "audioTranscriptEndpoint" && is_codex_live_call_endpoint(raw) {
        return Err(CmdError::failed(
            "audioTranscriptEndpoint rejected: ChatGPT via Codex live-call adapters are text-only",
        ));
    }
    let parsed =
        parse_base_url(raw).map_err(|e| CmdError::failed(format!("{key} rejected: {e}")))?;
    match classify_base_url(raw) {
        C::Empty | C::Loopback => Ok(()),
        C::Private => Err(CmdError::failed(format!(
            "{key} rejected: private-network destinations cannot receive caller data"
        ))),
        C::Metadata => Err(CmdError::failed(format!(
            "{key} rejected: cloud-metadata endpoints must never receive caller data"
        ))),
        C::LinkLocal => Err(CmdError::failed(format!(
            "{key} rejected: link-local addresses are almost always a misconfiguration"
        ))),
        C::Invalid => Err(CmdError::failed(format!("{key} rejected: not a valid URL"))),
        C::Public => {
            if parsed.url().scheme() == "https" {
                eprintln!(
                    "[aokie-plugin] {key} points at a public host — caller audio/transcripts will be sent to it"
                );
                Ok(())
            } else {
                Err(CmdError::failed(format!(
                    "{key} rejected: a public endpoint must use https:// (caller audio/transcripts must not travel in cleartext)"
                )))
            }
        }
    }
}

/// Optional string field: missing/null → None; a non-string is an error.
fn optional_str(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, CmdError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(CmdError::failed(format!(
            "field {key} must be a string, got {}",
            json_type_name(other)
        ))),
    }
}

/// How an `sms.send` failed: before anything was sent (the caller's messageId
/// is acknowledged with `aokie.sms.failed {refused: true}`) or after the dev
/// simulator's `aokie.sms.sent` reached the outbox (no second outcome).
enum SmsSendError {
    Refused(CmdError),
    AfterSent(CmdError),
}

impl From<CmdError> for SmsSendError {
    fn from(err: CmdError) -> Self {
        SmsSendError::Refused(err)
    }
}

/// The fewest digits a number a person texts from has. Short codes and
/// carriers' service numbers have three to six; the shortest national
/// numbers, written without their country, have seven.
const SMS_PERSON_MIN_DIGITS: usize = 7;

/// Whether an `sms.send` recipient is a short code or a service number, not a
/// person's: fewer than seven digits; or eight digits that begin with 1
/// (Australia's 19xx xxxx premium numbers, the dearest thing a flow can write
/// back to: no country's eight-digit subscriber numbers begin with 1); or
/// either of those with Australia's country code put in front ("+61 19xx
/// xxxx", "+61 55555"), as a host that writes every sender in international
/// form would give them.
fn sms_service_number(to: &str) -> bool {
    let digits: String = to.chars().filter(char::is_ascii_digit).collect();
    if digits.len() < SMS_PERSON_MIN_DIGITS {
        return true;
    }
    let service = |national: &str| {
        national.len() < SMS_PERSON_MIN_DIGITS || (national.len() == 8 && national.starts_with('1'))
    };
    if to.trim_start().starts_with('+') {
        // Another country's numbers are not read: only its digits are counted, above.
        return digits.strip_prefix("61").is_some_and(service);
    }
    match digits.strip_prefix("001161") {
        Some(national) => service(national),
        None => service(&digits),
    }
}

/// An SMS messageId is a correlation id and part of an idempotency key, so it
/// must be 1..=128 safe identifier characters (the event envelope caps
/// `correlationId` at 128).
fn is_safe_sms_message_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
}

/// The messageId the CALLER supplied to `sms.send`, trimmed, when it is one
/// that can key an event. `None` when absent (Aokie mints its own id and there
/// is no caller row to acknowledge) or unusable as an id.
fn supplied_sms_message_id(payload: &Value) -> Option<String> {
    payload
        .get("messageId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| is_safe_sms_message_id(id))
        .map(str::to_string)
}

/// The `to` of an `sms.send` exactly as given (it may be the invalid value
/// that got the send refused), capped at 64 characters; `""` when absent or
/// not a string.
fn sms_recipient_as_given(payload: &Value) -> String {
    payload
        .get("to")
        .and_then(Value::as_str)
        .map(|to| to.chars().take(64).collect())
        .unwrap_or_default()
}

fn require_str(obj: &Map<String, Value>, key: &str) -> Result<String, CmdError> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| CmdError::failed(format!("missing or non-string field: {key}")))
}

fn require_u16(obj: &Map<String, Value>, key: &str) -> Result<u16, CmdError> {
    obj.get(key)
        .and_then(Value::as_u64)
        .and_then(|v| u16::try_from(v).ok())
        .ok_or_else(|| CmdError::failed(format!("field {key} must be an integer in 0..=65535")))
}

/// `dongle.installDriver`'s `acceptLocalSigning`: the person accepted, on the dongle setup
/// screen and for this install, a driver signed on this computer (the managed beta; see
/// `aokie_dongle::installer::LocalSigning`). Absent or false: not accepted. Anything but a
/// boolean is refused, so a malformed request never reads as a yes. Never stored.
// Only Windows installs a driver; elsewhere only the tests read it.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn accepts_local_signing(obj: &Map<String, Value>) -> Result<bool, CmdError> {
    match obj.get("acceptLocalSigning") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(accepted)) => Ok(*accepted),
        Some(_) => Err(CmdError::failed("field acceptLocalSigning must be a boolean")),
    }
}

/// A Realtek dongle's firmware as the radio's last start left it (`dongle.list`'s `firmware`):
/// null where the controller was no Realtek ROM Aokie loads, or the build has no radio.
fn realtek_firmware() -> Value {
    #[cfg(aokie_radio)]
    {
        serde_json::to_value(aokie_dongle::realtek_firmware_status()).unwrap_or(Value::Null)
    }
    #[cfg(not(aokie_radio))]
    {
        Value::Null
    }
}

/// What this build does with a dongle that has no Microsoft-signed catalog, for the dongle
/// setup screen (`dongle.list`'s `driverSigning`): `managed-beta` asks the person before it
/// signs the driver here (`acceptanceRequired`, unless an administrator pre-authorised the
/// machine), `production` never signs here, `development` is a debug build.
fn driver_signing() -> Value {
    #[cfg(target_os = "windows")]
    {
        let status = aokie_dongle::installer::local_signing_status();
        json!({
            "flavour": status.flavour,
            "acceptanceRequired": status.acceptance_required,
            "preauthorised": status.preauthorised,
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        // No WinUSB install off Windows: nothing to sign or to ask about.
        json!({ "flavour": "unsupported", "acceptanceRequired": false, "preauthorised": false })
    }
}

fn apply_endpoint_env_from_settings(
    settings: &Map<String, Value>,
    setting_key: &str,
    env_key: &str,
) {
    match settings
        .get(setting_key)
        .and_then(Value::as_str)
        .map(str::trim)
    {
        Some(ep) if !ep.is_empty() => std::env::set_var(env_key, ep),
        _ => std::env::remove_var(env_key),
    }
}

fn has_receptionist_config_key(obj: &Map<String, Value>) -> bool {
    RECEPTIONIST_CONFIG_KEYS
        .iter()
        .any(|k| obj.contains_key(*k))
}

/// Resolve the spoken greeting from settings. BLANK and MISSING both mean the
/// DEFAULT friendly line — the desktop settings form saves the full settings bag
/// (greeting: "" when untouched) and a flow can push an empty form field; neither
/// must silence the receptionist. Order matters: filter empties THEN default.
fn greeting_from_settings(settings: &Map<String, Value>) -> Option<String> {
    settings
        .get("greeting")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| Some(crate::radio::DEFAULT_GREETING.to_string()))
}

fn string_setting(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(str::to_string)
}

fn endpoint_update(obj: &Map<String, Value>, key: &str) -> crate::radio::EndpointUpdate {
    match obj.get(key) {
        None => crate::radio::EndpointUpdate::Unchanged,
        Some(Value::Null) => crate::radio::EndpointUpdate::Clear,
        Some(Value::String(value)) if value.trim().is_empty() => {
            crate::radio::EndpointUpdate::Clear
        }
        Some(Value::String(value)) => crate::radio::EndpointUpdate::Set(value.trim().to_string()),
        Some(_) => crate::radio::EndpointUpdate::Unchanged,
    }
}

fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_bridge::VecSink;
    use crate::outbox::OutboxStatus;
    use aokie_protocol::v2::{peer_roster_hash, EndpointPublicKey};
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use ed25519_dalek::SigningKey;

    static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn valid_companion_bootstrap() -> Value {
        let endpoint_signing_key = SigningKey::from_bytes(&[41; 32]);
        let endpoint_key =
            EndpointPublicKey::from_ed25519_bytes(&endpoint_signing_key.verifying_key().to_bytes());
        let mobile_signing_key = SigningKey::from_bytes(&[42; 32]);
        let mobile_key =
            EndpointPublicKey::from_ed25519_bytes(&mobile_signing_key.verifying_key().to_bytes());
        let roster_revision = 1;
        let roster_hash = peer_roster_hash(roster_revision, &[mobile_key.thumbprint.clone()]);
        json!({
            "schemaVersion": 2,
            "gatewayUrl": "wss://127.0.0.1:9",
            "accessToken": "test-private-bootstrap-token",
            "appId": "app_a",
            "pluginId": "aokie",
            "iceServers": [{
                "urls": ["stun:stun.example.test:3478"],
                "username": "",
                "credential": ""
            }],
            "relayOnly": false,
            "endpointIdentity": {
                "algorithm": endpoint_key.algorithm,
                "publicKey": endpoint_key.public_key,
                "thumbprint": endpoint_key.thumbprint,
                "privateKeySeed": URL_SAFE_NO_PAD.encode(endpoint_signing_key.to_bytes())
            },
            "approvedMobileRoster": {
                "revision": roster_revision,
                "rosterHash": roster_hash,
                "keys": [mobile_key]
            }
        })
    }

    #[test]
    fn blank_or_missing_greeting_resolves_to_the_default_never_silence() {
        // Missing key (fresh install) → default.
        let empty = Map::new();
        assert_eq!(
            greeting_from_settings(&empty).as_deref(),
            Some(crate::radio::DEFAULT_GREETING)
        );
        // Blank/whitespace (desktop settings form saved the full bag, or a flow
        // pushed an empty form field) → STILL the default, never a silent answer.
        for blank in ["", "   "] {
            let mut settings = Map::new();
            settings.insert("greeting".to_string(), json!(blank));
            assert_eq!(
                greeting_from_settings(&settings).as_deref(),
                Some(crate::radio::DEFAULT_GREETING),
                "greeting {blank:?} must fall back to the default"
            );
        }
        // A real greeting wins.
        let mut settings = Map::new();
        settings.insert(
            "greeting".to_string(),
            json!("G'day, you've reached Sam."),
        );
        assert_eq!(
            greeting_from_settings(&settings).as_deref(),
            Some("G'day, you've reached Sam.")
        );
    }

    fn request(id: u64, method: &str, params: Value) -> RpcMessage {
        RpcMessage {
            id: Some(json!(id)),
            method: method.to_string(),
            params,
        }
    }

    fn connector_request(id: u64, command: &str, payload: Value) -> RpcMessage {
        request(
            id,
            "connector.request",
            json!({"connectorId": "aokie", "command": command, "payload": payload}),
        )
    }

    fn parse(line: &str) -> Value {
        serde_json::from_str(line).unwrap()
    }

    #[test]
    fn init_health_shutdown_handshake() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();

        let resp = plugin
            .handle_rpc(
                request(
                    1,
                    "plugin.init",
                    json!({"desktopVersion": "1.0.0", "pluginApiVersion": 1, "devMode": false}),
                ),
                &mut sink,
            )
            .unwrap();
        assert_eq!(parse(&resp)["result"]["ok"], json!(true));
        assert!(plugin.initialized);

        let resp = plugin
            .handle_rpc(request(2, "plugin.health", json!({})), &mut sink)
            .unwrap();
        // Truthful health (audit INT-006): real mode with no radio running is
        // DEGRADED, never a blanket ok — the receptionist cannot answer.
        assert_eq!(parse(&resp)["result"]["status"], json!("degraded"));
        let detail = parse(&resp)["result"]["detail"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(detail.contains("consent required"));
        assert!(detail.contains("no consent has been recorded"));

        let resp = plugin
            .handle_rpc(request(3, "plugin.shutdown", json!({})), &mut sink)
            .unwrap();
        assert_eq!(parse(&resp)["result"]["ok"], json!(true));
        assert!(plugin.shutdown_requested);
    }

    /// OAIY Desktop sends `plugin.shutdown` as a notification (no id), then
    /// closes stdin and kills the plugin after its grace: it must be carried
    /// out, not ignored as an unknown notification, and the radio told to stop.
    #[test]
    fn a_shutdown_notification_stops_the_radio_and_ends_the_loop() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let (radio, controls) = crate::radio::RadioHandle::test_handle();
        plugin.radio = Some(radio);
        let answered = std::thread::spawn(move || match controls.recv() {
            Ok(crate::radio::RadioControl::Shutdown { completion }) => {
                if let Some(completion) = completion {
                    let _ = completion.send(());
                }
                true
            }
            _ => false,
        });
        let notification = RpcMessage {
            id: None,
            method: "plugin.shutdown".into(),
            params: json!({}),
        };
        assert!(plugin.handle_rpc(notification, &mut sink).is_none());
        assert!(answered.join().unwrap(), "the radio was not told to stop");
        assert!(plugin.shutdown_requested);
        // Nothing starts the radio again behind a shutdown.
        plugin.initialized = true;
        plugin.radio = None;
        plugin.radio_start_error = Some("gone".into());
        plugin.revive_radio();
        assert_eq!(plugin.radio_restarts, 0);
    }

    #[test]
    fn a_shutdown_whose_radio_cannot_be_reached_still_finishes() {
        // A radio thread that is gone (its channel closed) holds nothing to
        // settle: stdin closing or SIGTERM must still end the process.
        let mut plugin = Plugin::ephemeral(false);
        let (radio, controls) = crate::radio::RadioHandle::test_handle();
        drop(controls);
        plugin.radio = Some(radio);
        assert_eq!(
            plugin.shutdown(
                std::time::Duration::from_millis(50),
                std::time::Duration::from_millis(50)
            ),
            Ok(())
        );
        assert!(plugin.shutdown_requested);
    }

    #[test]
    fn a_radio_whose_thread_ended_is_let_go_and_started_again_at_growing_gaps() {
        let mut plugin = Plugin::ephemeral(false);
        plugin
            .store
            .config
            .settings
            .insert("consentMode".into(), json!("warn"));
        plugin.initialized = true;
        let (radio, _controls) = crate::radio::RadioHandle::test_handle();
        *radio.status.last_error.lock().unwrap() = Some("no dongle found".into());
        radio
            .status
            .thread_finished
            .store(true, std::sync::atomic::Ordering::Release);
        plugin.radio = Some(radio);
        plugin.revive_radio();
        // Let go: the plugin no longer reads as having a radio, and says why.
        assert!(plugin.radio.is_none());
        assert_eq!(plugin.radio_start_error.as_deref(), Some("no dongle found"));
        assert_eq!(plugin.radio_restarts, 1);
        let due = plugin.radio_restart_at.expect("the next start is due later");
        assert!(due > std::time::Instant::now() + std::time::Duration::from_secs(3));
        // Not tried again before the gap is over.
        plugin.revive_radio();
        assert_eq!(plugin.radio_restarts, 1);
        // The phone screen says why there is no line, not "pair a phone".
        let mut sink = VecSink::default();
        let status = plugin
            .dispatch_command("phone.status", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(status["error"], json!("no dongle found"));
        assert_eq!(status["connected"], json!(false));
        assert_eq!(plugin.radio_restarts, 1);
        // Once due, it is tried again, with a longer gap after it.
        plugin.radio_restart_at = Some(std::time::Instant::now());
        plugin.revive_radio();
        assert_eq!(plugin.radio_restarts, 2);
        // A radio that comes up starts the count over once it has stayed up
        // a while (review 3 #20: one that crashed right after it initialised
        // was started again every 5 s).
        let (radio, _controls) = crate::radio::RadioHandle::test_handle();
        radio
            .status
            .initialized
            .store(true, std::sync::atomic::Ordering::Relaxed);
        plugin.radio = Some(radio);
        plugin.revive_radio();
        assert_eq!(plugin.radio_restarts, 2, "not just for coming up");
        assert!(plugin.radio.is_some());
        plugin.radio_up_since = std::time::Instant::now().checked_sub(RADIO_STEADY_UPTIME);
        plugin.revive_radio();
        assert_eq!(plugin.radio_restarts, 0);
        assert!(plugin.radio_restart_at.is_none());
        assert!(plugin.radio.is_some());
    }

    /// Review 4 #19: `plugin.init` holds the radio's start back while a driver
    /// step runs (a helper the last process started, taken up first, may be
    /// rebinding the dongle), and revive starts it once the step is over.
    #[test]
    fn the_radio_waits_at_init_for_a_running_driver_step_and_starts_after_it() {
        let mut plugin = Plugin::ephemeral(false);
        plugin
            .store
            .config
            .settings
            .insert("consentMode".into(), json!("warn"));
        plugin.initialized = true;
        plugin.start_radio_unless(true);
        assert!(plugin.radio.is_none());
        assert!(
            plugin.radio_start_error.as_deref().is_some_and(|error| error.contains("driver step")),
            "{:?}",
            plugin.radio_start_error
        );
        plugin.revive_radio_unless(true);
        assert_eq!(plugin.radio_restarts, 0, "held back while the step runs");
        plugin.revive_radio_unless(false);
        assert_eq!(plugin.radio_restarts, 1, "started once it is over");
    }

    /// Review 3 #20: no radio start while a driver step runs (it may be
    /// rebinding the very dongle), and no Companion gateway for a radio that
    /// has not opened its dongle: started with every try, a held or absent
    /// dongle churned admissions and relay connections for ever.
    #[test]
    fn a_radio_is_not_revived_during_a_driver_step_and_its_gateway_waits_for_the_dongle() {
        let mut plugin = Plugin::ephemeral(false);
        plugin
            .store
            .config
            .settings
            .insert("consentMode".into(), json!("warn"));
        plugin.initialized = true;
        plugin.radio_start_error = Some("no dongle found".into());
        plugin.revive_radio_unless(true);
        assert_eq!(plugin.radio_restarts, 0, "held back while the driver step runs");
        plugin.revive_radio_unless(false);
        assert_eq!(plugin.radio_restarts, 1);

        plugin.companion_bootstrap = Some(Plugin::identity_only_companion_bootstrap(
            crate::companion_gateway::CompanionBootstrap::parse(&valid_companion_bootstrap()).unwrap(),
        ));
        let (radio, _controls) = crate::radio::RadioHandle::test_handle();
        let status = radio.status.clone();
        plugin.radio = Some(radio);
        plugin.revive_radio_unless(false);
        assert!(plugin.companion_gateway.is_none(), "the dongle is not open yet");
        status.initialized.store(true, std::sync::atomic::Ordering::Relaxed);
        plugin.revive_radio_unless(false);
        assert!(plugin.companion_gateway.is_some(), "it starts once the radio is up");
        if let Some(gateway) = plugin.companion_gateway.take() {
            gateway.stop();
        }
    }

    #[test]
    fn a_radio_held_back_by_consent_or_dev_mode_is_not_revived() {
        let mut plugin = Plugin::ephemeral(false);
        plugin.initialized = true;
        plugin.radio_start_error = Some("no dongle".into());
        plugin.consent_blocked = Some("no consent has been recorded".into());
        plugin.revive_radio();
        assert_eq!(plugin.radio_restarts, 0);
        let mut dev = Plugin::ephemeral(true);
        dev.initialized = true;
        dev.radio_start_error = Some("no dongle".into());
        dev.revive_radio();
        assert_eq!(dev.radio_restarts, 0);
    }

    #[test]
    fn radio_restart_gaps_double_from_five_seconds_to_two_minutes() {
        let secs = |tries| radio_restart_gap(tries).as_secs();
        assert_eq!(
            [secs(1), secs(2), secs(3), secs(4), secs(5), secs(6), secs(40)],
            [5, 10, 20, 40, 80, 120, 120]
        );
    }

    /// Review 3 #7: a text a previous run handed to the radio and never got
    /// an outcome for (the process was killed with it queued) is answered at
    /// the first init: `aokie.sms.failed`, `plugin_restarted`, under the key
    /// the radio's own would have had. A text with its outcome, and one the
    /// dev simulator sent, are left alone.
    #[test]
    fn texts_a_previous_run_left_without_an_outcome_are_failed_at_the_first_init() {
        let dir = tempfile::tempdir().unwrap();
        let mut sink = VecSink::default();
        {
            let mut previous = Plugin::new(false, dir.path().to_path_buf()).unwrap();
            for (rid, id, result) in [
                ("req-open", "msg-open", json!({"messageId": "msg-open", "to": "+61432123456", "status": "queued", "via": "radio"})),
                ("req-sent", "msg-sent", json!({"messageId": "msg-sent", "to": "+61432123456", "status": "queued", "via": "radio"})),
                ("req-sim", "msg-sim", json!({"messageId": "msg-sim", "status": "queued", "simulated": true})),
            ] {
                let payload = json!({"to": "+61432123456", "body": "hi", "messageId": id});
                previous.command_journal.prepare(rid, "sms.send", &payload).unwrap();
                previous.command_journal.complete(rid, &result).unwrap();
            }
            previous
                .outbox
                .insert_pending(
                    &aokie_event(crate::contract::events::SMS_SENT, "msg-sent", json!({"messageId": "msg-sent"})),
                    outbox::TARGET_DESKTOP,
                )
                .unwrap();
        }
        let mut plugin = Plugin::new(false, dir.path().to_path_buf()).unwrap();
        plugin
            .handle_rpc(request(1, "plugin.init", json!({"pluginApiVersion": 1})), &mut sink)
            .unwrap();
        let failed_key = |id: &str| aokie_core::events::aokie_idempotency_key(id, "sms.failed");
        assert!(plugin.outbox.status_of(&failed_key("msg-open")).unwrap().is_some(), "the open text is answered");
        assert!(plugin.outbox.status_of(&failed_key("msg-sent")).unwrap().is_none(), "the sent one keeps its outcome");
        assert!(plugin.outbox.status_of(&failed_key("msg-sim")).unwrap().is_none(), "the simulator's is not the radio's");
        let sends = vec![json!({"messageId": "msg-open", "to": "+61432123456", "status": "queued", "via": "radio"})];
        let fails = texts_left_open(&sends, |_, _| false, "radio_restarted");
        assert_eq!(fails.len(), 1);
        assert_eq!(fails[0].data["reason"], json!("radio_restarted"));
        assert_eq!(fails[0].data["outcomeUnknown"], json!(true));
        assert_eq!(fails[0].idempotency_key, failed_key("msg-open"));
    }

    /// Review 3 #5 / #7: a radio thread that dies mid-call said nothing of
    /// its call or of the texts it held. Before it is started again, the call
    /// is closed (`radio_restarted`) and the text answered.
    #[test]
    fn a_radio_that_died_with_a_call_and_a_text_has_them_closed_before_it_is_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut plugin = Plugin::new(false, dir.path().to_path_buf()).unwrap();
        plugin.store.config.settings.insert("consentMode".into(), json!("warn"));
        plugin.initialized = true;
        let (radio, _controls) = crate::radio::RadioHandle::test_handle();
        radio.status.dongle_ready_epoch.store(1, std::sync::atomic::Ordering::Relaxed);
        radio.status.thread_finished.store(true, std::sync::atomic::Ordering::Release);
        plugin.radio = Some(radio);
        plugin
            .outbox
            .insert_pending(
                &aokie_event(crate::contract::events::CALL_ANSWERED, "call_live", json!({"callId": "call_live"})),
                outbox::TARGET_DESKTOP,
            )
            .unwrap();
        let payload = json!({"to": "+61432123456", "body": "hi", "messageId": "msg-held"});
        plugin.command_journal.prepare("req-held", "sms.send", &payload).unwrap();
        plugin
            .command_journal
            .complete("req-held", &json!({"messageId": "msg-held", "to": "+61432123456", "status": "queued", "via": "radio"}))
            .unwrap();
        plugin.revive_radio();
        assert!(plugin.radio.is_none());
        let ended = plugin
            .outbox
            .retryable(64)
            .unwrap()
            .into_iter()
            .find(|row| row.correlation_id == "call_live" && row.event_name == crate::contract::events::CALL_ENDED)
            .expect("the call is closed");
        let event: Value = serde_json::from_str(&ended.payload_json).unwrap();
        assert_eq!(event["data"]["reason"], json!("radio_restarted"));
        assert!(plugin
            .outbox
            .status_of(&aokie_core::events::aokie_idempotency_key("msg-held", "sms.failed"))
            .unwrap()
            .is_some());
    }

    #[test]
    fn calls_a_previous_run_left_open_are_closed_at_the_first_init() {
        let dir = tempfile::tempdir().unwrap();
        let mut sink = VecSink::default();
        {
            // The previous run: four calls, one of them ended.
            let previous = Plugin::new(false, dir.path().to_path_buf()).unwrap();
            let row = |name: &str, call: &str| {
                previous
                    .outbox
                    .insert_pending(
                        &aokie_event(name, call, json!({"callId": call, "from": "+61400000001"})),
                        outbox::TARGET_DESKTOP,
                    )
                    .unwrap();
            };
            use crate::contract::events::{CALL_ANSWERED, CALL_ENDED, CALL_INCOMING};
            row(CALL_INCOMING, "call_answered");
            row(CALL_ANSWERED, "call_answered");
            row(CALL_INCOMING, "call_ringing");
            row(CALL_INCOMING, "call_over");
            row(CALL_ANSWERED, "call_over");
            row(CALL_ENDED, "call_over");
            row(CALL_ANSWERED, "call_dialled");
        }
        let mut plugin = Plugin::new(false, dir.path().to_path_buf()).unwrap();
        let init = plugin
            .handle_rpc(request(1, "plugin.init", json!({"pluginApiVersion": 1})), &mut sink)
            .unwrap();
        assert_eq!(parse(&init)["result"]["ok"], json!(true));
        let ended: std::collections::HashMap<String, Value> = plugin
            .outbox
            .retryable(64)
            .unwrap()
            .into_iter()
            .filter(|row| row.event_name == crate::contract::events::CALL_ENDED)
            .map(|row| {
                let event: Value = serde_json::from_str(&row.payload_json).unwrap();
                (row.correlation_id, event)
            })
            .collect();
        assert_eq!(ended.len(), 4, "{ended:?}");
        let data = |call: &str| ended[call]["data"].clone();
        assert_eq!(data("call_answered")["outcome"], json!("completed"));
        assert_eq!(data("call_answered")["reason"], json!("plugin_restarted"));
        assert_eq!(data("call_answered")["direction"], json!("inbound"));
        assert_eq!(data("call_ringing")["outcome"], json!("missed"));
        // No number: a missed-call ring-back must not dial on the strength of it.
        assert_eq!(data("call_ringing")["from"], json!(""));
        assert_eq!(data("call_dialled")["direction"], json!("outbound"));
        // The call that ended keeps its own call.ended, unchanged.
        assert_ne!(data("call_over")["reason"], json!("plugin_restarted"));
        // Under the key the real one has: the host takes one per call.
        assert_eq!(
            ended["call_ringing"]["idempotencyKey"],
            json!("aokie:call_ringing:ended:v1")
        );

        // A call this process starts is not closed by a later init.
        plugin
            .outbox
            .insert_pending(
                &aokie_event(crate::contract::events::CALL_INCOMING, "call_now", json!({})),
                outbox::TARGET_DESKTOP,
            )
            .unwrap();
        plugin
            .handle_rpc(request(2, "plugin.init", json!({"pluginApiVersion": 1})), &mut sink)
            .unwrap();
        assert_eq!(
            plugin
                .outbox
                .status_of("aokie:call_now:ended:v1")
                .unwrap(),
            None
        );
    }

    #[test]
    fn a_journalled_result_that_cannot_be_recorded_is_still_answered() {
        let mut journal = CommandJournal::open_in_memory().unwrap();
        let payload = json!({"to": "+61400000001", "body": "hi"});
        assert_eq!(
            journal.prepare("req-1", "sms.send", &payload),
            Ok(JournalPrepare::New)
        );
        // The reservation is gone, so recording the result fails: the text
        // went all the same, and saying otherwise invites a second send.
        journal.abandon("req-1").unwrap();
        let sent = json!({"queued": true, "messageId": "sms_1"});
        assert_eq!(
            settle_journalled(&mut journal, "req-1", "sms.send", Ok(sent.clone())).unwrap(),
            sent
        );
    }

    #[test]
    fn a_refusal_frees_the_request_id_and_an_unanswered_radio_keeps_it() {
        let mut journal = CommandJournal::open_in_memory().unwrap();
        let payload = json!({"address": "AA:BB:CC:DD:EE:FF"});
        journal.prepare("req-1", "phone.connect", &payload).unwrap();
        let refused = settle_journalled(
            &mut journal,
            "req-1",
            "phone.connect",
            Err(CmdError::failed("the address is not bonded")),
        );
        assert!(refused.is_err());
        // Refused before anything happened: a corrected retry may use the id.
        assert_eq!(
            journal.prepare("req-1", "phone.connect", &payload),
            Ok(JournalPrepare::New)
        );
        let unanswered = settle_journalled(
            &mut journal,
            "req-1",
            "phone.connect",
            Err(CmdError::failed(format!(
                "the radio did not answer the connect request in time; {}",
                crate::radio::RADIO_OUTCOME_UNKNOWN
            ))),
        )
        .unwrap_err();
        assert_eq!(unanswered.code, crate::contract::errors::COMMAND_FAILED);
        assert!(unanswered.message.contains("stays reserved"), "{}", unanswered.message);
        // It may still page the phone: a retry under the id is refused.
        assert_eq!(
            journal.prepare("req-1", "phone.connect", &payload),
            Ok(JournalPrepare::Pending)
        );
    }

    #[test]
    fn a_dongle_reset_the_radio_does_not_answer_is_not_run_twice() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        plugin
            .store
            .config
            .settings
            .insert("consentMode".into(), json!("warn"));
        // A radio busy with something else: it takes the request and does
        // not answer within the wait.
        let (radio, _controls) = crate::radio::RadioHandle::test_handle();
        plugin.radio = Some(radio);
        let reset = |plugin: &mut Plugin, sink: &mut VecSink, id: u64| {
            parse(
                &plugin
                    .handle_rpc(
                        request(
                            id,
                            "connector.request",
                            json!({"connectorId": "aokie", "command": "dongle.reset", "requestId": "req-reset-1"}),
                        ),
                        sink,
                    )
                    .unwrap(),
            )
        };
        let first = reset(&mut plugin, &mut sink, 1);
        let message = first["error"]["message"].as_str().unwrap().to_owned();
        assert!(crate::radio::outcome_unknown(&message), "{message}");
        assert!(message.contains("stays reserved"), "{message}");
        let retry = reset(&mut plugin, &mut sink, 2);
        assert!(
            retry["error"]["message"]
                .as_str()
                .unwrap()
                .contains("completion is unknown"),
            "{retry}"
        );
    }

    #[test]
    fn ready_radio_init_without_bootstrap_is_local_only_then_accepts_explicit_bootstrap() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let (radio, _controls) = crate::radio::RadioHandle::test_handle();
        plugin.radio = Some(radio);
        // This fixture isolates Companion bootstrap behaviour. Explicit warn
        // mode keeps its synthetic radio alive without fabricating a consent
        // grant; enforce-mode live-handle teardown has dedicated tests.
        plugin
            .store
            .config
            .settings
            .insert("consentMode".into(), json!("warn"));

        // This is the production branch that regressed: a ready radio with no
        // approved mobile roster. It must not attempt an identity-less broker
        // bootstrap merely because unit tests are being compiled.
        let response = plugin
            .handle_rpc(
                request(1, "plugin.init", json!({"pluginApiVersion": 1})),
                &mut sink,
            )
            .unwrap();
        let response = parse(&response);
        assert_eq!(response["result"]["ok"], json!(true));
        assert!(response["result"]["companionGateway"].is_null());
        assert!(plugin.radio.is_some());
        assert!(plugin.companion_gateway.is_none());

        // After Companion enrollment the Desktop restarts/re-initializes the
        // plugin with a complete host-proofed trust snapshot. That explicit
        // bootstrap remains consumable and starts the gateway normally.
        let response = plugin
            .handle_rpc(
                request(
                    2,
                    "plugin.init",
                    json!({
                        "pluginApiVersion": 1,
                        "privateBootstrap": valid_companion_bootstrap()
                    }),
                ),
                &mut sink,
            )
            .unwrap();
        let response = parse(&response);
        assert_eq!(response["result"]["ok"], json!(true));
        assert_eq!(
            response["result"]["companionGateway"]["configured"],
            json!(true)
        );
        assert!(plugin.companion_gateway.is_some());
        assert!(plugin.companion_bootstrap.is_some());

        // Re-init without a trust snapshot explicitly removes both the live
        // gateway and any retained/deferred bootstrap authority.
        let response = plugin
            .handle_rpc(
                request(
                    3,
                    "plugin.init",
                    json!({"pluginApiVersion": 1, "privateBootstrap": Value::Null}),
                ),
                &mut sink,
            )
            .unwrap();
        assert!(parse(&response)["result"]["companionGateway"].is_null());
        assert!(plugin.companion_gateway.is_none());
        assert!(plugin.companion_bootstrap.is_none());

        plugin
            .handle_rpc(
                request(
                    4,
                    "plugin.init",
                    json!({
                        "pluginApiVersion": 1,
                        "privateBootstrap": valid_companion_bootstrap()
                    }),
                ),
                &mut sink,
            )
            .unwrap();
        assert!(plugin.companion_gateway.is_some());
        assert!(plugin.companion_bootstrap.is_some());
        plugin
            .handle_rpc(
                request(5, "plugin.init", json!({"pluginApiVersion": 1})),
                &mut sink,
            )
            .unwrap();
        assert!(plugin.companion_gateway.is_none());
        assert!(plugin.companion_bootstrap.is_none());
    }

    #[test]
    fn explicit_unusable_bootstrap_fails_closed_and_stops_any_old_gateway() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let (radio, _controls) = crate::radio::RadioHandle::test_handle();
        plugin.radio = Some(radio);
        plugin
            .store
            .config
            .settings
            .insert("consentMode".into(), json!("warn"));

        let started = plugin
            .handle_rpc(
                request(
                    1,
                    "plugin.init",
                    json!({
                        "pluginApiVersion": 1,
                        "privateBootstrap": valid_companion_bootstrap()
                    }),
                ),
                &mut sink,
            )
            .unwrap();
        assert_eq!(parse(&started)["result"]["ok"], json!(true));
        assert!(plugin.companion_gateway.is_some());
        assert!(plugin.companion_bootstrap.is_some());

        let mut malformed = valid_companion_bootstrap();
        malformed["unexpected"] = json!(true);
        let rejected = plugin
            .handle_rpc(
                request(
                    2,
                    "plugin.init",
                    json!({
                        "pluginApiVersion": 1,
                        "privateBootstrap": malformed
                    }),
                ),
                &mut sink,
            )
            .unwrap();
        assert_eq!(
            parse(&rejected)["error"]["code"],
            json!(rpc::INVALID_PARAMS)
        );
        assert!(plugin.companion_gateway.is_none());
        assert!(plugin.companion_bootstrap.is_none());
    }

    #[test]
    fn explicit_bootstrap_without_radio_is_deferred_not_refused() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        // Explicit warn isolates an ordinary missing hardware/media endpoint;
        // enforce with no grant is intentionally classified as consent-blocked
        // and covered by the deferred-bootstrap regression below.
        plugin
            .store
            .config
            .settings
            .insert("consentMode".into(), json!("warn"));
        plugin.radio_start_error = Some("no dongle plugged in".into());
        let response = plugin
            .handle_rpc(
                request(
                    1,
                    "plugin.init",
                    json!({
                        "pluginApiVersion": 1,
                        "privateBootstrap": valid_companion_bootstrap()
                    }),
                ),
                &mut sink,
            )
            .unwrap();
        // The plugin starts (texts, contacts and the setup screens need no
        // radio); the Companion waits for the radio, its snapshot kept.
        let response = parse(&response);
        assert_eq!(response["result"]["ok"], json!(true), "{response}");
        let gateway = &response["result"]["companionGateway"];
        assert_eq!(gateway["deferred"], json!(true));
        assert_eq!(gateway["connected"], json!(false));
        assert_eq!(gateway["radioUnavailable"], json!("no dongle plugged in"));
        assert!(plugin.companion_gateway.is_none());
        let kept = plugin.companion_bootstrap.as_ref().expect("snapshot kept");
        assert!(kept.access_token.is_none(), "short-lived material is not kept");
    }

    #[test]
    fn consent_blocked_init_defers_private_bootstrap_then_starts_after_consent() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();

        // Selecting Codex under enforce before destination consent is a valid
        // inert configuration: settings persist for disclosure, but no radio
        // or media endpoint may run yet.
        let selected = plugin
            .dispatch_command(
                "settings.set",
                &json!({"aiEndpoint": CODEX_LIVE_CALL_ENDPOINT_NONE}),
                &mut sink,
            )
            .unwrap();
        assert!(selected["blocked"]
            .as_str()
            .is_some_and(|reason| reason.contains(CODEX_LIVE_CALL_DESTINATION)));
        assert!(plugin.radio.is_none());

        let response = plugin
            .handle_rpc(
                request(
                    1,
                    "plugin.init",
                    json!({
                        "pluginApiVersion": 1,
                        "privateBootstrap": valid_companion_bootstrap()
                    }),
                ),
                &mut sink,
            )
            .unwrap();
        let parsed = parse(&response);
        assert_eq!(parsed["result"]["ok"], json!(true));
        assert_eq!(
            parsed["result"]["companionGateway"]["deferred"],
            json!(true)
        );
        assert_eq!(
            parsed["result"]["companionGateway"]["configured"],
            json!(true)
        );
        assert!(!response.contains("test-private-bootstrap-token"));
        assert!(plugin.companion_gateway.is_none());
        assert!(plugin.companion_bootstrap.is_some());
        let retained = plugin.companion_bootstrap.as_ref().unwrap();
        assert!(retained.gateway_url.is_none());
        assert!(retained.access_token.is_none());
        assert!(retained.app_id.is_none());
        assert!(retained.ice_servers.is_empty());
        assert!(!retained.relay_only);
        let health = plugin.build_health();
        let detail = health["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("consent required"), "{health}");
        assert!(detail.contains(CODEX_LIVE_CALL_DESTINATION), "{health}");
        assert!(!detail.contains("no dongle / driver not bound"), "{health}");

        // Unit tests never spawn hardware, so install the same bare live
        // handle used by the gateway tests. A complete grant then reconciles
        // the radio and consumes the retained host-proofed snapshot.
        let (radio, _controls) = crate::radio::RadioHandle::test_handle();
        plugin.radio = Some(radio);
        let consent = plugin
            .dispatch_command(
                "consent.set",
                &json!({
                    "version": crate::consent::CURRENT_CONSENT_VERSION,
                    "scopes": {
                        "bluetooth": true,
                        "transcription": true,
                        "destinations": [CODEX_LIVE_CALL_DESTINATION]
                    }
                }),
                &mut sink,
            )
            .unwrap();
        assert_eq!(consent["radioStarted"], json!(true));
        assert!(plugin.consent_blocked.is_none());
        assert!(plugin.companion_gateway.is_some());
        if let Some(gateway) = plugin.companion_gateway.take() {
            gateway.stop();
        }
    }

    #[test]
    fn init_rejects_wrong_api_version() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let resp = plugin
            .handle_rpc(
                request(1, "plugin.init", json!({"pluginApiVersion": 2})),
                &mut sink,
            )
            .unwrap();
        let v = parse(&resp);
        assert_eq!(v["error"]["code"], json!(rpc::INVALID_PARAMS));
        assert!(!plugin.initialized);
    }

    #[test]
    fn unknown_method_is_32601() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let resp = plugin
            .handle_rpc(request(9, "plugin.selfDestruct", json!({})), &mut sink)
            .unwrap();
        assert_eq!(parse(&resp)["error"]["code"], json!(rpc::METHOD_NOT_FOUND));
    }

    #[test]
    fn notifications_get_no_response() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let msg = RpcMessage {
            id: None,
            method: "plugin.health".to_string(),
            params: json!({}),
        };
        assert!(plugin.handle_rpc(msg, &mut sink).is_none());
    }

    #[test]
    fn unknown_command_is_typed_command_failed() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let resp = plugin
            .handle_rpc(
                connector_request(1, "dongle.levitate", json!(null)),
                &mut sink,
            )
            .unwrap();
        let v = parse(&resp);
        assert_eq!(v["error"]["code"], json!(rpc::COMMAND_ERROR));
        assert_eq!(v["error"]["data"]["code"], json!("command_failed"));
        assert!(v["error"]["data"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown command"));
    }

    #[test]
    fn wrong_connector_id_is_connector_missing() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let resp = plugin
            .handle_rpc(
                request(
                    1,
                    "connector.request",
                    json!({"connectorId": "vehicle", "command": "dongle.list"}),
                ),
                &mut sink,
            )
            .unwrap();
        assert_eq!(
            parse(&resp)["error"]["data"]["code"],
            json!("connector_missing")
        );
    }

    #[test]
    fn connector_request_rejects_unknown_fields() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let resp = plugin
            .handle_rpc(
                request(
                    1,
                    "connector.request",
                    json!({"connectorId": "aokie", "command": "dongle.list", "surprise": 1}),
                ),
                &mut sink,
            )
            .unwrap();
        assert_eq!(parse(&resp)["error"]["code"], json!(rpc::INVALID_PARAMS));
    }

    #[test]
    fn request_id_is_echoed_back() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let resp = plugin
            .handle_rpc(
                request(
                    1,
                    "connector.request",
                    json!({"connectorId": "aokie", "command": "dongle.list", "requestId": "trace-7"}),
                ),
                &mut sink,
            )
            .unwrap();
        let v = parse(&resp);
        assert_eq!(v["result"]["ok"], json!(true));
        assert_eq!(v["result"]["requestId"], json!("trace-7"));
    }

    #[test]
    fn dongle_list_serves_catalog_with_source() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let data = plugin
            .dispatch_command("dongle.list", &Value::Null, &mut sink)
            .unwrap();
        // Back-compat: `dongles` is still the compatibility catalog.
        let dongles = data["dongles"].as_array().unwrap();
        assert_eq!(dongles.len(), dongle_catalog::DEFAULT_CATALOG.len());
        assert_eq!(dongles[0]["source"], json!("catalog"));
        assert_eq!(
            dongles[0]["vid"].as_u64().unwrap() as u16,
            dongle_catalog::DEFAULT_CATALOG[0].vid
        );
        // New: live enumeration adds a `connected` array + a `liveEnumeration` flag. On Windows it
        // enumerates real USB devices (empty here with no dongle attached); off-Windows it's a note.
        assert!(data["connected"].is_array());
        assert!(data["liveEnumeration"].is_boolean());
        assert!(data["note"].is_string());
        // The driver step the screen polls (null before the first), and a Realtek dongle's firmware state.
        let obj = data.as_object().unwrap();
        assert!(obj.contains_key("driverJob") && obj.contains_key("firmware"), "{data}");
    }

    #[test]
    fn dongle_list_says_whether_this_build_asks_before_signing_a_driver_here() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let data = plugin
            .dispatch_command("dongle.list", &Value::Null, &mut sink)
            .unwrap();
        let signing = &data["driverSigning"];
        let flavour = signing["flavour"].as_str().unwrap();
        if !cfg!(target_os = "windows") {
            assert_eq!(flavour, "unsupported");
        } else if cfg!(feature = "managed-beta-driver") {
            assert_eq!(flavour, "managed-beta");
        } else if cfg!(debug_assertions) {
            assert_eq!(flavour, "development");
        } else {
            assert_eq!(flavour, "production");
        }
        // Only a managed-beta RELEASE build asks; a production build has nothing to accept.
        if flavour != "managed-beta" {
            assert_eq!(signing["acceptanceRequired"], json!(false));
        }
        assert!(signing["preauthorised"].is_boolean());
    }

    #[test]
    fn install_driver_reads_the_per_install_acceptance_strictly() {
        let obj = |v: Value| v.as_object().cloned().unwrap();
        assert!(!accepts_local_signing(&obj(json!({"vid": 1, "pid": 2}))).unwrap(), "absent: not accepted");
        assert!(!accepts_local_signing(&obj(json!({"acceptLocalSigning": null}))).unwrap());
        assert!(!accepts_local_signing(&obj(json!({"acceptLocalSigning": false}))).unwrap());
        assert!(accepts_local_signing(&obj(json!({"acceptLocalSigning": true}))).unwrap());
        // A malformed acceptance is refused, never read as a yes.
        for bad in [json!("true"), json!(1), json!({}), json!([true])] {
            let err = accepts_local_signing(&obj(json!({"acceptLocalSigning": bad.clone()}))).unwrap_err();
            assert!(err.message.contains("acceptLocalSigning"), "{bad}: {}", err.message);
        }
    }

    #[test]
    fn preferred_dongle_round_trips_through_config() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let data = plugin
            .dispatch_command("dongle.getPreferred", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(data["preferred"], Value::Null);

        plugin
            .dispatch_command(
                "dongle.setPreferred",
                &json!({"vid": 0x0a5c, "pid": 0x21e8}),
                &mut sink,
            )
            .unwrap();
        let data = plugin
            .dispatch_command("dongle.getPreferred", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(data["preferred"]["vid"], json!(0x0a5c));

        // And it persisted to disk.
        let reloaded = ConfigStore::load(&plugin.data_dir);
        assert_eq!(
            reloaded.config.preferred_dongle,
            Some(PreferredDongle {
                vid: 0x0a5c,
                pid: 0x21e8
            })
        );
    }

    #[test]
    fn set_preferred_validates_payload() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        for bad in [
            json!({"vid": "0a5c", "pid": 1}),
            json!({"vid": 70000, "pid": 1}),
            json!({"vid": 1}),
            json!({"vid": 1, "pid": 2, "extra": 3}),
            json!([1, 2]),
        ] {
            let err = plugin
                .dispatch_command("dongle.setPreferred", &bad, &mut sink)
                .unwrap_err();
            assert_eq!(err.code, "command_failed", "payload: {bad}");
        }
    }

    #[test]
    fn hardware_commands_fail_typed_not_fake_success() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        // dongle.installDriver is wired to the WinUSB installer on Windows and to the udev rule on Linux. With no
        // vid/pid and no preferred dongle it fails TYPED asking for them (never a fake success); on a Mac, which
        // installs nothing, it's unsupported.
        let err = plugin
            .dispatch_command("dongle.installDriver", &Value::Null, &mut sink)
            .unwrap_err();
        assert_eq!(err.code, "command_failed");
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        assert!(err.message.contains("vid"), "got: {}", err.message);
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        assert!(err.message.contains("Windows"), "got: {}", err.message);

        let err = plugin
            .dispatch_command("dongle.diagnostics", &Value::Null, &mut sink)
            .unwrap_err();
        assert!(err.message.contains("not yet wired to hardware"));
        // Diagnostics surfaces outbox health even in the error message.
        assert!(err.message.contains("dead"));
    }

    /// Linux: a controller the catalog does not name (a laptop's own Bluetooth is one, an Intel AX200 here) is
    /// refused before anything is asked of the person: no rule, no password prompt.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_leaves_a_controller_the_catalog_does_not_name_to_the_system() {
        if dongle_catalog::unknown_dongle_opted_in() {
            return;
        }
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let err = plugin
            .dispatch_command("dongle.installDriver", &json!({"vid": 0x8087, "pid": 0x0029}), &mut sink)
            .unwrap_err();
        assert_eq!(err.code, "command_failed");
        assert!(err.message.contains("8087:0029") && err.message.contains("leaves it to the system"), "got: {}", err.message);
    }

    #[test]
    fn consent_paused_radio_keeps_status_reads_available_but_mutations_fail_closed() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let reason = "signed grant does not cover OpenAI ChatGPT via Codex";
        plugin.consent_blocked = Some(reason.to_string());

        let current = plugin
            .dispatch_command("call.current", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(
            current,
            json!({
                "call": null,
                "companionMedia": null,
                "radio": {
                    "running": false,
                    "status": "paused",
                    "paused": true,
                    "blockedBy": "consent",
                    "reason": reason,
                },
            })
        );

        let diagnostics = plugin
            .dispatch_command("dongle.diagnostics", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(
            diagnostics["radio"],
            json!({
                "running": false,
                "status": "paused",
                "paused": true,
                "blockedBy": "consent",
                "reason": reason,
                "initialized": false,
                "connected": false,
                "callActive": false,
                "localAddress": null,
                "connectedPhone": null,
                "deviceName": "Aokie AI Assistant",
                "error": format!("consent required: {reason}"),
                "staleSttResults": 0,
                "duplex": null,
                "voiceSttError": null,
                "voiceTtsError": null,
            })
        );
        assert_eq!(
            diagnostics["outbox"],
            json!({
                "pending": 0,
                "failed": 0,
                "dead": 0,
                "keyCollisions": 0,
            })
        );

        // Review item D: the switchboard read is the one OAIY's update check
        // asks first, and it answers like `call.current` does: empty, and why.
        let switchboard = plugin
            .dispatch_command("call.switchboard", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(
            switchboard,
            json!({
                "foreground": null,
                "waiting": null,
                "parked": null,
                "revision": 0,
                "switchInProgress": false,
                "callHeldState": 0,
                "radio": {
                    "running": false,
                    "status": "paused",
                    "paused": true,
                    "blockedBy": "consent",
                    "reason": reason,
                },
            })
        );
        // It still names no field it does not take.
        assert!(plugin
            .dispatch_command("call.switchboard", &json!({"callId": "x"}), &mut sink)
            .is_err());
        // A dev-mode plugin has the simulated call, not a pause: its own view, no radio block.
        let mut dev = Plugin::ephemeral(true);
        dev.consent_blocked = Some(reason.to_string());
        let mock = dev
            .dispatch_command("call.switchboard", &Value::Null, &mut sink)
            .unwrap();
        assert!(mock.get("radio").is_none(), "{mock}");
        assert_eq!(mock["revision"], 0);

        // Only the three status reads above gain a consent-pause path. A command
        // that could touch the real call remains behind the strict radio gate
        // and cannot emit a fabricated success/event.
        let err = plugin
            .dispatch_command("call.answer", &Value::Null, &mut sink)
            .unwrap_err();
        assert_eq!(err.code, "command_failed");
        assert!(err.message.contains("radio is not running"));
        assert!(err.message.contains("consent required"));
        assert!(err.message.contains(reason));
        assert!(err.message.contains("command not performed"));
        assert!(sink.lines.is_empty());

        // A plain hardware outage is not mislabeled as a consent pause.
        plugin.consent_blocked = None;
        let err = plugin
            .dispatch_command("call.current", &Value::Null, &mut sink)
            .unwrap_err();
        assert!(err.message.contains("radio is not running"));
        assert!(err
            .message
            .contains("no dongle / driver not bound / startup failed"));
        assert!(!err.message.contains("consent required"));
        // ...and neither is the switchboard's: with no consent pause a missing radio is an error.
        let err = plugin
            .dispatch_command("call.switchboard", &Value::Null, &mut sink)
            .unwrap_err();
        assert!(err.message.contains("radio is not running"));
        assert!(!err.message.contains("consent required"));
        let err = plugin
            .dispatch_command("dongle.diagnostics", &Value::Null, &mut sink)
            .unwrap_err();
        assert!(err.message.contains("not yet wired to hardware"));
    }

    /// How OAIY's update check reads one of the two "is a call live" answers over
    /// the wire, as `update/phone.rs` (`count_calls`, strict: `foreground` must be
    /// there, null or a call; `waiting` and `parked` are counted when present;
    /// every other key is ignored) and `setup::unwrap_reply` (an error, or
    /// `ok: false`, is no answer) do. `Ok(0)` is idle and lets it restart or
    /// install; `Err` is "cannot tell" and holds it back; `Ok(n)` is `n` calls.
    fn oaiy_reads_the_wire(line: &str, command: &str) -> Result<usize, String> {
        let reply: Value = serde_json::from_str(line).unwrap();
        if let Some(error) = reply.get("error") {
            return Err(error["message"].as_str().unwrap_or("an error").to_string());
        }
        let body = &reply["result"];
        assert_eq!(body["ok"], json!(true), "{line}");
        let data = &body["data"];
        let slot = |key: &str, required: bool| match data.get(key) {
            Some(Value::Null) => Ok(0),
            Some(Value::Object(_)) => Ok(1),
            Some(_) => Err(format!("{key} is neither empty nor a call")),
            None if required => Err(format!("no {key}")),
            None => Ok(0),
        };
        match command {
            "call.switchboard" => Ok(slot("foreground", true)? + slot("waiting", false)? + slot("parked", false)?),
            "call.current" => slot("call", true),
            other => panic!("{other}"),
        }
    }

    /// Review G3-1: a consent pause answers "no call" only when the radio is known
    /// to have stopped. A radio that was told to stop and never confirmed it (15 s
    /// in life) may still be running with a call on it, and an empty answer would
    /// let OAIY's update check restart the desktop, or install, over that call.
    /// The answer is then an error that says so (which OAIY reads as "cannot
    /// tell", and holds the update back), until the radio's thread is seen to
    /// have ended. The radio here is a bare channel the test answers for, or does
    /// not; its `initialized` flag is what the real thread clears as it ends.
    #[test]
    fn a_consent_pause_says_no_call_only_when_the_radio_is_known_to_have_stopped() {
        use std::sync::atomic::Ordering::Relaxed;
        let reason = "signed grant does not cover OpenAI ChatGPT via Codex";
        let asked = |plugin: &mut Plugin, command: &str| {
            let mut sink = VecSink::default();
            let line = plugin
                .handle_rpc(
                    request(
                        7,
                        "connector.request",
                        json!({"connectorId": CONNECTOR_ID, "command": command}),
                    ),
                    &mut sink,
                )
                .expect("a request is answered");
            (oaiy_reads_the_wire(&line, command), line)
        };
        let is_quiet = |plugin: &mut Plugin| {
            for command in ["call.switchboard", "call.current"] {
                let (read, line) = asked(plugin, command);
                assert_eq!(read, Ok(0), "{command}: {line}");
                assert!(line.contains("\"paused\":true"), "{command} says why: {line}");
            }
        };
        let cannot_say = |plugin: &mut Plugin| {
            for command in ["call.switchboard", "call.current"] {
                let (read, line) = asked(plugin, command);
                let why = read.expect_err(&format!("{command} must not read as no call: {line}"));
                assert!(why.contains(command), "{why}");
                assert!(why.contains("cannot say whether a call is live"), "{why}");
                assert!(why.contains("did not complete graceful shutdown"), "{why}");
                assert!(why.contains("a call may still be on it"), "{why}");
                assert!(!line.contains("\"paused\":true"), "it is not the pause view: {line}");
            }
        };
        let stopped_for_consent = |plugin: &mut Plugin, radio: crate::radio::RadioHandle| {
            plugin.radio = Some(radio);
            assert!(plugin.block_radio_for_consent(reason.to_string()));
        };

        // The radio confirms it stopped: nothing is on it, and the pause says so.
        let mut plugin = Plugin::ephemeral(false);
        let (radio, control_rx) = crate::radio::RadioHandle::test_handle();
        radio.status.initialized.store(true, Relaxed);
        let confirming = std::thread::spawn(move || {
            if let Ok(crate::radio::RadioControl::Shutdown { completion: Some(done) }) = control_rx.recv() {
                let _ = done.send(());
            }
        });
        stopped_for_consent(&mut plugin, radio);
        confirming.join().unwrap();
        is_quiet(&mut plugin);

        // The radio never confirms: the plugin cannot say, and says so, for as
        // long as the radio's thread has not ended.
        let mut plugin = Plugin::ephemeral(false);
        plugin.radio_shutdown_wait = std::time::Duration::from_millis(30);
        let (radio, _control_rx) = crate::radio::RadioHandle::test_handle();
        radio.status.initialized.store(true, Relaxed);
        let thread = radio.status.clone();
        stopped_for_consent(&mut plugin, radio);
        cannot_say(&mut plugin);
        cannot_say(&mut plugin);
        // Anything that could touch the call keeps the strict gate either way.
        let mut sink = VecSink::default();
        assert!(plugin.dispatch_command("call.answer", &Value::Null, &mut sink).is_err());
        // The thread ends at last (it clears `initialized` as it goes): quiet again.
        thread.initialized.store(false, Relaxed);
        is_quiet(&mut plugin);

        // A radio that was never initialised holds no call, answered or not.
        let mut plugin = Plugin::ephemeral(false);
        plugin.radio_shutdown_wait = std::time::Duration::from_millis(30);
        let (radio, _control_rx) = crate::radio::RadioHandle::test_handle();
        stopped_for_consent(&mut plugin, radio);
        is_quiet(&mut plugin);

        // A radio whose thread is already gone (nobody receives) confirms nothing
        // and holds no call either.
        let mut plugin = Plugin::ephemeral(false);
        let (radio, control_rx) = crate::radio::RadioHandle::test_handle();
        radio.status.initialized.store(false, Relaxed);
        drop(control_rx);
        stopped_for_consent(&mut plugin, radio);
        is_quiet(&mut plugin);

        // Revoking consent stops the radio the same way, and is judged the same.
        let mut plugin = Plugin::ephemeral(false);
        plugin.radio_shutdown_wait = std::time::Duration::from_millis(30);
        let (radio, _control_rx) = crate::radio::RadioHandle::test_handle();
        radio.status.initialized.store(true, Relaxed);
        plugin.radio = Some(radio);
        let mut sink = VecSink::default();
        let revoked = plugin
            .dispatch_command("consent.revoke", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(revoked["radioStopped"], json!(true));
        cannot_say(&mut plugin);
        let mut plugin = Plugin::ephemeral(false);
        let (radio, control_rx) = crate::radio::RadioHandle::test_handle();
        radio.status.initialized.store(true, Relaxed);
        let confirming = std::thread::spawn(move || {
            if let Ok(crate::radio::RadioControl::Shutdown { completion: Some(done) }) = control_rx.recv() {
                let _ = done.send(());
            }
        });
        plugin.radio = Some(radio);
        plugin
            .dispatch_command("consent.revoke", &Value::Null, &mut sink)
            .unwrap();
        confirming.join().unwrap();
        is_quiet(&mut plugin);
    }

    #[test]
    fn simulate_requires_dev_mode() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let err = plugin
            .dispatch_command(
                "dongle.diagnostics",
                &json!({"simulate": "call"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("dev mode"));
        assert!(sink.lines.is_empty());
    }

    #[test]
    fn simulated_call_lifecycle_order_and_idempotency_keys() {
        let mut plugin = Plugin::ephemeral(true);
        let mut sink = VecSink::default();
        let data = plugin
            .dispatch_command(
                "dongle.diagnostics",
                &json!({"simulate": "call"}),
                &mut sink,
            )
            .unwrap();

        // Contract §4 order.
        let expected = [
            crate::contract::events::DONGLE_DETECTED,
            crate::contract::events::DONGLE_READY,
            crate::contract::events::CALL_INCOMING,
            crate::contract::events::CALL_ANSWERED,
            crate::contract::events::CALL_TURN_FINAL,
            crate::contract::events::CALL_TURN_FINAL,
            crate::contract::events::CALL_ENDED,
            crate::contract::events::CALL_TRANSCRIPT_SETTLED,
            crate::contract::events::SMS_RECEIVED,
        ];
        let events: Vec<Value> = sink.lines.iter().map(|l| parse(l)).collect();
        assert_eq!(events.len(), expected.len());
        let corr = data["correlationId"].as_str().unwrap();
        assert!(corr.starts_with("call_"));
        for (i, (line, want)) in events.iter().zip(expected.iter()).enumerate() {
            assert_eq!(line["method"], json!("event.emit"), "event {i}");
            let ev = &line["params"]["event"];
            assert_eq!(ev["name"], json!(*want), "event {i}");
            // One correlation id across the whole scripted sequence.
            assert_eq!(ev["correlationId"], json!(corr), "event {i}");
        }

        // Idempotency keys follow aokie:<corr>:<step>:v1 with the
        // call./aokie. prefixes stripped and turn indexes appended.
        let key = |i: usize| events[i]["params"]["event"]["idempotencyKey"].clone();
        assert_eq!(key(0), json!(format!("aokie:{corr}:dongle.detected:v1")));
        assert_eq!(key(2), json!(format!("aokie:{corr}:incoming:v1")));
        assert_eq!(key(3), json!(format!("aokie:{corr}:answered:v1")));
        assert_eq!(key(4), json!(format!("aokie:{corr}:turn.1.final:v1")));
        assert_eq!(key(5), json!(format!("aokie:{corr}:turn.2.final:v1")));
        assert_eq!(key(6), json!(format!("aokie:{corr}:ended:v1")));
        assert_eq!(key(7), json!(format!("aokie:{corr}:transcript.settled:v1")));
        assert_eq!(key(8), json!(format!("aokie:{corr}:sms.received:v1")));

        // Host flows join the production radio payloads by callId and turn,
        // and filter terminal events before processing the transcript.
        let payload = |i: usize| &events[i]["params"]["event"]["data"];
        assert_eq!(payload(2)["callId"], corr);
        for i in [4, 5] {
            assert_eq!(payload(i)["callId"], corr);
            assert_eq!(payload(i)["turn"], i - 3);
            assert!(payload(i)["at"].is_string());
        }
        assert_eq!(payload(5)["delivery"], "complete");
        for i in [6, 7] {
            assert_eq!(payload(i)["direction"], "inbound");
            assert_eq!(payload(i)["manager"], false);
            assert_eq!(payload(i)["reason"], "remote_or_operator");
            assert_eq!(payload(i)["configVersion"], plugin.store.config.config_version);
        }
        assert_eq!(payload(7)["transcriptCorrectionTimedOut"], false);

        // Every scripted step landed in the outbox and was marked sent.
        for ev in &events {
            let k = ev["params"]["event"]["idempotencyKey"].as_str().unwrap();
            assert_eq!(
                plugin.outbox.status_of(k).unwrap(),
                Some(OutboxStatus::Sent),
                "outbox missing {k}"
            );
        }
        assert_eq!(data["outbox"]["sent"], json!(9));

        // The mock call ended; the confirmation SMS seeded a thread.
        assert_eq!(
            plugin.mock.current_call.as_ref().unwrap().state,
            MockCallState::Ended
        );
        assert_eq!(plugin.mock.sms_threads.len(), 1);
    }

    #[test]
    fn in_response_to_staleness_and_shape() {
        // Pure check: omitted = legacy OK; matching = fresh; older = stale_turn.
        assert!(check_in_response_to(None, 7).is_ok());
        assert!(check_in_response_to(Some(7), 7).is_ok());
        let err = check_in_response_to(Some(5), 7).unwrap_err();
        assert_eq!(err.code, crate::contract::errors::STALE_TURN);
        let err = check_in_response_to(Some(9), 0).unwrap_err();
        assert_eq!(err.code, crate::contract::errors::STALE_TURN);

        // Dispatch shape: a non-numeric inResponseTo is refused typed; a
        // numeric one passes the mock path (which has no caller turns to
        // compare against — staleness lives on the radio arm).
        let mut plugin = Plugin::ephemeral(true);
        let mut sink = VecSink::default();
        plugin
            .dispatch_command(
                "dongle.diagnostics",
                &json!({"simulate": "call"}),
                &mut sink,
            )
            .unwrap();
        {
            let call = plugin.mock.current_call.as_mut().unwrap();
            call.state = MockCallState::Incoming;
            call.correlation_id = format!("call_{}", uuid::Uuid::new_v4().simple());
        }
        plugin
            .dispatch_command("call.answer", &Value::Null, &mut sink)
            .unwrap();
        let err = plugin
            .dispatch_command(
                "call.operatorSpeak",
                &json!({"text": "Hi", "inResponseTo": "turn seven"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("inResponseTo"), "{}", err.message);
        let data = plugin
            .dispatch_command(
                "call.operatorSpeak",
                &json!({"text": "Hi", "inResponseTo": 4}),
                &mut sink,
            )
            .unwrap();
        assert_eq!(data["spoken"], json!(true));
    }

    #[test]
    fn call_configure_agent_is_call_scoped_and_validated() {
        let mut plugin = Plugin::ephemeral(true);
        let mut sink = VecSink::default();
        plugin
            .dispatch_command(
                "dongle.diagnostics",
                &json!({"simulate": "call"}),
                &mut sink,
            )
            .unwrap();
        {
            let call = plugin.mock.current_call.as_mut().unwrap();
            call.state = MockCallState::Incoming;
            call.correlation_id = format!("call_{}", uuid::Uuid::new_v4().simple());
        }
        plugin
            .dispatch_command("call.answer", &Value::Null, &mut sink)
            .unwrap();
        let current = plugin.mock_call_id().unwrap();

        // callId is REQUIRED — no legacy-compat window on a new surface.
        let err = plugin
            .dispatch_command("call.configureAgent", &json!({"persona": "P"}), &mut sink)
            .unwrap_err();
        assert!(err.message.contains("callId"), "{}", err.message);

        // A stale call id is refused typed; the phone state is untouched.
        let err = plugin
            .dispatch_command(
                "call.configureAgent",
                &json!({"callId": "call_gone", "persona": "P"}),
                &mut sink,
            )
            .unwrap_err();
        assert_eq!(err.code, crate::contract::errors::STALE_CALL);

        // Nothing to apply is refused, not silently accepted.
        let err = plugin
            .dispatch_command(
                "call.configureAgent",
                &json!({"callId": current, "persona": "  "}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("persona"), "{}", err.message);

        // The current call accepts a real config.
        let data = plugin
            .dispatch_command(
                "call.configureAgent",
                &json!({"callId": current, "persona": "P", "greeting": "Hi Sam!"}),
                &mut sink,
            )
            .unwrap();
        assert_eq!(data["accepted"], json!(true));
        assert_eq!(data["callId"], json!(current));
    }

    #[test]
    fn call_state_machine_over_simulated_call() {
        let mut plugin = Plugin::ephemeral(true);
        let mut sink = VecSink::default();

        // No call yet.
        let err = plugin
            .dispatch_command("call.answer", &Value::Null, &mut sink)
            .unwrap_err();
        assert!(err.message.contains("no active call"));

        plugin
            .dispatch_command(
                "dongle.diagnostics",
                &json!({"simulate": "call"}),
                &mut sink,
            )
            .unwrap();
        // Scripted call already ended → answer fails typed.
        let err = plugin
            .dispatch_command("call.answer", &Value::Null, &mut sink)
            .unwrap_err();
        assert!(err.message.contains("ended"));

        // Fabricate a FRESH incoming call to drive manually. It must be a new
        // call identity — re-ending the scripted call's correlation would (and
        // now does) trip the outbox key-collision tripwire (AOK-EVENT-001):
        // one call ends once.
        {
            let call = plugin.mock.current_call.as_mut().unwrap();
            call.state = MockCallState::Incoming;
            call.correlation_id = format!("call_{}", uuid::Uuid::new_v4().simple());
        }
        sink.lines.clear();
        let data = plugin
            .dispatch_command("call.answer", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(data["answered"], json!(true));
        assert_eq!(data["call"]["state"], json!("active"));
        let v = parse(&sink.lines[0]);
        assert_eq!(
            v["params"]["event"]["name"],
            json!(crate::contract::events::CALL_ANSWERED)
        );

        let data = plugin
            .dispatch_command("call.current", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(data["call"]["state"], json!("active"));

        let data = plugin
            .dispatch_command(
                "call.operatorSpeak",
                &json!({"text": "One moment"}),
                &mut sink,
            )
            .unwrap();
        assert_eq!(data["spoken"], json!(true));

        sink.lines.clear();
        let data = plugin
            .dispatch_command("call.hangup", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(data["ended"], json!(true));
        let v = parse(&sink.lines[0]);
        assert_eq!(
            v["params"]["event"]["name"],
            json!(crate::contract::events::CALL_ENDED)
        );

        // Ended call: hangup again fails.
        assert!(plugin
            .dispatch_command("call.hangup", &Value::Null, &mut sink)
            .is_err());
    }

    /// Audit INT-006/C-15: health is COMPUTED, never a constant ok — a build
    /// that cannot speak, or a real-mode process with no radio, says so.
    #[test]
    fn health_reports_real_component_state() {
        let mut plugin = Plugin::ephemeral(true); // dev mode: no radio expected
        let mut sink = VecSink::default();
        let resp = plugin
            .handle_rpc(request(1, "plugin.health", json!({})), &mut sink)
            .unwrap();
        let v: Value = serde_json::from_str(&resp).unwrap();
        let health = &v["result"];
        assert_eq!(
            health["components"]["voice"],
            json!(cfg!(feature = "voice"))
        );
        assert_eq!(health["components"]["devMode"], json!(true));
        assert_eq!(health["components"]["radio"]["present"], json!(false));
        assert!(health["components"]["outbox"]["dead"].is_u64());
        if cfg!(feature = "voice") {
            // Dev mode with voice compiled and a clean outbox: genuinely ok.
            assert_eq!(health["status"], json!("ok"));
        } else {
            // No voice output → the receptionist cannot speak → degraded.
            assert_eq!(health["status"], json!("degraded"));
            assert!(health["detail"].as_str().unwrap().contains("voice"));
        }

        // Non-dev with no radio is degraded in EVERY build.
        let mut real = Plugin::ephemeral(false);
        let resp = real
            .handle_rpc(request(2, "plugin.health", json!({})), &mut sink)
            .unwrap();
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["result"]["status"], json!("degraded"));
    }

    /// PROC-001 item 4: the responder (whatever produces replies) is part of
    /// readiness. Default settings = flow mode (host flows reply — the plugin
    /// points at the real check instead of guessing); aiReceptionist=true =
    /// agent mode, whose readiness is the LLM probe's llm_error slot (no radio
    /// in this test → no recorded failure → ready).
    #[test]
    fn health_names_the_responder_mode() {
        let mut plugin = Plugin::ephemeral(true);
        let mut sink = VecSink::default();

        let health = plugin.build_health();
        let responder = &health["components"]["responder"];
        assert_eq!(responder["mode"], json!("flow"), "default = flow responder");
        assert_eq!(responder["ready"], json!(true));
        assert!(
            responder["note"].as_str().unwrap().contains("host flows"),
            "flow mode names where the real readiness check lives"
        );

        plugin
            .dispatch_command("settings.set", &json!({"aiReceptionist": true}), &mut sink)
            .unwrap();
        let health = plugin.build_health();
        let responder = &health["components"]["responder"];
        assert_eq!(responder["mode"], json!("agent"));
        // No radio in dev mode → no probe → no recorded LLM failure → ready.
        assert_eq!(responder["ready"], json!(true));
        assert_eq!(responder["llmError"], Value::Null);
    }

    /// AOK-CONSENT-001: in enforce mode, sensitive commands are refused until
    /// a scoped grant is recorded; consent.set unblocks them; consent.revoke
    /// FORMLOGIC_CONSENT_VERIFY_KEY is process-global: every test that sets
    /// OR depends on its absence takes this lock so parallel runs can't leak
    /// a signing requirement into a legacy-path test.
    fn consent_env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// clears the grant + disables auto-answer.
    #[test]
    fn consent_enforce_blocks_then_records_then_revokes() {
        let _env = consent_env_lock();
        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
        let mut plugin = Plugin::ephemeral(false); // non-dev → consent is live
        let mut sink = VecSink::default();

        // Flip to enforce.
        plugin
            .dispatch_command(
                "settings.set",
                &json!({"consentMode": "enforce"}),
                &mut sink,
            )
            .unwrap();

        // No grant yet → pairing + sms.send are refused with a consent message.
        let err = plugin
            .dispatch_command("phone.startPairing", &json!({}), &mut sink)
            .unwrap_err();
        assert!(
            err.message.to_lowercase().contains("consent"),
            "got: {}",
            err.message
        );
        let err = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "+61400000000", "body": "hi"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(
            err.message.to_lowercase().contains("consent"),
            "got: {}",
            err.message
        );

        // consent.get reflects the block.
        let g = plugin
            .dispatch_command("consent.get", &json!({}), &mut sink)
            .unwrap();
        assert_eq!(g["mode"], json!("enforce"));
        assert_eq!(g["bluetooth"]["allowed"], json!(false));

        // Record consent for bluetooth + sms.
        let set = plugin
            .dispatch_command(
                "consent.set",
                &json!({"scopes": {"bluetooth": true, "sms": true}, "acceptedBy": "op@example.com"}),
                &mut sink,
            )
            .unwrap();
        assert_eq!(set["recorded"], json!(true));

        // Now allowed: consent.get says so, and pairing no longer fails on
        // consent (it fails later, for lack of a radio in the test process).
        let g = plugin
            .dispatch_command("consent.get", &json!({}), &mut sink)
            .unwrap();
        assert_eq!(g["bluetooth"]["allowed"], json!(true));
        let err = plugin
            .dispatch_command("phone.startPairing", &json!({}), &mut sink)
            .unwrap_err();
        assert!(
            !err.message.to_lowercase().contains("consent"),
            "got: {}",
            err.message
        );

        // Revoke: grant gone, auto-answer disabled, gate blocks again.
        let rev = plugin
            .dispatch_command("consent.revoke", &json!({}), &mut sink)
            .unwrap();
        assert_eq!(rev["revoked"], json!(true));
        assert_eq!(rev["autoAnswerDisabled"], json!(true));
        let g = plugin
            .dispatch_command("consent.get", &json!({}), &mut sink)
            .unwrap();
        assert_eq!(g["grant"], Value::Null);
        assert_eq!(g["bluetooth"]["allowed"], json!(false));
        assert_eq!(
            plugin.store.config.settings.get("autoAnswer"),
            Some(&json!(false))
        );
    }

    /// Audit INT-006/C-15: auto-answer is opt-in, never assumed.
    #[test]
    fn auto_answer_defaults_off_and_requires_explicit_true() {
        let empty = Map::new();
        assert!(!auto_answer_from_settings(&empty), "default is OFF");
        let mut on = Map::new();
        on.insert("autoAnswer".to_string(), json!(true));
        assert!(auto_answer_from_settings(&on));
        let mut on_str = Map::new();
        on_str.insert("autoAnswer".to_string(), json!("true"));
        assert!(auto_answer_from_settings(&on_str));
        let mut off = Map::new();
        off.insert("autoAnswer".to_string(), json!(false));
        assert!(!auto_answer_from_settings(&off));
    }

    /// Audit AOK-CONFIG-002: SETTING_SPECS is the single source for setting
    /// types/bounds/apply-times, and the shared cross-repo schema fixture
    /// must mirror it exactly — a drift fails this repo's CI until the
    /// fixture is updated in a coordinated two-repo PR set.
    #[test]
    fn settings_schema_fixture_matches_setting_specs() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../docs/contracts/aokie-settings-schema.v1.json"
        ))
        .expect("settings schema fixture parses");
        assert_eq!(fixture["settingsSchemaVersion"], 1);
        let rendered: Vec<Value> = SETTING_SPECS
            .iter()
            .map(|spec| {
                let mut v = serde_json::Map::new();
                v.insert("key".into(), json!(spec.key));
                match &spec.kind {
                    SettingKind::Bool => {
                        v.insert("type".into(), json!("bool"));
                    }
                    SettingKind::Int { min, max } => {
                        v.insert("type".into(), json!("int"));
                        v.insert("min".into(), json!(min));
                        v.insert("max".into(), json!(max));
                    }
                    SettingKind::Enum(options) => {
                        v.insert("type".into(), json!("enum"));
                        v.insert("options".into(), json!(options));
                    }
                    SettingKind::Str { max_chars } => {
                        v.insert("type".into(), json!("string"));
                        v.insert("maxChars".into(), json!(max_chars));
                    }
                    SettingKind::EndpointUrl => {
                        v.insert("type".into(), json!("endpointUrl"));
                    }
                }
                v.insert("appliesLive".into(), json!(spec.applies_live));
                Value::Object(v)
            })
            .collect();
        assert_eq!(
            json!(rendered),
            fixture["settings"],
            "SETTING_SPECS drifted from the shared settings schema fixture"
        );
    }

    /// Audit AK-006: settings are TYPED — wrong types, out-of-range numbers,
    /// bogus enums and unbounded blobs are rejected atomically (one bad key
    /// fails the whole batch, nothing persists), while valid writes report
    /// their apply-state and bump the visible config version.
    #[test]
    fn settings_set_is_typed_versioned_and_atomic() {
        let mut plugin = Plugin::ephemeral(true);
        let mut sink = VecSink::default();

        for (payload, why) in [
            (json!({"autoAnswer": "yes"}), "non-bool bool"),
            (json!({"bargeSensitivity": 9000}), "out of range"),
            (json!({"bargeSensitivity": "500"}), "stringly number"),
            (json!({"sttEndpointMs": 5}), "below range"),
            (json!({"hfpCodec": "mp3"}), "bogus enum"),
            (json!({"persona": "x".repeat(4001)}), "unbounded blob"),
            (
                json!({"customKey": {"nested": true}}),
                "non-scalar unknown key",
            ),
            // Atomicity: the valid key must not survive its bad sibling.
            (json!({"greeting": "Hi!", "hfpCodec": "mp3"}), "bad sibling"),
        ] {
            assert!(
                plugin
                    .dispatch_command("settings.set", &payload, &mut sink)
                    .is_err(),
                "{why} must be rejected"
            );
        }
        let all = plugin
            .dispatch_command("settings.get", &json!({}), &mut sink)
            .unwrap();
        assert_eq!(
            all["configVersion"], 0,
            "rejected writes must not bump the version"
        );
        assert!(
            all["settings"].get("greeting").is_none(),
            "bad batch persisted its valid key"
        );
        assert_eq!(all["configQuarantined"], false);

        // Valid writes: version bumps, apply-state is truthful (no radio in
        // ephemeral mode, so even live keys wait for the next connect).
        let res = plugin
            .dispatch_command(
                "settings.set",
                &json!({"greeting": "Hi!", "bargeSensitivity": 500, "autoAnswer": true, "customFlag": true}),
                &mut sink,
            )
            .unwrap();
        assert_eq!(res["configVersion"], 1);
        assert_eq!(res["appliedLive"], json!([]));
        let mut reconnect: Vec<String> = res["appliesAtReconnect"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        reconnect.sort();
        assert_eq!(reconnect, ["autoAnswer", "bargeSensitivity", "greeting"]);
        assert!(plugin
            .dispatch_command("settings.set", &json!({"hfpCodec": "wbs"}), &mut sink)
            .is_ok());
        let all = plugin
            .dispatch_command("settings.get", &json!({}), &mut sink)
            .unwrap();
        assert_eq!(all["configVersion"], 2);
    }

    /// Audit PRIV-001/C-16: AI/speech endpoints are classified BEFORE being
    /// persisted — unsafe destinations for caller audio/transcripts never
    /// reach the config.
    #[test]
    fn settings_set_rejects_unsafe_endpoints() {
        let mut plugin = Plugin::ephemeral(true);
        let mut sink = VecSink::default();

        // Loopback (the design target) and clearing are fine.
        plugin
            .dispatch_command(
                "settings.set",
                &json!({"sttEndpoint": "http://127.0.0.1:17920/v1/audio/transcriptions"}),
                &mut sink,
            )
            .unwrap();
        plugin
            .dispatch_command("settings.set", &json!({"sttEndpoint": ""}), &mut sink)
            .unwrap();
        // Public HTTPS is allowed (with disclosure); public HTTP is not.
        plugin
            .dispatch_command(
                "settings.set",
                &json!({"aiEndpoint": "https://api.example.com/v1/chat/completions"}),
                &mut sink,
            )
            .unwrap();
        for (key, url, why) in [
            (
                "aiEndpoint",
                "http://api.example.com/v1",
                "cleartext public",
            ),
            (
                "aiEndpoint",
                "http://169.254.169.254/latest/meta-data",
                "metadata",
            ),
        ] {
            let err = plugin
                .dispatch_command("settings.set", &json!({ key: url }), &mut sink)
                .unwrap_err();
            assert_eq!(err.code, crate::contract::errors::COMMAND_FAILED, "{why}");
            // Rejected values are NEVER persisted.
            assert!(
                plugin
                    .store
                    .config
                    .settings
                    .get(key)
                    .map(|v| v != &json!(url))
                    .unwrap_or(true),
                "{why}: rejected URL must not be stored"
            );
        }
        let err = plugin
            .dispatch_command(
                "settings.set",
                &json!({
                    "audioTranscriptEndpoint": format!(
                        "http://localhost:17872{CODEX_LIVE_CALL_PATH_LOW}?correction=1"
                    )
                }),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("text-only"), "{}", err.message);
        assert!(plugin
            .store
            .config
            .settings
            .get("audioTranscriptEndpoint")
            .is_none());
    }

    /// MOB-10: the OAIY route is offered the transfer tool only when the host
    /// announced `ringPlan` and at least one Companion device is approved. Every
    /// `plugin.init` replaces both facts, and the radio is told.
    #[test]
    fn init_features_announce_the_ring_plan_and_the_roster_makes_transfer_ready() {
        use std::sync::atomic::Ordering;
        let mut plugin = Plugin::ephemeral(false);
        let (handle, _rx) = crate::radio::RadioHandle::test_handle();
        let status = handle.status.clone();
        plugin.radio = Some(handle);
        // As the bootstrap fixture above: explicit warn mode keeps the
        // synthetic radio alive without fabricating a consent grant.
        plugin
            .store
            .config
            .settings
            .insert("consentMode".into(), json!("warn"));
        let mut sink = VecSink::default();
        let init = |plugin: &mut Plugin, sink: &mut VecSink, params: Value| {
            let resp = plugin
                .handle_rpc(request(1, "plugin.init", params), sink)
                .unwrap();
            assert!(resp.contains("\"ok\":true"), "{resp}");
        };

        // An older host: no features, no roster.
        init(&mut plugin, &mut sink, json!({"pluginApiVersion": 1}));
        assert!(!plugin.host_ring_plan);
        assert_eq!(plugin.companion_roster_devices, 0);
        assert!(!status.transfer_ready.load(Ordering::Relaxed));

        // A host with the ring policy but no approved device: still not ready.
        init(
            &mut plugin,
            &mut sink,
            json!({"pluginApiVersion": 1, "features": ["eventAck", "ringPlan"]}),
        );
        assert!(plugin.host_ring_plan);
        assert_eq!(plugin.companion_roster_devices, 0);
        assert!(!status.transfer_ready.load(Ordering::Relaxed));

        // A roster with no ring policy: not ready either.
        init(
            &mut plugin,
            &mut sink,
            json!({"pluginApiVersion": 1, "privateBootstrap": valid_companion_bootstrap()}),
        );
        assert!(!plugin.host_ring_plan);
        assert_eq!(plugin.companion_roster_devices, 1);
        assert!(!status.transfer_ready.load(Ordering::Relaxed));

        // Both: ready.
        init(
            &mut plugin,
            &mut sink,
            json!({"pluginApiVersion": 1, "features": ["ringPlan"], "privateBootstrap": valid_companion_bootstrap()}),
        );
        assert!(plugin.host_ring_plan);
        assert_eq!(plugin.companion_roster_devices, 1);
        assert!(status.transfer_ready.load(Ordering::Relaxed));

        // A feature that merely resembles it announces nothing, and a re-init
        // replaces what the last one said.
        init(
            &mut plugin,
            &mut sink,
            json!({"pluginApiVersion": 1, "features": ["ringplan", "ring_plan", 7], "privateBootstrap": valid_companion_bootstrap()}),
        );
        assert!(!plugin.host_ring_plan);
        assert!(!status.transfer_ready.load(Ordering::Relaxed));
    }

    /// The ring-plan fixture's `init` cases are what the plugin reads from
    /// `plugin.init`: each `params` announces the ring plan or does not.
    #[test]
    fn the_ring_plan_fixture_says_which_plugin_init_features_announce_it() {
        use std::sync::atomic::Ordering;
        let fixture = crate::transfer::fixture_tests::fixture("transfer-v1.ring-plan.fixture.json");
        assert_eq!(fixture["init"]["method"], "plugin.init");
        assert_eq!(fixture["init"]["feature"], "ringPlan");
        let cases = fixture["init"]["cases"].as_array().unwrap();
        assert!(cases.iter().any(|case| case["ringPlan"] == true));
        assert!(cases.iter().any(|case| case["ringPlan"] == false));

        let mut plugin = Plugin::ephemeral(false);
        let (handle, _rx) = crate::radio::RadioHandle::test_handle();
        let status = handle.status.clone();
        plugin.radio = Some(handle);
        plugin
            .store
            .config
            .settings
            .insert("consentMode".into(), json!("warn"));
        let mut sink = VecSink::default();
        for case in cases {
            let resp = plugin
                .handle_rpc(request(1, "plugin.init", case["params"].clone()), &mut sink)
                .unwrap();
            assert!(resp.contains("\"ok\":true"), "{case}: {resp}");
            assert_eq!(plugin.host_ring_plan, case["ringPlan"] == true, "{case}");
            // With no approved Companion device, announcing it is still not enough.
            assert!(!status.transfer_ready.load(Ordering::Relaxed), "{case}");
        }
    }

    /// Audit INT-003: `plugin.init` feature negotiation flips ack mode, and
    /// an `event.ack` NOTIFICATION (no id, no response) marks the outbox row
    /// delivered — the ack path end to end at the dispatch layer.
    #[test]
    fn init_features_enable_ack_mode_and_event_ack_marks_sent() {
        let mut plugin = Plugin::ephemeral(true);
        let mut sink = VecSink::default();
        assert!(!plugin.ack_mode);

        // Handshake WITHOUT the feature: legacy mode.
        let resp = plugin
            .handle_rpc(
                request(1, "plugin.init", json!({"pluginApiVersion": 1})),
                &mut sink,
            )
            .unwrap();
        assert!(resp.contains("\"ok\":true"));
        assert!(!plugin.ack_mode);

        // Handshake WITH eventAck: ack mode on.
        let resp = plugin
            .handle_rpc(
                request(
                    2,
                    "plugin.init",
                    json!({"pluginApiVersion": 1, "features": ["eventAck"]}),
                ),
                &mut sink,
            )
            .unwrap();
        assert!(resp.contains("\"ok\":true"));
        assert!(plugin.ack_mode);

        // An outboxed emission now awaits the ack…
        let ev = aokie_event(
            crate::contract::events::CALL_INCOMING,
            "call_ack",
            json!({"from": "x"}),
        );
        crate::event_bridge::emit_event(
            &mut sink,
            &plugin.outbox,
            &ev,
            false,
            crate::event_bridge::EmitMode::for_host(
                plugin.ack_mode,
                plugin.dev_mode || crate::event_bridge::legacy_host_allowed(),
            ),
        )
        .unwrap();
        assert_eq!(
            plugin.outbox.status_of(&ev.idempotency_key).unwrap(),
            Some(OutboxStatus::Pending)
        );

        // …and the host's event.ack notification (id-less; must produce NO
        // response line) marks it sent.
        let ack = RpcMessage {
            id: None,
            method: "event.ack".to_string(),
            params: json!({"idempotencyKey": ev.idempotency_key}),
        };
        assert!(plugin.handle_rpc(ack, &mut sink).is_none());
        assert_eq!(
            plugin.outbox.status_of(&ev.idempotency_key).unwrap(),
            Some(OutboxStatus::Sent)
        );

        // An ack for an unknown key is harmless (idempotent, still silent).
        let stray = RpcMessage {
            id: None,
            method: "event.ack".to_string(),
            params: json!({"idempotencyKey": "aokie:nope:incoming:v1"}),
        };
        assert!(plugin.handle_rpc(stray, &mut sink).is_none());
    }

    /// AOK-DUR-001 item 3: a PRODUCTION (non-dev) host without eventAck is
    /// unhealthy — health names the incompatibility and the outbox component
    /// reports ackMode — while an ack-capable host clears the reason.
    #[test]
    fn non_ack_production_host_degrades_health() {
        let mut plugin = Plugin::ephemeral(false); // non-dev = production posture
        let mut sink = VecSink::default();
        plugin
            .handle_rpc(
                request(1, "plugin.init", json!({"pluginApiVersion": 1})),
                &mut sink,
            )
            .unwrap();
        let health = plugin.build_health();
        assert_eq!(health["status"], json!("degraded"));
        assert!(
            health["detail"].as_str().unwrap_or("").contains("eventAck"),
            "names the incompatible host: {}",
            health["detail"]
        );
        assert_eq!(health["components"]["outbox"]["ackMode"], json!(false));

        // The same host WITH eventAck: no ack-related reason.
        plugin
            .handle_rpc(
                request(
                    2,
                    "plugin.init",
                    json!({"pluginApiVersion": 1, "features": ["eventAck"]}),
                ),
                &mut sink,
            )
            .unwrap();
        let health = plugin.build_health();
        assert!(
            !health["detail"].as_str().unwrap_or("").contains("eventAck"),
            "ack-capable host is not flagged: {}",
            health["detail"]
        );
        assert_eq!(health["components"]["outbox"]["ackMode"], json!(true));
    }

    /// `dongle.reset {}`: the dev mock answers the canonical shape, the
    /// command takes no fields, a call in progress is refused with the exact
    /// message, and without a radio (no dev mode) it never fakes success.
    #[test]
    fn dongle_reset_shape_and_refusal_during_a_call() {
        let mut plugin = Plugin::ephemeral(true);
        let mut sink = VecSink::default();
        let ok = plugin
            .dispatch_command("dongle.reset", &json!({}), &mut sink)
            .unwrap();
        assert_eq!(ok["accepted"], json!(true));
        assert_eq!(ok["via"], json!("software"));
        assert!(ok["phoneReconnected"].is_boolean());
        assert!(plugin
            .dispatch_command("dongle.reset", &json!({"force": true}), &mut sink)
            .is_err());

        plugin.mock.current_call = Some(MockCall {
            correlation_id: "call_live".into(),
            caller: "+61400000000".into(),
            state: MockCallState::Active,
            started_at: "2026-09-29T00:00:00Z".into(),
            turns: 0,
        });
        let err = plugin
            .dispatch_command("dongle.reset", &json!({}), &mut sink)
            .unwrap_err();
        assert_eq!(err.code, crate::contract::errors::COMMAND_FAILED);
        assert_eq!(
            err.message,
            crate::contract::commands::DONGLE_RESET_DURING_CALL
        );

        let mut no_radio = Plugin::ephemeral(false);
        assert!(no_radio
            .dispatch_command("dongle.reset", &json!({}), &mut sink)
            .is_err());
    }

    /// Audit C-01: call controls accept an optional `callId`; a stale one
    /// (wrong call, or no call at all) is the typed `stale_call` error and
    /// leaves the call state untouched.
    #[test]
    fn call_controls_verify_call_id() {
        let mut plugin = Plugin::ephemeral(true);
        let mut sink = VecSink::default();

        // A callId with no call behind it is stale, not "no active call".
        let err = plugin
            .dispatch_command("call.answer", &json!({"callId": "call_gone"}), &mut sink)
            .unwrap_err();
        assert_eq!(err.code, crate::contract::errors::STALE_CALL);

        plugin
            .dispatch_command(
                "dongle.diagnostics",
                &json!({"simulate": "call"}),
                &mut sink,
            )
            .unwrap();
        // Fresh call identity for the manual drive — re-ending the scripted
        // call's correlation would trip the key-collision tripwire (one call
        // ends once, AOK-EVENT-001).
        {
            let call = plugin.mock.current_call.as_mut().unwrap();
            call.state = MockCallState::Incoming;
            call.correlation_id = format!("call_{}", uuid::Uuid::new_v4().simple());
        }
        let current = plugin.mock_call_id().unwrap();

        // Wrong callId → stale_call, state untouched.
        for command in ["call.answer", "call.reject", "call.hangup"] {
            let err = plugin
                .dispatch_command(command, &json!({"callId": "call_stale"}), &mut sink)
                .unwrap_err();
            assert_eq!(err.code, crate::contract::errors::STALE_CALL, "{command}");
            assert_eq!(
                plugin.mock.current_call.as_ref().unwrap().state,
                MockCallState::Incoming,
                "{command} must not touch a call it failed to target"
            );
        }
        // Non-string callId is a validation failure, not a stale call.
        let err = plugin
            .dispatch_command("call.answer", &json!({"callId": 7}), &mut sink)
            .unwrap_err();
        assert_eq!(err.code, crate::contract::errors::COMMAND_FAILED);

        // The RIGHT callId answers the call (this is the exact payload the
        // Live Call screen sends — audit C-01's broken case).
        let data = plugin
            .dispatch_command("call.answer", &json!({"callId": current}), &mut sink)
            .unwrap();
        assert_eq!(data["answered"], json!(true));

        // operatorSpeak also honours the guard.
        let err = plugin
            .dispatch_command(
                "call.operatorSpeak",
                &json!({"text": "hello", "callId": "call_stale"}),
                &mut sink,
            )
            .unwrap_err();
        assert_eq!(err.code, crate::contract::errors::STALE_CALL);
        let data = plugin
            .dispatch_command(
                "call.operatorSpeak",
                &json!({"text": "hello", "callId": current}),
                &mut sink,
            )
            .unwrap();
        assert_eq!(data["spoken"], json!(true));

        // And hangup with the right id ends it.
        let data = plugin
            .dispatch_command("call.hangup", &json!({"callId": current}), &mut sink)
            .unwrap();
        assert_eq!(data["ended"], json!(true));
    }

    /// Audit C-02: `call.current` returns ONE canonical call object —
    /// `callId`/`from`/`state`/`startedAt` with contract state values —
    /// from the mock path (the radio path mirrors it from RadioStatus).
    #[test]
    fn call_current_returns_the_canonical_shape() {
        let mut plugin = Plugin::ephemeral(true);
        let mut sink = VecSink::default();

        // No call → explicit null.
        let data = plugin
            .dispatch_command("call.current", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(data["call"], Value::Null);

        plugin
            .dispatch_command(
                "dongle.diagnostics",
                &json!({"simulate": "call"}),
                &mut sink,
            )
            .unwrap();
        plugin.mock.current_call.as_mut().unwrap().state = MockCallState::Incoming;

        let data = plugin
            .dispatch_command("call.current", &Value::Null, &mut sink)
            .unwrap();
        let call = &data["call"];
        assert!(call["callId"].as_str().unwrap().starts_with("call_"));
        assert_eq!(call["from"], json!("+61412345678"));
        assert_eq!(call["direction"], json!("inbound"));
        // Internal "incoming" maps to the contract's "ringing".
        assert_eq!(call["state"], json!(crate::contract::call_state::RINGING));
        assert!(call["startedAt"].as_str().is_some());
        // The legacy keys are GONE — one shape only.
        assert!(call.get("correlationId").is_none());
        assert!(call.get("caller").is_none());
        assert!(call.get("active").is_none());
    }

    #[test]
    fn call_current_and_switchboard_preserve_outbound_direction_after_answer() {
        let mut plugin = Plugin::ephemeral(true);
        let (handle, _control_rx) = crate::radio::RadioHandle::test_handle();
        *handle.status.current_call_id.lock().unwrap() = Some("call_incoming".into());
        plugin.radio = Some(handle);
        let mut sink = VecSink::default();

        for (call_id, outbound_id, active, expected) in [
            ("call_incoming", None, false, "inbound"),
            ("call_dial", Some("call_dial"), false, "outbound"),
            ("call_dial", Some("call_dial"), true, "outbound"),
            // Retained metadata cannot misclassify the next incoming caller.
            ("call_next", Some("call_dial"), false, "inbound"),
        ] {
            let radio = plugin.radio.as_ref().unwrap();
            *radio.status.current_call_id.lock().unwrap() = Some(call_id.into());
            *radio.status.outbound_call_id.lock().unwrap() = outbound_id.map(str::to_owned);
            radio
                .status
                .call_active
                .store(active, std::sync::atomic::Ordering::Relaxed);
            let current = plugin
                .dispatch_command("call.current", &Value::Null, &mut sink)
                .unwrap();
            let board = plugin
                .dispatch_command("call.switchboard", &Value::Null, &mut sink)
                .unwrap();
            for call in [&current["call"], &board["foreground"]] {
                assert_eq!(call["callId"], call_id);
                assert_eq!(call["direction"], expected);
                assert_eq!(call["state"], if active { "active" } else { "ringing" });
            }
        }
        *plugin
            .radio
            .as_ref()
            .unwrap()
            .status
            .current_call_id
            .lock()
            .unwrap() = None;
        let current = plugin
            .dispatch_command("call.current", &Value::Null, &mut sink)
            .unwrap();
        assert!(
            current["call"].is_null(),
            "an ended outbound call must disappear"
        );
    }

    /// AOK-CTRL-001: RADIO-backed call controls report ACCEPTANCE (accepted/
    /// queued + operationId), never the final verb — the phone hasn't acted
    /// when the result returns. The queued RadioControl carries the SAME
    /// operation id so an asynchronous `control_failed` correlates back, and
    /// `call.operatorSpeak` is refused typed while the running radio's
    /// in-plugin agent owns replies (the radio would drop it).
    #[test]
    fn radio_call_controls_report_acceptance_not_final_verbs() {
        let mut plugin = Plugin::ephemeral(true);
        let (handle, control_rx) = crate::radio::RadioHandle::test_handle();
        *handle.status.current_call_id.lock().unwrap() = Some("call_live1".to_string());
        plugin.radio = Some(handle);
        let mut sink = VecSink::default();

        let data = plugin
            .dispatch_command("call.answer", &json!({"callId": "call_live1"}), &mut sink)
            .unwrap();
        assert_eq!(data["accepted"], json!(true));
        assert_eq!(data["queued"], json!(true));
        let op = data["operationId"].as_str().unwrap().to_string();
        assert!(op.starts_with("op_"), "{op}");
        assert!(
            data.get("answered").is_none(),
            "the final verb must wait for the phone's confirmation event: {data}"
        );
        match control_rx.try_recv().unwrap() {
            crate::radio::RadioControl::Answer { op: sent, call_id } => {
                assert_eq!(sent.as_deref(), Some(op.as_str()));
                // The call it was checked against goes with it, for the radio to check again.
                assert_eq!(call_id.as_deref(), Some("call_live1"));
            }
            _ => panic!("expected the Answer control"),
        }

        let data = plugin
            .dispatch_command("call.hangup", &json!({"callId": "call_live1"}), &mut sink)
            .unwrap();
        assert_eq!(data["accepted"], json!(true));
        assert!(data.get("ended").is_none(), "{data}");
        assert!(matches!(
            control_rx.try_recv().unwrap(),
            crate::radio::RadioControl::Hangup { op: Some(_), call_id: Some(ref id) } if id == "call_live1"
        ));

        let data = plugin
            .dispatch_command("call.reject", &json!({"callId": "call_live1"}), &mut sink)
            .unwrap();
        assert_eq!(data["accepted"], json!(true));
        assert!(data.get("rejected").is_none(), "{data}");
        assert!(matches!(
            control_rx.try_recv().unwrap(),
            crate::radio::RadioControl::Reject { op: Some(_), call_id: Some(ref id) } if id == "call_live1"
        ));

        // operatorSpeak: voice builds accept (queued, op id) unless the agent
        // owns replies; non-voice builds refuse outright (INT-006 gate).
        let speak = plugin.dispatch_command(
            "call.operatorSpeak",
            &json!({"text": "One moment", "callId": "call_live1"}),
            &mut sink,
        );
        #[cfg(feature = "voice")]
        {
            let data = speak.unwrap();
            assert_eq!(data["accepted"], json!(true));
            assert!(data.get("spoken").is_none(), "{data}");
            assert!(matches!(
                control_rx.try_recv().unwrap(),
                crate::radio::RadioControl::Speak { op: Some(_), .. }
            ));

            // Agent owns replies → typed refusal, nothing queued.
            plugin
                .radio
                .as_ref()
                .unwrap()
                .status
                .agent_enabled
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let err = plugin
                .dispatch_command(
                    "call.operatorSpeak",
                    &json!({"text": "One moment", "callId": "call_live1"}),
                    &mut sink,
                )
                .unwrap_err();
            assert!(err.message.contains("owns replies"), "{}", err.message);
            assert!(control_rx.try_recv().is_err(), "nothing may be queued");
        }
        #[cfg(not(feature = "voice"))]
        {
            let err = speak.unwrap_err();
            assert!(err.message.contains("no voice output"), "{}", err.message);
        }

        // The callId guard still applies to accepted controls.
        let err = plugin
            .dispatch_command("call.answer", &json!({"callId": "call_stale"}), &mut sink)
            .unwrap_err();
        assert_eq!(err.code, "stale_call");
    }

    /// Phase 1 abuse auto-block: numbers the RADIO queued on the shared
    /// status are merged into the persisted `blockedNumbers` setting on the
    /// next command dispatch (production: the desktop health poll) — deduped
    /// by digit suffix, config version bumped, existing entries untouched.
    #[test]
    fn abuse_auto_blocks_persist_via_dispatch_drain() {
        let mut plugin = Plugin::ephemeral(true);
        let (handle, _control_rx) = crate::radio::RadioHandle::test_handle();
        handle
            .status
            .pending_blocked_numbers
            .lock()
            .unwrap()
            .push("+61 400 111 222".to_string());
        plugin.radio = Some(handle);
        plugin
            .store
            .config
            .settings
            .insert("blockedNumbers".into(), json!("0491570156"));
        let v0 = plugin.store.config.config_version;
        let mut sink = VecSink::default();
        // ANY dispatch drains the queue.
        plugin
            .dispatch_command("settings.get", &json!({}), &mut sink)
            .unwrap();
        let list = plugin
            .store
            .config
            .settings
            .get("blockedNumbers")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        assert!(list.contains("0491570156"), "existing entries kept: {list}");
        assert!(
            list.contains("+61 400 111 222"),
            "new block appended: {list}"
        );
        assert_eq!(plugin.store.config.config_version, v0 + 1);
        assert!(
            plugin
                .radio
                .as_ref()
                .unwrap()
                .status
                .pending_blocked_numbers
                .lock()
                .unwrap()
                .is_empty(),
            "queue consumed"
        );
        // Dedupe: the same number in ANOTHER format never lands twice.
        plugin
            .radio
            .as_ref()
            .unwrap()
            .status
            .pending_blocked_numbers
            .lock()
            .unwrap()
            .push("0400111222".to_string());
        plugin
            .dispatch_command("settings.get", &json!({}), &mut sink)
            .unwrap();
        let list2 = plugin
            .store
            .config
            .settings
            .get("blockedNumbers")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        assert_eq!(list, list2, "suffix-equal number must not append again");
    }

    /// Phase 2 quiet hours: wrapping + plain windows, and the equal-hours
    /// escape hatch (no silent "block all day" — that's the kill switch).
    #[test]
    fn quiet_hours_windows() {
        // 21 → 8 wraps: evening AND early morning blocked.
        assert!(quiet_hours_block(21, 8, 21));
        assert!(quiet_hours_block(21, 8, 23));
        assert!(quiet_hours_block(21, 8, 0));
        assert!(quiet_hours_block(21, 8, 7));
        assert!(!quiet_hours_block(21, 8, 8));
        assert!(!quiet_hours_block(21, 8, 12));
        assert!(!quiet_hours_block(21, 8, 20));
        // Plain window 0 → 6.
        assert!(quiet_hours_block(0, 6, 3));
        assert!(!quiet_hours_block(0, 6, 6));
        // start == end disables the window.
        assert!(!quiet_hours_block(9, 9, 9));
        assert!(!quiet_hours_block(0, 0, 12));
    }

    /// Phase 2 call.dial: the kill switch defaults OFF, guardrails refuse
    /// typed BEFORE the radio, an accepted dial queues RadioControl::Dial
    /// with the returned callId, and the persisted daily ledger enforces
    /// the cap across dispatches.
    #[test]
    fn call_dial_guardrails_and_accept_path() {
        let mut plugin = Plugin::ephemeral(true);
        let (handle, control_rx) = crate::radio::RadioHandle::test_handle();
        handle
            .status
            .connected
            .store(true, std::sync::atomic::Ordering::Relaxed);
        plugin.radio = Some(handle);
        let mut sink = VecSink::default();
        let dial = json!({"number": "+61 400 111 222", "openingLine": "Hi, this is the clinic confirming your booking.", "purpose": "confirm the Tuesday booking"});

        // Kill switch OFF by default: typed refusal, nothing reaches the radio.
        let err = plugin
            .dispatch_command("call.dial", &dial, &mut sink)
            .unwrap_err();
        assert!(err.message.contains("outboundEnabled"), "{}", err.message);
        assert!(control_rx.try_recv().is_err(), "nothing queued while off");

        // Enable + disable quiet hours (equal start/end): accepted.
        plugin
            .store
            .config
            .settings
            .insert("outboundEnabled".into(), json!(true));
        plugin
            .store
            .config
            .settings
            .insert("quietHoursStart".into(), json!(0));
        plugin
            .store
            .config
            .settings
            .insert("quietHoursEnd".into(), json!(0));
        plugin
            .store
            .config
            .settings
            .insert("maxDailyDials".into(), json!(2));
        let data = plugin
            .dispatch_command("call.dial", &dial, &mut sink)
            .unwrap();
        assert_eq!(data["accepted"], json!(true));
        assert_eq!(data["queued"], json!(true));
        assert_eq!(data["dialsToday"], json!(1));
        let call_id = data["callId"].as_str().unwrap().to_string();
        assert!(call_id.starts_with("call_"));
        match control_rx.try_recv().unwrap() {
            crate::radio::RadioControl::Dial {
                call_id: sent,
                number,
                opening_line,
                purpose,
                op,
            } => {
                assert_eq!(sent, call_id);
                assert_eq!(number, "+61 400 111 222");
                assert!(opening_line.contains("confirming your booking"));
                assert_eq!(purpose.as_deref(), Some("confirm the Tuesday booking"));
                assert!(op.is_some());
            }
            _ => panic!("expected the Dial control"),
        }
        // The attempt is counted + persisted (a restart can't reset the cap).
        assert_eq!(plugin.store.config.dial_ledger.as_ref().unwrap().count, 1);

        // A live call refuses further dials.
        *plugin
            .radio
            .as_ref()
            .unwrap()
            .status
            .current_call_id
            .lock()
            .unwrap() = Some("call_busy".into());
        let err = plugin
            .dispatch_command("call.dial", &dial, &mut sink)
            .unwrap_err();
        assert!(
            err.message.contains("already in progress"),
            "{}",
            err.message
        );
        *plugin
            .radio
            .as_ref()
            .unwrap()
            .status
            .current_call_id
            .lock()
            .unwrap() = None;

        // Daily cap: second dial fits (cap 2), third refuses typed.
        plugin
            .dispatch_command("call.dial", &dial, &mut sink)
            .unwrap();
        let _ = control_rx.try_recv();
        let err = plugin
            .dispatch_command("call.dial", &dial, &mut sink)
            .unwrap_err();
        assert!(err.message.contains("daily dial cap"), "{}", err.message);

        // Quiet hours: a window covering the current local hour refuses.
        let hour = aokie_core::events::local_hour() as i64;
        plugin
            .store
            .config
            .settings
            .insert("quietHoursStart".into(), json!(hour));
        plugin
            .store
            .config
            .settings
            .insert("quietHoursEnd".into(), json!((hour + 1) % 24));
        plugin
            .store
            .config
            .settings
            .insert("maxDailyDials".into(), json!(200));
        let err = plugin
            .dispatch_command("call.dial", &dial, &mut sink)
            .unwrap_err();
        assert!(err.message.contains("quiet hours"), "{}", err.message);

        // Validation: junk number / empty opening line never dial.
        plugin
            .store
            .config
            .settings
            .insert("quietHoursStart".into(), json!(0));
        plugin
            .store
            .config
            .settings
            .insert("quietHoursEnd".into(), json!(0));
        let err = plugin
            .dispatch_command(
                "call.dial",
                &json!({"number": "not-a-number!", "openingLine": "x"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("number"), "{}", err.message);
        let err = plugin
            .dispatch_command(
                "call.dial",
                &json!({"number": "+61400111222", "openingLine": "   "}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("openingLine"), "{}", err.message);
    }

    // ---- CONSENT-001: enforce-by-default + signed grants + destinations ----

    #[test]
    fn consent_enforce_is_the_default_and_denies_sensitive_commands() {
        // A REAL-mode plugin with no consentMode setting and no grant must
        // DENY sensitive commands (production default = enforce, never warn).
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let err = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "+61432123456", "body": "hi"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("consent"), "{}", err.message);
        assert!(sink.lines.is_empty(), "no event for a consent-denied send");
    }

    #[test]
    fn bluetooth_only_setup_keeps_a_radio_started_without_transcription() {
        let _env = consent_env_lock();
        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        plugin.dispatch_command("consent.set", &json!({
            "version": crate::consent::CURRENT_CONSENT_VERSION,
            "scopes": {"bluetooth": true, "transcription": false}
        }), &mut sink).unwrap();
        let (radio, _rx) = crate::radio::RadioHandle::test_handle();
        plugin.radio = Some(radio);
        plugin.radio_transcription_disabled = true;
        plugin.ensure_radio_started();
        plugin.ensure_radio_started();
        assert!(plugin.radio.is_some(), "Bluetooth-only pairing must remain available");
        assert!(plugin.consent_blocked.is_none());
        assert_eq!(std::env::var("AOKIE_STT_DISABLED").unwrap(), "1");
        std::env::remove_var("AOKIE_STT_DISABLED");
    }

    #[test]
    fn reconsent_scope_downgrade_stops_an_already_live_radio() {
        let _env = consent_env_lock();
        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();

        let (radio, _bluetooth_rx) = crate::radio::RadioHandle::test_handle();
        plugin.radio = Some(radio);
        let out = plugin
            .dispatch_command(
                "consent.set",
                &json!({
                    "version": crate::consent::CURRENT_CONSENT_VERSION,
                    "scopes": {"bluetooth": false, "transcription": true}
                }),
                &mut sink,
            )
            .unwrap();
        assert_eq!(out["radioStarted"], json!(false));
        assert!(plugin.radio.is_none());
        assert!(plugin.consent_blocked.is_some());

        let (radio, _transcription_rx) = crate::radio::RadioHandle::test_handle();
        plugin.radio = Some(radio);
        let out = plugin
            .dispatch_command(
                "consent.set",
                &json!({
                    "version": crate::consent::CURRENT_CONSENT_VERSION,
                    "scopes": {"bluetooth": true, "transcription": false}
                }),
                &mut sink,
            )
            .unwrap();
        assert_eq!(out["radioStarted"], json!(false));
        assert!(plugin.radio.is_none());
        assert!(plugin.consent_blocked.is_some());
        std::env::remove_var("AOKIE_STT_DISABLED");
    }

    #[test]
    fn consent_set_requires_signed_envelope_under_a_signing_desktop() {
        use base64::Engine as _;
        use ed25519_dalek::Signer as _;
        let _env = consent_env_lock();
        let key = ed25519_dalek::SigningKey::from_bytes(&[11u8; 32]);
        let pub_b64 =
            base64::engine::general_purpose::STANDARD.encode(key.verifying_key().to_bytes());
        std::env::set_var("FORMLOGIC_CONSENT_VERIFY_KEY", &pub_b64);

        let dir = std::env::temp_dir().join(format!(
            "aokie-consent-conn-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut plugin = Plugin::new(false, dir.clone()).unwrap();
        let mut sink = VecSink::default();

        // A plain (unsigned) consent.set is refused outright.
        let err = plugin
            .dispatch_command(
                "consent.set",
                &json!({"scopes": {"bluetooth": true, "sms": true}}),
                &mut sink,
            )
            .unwrap_err();
        assert!(
            err.message.contains("signs consent grants"),
            "{}",
            err.message
        );

        // A correctly signed envelope records + satisfies the gate.
        let grant = crate::consent::ConsentGrant {
            version: crate::consent::CURRENT_CONSENT_VERSION,
            scopes: crate::consent::ConsentScopes {
                bluetooth: true,
                sms: true,
                transcription: true,
                contacts: false,
                recording: false,
                remote_captions: true,
                remote_assistance: true,
                remote_monitoring: true,
                remote_consult: true,
                remote_takeover: true,
                retention_days: Some(90),
                destinations: vec!["https://api.example.com/v1".into()],
            },
            accepted_at: "2026-07-12T00:00:00Z".into(),
            accepted_by: Some("op@example.com".into()),
            expires_at: Some("2027-07-12T00:00:00Z".into()),
            signature: None,
        };
        let payload = serde_json::to_vec(&grant).unwrap();
        let sig = key.sign(&payload);
        let envelope = json!({
            "format": 1,
            "alg": "Ed25519",
            "keyId": "desktop-test",
            "payloadB64": base64::engine::general_purpose::STANDARD.encode(&payload),
            "signature": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig.to_bytes()),
        });
        let out = plugin
            .dispatch_command("consent.set", &json!({"envelope": envelope}), &mut sink)
            .unwrap();
        assert_eq!(out["recorded"], json!(true));
        assert_eq!(out["signed"], json!(true));

        // A TAMPERED envelope (payload swapped for wider scopes) is refused.
        let mut wider = grant.clone();
        wider.scopes.recording = true;
        let forged = json!({
            "format": 1,
            "alg": "Ed25519",
            "keyId": "desktop-test",
            "payloadB64": base64::engine::general_purpose::STANDARD
                .encode(serde_json::to_vec(&wider).unwrap()),
            "signature": envelope["signature"],
        });
        let err = plugin
            .dispatch_command("consent.set", &json!({"envelope": forged}), &mut sink)
            .unwrap_err();
        assert!(
            err.message.contains("verification failed"),
            "{}",
            err.message
        );

        // CONSENT-001 destinations: with the signed grant recorded, a remote
        // endpoint NOT in grant.destinations is persisted only as an inert
        // configuration. The response names the block and no radio can keep
        // processing while enforce mode is active.
        let out = plugin
            .dispatch_command(
                "settings.set",
                &json!({"aiEndpoint": "https://rogue.example.net/v1"}),
                &mut sink,
            )
            .unwrap();
        assert!(
            out["blocked"]
                .as_str()
                .is_some_and(|reason| reason.contains("not a consented destination")),
            "{out}"
        );
        assert_eq!(out["radioStarted"], json!(false));
        plugin
            .dispatch_command(
                "settings.set",
                &json!({"aiEndpoint": "https://api.example.com/v1"}),
                &mut sink,
            )
            .unwrap();

        let out = plugin
            .dispatch_command(
                "settings.set",
                &json!({
                    "audioTranscriptEndpoint": "https://unconsented-audio.example.net/v1/chat/completions"
                }),
                &mut sink,
            )
            .unwrap();
        assert!(
            out["blocked"].as_str().is_some_and(|reason| {
                reason.contains("audioTranscriptEndpoint")
                    && reason.contains("not a consented destination")
            }),
            "{out}"
        );
        // A consented one is live-eligible, and loopback needs no destination grant.
        plugin
            .dispatch_command(
                "settings.set",
                &json!({"sttEndpoint": "http://127.0.0.1:17920/v1"}),
                &mut sink,
            )
            .unwrap();
        plugin
            .dispatch_command(
                "settings.set",
                &json!({
                    "audioTranscriptEndpoint": "https://api.example.com/v1/audio-correction"
                }),
                &mut sink,
            )
            .unwrap();

        // Generic loopback remains local, including near-misses around the
        // reserved Codex route. Exact means exact: a trailing slash does not
        // silently widen the effective-destination exception.
        let near_miss = format!("{CODEX_LIVE_CALL_ENDPOINT_NONE}/");
        let out = plugin
            .dispatch_command(
                "settings.set",
                &json!({
                    "aiEndpoint": near_miss,
                    "aiModel": "local-audio-model",
                    "sendAudio": true,
                }),
                &mut sink,
            )
            .unwrap();
        assert_eq!(out["settings"]["aiModel"], json!("local-audio-model"));
        assert_eq!(out["settings"]["sendAudio"], json!(true));

        // Every URL spelling that reaches the reserved loopback broker route
        // is effectively remote. Query/fragment are not part of Axum route
        // matching and localhost is the same loopback destination, so neither
        // can bypass the disclosure policy.
        let equivalent_codex_route = "http://localhost:17872/api/ai/providers/openai%2Dcodex-agent-none/v1/chat/completions?request=1#ignored";
        let out = plugin
            .dispatch_command(
                "settings.set",
                &json!({"aiEndpoint": equivalent_codex_route}),
                &mut sink,
            )
            .unwrap();
        assert!(
            out["blocked"].as_str().is_some_and(|reason| {
                reason.contains(CODEX_LIVE_CALL_DESTINATION)
                    && reason.contains("not a consented destination")
            }),
            "{out}"
        );

        // The canonical broker spelling is remote too. The old
        // signed grant did not name it, so enforce mode requires a renewed
        // Desktop-signed destination grant before the inert setting can run.
        let out = plugin
            .dispatch_command(
                "settings.set",
                &json!({"aiEndpoint": CODEX_LIVE_CALL_ENDPOINT_NONE}),
                &mut sink,
            )
            .unwrap();
        assert!(
            out["blocked"].as_str().is_some_and(|reason| {
                reason.contains(CODEX_LIVE_CALL_DESTINATION)
                    && reason.contains("not a consented destination")
            }),
            "{out}"
        );
        // A legacy/warn-mode file cannot bypass that renewal by switching
        // enforcement (or changing an unrelated setting) after the endpoint
        // is already present: the complete prospective bag is checked.
        plugin
            .store
            .config
            .settings
            .insert("aiEndpoint".into(), json!(CODEX_LIVE_CALL_ENDPOINT_NONE));
        let out = plugin
            .dispatch_command(
                "settings.set",
                &json!({"greeting": "This must not bypass destination consent"}),
                &mut sink,
            )
            .unwrap();
        assert!(
            out["blocked"].as_str().is_some_and(|reason| {
                reason.contains(CODEX_LIVE_CALL_DESTINATION)
                    && reason.contains("not a consented destination")
            }),
            "{out}"
        );

        // A correctly signed but destination-incomplete grant cannot clear
        // the inert state. The same check runs at startup/restart, before the
        // cfg(test) hardware short-circuit.
        let err = plugin
            .dispatch_command("consent.set", &json!({"envelope": envelope}), &mut sink)
            .unwrap_err();
        assert!(
            err.message.contains("signed grant does not cover")
                && err.message.contains(CODEX_LIVE_CALL_DESTINATION),
            "{}",
            err.message
        );
        plugin.consent_blocked = None;
        plugin.ensure_radio_started();
        assert!(
            plugin
                .consent_blocked
                .as_deref()
                .is_some_and(|reason| reason.contains(CODEX_LIVE_CALL_DESTINATION)),
            "startup must remain gated by the persisted effective destination"
        );

        let mut renewed = grant.clone();
        renewed.accepted_at = "2026-07-13T00:00:00Z".into();
        renewed
            .scopes
            .destinations
            .push(CODEX_LIVE_CALL_DESTINATION.into());
        let renewed_payload = serde_json::to_vec(&renewed).unwrap();
        let renewed_sig = key.sign(&renewed_payload);
        let renewed_envelope = json!({
            "format": 1,
            "alg": "Ed25519",
            "keyId": "desktop-test",
            "payloadB64": base64::engine::general_purpose::STANDARD.encode(&renewed_payload),
            "signature": base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(renewed_sig.to_bytes()),
        });
        plugin
            .dispatch_command(
                "consent.set",
                &json!({"envelope": renewed_envelope}),
                &mut sink,
            )
            .unwrap();

        // All writers are normalized at the connector boundary: raw model is
        // fixed and caller audio cannot be attached to either text-only route.
        let out = plugin
            .dispatch_command(
                "settings.set",
                &json!({
                    "aiEndpoint": CODEX_LIVE_CALL_ENDPOINT_NONE,
                    "aiModel": "must-not-pass-through",
                    "sendAudio": true,
                }),
                &mut sink,
            )
            .unwrap();
        assert_eq!(
            out["settings"]["aiEndpoint"],
            json!(CODEX_LIVE_CALL_ENDPOINT_NONE)
        );
        assert_eq!(out["settings"]["aiModel"], json!(CODEX_LIVE_CALL_MODEL));
        assert_eq!(out["settings"]["sendAudio"], json!(false));

        // Revocation stops enforcement satisfaction immediately (no restart):
        // the next sensitive command denies again.
        plugin
            .dispatch_command("consent.revoke", &Value::Null, &mut sink)
            .unwrap();
        sink.lines.clear();
        let err = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "+61432123456", "body": "hi"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("consent"), "{}", err.message);

        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loopback_endpoint_detection() {
        assert!(is_loopback_endpoint("http://127.0.0.1:17920/v1"));
        assert!(is_loopback_endpoint("http://localhost:8080"));
        assert!(is_loopback_endpoint("http://[::1]:9000/x"));
        assert!(!is_loopback_endpoint("https://api.example.com/v1"));
        assert!(!is_loopback_endpoint("http://192.168.1.10:8080"));
        assert!(!is_loopback_endpoint("http://localhost.evil.com/v1"));
    }

    #[test]
    fn realtime_voice_requires_agent_transcription_and_exact_remote_destination() {
        let endpoint = "ws://127.0.0.1:17872/api/ai/providers/openai-realtime/v1/realtime/stream";
        let mut settings = Map::new();
        settings.insert("aiReceptionist".into(), json!(true));
        settings.insert("realtimeVoiceMode".into(), json!("desktop_realtime"));
        settings.insert("realtimeVoiceEndpoint".into(), json!(endpoint));
        settings.insert(
            "realtimeVoiceDestination".into(),
            json!("https://api.openai.com"),
        );
        assert!(validate_realtime_voice_settings(&settings).is_ok());
        assert_eq!(effective_consent_destination(endpoint).unwrap(), None);
        assert!(
            validate_realtime_voice_consent(&settings, None, "2026-07-20T00:00:00Z")
                .unwrap_err()
                .contains("transcription consent")
        );

        let grant = crate::consent::ConsentGrant {
            version: crate::consent::CURRENT_CONSENT_VERSION,
            scopes: crate::consent::ConsentScopes {
                transcription: true,
                destinations: vec!["https://api.openai.com".into()],
                ..Default::default()
            },
            accepted_at: "2026-07-19T00:00:00Z".into(),
            accepted_by: Some("operator@example.test".into()),
            expires_at: None,
            signature: None,
        };
        validate_realtime_voice_consent(&settings, Some(&grant), "2026-07-20T00:00:00Z").unwrap();

        let mut wrong = grant.clone();
        wrong.scopes.destinations = vec!["https://other.example".into()];
        assert!(
            validate_realtime_voice_consent(&settings, Some(&wrong), "2026-07-20T00:00:00Z")
                .unwrap_err()
                .contains("not a consented destination")
        );

        settings.insert("aiReceptionist".into(), json!(false));
        assert!(validate_realtime_voice_settings(&settings)
            .unwrap_err()
            .message
            .contains("requires aiReceptionist=true"));

        settings.insert("aiReceptionist".into(), json!(true));
        settings.insert("transportMode".into(), json!("native"));
        assert!(validate_realtime_voice_settings(&settings)
            .unwrap_err()
            .message
            .contains("requires the USB dongle"));
        // `auto` is the dongle whenever one is plugged in, as the screens read it (review 3 #27).
        for dongle in ["dongle", "auto"] {
            settings.insert("transportMode".into(), json!(dongle));
            assert!(validate_realtime_voice_settings(&settings).is_ok(), "{dongle}");
        }
    }

    #[test]
    fn realtime_health_ignores_unselected_local_pipeline_failures() {
        let mut plugin = Plugin::ephemeral(true);
        plugin
            .store
            .config
            .settings
            .insert("consentMode".into(), json!("off"));
        plugin
            .store
            .config
            .settings
            .insert("aiReceptionist".into(), json!(true));
        plugin
            .store
            .config
            .settings
            .insert("realtimeVoiceMode".into(), json!("desktop_realtime"));
        let (radio, _rx) = crate::radio::RadioHandle::test_handle();
        radio
            .status
            .initialized
            .store(true, std::sync::atomic::Ordering::Relaxed);
        radio
            .status
            .connected
            .store(true, std::sync::atomic::Ordering::Relaxed);
        radio
            .status
            .realtime_selected
            .store(true, std::sync::atomic::Ordering::Relaxed);
        *radio.status.realtime_destination.lock().unwrap() = Some("https://api.openai.com".into());
        *radio.status.stt_error.lock().unwrap() = Some("local STT stopped".into());
        *radio.status.tts_error.lock().unwrap() = Some("local TTS stopped".into());
        *radio.status.llm_error.lock().unwrap() = Some("local LLM stopped".into());
        *radio.status.self_test.lock().unwrap() = Some(crate::radio::VoiceSelfTest {
            ok: false,
            at: "2026-07-20T00:00:00Z".into(),
            duration_ms: 1,
            detail: "local loopback failed".into(),
        });
        plugin.radio = Some(radio);

        let health = plugin.build_health();
        let runtime = &health["components"]["radio"]["voiceRuntime"];
        assert_eq!(runtime["ready"], json!(true));
        assert_eq!(runtime["realtime"]["selected"], json!(true));
        assert_eq!(
            runtime["realtime"]["destination"],
            json!("https://api.openai.com")
        );
        let responder = &health["components"]["responder"];
        assert_eq!(responder["mode"], json!("desktop_realtime"));
        assert_eq!(responder["ready"], json!(true));
        assert_eq!(responder["llmError"], Value::Null);
    }

    #[test]
    fn every_semantically_equivalent_codex_route_has_the_remote_effective_destination() {
        for endpoint in [
            CODEX_LIVE_CALL_ENDPOINT_NONE.to_string(),
            CODEX_LIVE_CALL_ENDPOINT_LOW.to_string(),
            CODEX_LIVE_CALL_ENDPOINT_LUNA_LOW.to_string(),
            CODEX_LIVE_CALL_ENDPOINT_LUNA_LOW_FAST.to_string(),
            format!("http://localhost:17872{CODEX_LIVE_CALL_PATH_NONE}?request=1#ignored"),
            format!("http://user:pass@127.0.0.1:17872{CODEX_LIVE_CALL_PATH_LOW}"),
            format!("https://[::1]:17872{CODEX_LIVE_CALL_PATH_NONE}"),
            format!("http://[::]:17872{CODEX_LIVE_CALL_PATH_LOW}"),
            format!("http://[::ffff:127.0.0.1]:17872{CODEX_LIVE_CALL_PATH_NONE}"),
            format!("http://127.0.0.2:17872{CODEX_LIVE_CALL_PATH_LOW}"),
            format!("http://0.0.0.0:17872{CODEX_LIVE_CALL_PATH_NONE}"),
            "http://127.0.0.1:17872/api/ai/providers/openai%2Dcodex-agent-none/v1/chat/completions"
                .to_string(),
            "http://localhost:17872/api/ai/providers/%6fpenai-codex-agent-low/v1/chat/completions"
                .to_string(),
            "http://127.0.0.1:17872/api/ai/providers/openai-codex-agent-luna%2Dlow/v1/chat/completions"
                .to_string(),
            "http://localhost:17872/api/ai/providers/openai-codex-agent-luna-low%2Dfast/v1/chat/completions"
                .to_string(),
        ] {
            assert!(is_codex_live_call_endpoint(&endpoint), "{endpoint}");
            assert_eq!(
                effective_consent_destination(&endpoint).unwrap().as_deref(),
                Some(CODEX_LIVE_CALL_DESTINATION)
            );
            assert_eq!(
                normalize_granted_destination(&endpoint).unwrap().as_deref(),
                Some(CODEX_LIVE_CALL_DESTINATION)
            );
        }
        assert_eq!(
            normalize_granted_destination(CODEX_LIVE_CALL_DESTINATION)
                .unwrap()
                .as_deref(),
            Some(CODEX_LIVE_CALL_DESTINATION)
        );

        for near_miss in [
            format!("{CODEX_LIVE_CALL_ENDPOINT_NONE}/"),
            CODEX_LIVE_CALL_ENDPOINT_NONE.replace("-none", "-NONE"),
            CODEX_LIVE_CALL_ENDPOINT_LOW.replace(":17872", ":17873"),
            "http://127.0.0.1:17872/api/ai/providers/another-provider/v1/chat/completions"
                .to_string(),
            "http://127.0.0.1:17872/api/ai/providers/openai-codex%2Fagent-none/v1/chat/completions"
                .to_string(),
            "http://127.0.0.1:17872/api/ai/providers/openai-codex%5Cagent-low/v1/chat/completions"
                .to_string(),
            "http://127.0.0.1:17872/api/ai/providers/openai%252Dcodex-agent-none/v1/chat/completions"
                .to_string(),
        ] {
            assert!(!is_codex_live_call_endpoint(&near_miss), "{near_miss}");
            assert_eq!(
                effective_consent_destination(&near_miss).unwrap(),
                None,
                "generic loopback must remain local: {near_miss}"
            );
        }
    }

    #[test]
    fn the_oaiy_desktop_gateway_port_is_recognised_like_formlogics() {
        // OAIY Desktop serves the same four openai-codex-agent-* provider ids
        // on 17972. Recognising the route is what forces the pinned model and
        // stops caller audio being sent; without this the same endpoint on OAIY
        // was treated as an ordinary local provider.
        for path in [
            CODEX_LIVE_CALL_PATH_NONE,
            CODEX_LIVE_CALL_PATH_LOW,
            CODEX_LIVE_CALL_PATH_LUNA_LOW,
            CODEX_LIVE_CALL_PATH_LUNA_LOW_FAST,
        ] {
            let formlogic = format!("http://127.0.0.1:17872{path}");
            let oaiy = format!("http://127.0.0.1:17972{path}");
            assert_eq!(
                codex_live_call_model_for_endpoint(&oaiy),
                codex_live_call_model_for_endpoint(&formlogic),
                "both desktops must resolve {path} to the same model"
            );
            assert!(is_codex_live_call_endpoint(&oaiy), "{oaiy}");
        }
        // The host rules are unchanged — a port allow-list must not become a
        // way to reach a NON-loopback address.
        assert!(is_codex_live_call_endpoint(&format!(
            "http://localhost:17972{CODEX_LIVE_CALL_PATH_LOW}"
        )));
        assert!(!is_codex_live_call_endpoint(&format!(
            "http://192.168.1.10:17972{CODEX_LIVE_CALL_PATH_LOW}"
        )));
    }

    #[test]
    fn an_unlisted_loopback_port_is_still_an_ordinary_local_provider() {
        // The allow-list is deliberate: recognition forces a model and refuses
        // caller audio, so an unrelated local service must not inherit a policy
        // written for a known route. Failing to recognise is the safe
        // direction; that route just keeps normal local-provider handling.
        for port in [17871, 17873, 17971, 17973, 8080] {
            let url = format!("http://127.0.0.1:{port}{CODEX_LIVE_CALL_PATH_NONE}");
            assert!(!is_codex_live_call_endpoint(&url), "{url}");
            assert_eq!(
                effective_consent_destination(&url).unwrap(),
                None,
                "generic loopback must remain local: {url}"
            );
        }
    }

    #[test]
    fn prospective_enforce_mode_persists_codex_only_as_blocked_until_consent() {
        // (settings.set refuses consentMode warn while a signing Desktop's key is in the
        // environment, which other tests set: they hold this lock)
        let _env = consent_env_lock();
        let encoded =
            "http://localhost:17872/api/ai/providers/openai%2Dcodex-agent-low/v1/chat/completions?live=1";
        let mut sink = VecSink::default();

        // A route already configured under the explicit developer warn mode
        // cannot remain live when enforcement is turned on later.
        let mut plugin = Plugin::ephemeral(false);
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();
        plugin
            .dispatch_command("settings.set", &json!({"aiEndpoint": encoded}), &mut sink)
            .unwrap();
        let out = plugin
            .dispatch_command(
                "settings.set",
                &json!({"consentMode": "enforce"}),
                &mut sink,
            )
            .unwrap();
        assert_eq!(out["settings"]["consentMode"], json!("enforce"));
        assert_eq!(out["settings"]["aiModel"], json!(CODEX_LIVE_CALL_MODEL));
        assert_eq!(out["settings"]["sendAudio"], json!(false));
        assert_eq!(out["radioStarted"], json!(false));
        assert!(out["blocked"].as_str().is_some_and(|reason| {
            reason.contains(CODEX_LIVE_CALL_DESTINATION)
                && reason.contains("not a consented destination")
        }));

        // The inert posture is durable: a fresh process re-evaluates the
        // persisted effective destination before its test/hardware fast path.
        let data_dir = plugin.data_dir.clone();
        drop(plugin);
        let mut restarted = Plugin::new(false, data_dir).unwrap();
        restarted.ensure_radio_started();
        assert!(restarted
            .consent_blocked
            .as_deref()
            .is_some_and(|reason| reason.contains(CODEX_LIVE_CALL_DESTINATION)));
        assert!(restarted.radio.is_none());

        // The same invariant applies when selection + enforcement arrive in
        // one atomic settings.set request; evaluation never uses the old mode.
        let mut simultaneous = Plugin::ephemeral(false);
        simultaneous
            .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();
        let out = simultaneous
            .dispatch_command(
                "settings.set",
                &json!({
                    "aiEndpoint": encoded,
                    "consentMode": "enforce",
                    "sendAudio": true,
                }),
                &mut sink,
            )
            .unwrap();
        assert_eq!(out["settings"]["consentMode"], json!("enforce"));
        assert_eq!(out["settings"]["sendAudio"], json!(false));
        assert_eq!(out["radioStarted"], json!(false));
        assert!(out["blocked"]
            .as_str()
            .is_some_and(|reason| reason.contains(CODEX_LIVE_CALL_DESTINATION)));
    }

    #[test]
    fn codex_setting_normalization_pins_model_and_disables_audio() {
        let mut current = Map::new();
        current.insert("aiEndpoint".into(), json!(CODEX_LIVE_CALL_ENDPOINT_LOW));
        current.insert("aiModel".into(), json!("old-local-model"));
        current.insert("sendAudio".into(), json!(true));
        let mut unrelated_patch = json!({"greeting": "Hello"}).as_object().unwrap().clone();
        assert!(normalize_codex_live_call_settings(
            &mut unrelated_patch,
            &current
        ));
        assert_eq!(
            unrelated_patch.get("aiModel"),
            Some(&json!(CODEX_LIVE_CALL_MODEL))
        );
        assert_eq!(unrelated_patch.get("sendAudio"), Some(&json!(false)));

        let mut local_patch = json!({
            "aiEndpoint": format!("{CODEX_LIVE_CALL_ENDPOINT_LOW}/"),
            "aiModel": "local-model",
            "sendAudio": true,
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(!normalize_codex_live_call_settings(
            &mut local_patch,
            &current
        ));
        assert_eq!(local_patch.get("aiModel"), Some(&json!("local-model")));
        assert_eq!(local_patch.get("sendAudio"), Some(&json!(true)));

        let mut equivalent_route_patch = json!({
            "aiEndpoint": format!(
                "http://localhost:17872{CODEX_LIVE_CALL_PATH_LOW}?request=1#ignored"
            ),
            "aiModel": "must-not-pass-through",
            "sendAudio": true,
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(normalize_codex_live_call_settings(
            &mut equivalent_route_patch,
            &Map::new()
        ));
        assert_eq!(
            equivalent_route_patch.get("aiModel"),
            Some(&json!(CODEX_LIVE_CALL_MODEL))
        );
        assert_eq!(equivalent_route_patch.get("sendAudio"), Some(&json!(false)));

        for (endpoint, expected_model) in [
            (
                CODEX_LIVE_CALL_ENDPOINT_LUNA_LOW,
                CODEX_LIVE_CALL_MODEL_LUNA,
            ),
            (
                CODEX_LIVE_CALL_ENDPOINT_LUNA_LOW_FAST,
                CODEX_LIVE_CALL_MODEL_LUNA,
            ),
            (CODEX_LIVE_CALL_ENDPOINT_NONE, CODEX_LIVE_CALL_MODEL),
            (CODEX_LIVE_CALL_ENDPOINT_LOW, CODEX_LIVE_CALL_MODEL),
        ] {
            let mut patch = json!({
                "aiEndpoint": endpoint,
                "aiModel": "stale-local-model",
                "sendAudio": true,
            })
            .as_object()
            .unwrap()
            .clone();
            assert!(normalize_codex_live_call_settings(&mut patch, &Map::new()));
            assert_eq!(
                patch.get("aiModel"),
                Some(&json!(expected_model)),
                "{endpoint}"
            );
            assert_eq!(patch.get("sendAudio"), Some(&json!(false)), "{endpoint}");
            assert_eq!(
                codex_live_call_model_for_endpoint(endpoint),
                Some(expected_model),
                "{endpoint}"
            );
        }

        assert_eq!(
            codex_text_only_audio_policy(true, true, true, false),
            (false, false),
            "neither reply audio nor fallback correction audio may reach Codex"
        );
        assert_eq!(
            codex_text_only_audio_policy(true, true, true, true),
            (false, true),
            "a separately addressed audio correction service remains valid"
        );
        assert_eq!(
            codex_text_only_audio_policy(false, true, true, false),
            (true, true),
            "ordinary local audio-capable providers keep legacy behaviour"
        );
    }

    #[test]
    fn sms_send_real_mode_without_radio_is_a_typed_outage_never_queued() {
        // (settings.set refuses consentMode warn while a signing Desktop's key is in the
        // environment, which other tests set: they hold this lock)
        let _env = consent_env_lock();
        // FL-CONN-001: the canonical fake success — a real-mode plugin whose
        // radio never started must NOT report an SMS as queued (nor emit
        // sms.sent); the caller was promised a message that could never exist.
        // consentMode=warn (the explicit dev override) so the RADIO outage is
        // what surfaces — the enforce-default consent denial has its own test.
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();
        let err = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "+61432123456", "body": "See you at 9:30"}),
                &mut sink,
            )
            .unwrap_err();
        assert_eq!(err.code, "command_failed");
        assert!(err.message.contains("radio is not running"));
        assert!(err.message.contains("not performed"));
        assert!(
            sink.lines.is_empty(),
            "no sms.sent event for an unsendable message"
        );

        // The dev-only mock thread reads fail typed in real mode too.
        let err = plugin
            .dispatch_command("sms.threads", &Value::Null, &mut sink)
            .unwrap_err();
        assert!(err.message.contains("radio is not running"));
    }

    #[test]
    fn sms_send_validates_and_emits_outboxed_event() {
        let mut plugin = Plugin::ephemeral(true); // dev mode: the explicit simulator
        let mut sink = VecSink::default();

        let err = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "DROP TABLE", "body": "x"}),
                &mut sink,
            )
            .unwrap_err();
        assert_eq!(err.code, "command_failed");
        let err = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "+61432123456", "body": ""}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("empty"));
        assert!(sink.lines.is_empty());

        let data = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "+61432123456", "body": "See you at 9:30"}),
                &mut sink,
            )
            .unwrap();
        assert_eq!(data["status"], json!("queued"));
        assert_eq!(
            data["simulated"],
            json!(true),
            "dev-mode results are stamped simulated"
        );
        let message_id = data["messageId"].as_str().unwrap();
        assert!(message_id.starts_with("sms_"));

        let v = parse(&sink.lines[0]);
        assert_eq!(
            v["params"]["event"]["name"],
            json!(crate::contract::events::SMS_SENT)
        );
        assert_eq!(v["params"]["event"]["correlationId"], json!(message_id));
        let key = v["params"]["event"]["idempotencyKey"].as_str().unwrap();
        assert_eq!(key, format!("aokie:{message_id}:sms.sent:v1"));
        assert_eq!(
            plugin.outbox.status_of(key).unwrap(),
            Some(OutboxStatus::Sent)
        );

        // Thread bookkeeping.
        let data = plugin
            .dispatch_command("sms.threads", &Value::Null, &mut sink)
            .unwrap();
        let threads = data["threads"].as_array().unwrap();
        assert_eq!(threads.len(), 1);
        let thread_id = threads[0]["id"].as_str().unwrap().to_string();
        let data = plugin
            .dispatch_command("sms.thread", &json!({"threadId": thread_id}), &mut sink)
            .unwrap();
        assert_eq!(data["messages"][0]["direction"], json!("out"));

        let err = plugin
            .dispatch_command("sms.thread", &json!({"threadId": "thread_999"}), &mut sink)
            .unwrap_err();
        assert!(err.message.contains("unknown thread"));
    }

    // ---- A refused sms.send still acknowledges the caller's messageId ----

    /// The one `aokie.sms.failed` a refused send emitted: the radio failure's
    /// data fields (`messageId`, `to`, `reason`, `at`) plus `refused: true`
    /// and nothing else, keyed as a per-refusal occurrence of the messageId.
    fn sms_refusal_event(sink: &VecSink, message_id: &str) -> Value {
        let events: Vec<Value> = sink
            .lines
            .iter()
            .map(|line| parse(line)["params"]["event"].clone())
            .filter(|ev| ev["name"] == json!(crate::contract::events::SMS_FAILED))
            .collect();
        assert_eq!(
            events.len(),
            1,
            "exactly one aokie.sms.failed: {:?}",
            sink.lines
        );
        let ev = events[0].clone();
        assert_eq!(ev["correlationId"], json!(message_id));
        let key = ev["idempotencyKey"].as_str().unwrap();
        assert!(
            key.starts_with(&format!("aokie:{message_id}:sms.failed.")) && key.ends_with(":v1"),
            "{key}"
        );
        let data = ev["data"].as_object().unwrap();
        let mut fields: Vec<&str> = data.keys().map(String::as_str).collect();
        fields.sort_unstable();
        assert_eq!(fields, ["at", "messageId", "reason", "refused", "to"]);
        assert_eq!(data["messageId"], json!(message_id));
        assert_eq!(data["refused"], json!(true));
        assert!(data["at"].as_str().is_some_and(|at| !at.is_empty()));
        ev
    }

    #[test]
    fn sms_send_refused_for_an_invalid_number_acknowledges_the_message_id() {
        let mut plugin = Plugin::ephemeral(false);
        plugin.ack_mode = true;
        let mut sink = VecSink::default();
        let err = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "abc", "body": "test", "messageId": "msg-invalid-1"}),
                &mut sink,
            )
            .unwrap_err();
        assert_eq!(err.code, "command_failed");
        assert!(
            err.message.contains("disallowed characters"),
            "{}",
            err.message
        );
        let ev = sms_refusal_event(&sink, "msg-invalid-1");
        assert_eq!(ev["data"]["to"], json!("abc"), "the number as given");
        assert_eq!(ev["data"]["reason"], json!(err.message));
        assert_eq!(
            plugin
                .outbox
                .status_of(ev["idempotencyKey"].as_str().unwrap())
                .unwrap(),
            Some(OutboxStatus::Pending),
            "essential: outboxed until the host acknowledges it"
        );
    }

    #[test]
    fn sms_send_refused_without_a_radio_acknowledges_the_message_id() {
        // (settings.set refuses consentMode warn while a signing Desktop's key is in the
        // environment, which other tests set: they hold this lock)
        let _env = consent_env_lock();
        let mut plugin = Plugin::ephemeral(false);
        plugin.ack_mode = true;
        let mut sink = VecSink::default();
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();
        sink.lines.clear();
        let err = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": " +61432123456 ", "body": "See you at 9:30", "messageId": "msg-noradio-1"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(
            err.message.contains("radio is not running"),
            "{}",
            err.message
        );
        let ev = sms_refusal_event(&sink, "msg-noradio-1");
        assert_eq!(ev["data"]["to"], json!(" +61432123456 "), "as given");
        assert_eq!(ev["data"]["reason"], json!(err.message));
    }

    #[test]
    fn sms_send_to_a_blocked_number_is_refused_whoever_asks_and_acknowledges_the_message_id() {
        // (settings.set refuses consentMode warn while a signing Desktop's key is in the
        // environment, which other tests set: they hold this lock)
        let _env = consent_env_lock();
        let mut plugin = Plugin::ephemeral(false);
        plugin.ack_mode = true;
        let mut sink = VecSink::default();
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();
        plugin.store.config.settings.insert(
            "blockedNumbers".into(),
            json!("+61 432 123 456\n0400 111 222"),
        );
        sink.lines.clear();
        // However the number is written, and before consent or a radio is looked at.
        for (to, id) in [
            ("0432 123 456", "msg-blocked-1"),
            ("+61400111222", "msg-blocked-2"),
        ] {
            sink.lines.clear();
            let err = plugin
                .dispatch_command(
                    "sms.send",
                    &json!({"to": to, "body": "See you at 9:30", "messageId": id}),
                    &mut sink,
                )
                .unwrap_err();
            assert_eq!(err.code, "command_failed");
            assert!(err.message.contains("blocked list"), "{}", err.message);
            let ev = sms_refusal_event(&sink, id);
            assert_eq!(ev["data"]["reason"], json!(err.message));
        }
        // A number that is not on it gets as far as it did before: there is no radio here.
        let err = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "0499 999 999", "body": "Hello", "messageId": "msg-open-1"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(
            err.message.contains("radio is not running"),
            "{}",
            err.message
        );
    }

    #[test]
    fn sms_send_to_a_short_code_is_refused_and_acknowledges_the_message_id() {
        // (settings.set refuses consentMode warn while a signing Desktop's key is in the
        // environment, which other tests set: they hold this lock)
        let _env = consent_env_lock();
        let mut plugin = Plugin::ephemeral(false);
        plugin.ack_mode = true;
        let mut sink = VecSink::default();
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();
        for (to, id) in [
            ("55555", "msg-short-1"),
            ("19 12 34", "msg-short-2"),
            ("+61101", "msg-short-3"),
            // A premium number of eight digits, and the same or a short code with the country in front.
            ("1912 3456", "msg-short-4"),
            ("+61 1912 3456", "msg-short-5"),
            ("+61 55555", "msg-short-6"),
            ("0011 61 19 123 456", "msg-short-7"),
        ] {
            sink.lines.clear();
            let err = plugin
                .dispatch_command(
                    "sms.send",
                    &json!({"to": to, "body": "Thanks for your message", "messageId": id}),
                    &mut sink,
                )
                .unwrap_err();
            assert_eq!(err.code, "command_failed");
            assert!(err.message.contains("short code"), "{}", err.message);
            let ev = sms_refusal_event(&sink, id);
            assert_eq!(ev["data"]["reason"], json!(err.message));
        }
        // Seven digits is someone's number somewhere, and so are these: each gets as far as it did before
        // (no radio here).
        for (to, id) in [
            ("555 0123", "msg-person-1"),
            ("0412 345 678", "msg-person-2"),
            ("+61 412 345 678", "msg-person-3"),
            ("9123 4567", "msg-person-4"),
            ("+61 2 9123 4567", "msg-person-5"),
            ("+64 9 123 4567", "msg-person-6"),
            ("+1 212 555 0123", "msg-person-7"),
            ("+65 9123 4567", "msg-person-8"),
        ] {
            sink.lines.clear();
            let err = plugin
                .dispatch_command(
                    "sms.send",
                    &json!({"to": to, "body": "Hello", "messageId": id}),
                    &mut sink,
                )
                .unwrap_err();
            assert!(
                err.message.contains("radio is not running"),
                "{to}: {}",
                err.message
            );
        }
    }

    #[test]
    fn call_dial_to_a_blocked_number_is_refused_and_nothing_reaches_the_radio() {
        let mut plugin = Plugin::ephemeral(true);
        let (handle, control_rx) = crate::radio::RadioHandle::test_handle();
        handle
            .status
            .connected
            .store(true, std::sync::atomic::Ordering::Relaxed);
        plugin.radio = Some(handle);
        for (key, value) in [
            ("outboundEnabled", json!(true)),
            ("quietHoursStart", json!(0)),
            ("quietHoursEnd", json!(0)),
            ("blockedNumbers", json!("0400 111 222")),
        ] {
            plugin.store.config.settings.insert(key.into(), value);
        }
        let mut sink = VecSink::default();
        let err = plugin
            .dispatch_command(
                "call.dial",
                &json!({"number": "+61 400 111 222", "openingLine": "Hi, this is the clinic.", "purpose": "a call back"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("blocked list"), "{}", err.message);
        assert!(control_rx.try_recv().is_err(), "nothing reached the radio");
    }

    /// While texts or calls are kept to the allowed list, nobody else is
    /// texted or rung, however the number is written; with the switch off the
    /// list keeps nobody out.
    #[test]
    fn the_allowed_list_keeps_texts_and_dials_to_its_numbers_while_it_is_on() {
        // (settings.set refuses consentMode warn while a signing Desktop's key is in the
        // environment, which other tests set: they hold this lock)
        let _env = consent_env_lock();
        let mut plugin = Plugin::ephemeral(false);
        plugin.ack_mode = true;
        let mut sink = VecSink::default();
        plugin
            .dispatch_command(
                "settings.set",
                &json!({"consentMode": "warn", "allowedNumbers": "+61 491 570 156\n0400 111 222", "textsAllowedOnly": true}),
                &mut sink,
            )
            .unwrap();
        sink.lines.clear();
        let err = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "02 8390 1963", "body": "Thanks for your message", "messageId": "msg-other-1"}),
                &mut sink,
            )
            .unwrap_err();
        assert_eq!(err.code, "command_failed");
        assert!(err.message.contains("allowed list") && err.message.contains("textsAllowedOnly"), "{}", err.message);
        let ev = sms_refusal_event(&sink, "msg-other-1");
        assert_eq!(ev["data"]["reason"], json!(err.message));
        // A listed number gets as far as it did before: there is no radio here.
        for (to, id) in [("0491 570 156", "msg-listed-1"), ("+61400111222", "msg-listed-2")] {
            let err = plugin
                .dispatch_command("sms.send", &json!({"to": to, "body": "Hello", "messageId": id}), &mut sink)
                .unwrap_err();
            assert!(err.message.contains("radio is not running"), "{to}: {}", err.message);
        }
        // Off, the list keeps nobody out.
        plugin
            .dispatch_command("settings.set", &json!({"textsAllowedOnly": false}), &mut sink)
            .unwrap();
        let err = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "02 8390 1963", "body": "Hello", "messageId": "msg-other-2"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("radio is not running"), "{}", err.message);

        // Calls: the same, with callsAllowedOnly.
        let mut plugin = Plugin::ephemeral(true);
        let (handle, control_rx) = crate::radio::RadioHandle::test_handle();
        handle
            .status
            .connected
            .store(true, std::sync::atomic::Ordering::Relaxed);
        plugin.radio = Some(handle);
        for (key, value) in [
            ("outboundEnabled", json!(true)),
            ("quietHoursStart", json!(0)),
            ("quietHoursEnd", json!(0)),
            ("allowedNumbers", json!("0400 111 222")),
            ("callsAllowedOnly", json!(true)),
        ] {
            plugin.store.config.settings.insert(key.into(), value);
        }
        let err = plugin
            .dispatch_command(
                "call.dial",
                &json!({"number": "+61 2 8390 1963", "openingLine": "Hi, this is the clinic.", "purpose": "a call back"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("allowed list") && err.message.contains("callsAllowedOnly"), "{}", err.message);
        assert!(control_rx.try_recv().is_err(), "nothing reached the radio");
    }

    /// The allowed-list settings are typed like the rest: `otherCallers` is
    /// "ring" or "reject", and nothing else is kept.
    #[test]
    fn the_allowed_list_settings_are_typed() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        plugin
            .dispatch_command(
                "settings.set",
                &json!({"allowedNumbers": "0400 111 222", "callsAllowedOnly": true, "otherCallers": "reject", "textsAllowedOnly": true}),
                &mut sink,
            )
            .unwrap();
        assert_eq!(plugin.store.config.settings["otherCallers"], json!("reject"));
        assert!(plugin
            .dispatch_command("settings.set", &json!({"otherCallers": "voicemail"}), &mut sink)
            .is_err());
        assert!(plugin
            .dispatch_command("settings.set", &json!({"callsAllowedOnly": "yes please"}), &mut sink)
            .is_err());
        assert_eq!(plugin.store.config.settings["otherCallers"], json!("reject"));
    }

    #[test]
    fn sms_send_refused_for_missing_consent_acknowledges_the_message_id() {
        let _env = consent_env_lock();
        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
        // Real mode, enforce by default, no grant.
        let mut plugin = Plugin::ephemeral(false);
        plugin.ack_mode = true;
        let mut sink = VecSink::default();
        let err = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "+61432123456", "body": "hi", "messageId": "msg-consent-1"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("consent"), "{}", err.message);
        let ev = sms_refusal_event(&sink, "msg-consent-1");
        assert_eq!(ev["data"]["to"], json!("+61432123456"));
        assert_eq!(ev["data"]["reason"], json!(err.message));
    }

    #[test]
    fn sms_send_refused_without_a_usable_message_id_emits_nothing() {
        let _env = consent_env_lock();
        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
        let mut plugin = Plugin::ephemeral(false);
        plugin.ack_mode = true;
        let mut sink = VecSink::default();
        for payload in [
            // Invalid number, no messageId.
            json!({"to": "abc", "body": "test"}),
            // Consent refusal, no messageId.
            json!({"to": "+61432123456", "body": "hi"}),
            // A blank messageId is no messageId.
            json!({"to": "abc", "body": "test", "messageId": "   "}),
            // One that cannot be a correlation id cannot be acknowledged.
            json!({"to": "+61432123456", "body": "hi", "messageId": "not a safe id"}),
        ] {
            plugin
                .dispatch_command("sms.send", &payload, &mut sink)
                .unwrap_err();
        }
        assert!(sink.lines.is_empty(), "{:?}", sink.lines);
        assert!(plugin.outbox.retryable(10).unwrap().is_empty());
    }

    #[test]
    fn sms_send_refused_when_the_radio_thread_is_gone_acknowledges_the_message_id() {
        // (settings.set refuses consentMode warn while a signing Desktop's key is in the
        // environment, which other tests set: they hold this lock)
        let _env = consent_env_lock();
        let mut plugin = Plugin::ephemeral(false);
        plugin.ack_mode = true;
        let mut sink = VecSink::default();
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();
        sink.lines.clear();
        // The control channel is closed: the radio never gets the text, so
        // its own failure event cannot follow this one.
        let (radio, controls) = crate::radio::RadioHandle::test_handle();
        drop(controls);
        radio
            .status
            .connected
            .store(true, std::sync::atomic::Ordering::Relaxed);
        plugin.radio = Some(radio);
        let err = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "+61432123456", "body": "hi", "messageId": "msg-radio-gone-1"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(
            err.message.contains("radio thread is not running"),
            "{}",
            err.message
        );
        let ev = sms_refusal_event(&sink, "msg-radio-gone-1");
        assert_eq!(ev["data"]["reason"], json!(err.message));
    }

    /// Review 3 #8: a text whose messageId already has an outcome (a host's
    /// retry after its 30 s timeout, under a new requestId) is answered with
    /// that outcome and never handed to the radio again, and it does not
    /// count against the day's cap.
    #[test]
    fn sms_send_under_a_message_id_that_has_an_outcome_is_not_sent_twice() {
        let _env = consent_env_lock();
        let mut plugin = Plugin::ephemeral(false);
        plugin.ack_mode = true;
        let mut sink = VecSink::default();
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();
        let (radio, controls) = crate::radio::RadioHandle::test_handle();
        radio.status.connected.store(true, std::sync::atomic::Ordering::Relaxed);
        plugin.radio = Some(radio);
        for (name, id) in [
            (crate::contract::events::SMS_SENT, "msg-dup-sent"),
            (crate::contract::events::SMS_FAILED, "msg-dup-failed"),
        ] {
            let ev = aokie_event(name, id, json!({"messageId": id, "to": "+61432123456", "at": now_iso8601()}));
            plugin.outbox.insert_pending(&ev, outbox::TARGET_DESKTOP).unwrap();
        }
        let send = |plugin: &mut Plugin, sink: &mut VecSink, id: &str| {
            plugin
                .dispatch_command(
                    "sms.send",
                    &json!({"to": "+61432123456", "body": "hi", "messageId": id}),
                    sink,
                )
                .unwrap()
        };
        let used = |plugin: &Plugin| plugin.store.config.sms_ledger.as_ref().map_or(0, |l| l.count);
        let before = used(&plugin);
        let data = send(&mut plugin, &mut sink, "msg-dup-sent");
        assert_eq!((data["status"].clone(), data["duplicate"].clone()), (json!("sent"), json!(true)));
        let data = send(&mut plugin, &mut sink, "msg-dup-failed");
        assert_eq!(data["status"], json!("failed"));
        assert_eq!(used(&plugin), before, "a retry is not counted again");
        assert!(
            !controls.try_iter().any(|c| matches!(c, crate::radio::RadioControl::SendSms { .. })),
            "nothing reached the radio"
        );
        // A new id goes to the radio as before.
        assert_eq!(send(&mut plugin, &mut sink, "msg-new")["status"], json!("queued"));
    }

    /// Review 4 #4 / #17: a text that failed for certain (it never reached
    /// the phone, or the phone refused it) is sent again under its id, each
    /// try's failure under a key of its own, so the second reaches the host
    /// too. One that failed in doubt is answered with that failure, not sent.
    /// A retry while it is on its way is not sent, nor counted against the
    /// daily cap.
    #[test]
    fn a_text_that_failed_for_certain_is_sent_again_and_one_on_its_way_is_not() {
        let _env = consent_env_lock();
        let mut plugin = Plugin::ephemeral(false);
        plugin.ack_mode = true;
        let mut sink = VecSink::default();
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();
        let (radio, controls) = crate::radio::RadioHandle::test_handle();
        radio.status.connected.store(true, std::sync::atomic::Ordering::Relaxed);
        let status = radio.status.clone();
        plugin.radio = Some(radio);
        let send = |plugin: &mut Plugin, sink: &mut VecSink, id: &str| {
            plugin
                .dispatch_command("sms.send", &json!({"to": "+61432123456", "body": "hi", "messageId": id}), sink)
                .unwrap()
        };
        let to_radio = || controls.try_iter().filter(|c| matches!(c, crate::radio::RadioControl::SendSms { .. })).count();
        let used = |plugin: &Plugin| plugin.store.config.sms_ledger.as_ref().map_or(0, |l| l.count);
        // What the radio thread does with the text's outcome (event_handler).
        let fail = |plugin: &Plugin, id: &str, in_doubt: bool| {
            let attempt = status.texts_in_flight.lock().unwrap().remove(id);
            let event = crate::radio::sms_failed_event(id, "+61432123456", "the phone refused it", in_doubt, attempt.as_deref());
            assert_eq!(
                plugin.outbox.insert_pending(&event, outbox::TARGET_DESKTOP).unwrap(),
                outbox::InsertOutcome::Inserted,
                "each failure is its own row"
            );
            event
        };

        let first = send(&mut plugin, &mut sink, "msg-retry");
        assert_eq!(first["status"], json!("queued"));
        let attempt = first["attempt"].as_str().expect("the try is named").to_string();
        assert_eq!(to_radio(), 1);
        let counted = used(&plugin);
        // On its way: the retry is the same text.
        let again = send(&mut plugin, &mut sink, "msg-retry");
        assert_eq!((again["status"].clone(), again["duplicate"].clone()), (json!("queued"), json!(true)));
        assert_eq!((to_radio(), used(&plugin)), (0, counted), "not sent, not counted");
        // Failed for certain: under its try's key; sent again when retried.
        let failed = fail(&plugin, "msg-retry", false);
        assert_eq!(failed.idempotency_key, crate::radio::sms_attempt_failed_key("msg-retry", &attempt));
        assert!(failed.data.get("outcomeUnknown").is_none());
        let second = send(&mut plugin, &mut sink, "msg-retry");
        assert_eq!(second["status"], json!("queued"));
        assert!(second.get("duplicate").is_none());
        assert_ne!(second["attempt"], json!(attempt), "a try of its own");
        assert_eq!((to_radio(), used(&plugin)), (1, counted + 1));
        // Its second failure is a row of its own.
        fail(&plugin, "msg-retry", false);

        // In doubt: the text's one outcome, and a retry is answered with it.
        send(&mut plugin, &mut sink, "msg-doubt");
        assert_eq!(to_radio(), 1);
        let doubt = fail(&plugin, "msg-doubt", true);
        assert_eq!(doubt.idempotency_key, aokie_core::events::aokie_idempotency_key("msg-doubt", "sms.failed"));
        assert_eq!(doubt.data["outcomeUnknown"], json!(true));
        let replay = send(&mut plugin, &mut sink, "msg-doubt");
        assert_eq!(
            (replay["status"].clone(), replay["duplicate"].clone(), replay["outcomeUnknown"].clone()),
            (json!("failed"), json!(true), json!(true))
        );
        assert_eq!(to_radio(), 0, "not sent twice");
    }

    /// Review 4 #33: an outcome that went to the host live, the outbox
    /// unable to take it (a full disk), is the text's outcome all the same: a
    /// retry is answered with it and the sweep owes the text none.
    #[test]
    fn an_outcome_that_went_out_live_is_the_texts_outcome() {
        let _env = consent_env_lock();
        let plugin = Plugin::ephemeral(false);
        plugin.outbox.break_for_tests();
        let sent = aokie_event(
            crate::contract::events::SMS_SENT,
            "msg-live-only",
            json!({"messageId": "msg-live-only", "to": "+61432123456", "at": now_iso8601()}),
        );
        let mut sink = VecSink::default();
        crate::event_bridge::emit_event(
            &mut sink,
            &plugin.outbox,
            &sent,
            false,
            crate::event_bridge::EmitMode::AckExpected,
        )
        .unwrap();
        assert_eq!(sink.lines.len(), 1, "it went to the host");
        assert!(crate::event_bridge::emitted_live_only(&sent.idempotency_key));
        assert_eq!(plugin.text_outcome("msg-live-only"), Some("sent"));
        let sends = vec![json!({"messageId": "msg-live-only", "to": "+61432123456", "status": "queued", "via": "radio", "attempt": "a1"})];
        let owed = texts_left_open(&sends, |id, _| plugin.text_outcome(id).is_some(), "plugin_restarted");
        assert!(owed.is_empty(), "no second outcome");
    }

    /// Review 4 #4: the sweep owes a text the outcome of its last try: one
    /// whose first try failed for certain and whose second has nothing is
    /// owed one; a retry answered as a duplicate was no try.
    #[test]
    fn the_sweep_owes_a_text_its_last_tries_outcome() {
        let row = |id: &str, attempt: Option<&str>, duplicate: bool| {
            let mut row = json!({"messageId": id, "to": "+61432123456", "status": "queued", "via": "radio"});
            if let Some(attempt) = attempt {
                row["attempt"] = json!(attempt);
            }
            if duplicate {
                row["duplicate"] = json!(true);
            }
            row
        };
        let sends = vec![
            row("m1", Some("a1"), false),
            row("m1", None, true),
            row("m1", Some("a2"), false),
            row("m2", Some("b1"), false),
            row("m2", None, true),
        ];
        // Each one's first try failed for certain; m1's second has nothing.
        let answered = |id: &str, attempt: Option<&str>| matches!((id, attempt), ("m1", Some("a1")) | ("m2", Some("b1")));
        let owed = texts_left_open(&sends, answered, "radio_restarted");
        assert_eq!(owed.iter().map(|e| e.correlation_id.as_str()).collect::<Vec<_>>(), vec!["m1"]);
        assert_eq!(owed[0].data["outcomeUnknown"], json!(true));
    }

    /// Review 3 #10: on Windows' own stack the idle hands-free line drops
    /// between calls and `connected` with it, while a text pages the bonded
    /// phone on its own: sms.send is refused only when no phone is known.
    #[test]
    fn sms_send_goes_to_a_known_phone_whose_idle_line_is_down() {
        let _env = consent_env_lock();
        let mut plugin = Plugin::ephemeral(false);
        plugin.ack_mode = true;
        let mut sink = VecSink::default();
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();
        let (radio, controls) = crate::radio::RadioHandle::test_handle();
        let status = radio.status.clone();
        plugin.radio = Some(radio);
        let send = |plugin: &mut Plugin, sink: &mut VecSink, id: &str| {
            plugin.dispatch_command(
                "sms.send",
                &json!({"to": "+61432123456", "body": "hi", "messageId": id}),
                sink,
            )
        };
        let err = send(&mut plugin, &mut sink, "msg-nobody").unwrap_err();
        assert!(err.message.contains("no phone is connected"), "{}", err.message);
        status.texts_phone_known.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(send(&mut plugin, &mut sink, "msg-bonded").unwrap()["status"], json!("queued"));
        assert!(controls
            .try_iter()
            .any(|c| matches!(c, crate::radio::RadioControl::SendSms { ref message_id, .. } if message_id == "msg-bonded")));
    }

    #[test]
    fn sms_send_accepted_by_the_radio_leaves_the_outcome_to_the_radio() {
        // (settings.set refuses consentMode warn while a signing Desktop's key is in the
        // environment, which other tests set: they hold this lock)
        let _env = consent_env_lock();
        let mut plugin = Plugin::ephemeral(false);
        plugin.ack_mode = true;
        let mut sink = VecSink::default();
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();
        sink.lines.clear();
        let (radio, controls) = crate::radio::RadioHandle::test_handle();
        radio
            .status
            .connected
            .store(true, std::sync::atomic::Ordering::Relaxed);
        plugin.radio = Some(radio);
        let data = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "+61432123456", "body": "hi", "messageId": "msg-accepted-1"}),
                &mut sink,
            )
            .unwrap();
        assert_eq!(data["messageId"], json!("msg-accepted-1"));
        assert_eq!(data["status"], json!("queued"));
        assert!(
            sink.lines.is_empty(),
            "the radio reports sent or failed, the command does not: {:?}",
            sink.lines
        );
        let sent = controls.try_iter().any(|control| {
            matches!(
                control,
                crate::radio::RadioControl::SendSms { ref message_id, .. }
                    if message_id == "msg-accepted-1"
            )
        });
        assert!(sent, "the radio got the text under the caller's messageId");
    }

    /// Review 2026-10: a text sent with no phone connected was answered
    /// `queued` and then dropped by the radio with no failure. It is refused
    /// (and acknowledged failed) at once; so is one past the dongle's packet,
    /// and one past the day's cap — each before the radio is touched.
    #[test]
    fn sms_send_refuses_no_phone_too_long_and_past_the_daily_cap() {
        let _env = consent_env_lock();
        let mut plugin = Plugin::ephemeral(false);
        plugin.ack_mode = true;
        let mut sink = VecSink::default();
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "warn", "maxDailyTexts": 2}), &mut sink)
            .unwrap();
        sink.lines.clear();
        let (radio, controls) = crate::radio::RadioHandle::test_handle();
        let status = radio.status.clone();
        plugin.radio = Some(radio);
        let send = |plugin: &mut Plugin, sink: &mut VecSink, id: &str, body: &str| {
            plugin.dispatch_command(
                "sms.send",
                &json!({"to": "+61432123456", "body": body, "messageId": id}),
                sink,
            )
        };
        let err = send(&mut plugin, &mut sink, "msg-no-phone", "hi").unwrap_err();
        assert!(err.message.contains("no phone is connected"), "{}", err.message);
        sms_refusal_event(&sink, "msg-no-phone");
        status.connected.store(true, std::sync::atomic::Ordering::Relaxed);
        sink.lines.clear();
        let long = "x".repeat(SMS_BODY_MAX_BYTES + 1);
        let err = send(&mut plugin, &mut sink, "msg-long", &long).unwrap_err();
        assert!(err.message.contains("600 go in one message"), "{}", err.message);
        // Bytes, not letters: 201 CJK characters are 603 bytes.
        let err = send(&mut plugin, &mut sink, "msg-cjk", &"予".repeat(201)).unwrap_err();
        assert!(err.message.contains("603 bytes"), "{}", err.message);
        send(&mut plugin, &mut sink, "msg-1", &"x".repeat(SMS_BODY_MAX_BYTES)).unwrap();
        send(&mut plugin, &mut sink, "msg-2", "hi").unwrap();
        sink.lines.clear();
        let err = send(&mut plugin, &mut sink, "msg-3", "hi").unwrap_err();
        assert!(err.message.contains("daily text cap reached (2/2 today)"), "{}", err.message);
        sms_refusal_event(&sink, "msg-3");
        let queued: Vec<String> = controls
            .try_iter()
            .filter_map(|c| match c {
                crate::radio::RadioControl::SendSms { message_id, .. } => Some(message_id),
                _ => None,
            })
            .collect();
        assert_eq!(queued, vec!["msg-1".to_string(), "msg-2".to_string()]);
        // The cap survives a restart (it is in the settings file).
        assert_eq!(
            ConfigStore::load(&plugin.data_dir).config.sms_ledger.map(|l| l.count),
            Some(2)
        );
    }

    /// A Desktop that signs consent grants keeps enforcement on: a plain
    /// settings write cannot set consentMode to warn or off (review 2026-10).
    #[test]
    fn settings_set_cannot_turn_signed_consent_down() {
        let _env = consent_env_lock();
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        std::env::set_var("FORMLOGIC_CONSENT_VERIFY_KEY", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=");
        for mode in ["warn", "off", "OFF"] {
            let err = plugin
                .dispatch_command("settings.set", &json!({"consentMode": mode}), &mut sink)
                .unwrap_err();
            assert!(err.message.contains("enforcement stays on"), "{}", err.message);
        }
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "enforce"}), &mut sink)
            .unwrap();
        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();
    }

    /// A host that does not sign grants (OAIY): warn or off is the pre-consent
    /// override only. Once consent is recorded here, or revoked since, a plain
    /// settings write cannot set it aside (review 3 #26).
    #[test]
    fn settings_set_cannot_turn_recorded_consent_down_where_grants_are_not_signed() {
        let _env = consent_env_lock();
        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        // Nothing recorded yet: the explicit override stands.
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();
        plugin
            .dispatch_command("consent.set", &json!({"scopes": {"bluetooth": true}}), &mut sink)
            .unwrap();
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "enforce"}), &mut sink)
            .unwrap();
        for mode in ["warn", "off", "Off"] {
            let err = plugin
                .dispatch_command("settings.set", &json!({"consentMode": mode}), &mut sink)
                .unwrap_err();
            assert!(err.message.contains("consent has been recorded"), "{}", err.message);
        }
        // Revoked: still recorded once, so still refused.
        plugin.dispatch_command("consent.revoke", &json!({}), &mut sink).unwrap();
        let err = plugin
            .dispatch_command("settings.set", &json!({"consentMode": "off"}), &mut sink)
            .unwrap_err();
        assert!(err.message.contains("enforcement stays on"), "{}", err.message);
        assert_eq!(plugin.store.config.settings["consentMode"], json!("enforce"));
        // Dev mode never enforces in the first place.
        let mut dev = Plugin::ephemeral(true);
        dev.dispatch_command("consent.set", &json!({"scopes": {"bluetooth": true}}), &mut sink)
            .unwrap();
        dev.dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();
    }

    /// An older signed grant cannot replace a newer one, nor come back after
    /// a revoke (review 2026-10). The unsigned path stamps the 12-month
    /// expiry the wizard promises.
    #[test]
    fn consent_set_refuses_a_replayed_older_signed_grant() {
        use base64::Engine as _;
        use ed25519_dalek::Signer as _;
        let _env = consent_env_lock();
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        // Unsigned first: the expiry is stamped a year out.
        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
        let out = plugin
            .dispatch_command("consent.set", &json!({"scopes": {"bluetooth": true}}), &mut sink)
            .unwrap();
        let expires = crate::consent::parse_instant(out["expiresAt"].as_str().unwrap()).unwrap();
        let days = (expires - chrono::Utc::now()).num_days();
        assert!((364..=365).contains(&days), "{days}");

        let key = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        std::env::set_var(
            "FORMLOGIC_CONSENT_VERIFY_KEY",
            base64::engine::general_purpose::STANDARD.encode(key.verifying_key().to_bytes()),
        );
        let envelope = |accepted_at: &str| {
            let grant = crate::consent::ConsentGrant {
                version: crate::consent::CURRENT_CONSENT_VERSION,
                scopes: crate::consent::ConsentScopes {
                    bluetooth: true,
                    ..Default::default()
                },
                accepted_at: accepted_at.into(),
                accepted_by: None,
                expires_at: Some("2099-01-01T00:00:00Z".into()),
                signature: None,
            };
            let payload = serde_json::to_vec(&grant).unwrap();
            json!({"envelope": {
                "format": 1, "alg": "Ed25519", "keyId": "t",
                "payloadB64": base64::engine::general_purpose::STANDARD.encode(&payload),
                "signature": base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(key.sign(&payload).to_bytes()),
            }})
        };
        let now = chrono::Utc::now();
        let earlier = (now - chrono::Duration::days(2)).to_rfc3339();
        let later = (now - chrono::Duration::days(1)).to_rfc3339();
        plugin.dispatch_command("consent.set", &envelope(&later), &mut sink).unwrap();
        let err = plugin
            .dispatch_command("consent.set", &envelope(&earlier), &mut sink)
            .unwrap_err();
        assert!(err.message.contains("an older grant cannot replace it"), "{}", err.message);
        // The same grant again is harmless.
        plugin.dispatch_command("consent.set", &envelope(&later), &mut sink).unwrap();
        // After a revoke, a grant from before it does not come back.
        plugin.dispatch_command("consent.revoke", &json!({}), &mut sink).unwrap();
        let err = plugin
            .dispatch_command("consent.set", &envelope(&later), &mut sink)
            .unwrap_err();
        assert!(err.message.contains("an older grant cannot replace it"), "{}", err.message);
        let fresh = (chrono::Utc::now() + chrono::Duration::seconds(5)).to_rfc3339();
        plugin.dispatch_command("consent.set", &envelope(&fresh), &mut sink).unwrap();
        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
    }

    /// Revoking stops the radio before it forgets the grant (review 2026-10:
    /// the grant went first, and a failed settings write left the radio on).
    #[test]
    fn consent_revoke_stops_the_radio_first() {
        let _env = consent_env_lock();
        let mut plugin = Plugin::ephemeral(false);
        plugin.radio_shutdown_wait = std::time::Duration::from_millis(10);
        let mut sink = VecSink::default();
        let (radio, _controls) = crate::radio::RadioHandle::test_handle();
        plugin.radio = Some(radio);
        let out = plugin.dispatch_command("consent.revoke", &json!({}), &mut sink).unwrap();
        assert_eq!(out["revoked"], json!(true));
        assert_eq!(out["radioStopped"], json!(true));
        assert!(plugin.radio.is_none());
        assert!(plugin.consent_blocked.is_some());
    }

    /// consent.get says where the saved settings send call data, as the
    /// plugin reads them, and whether the grant covers it (review 2026-10:
    /// the screen's own reading missed routes the plugin enforces).
    #[test]
    fn consent_get_reports_the_effective_destinations() {
        let _env = consent_env_lock();
        let mut plugin = Plugin::ephemeral(false);
        plugin.store.config.settings.insert(
            "aiEndpoint".into(),
            json!("http://127.0.0.1:17972/api/ai/providers/openai-codex-agent-luna-low/v1/chat/completions"),
        );
        let mut sink = VecSink::default();
        let out = plugin.dispatch_command("consent.get", &json!({}), &mut sink).unwrap();
        assert_eq!(out["destinations"], json!([CODEX_LIVE_CALL_DESTINATION]));
        assert_eq!(out["destinationsCovered"], json!(false));
    }

    /// A grant that expires while the radio runs stops it between calls,
    /// and never under a live call.
    #[test]
    fn an_expired_grant_stops_the_radio_between_calls() {
        let _env = consent_env_lock();
        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
        let mut plugin = Plugin::ephemeral(false);
        plugin.radio_shutdown_wait = std::time::Duration::from_millis(10);
        plugin.store.config.settings.insert("consentMode".into(), json!("enforce"));
        let mut grant = crate::consent::save(
            &plugin.data_dir,
            crate::consent::ConsentGrant {
                version: crate::consent::CURRENT_CONSENT_VERSION,
                scopes: crate::consent::ConsentScopes {
                    bluetooth: true,
                    ..Default::default()
                },
                accepted_at: String::new(),
                accepted_by: None,
                expires_at: None,
                signature: None,
            },
        )
        .unwrap();
        let (radio, _controls) = crate::radio::RadioHandle::test_handle();
        plugin.radio = Some(radio);
        assert!(!plugin.stop_radio_if_consent_expired(), "a current grant keeps the radio");
        grant.expires_at = Some("2020-01-01T00:00:00+00:00".into());
        std::fs::write(
            plugin.data_dir.join("consent.json"),
            serde_json::to_vec(&grant).unwrap(),
        )
        .unwrap();
        *plugin.radio.as_ref().unwrap().status.current_call_id.lock().unwrap() = Some("call_live".into());
        assert!(!plugin.stop_radio_if_consent_expired(), "not under a live call");
        // Review 3 #6: the radio is told, and takes no new call past it.
        let status = plugin.radio.as_ref().unwrap().status.clone();
        assert!(status.consent_expired(), "the radio knows the grant has expired");
        *plugin.radio.as_ref().unwrap().status.current_call_id.lock().unwrap() = None;
        assert!(plugin.stop_radio_if_consent_expired());
        assert!(plugin.radio.is_none());
        assert!(plugin.consent_blocked.as_deref().is_some_and(|r| r.contains("expired")));
    }

    /// Review 4 #22: `warn`, set before any consent was recorded, does not
    /// outlive consent being recorded, nor revoked: enforcement is back on.
    #[test]
    fn a_warn_mode_set_before_consent_does_not_outlive_it() {
        let _env = consent_env_lock();
        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
        for revoke_only in [false, true] {
            let mut plugin = Plugin::ephemeral(false);
            plugin.radio_shutdown_wait = std::time::Duration::from_millis(10);
            let mut sink = VecSink::default();
            plugin
                .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
                .unwrap();
            assert_eq!(plugin.consent_mode(), crate::consent::ConsentMode::Warn);
            if revoke_only {
                plugin.dispatch_command("consent.revoke", &json!({}), &mut sink).unwrap();
            } else {
                let set = plugin
                    .dispatch_command("consent.set", &json!({"scopes": {"bluetooth": true}}), &mut sink)
                    .unwrap();
                assert_eq!(set["mode"], json!("enforce"));
            }
            assert_eq!(plugin.consent_mode(), crate::consent::ConsentMode::Enforce, "revoke only: {revoke_only}");
            assert_eq!(plugin.store.config.settings["consentMode"], json!("enforce"));
            // And it cannot be turned down again.
            assert!(plugin
                .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
                .is_err());
        }
    }

    /// Review 4 #20: an expiry that cannot be read is one that has passed,
    /// for the radio too (it was told "never").
    #[test]
    fn an_unreadable_expiry_has_passed_for_the_radio_too() {
        let _env = consent_env_lock();
        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
        let mut plugin = Plugin::ephemeral(false);
        plugin.radio_shutdown_wait = std::time::Duration::from_millis(10);
        plugin.store.config.settings.insert("consentMode".into(), json!("enforce"));
        let mut grant = crate::consent::save(
            &plugin.data_dir,
            crate::consent::ConsentGrant {
                version: crate::consent::CURRENT_CONSENT_VERSION,
                scopes: crate::consent::ConsentScopes {
                    bluetooth: true,
                    ..Default::default()
                },
                accepted_at: String::new(),
                accepted_by: None,
                expires_at: None,
                signature: None,
            },
        )
        .unwrap();
        grant.expires_at = Some("next spring".into());
        std::fs::write(plugin.data_dir.join("consent.json"), serde_json::to_vec(&grant).unwrap()).unwrap();
        let (radio, _controls) = crate::radio::RadioHandle::test_handle();
        let status = radio.status.clone();
        *radio.status.current_call_id.lock().unwrap() = Some("call_live".into());
        plugin.radio = Some(radio);
        assert!(!plugin.stop_radio_if_consent_expired(), "not under a live call");
        assert!(status.consent_expired(), "the radio takes no new call on it");
    }

    /// Review 3 #6: with no screen open, OAIY's health poll is all that comes:
    /// it stops a radio whose grant has expired too (between calls), and a
    /// grant with no expiry tells the radio none.
    #[test]
    fn the_health_poll_stops_a_radio_whose_consent_expired() {
        let _env = consent_env_lock();
        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
        let mut plugin = Plugin::ephemeral(false);
        plugin.radio_shutdown_wait = std::time::Duration::from_millis(10);
        plugin.store.config.settings.insert("consentMode".into(), json!("enforce"));
        let grant = crate::consent::save(
            &plugin.data_dir,
            crate::consent::ConsentGrant {
                version: crate::consent::CURRENT_CONSENT_VERSION,
                scopes: crate::consent::ConsentScopes {
                    bluetooth: true,
                    ..Default::default()
                },
                accepted_at: String::new(),
                accepted_by: None,
                expires_at: None,
                signature: None,
            },
        )
        .unwrap();
        let (radio, _controls) = crate::radio::RadioHandle::test_handle();
        let status = radio.status.clone();
        plugin.radio = Some(radio);
        let mut sink = VecSink::default();
        plugin.handle_rpc(request(1, "plugin.health", json!({})), &mut sink).unwrap();
        assert!(plugin.radio.is_some());
        assert!(!status.consent_expired());
        let mut expired = grant;
        expired.expires_at = Some("2020-01-01T00:00:00+00:00".into());
        std::fs::write(plugin.data_dir.join("consent.json"), serde_json::to_vec(&expired).unwrap()).unwrap();
        plugin.handle_rpc(request(2, "plugin.health", json!({})), &mut sink).unwrap();
        assert!(plugin.radio.is_none(), "stopped by the health poll");
        assert!(plugin.consent_blocked.as_deref().is_some_and(|r| r.contains("expired")));
    }

    /// The private Companion media adapter answers only a host that said at
    /// init that it brokers it.
    #[test]
    fn private_companion_media_commands_need_the_hosts_feature() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        let request = json!({"connectorId": "aokie", "command": "_companion.media.snapshot", "payload": {}});
        let line = plugin.handle_connector_request(&json!(1), &request, &mut sink);
        assert!(line.contains("did not announce the Companion media adapter"), "{line}");
        plugin.host_companion_media = true;
        let line = plugin.handle_connector_request(&json!(2), &request, &mut sink);
        assert!(!line.contains("did not announce"), "{line}");
    }

    #[test]
    fn sms_send_whose_simulated_sent_event_is_outboxed_is_never_also_failed() {
        // Dev mode with a broken host pipe: the simulated aokie.sms.sent is
        // in the outbox and will be delivered, so the failed command must
        // not add an aokie.sms.failed for the same text.
        let mut plugin = Plugin::ephemeral(true);
        let mut sink = VecSink {
            fail: true,
            ..Default::default()
        };
        let err = plugin
            .dispatch_command(
                "sms.send",
                &json!({"to": "+61432123456", "body": "hi", "messageId": "msg-dev-1"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("event.emit failed"), "{}", err.message);
        let names: Vec<String> = plugin
            .outbox
            .retryable(10)
            .unwrap()
            .into_iter()
            .map(|row| row.event_name)
            .collect();
        assert_eq!(names, [crate::contract::events::SMS_SENT]);
    }

    #[test]
    fn sms_send_refused_twice_under_one_message_id_never_collides() {
        let _env = consent_env_lock();
        std::env::remove_var("FORMLOGIC_CONSENT_VERIFY_KEY");
        let mut plugin = Plugin::ephemeral(false);
        plugin.ack_mode = true;
        let mut sink = VecSink::default();
        // A retry under the same messageId, refused for another reason.
        for payload in [
            json!({"to": "abc", "body": "x", "messageId": "msg-retry-1"}),
            json!({"to": "+61432123456", "body": "x", "messageId": "msg-retry-1"}),
        ] {
            plugin
                .dispatch_command("sms.send", &payload, &mut sink)
                .unwrap_err();
        }
        let keys: Vec<String> = sink
            .lines
            .iter()
            .map(|line| {
                parse(line)["params"]["event"]["idempotencyKey"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(keys.len(), 2, "{:?}", sink.lines);
        assert_ne!(keys[0], keys[1]);
        assert!(
            keys.iter()
                .all(|key| key != "aokie:msg-retry-1:sms.failed:v1"),
            "the radio's own failure key stays free for an accepted retry"
        );
        assert_eq!(plugin.outbox.collision_count().unwrap(), 0);
    }

    #[test]
    fn settings_get_set_round_trip() {
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();

        let data = plugin
            .dispatch_command("settings.get", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(data["settings"], json!({}));

        plugin
            .dispatch_command("settings.set", &json!({"mockCalls": true}), &mut sink)
            .unwrap();
        let data = plugin
            .dispatch_command("settings.get", &json!({"key": "mockCalls"}), &mut sink)
            .unwrap();
        assert_eq!(data["value"], json!(true));

        // Persisted.
        let reloaded = ConfigStore::load(&plugin.data_dir);
        assert_eq!(
            reloaded.config.settings.get("mockCalls"),
            Some(&json!(true))
        );

        // Invalid payloads.
        assert!(plugin
            .dispatch_command("settings.set", &json!({}), &mut sink)
            .is_err());
        assert!(plugin
            .dispatch_command("settings.set", &json!(null), &mut sink)
            .is_err());
    }

    /// AOK-304A: the manager PIN is write-only — `settings.set` seals it, and
    /// no read path (`settings.get` whole-object OR single-key) ever returns it;
    /// the caller only learns whether one is set.
    #[test]
    fn manager_pin_is_write_only_and_sealed() {
        // settings.set(managerPin) also writes AOKIE_MANAGER_PIN (a screening
        // key) — serialize against the other env-touching tests.
        let _guard = ENV_TEST_LOCK.lock().unwrap();
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();

        let set_res = plugin
            .dispatch_command("settings.set", &json!({"managerPin": "731905"}), &mut sink)
            .unwrap();
        // The settings.set RESPONSE is a read path too (it rides the relay to
        // the web console) — it must be redacted exactly like settings.get.
        assert!(
            set_res["settings"].get("managerPin").is_none(),
            "settings.set response must never echo the stored managerPin"
        );
        assert_eq!(set_res["managerPinSet"], json!(true));

        // Whole-object get: managerPin absent, managerPinSet true.
        let all = plugin
            .dispatch_command("settings.get", &Value::Null, &mut sink)
            .unwrap();
        assert!(
            all["settings"].get("managerPin").is_none(),
            "managerPin must never be returned in the settings object"
        );
        assert_eq!(all["managerPinSet"], json!(true));

        // Single-key get: value null, set true.
        let one = plugin
            .dispatch_command("settings.get", &json!({"key": "managerPin"}), &mut sink)
            .unwrap();
        assert_eq!(one["value"], Value::Null, "the PIN is never read back");
        assert_eq!(one["set"], json!(true));

        // At rest: not the plaintext PIN (sealed on Windows), and reveal() — the
        // only thing that turns it back into the PIN — recovers it.
        let stored = plugin
            .store
            .config
            .settings
            .get("managerPin")
            .and_then(Value::as_str)
            .expect("managerPin persisted");
        assert!(!stored.is_empty());
        if aokie_core::dpapi::platform_supported() {
            assert!(
                aokie_core::dpapi::is_sealed(stored),
                "windows seals the PIN at rest"
            );
            assert_ne!(stored, "731905", "the PIN is never stored in the clear");
        }
        assert_eq!(crate::manager_pin::reveal(stored), "731905");

        // Clearing it flips managerPinSet back to false.
        plugin
            .dispatch_command("settings.set", &json!({"managerPin": ""}), &mut sink)
            .unwrap();
        let one = plugin
            .dispatch_command("settings.get", &json!({"key": "managerPin"}), &mut sink)
            .unwrap();
        assert_eq!(one["set"], json!(false));

        std::env::remove_var("AOKIE_MANAGER_PIN");
    }

    /// AOK-304A: a pre-migration install with a PLAINTEXT managerPin (in both
    /// settings.json and the .bak) is sealed in place at load, the PIN stays
    /// usable, and the plaintext copies are scrubbed.
    #[test]
    fn legacy_plaintext_manager_pin_is_sealed_and_scrubbed_at_load() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = ConfigStore::load(dir.path());
            store
                .config
                .settings
                .insert("managerPin".into(), json!("731905"));
            store.save().unwrap(); // writes the live file
            store.save().unwrap(); // second save copies the plaintext live → .bak
        }
        let bak = dir.path().join("settings.json.bak");
        assert!(
            std::fs::read_to_string(&bak).unwrap().contains("731905"),
            "precondition: the .bak leaks the plaintext PIN"
        );

        // Loading through Plugin::new runs migrate_manager_pin_at_rest.
        let plugin = Plugin::new(false, dir.path().to_path_buf()).unwrap();
        let stored = plugin
            .store
            .config
            .settings
            .get("managerPin")
            .and_then(Value::as_str)
            .expect("managerPin survives migration");
        assert_eq!(
            crate::manager_pin::reveal(stored),
            "731905",
            "the PIN is still usable after migration"
        );
        if aokie_core::dpapi::platform_supported() {
            assert!(aokie_core::dpapi::is_sealed(stored), "sealed in place");
            let live = std::fs::read_to_string(dir.path().join("settings.json")).unwrap();
            assert!(!live.contains("731905"), "live file scrubbed of plaintext");
            let bak_after = std::fs::read_to_string(&bak).unwrap_or_default();
            assert!(!bak_after.contains("731905"), ".bak scrubbed of plaintext");
        }
    }

    /// AOK-304A: the sibling scrub removes only PLAINTEXT leaks. A `.corrupt`
    /// quarantine whose managerPin is already SEALED keeps its evidentiary
    /// value (the AK-006 quarantine exists to preserve corruption evidence; a
    /// `dpapi:` blob never leaks the PIN), while a plaintext-leaking one goes.
    #[test]
    fn corrupt_quarantine_with_sealed_pin_survives_the_sibling_scrub() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("settings.json");
        std::fs::write(&live, r#"{"settings":{}}"#).unwrap();
        let corrupt = dir.path().join("settings.json.corrupt");
        // Unparseable (truncated) but carrying a SEALED managerPin token.
        std::fs::write(
            &corrupt,
            r#"{"settings":{"managerPin":"dpapi:AAAA","truncated"#,
        )
        .unwrap();
        scrub_manager_pin_siblings(&live);
        assert!(corrupt.is_file(), "sealed-PIN corruption evidence is kept");
        // The same file carrying a PLAINTEXT pin is a leak — scrubbed.
        std::fs::write(&corrupt, r#"{"settings":{"managerPin":"731905","truncated"#).unwrap();
        scrub_manager_pin_siblings(&live);
        assert!(
            !corrupt.is_file(),
            "plaintext-PIN corruption evidence is scrubbed"
        );
    }

    #[test]
    fn endpoint_settings_map_to_radio_env_vars() {
        let _guard = ENV_TEST_LOCK.lock().unwrap();
        std::env::remove_var("AOKIE_AI_ENDPOINT");
        std::env::set_var("AOKIE_REALTIME_VOICE_DESTINATION", "http://stale.invalid");

        let mut settings = Map::new();
        settings.insert(
            "aiEndpoint".to_string(),
            json!("  http://127.0.0.1:8080/v1/chat/completions  "),
        );
        settings.insert("realtimeVoiceDestination".to_string(), json!(""));

        apply_endpoint_env_from_settings(&settings, "aiEndpoint", "AOKIE_AI_ENDPOINT");
        apply_endpoint_env_from_settings(
            &settings,
            "realtimeVoiceDestination",
            "AOKIE_REALTIME_VOICE_DESTINATION",
        );

        assert_eq!(
            std::env::var("AOKIE_AI_ENDPOINT").unwrap(),
            "http://127.0.0.1:8080/v1/chat/completions"
        );
        assert!(std::env::var("AOKIE_REALTIME_VOICE_DESTINATION").is_err());

        std::env::remove_var("AOKIE_AI_ENDPOINT");
        std::env::remove_var("AOKIE_REALTIME_VOICE_DESTINATION");
    }

    /// Aokie's own speech is gone. Its settings (engines, voices, speech
    /// endpoints), from an app or an older settings file, are accepted with
    /// any value and kept, but reach nothing: no env, no live reconfigure, no
    /// consent destination.
    #[test]
    fn own_speech_settings_are_kept_and_never_used() {
        let _guard = ENV_TEST_LOCK.lock().unwrap();
        let mut plugin = Plugin::ephemeral(true);
        let mut sink = VecSink::default();
        let old = json!({
            "ttsVoice": "vits-piper-en_GB-jenny_dioco-medium",
            "ttsEngine": "sherpa",
            "ttsModelDir": "/nowhere/at/all",
            "sttEndpoint": "http://169.254.7.9:9000/stt",
            "ttsEndpoint": {"not": "a url"},
        });
        let saved = plugin
            .dispatch_command("settings.set", &old, &mut sink)
            .unwrap();
        for (key, value) in old.as_object().unwrap() {
            assert_eq!(&saved["settings"][key], value, "{key} is kept as it was");
            for list in ["appliedLive", "appliesAtReconnect"] {
                assert!(
                    !saved[list].as_array().unwrap().contains(&json!(key)),
                    "{key} applies nowhere, so it is not in {list}"
                );
            }
        }
        assert!(!has_receptionist_config_key(old.as_object().unwrap()));
        for key in ["sttEndpoint", "ttsEndpoint"] {
            assert!(!CONSENT_DESTINATION_SETTING_KEYS.contains(&key));
        }
        for var in ["AOKIE_STT_ENDPOINT", "AOKIE_TTS_ENDPOINT", "AOKIE_TTS_ENGINE", "AOKIE_TTS_VOICE"] {
            assert!(std::env::var(var).is_err(), "{var} is not stamped");
        }

        // The live receptionist keys still reconfigure a running radio.
        let obj = json!({"persona": "Notes", "aiEndpoint": null})
            .as_object()
            .unwrap()
            .clone();
        assert!(has_receptionist_config_key(&obj));
        assert_eq!(
            endpoint_update(&obj, "aiEndpoint"),
            crate::radio::EndpointUpdate::Clear
        );
        let obj = json!({"mockCalls": true}).as_object().unwrap().clone();
        assert!(!has_receptionist_config_key(&obj));
    }

    #[test]
    fn phone_pairing_mocks_are_dev_only_and_stamped() {
        let mut plugin = Plugin::ephemeral(true); // dev mode: the explicit simulator
        let mut sink = VecSink::default();

        let data = plugin
            .dispatch_command("phone.status", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(data["paired"], json!(false));

        let data = plugin
            .dispatch_command("phone.startPairing", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(data["status"], json!("pairing"));
        assert_eq!(data["simulated"], json!(true));
        assert!(data["sessionId"].as_str().unwrap().starts_with("pair_"));
        let v = parse(&sink.lines[0]);
        assert_eq!(
            v["params"]["event"]["name"],
            json!(crate::contract::events::PHONE_PAIRING_STARTED)
        );
        assert_eq!(v["params"]["event"]["data"]["simulated"], json!(true));

        let data = plugin
            .dispatch_command("phone.stopPairing", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(data["stopped"], json!(true));

        let data = plugin
            .dispatch_command("phone.listPaired", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(data["devices"], json!([]));
    }

    #[test]
    fn phone_pairing_real_mode_without_radio_fails_typed() {
        // (settings.set refuses consentMode warn while a signing Desktop's key is in the
        // environment, which other tests set: they hold this lock)
        let _env = consent_env_lock();
        // FL-CONN-001 + AOK-BT-001: a real-mode plugin whose radio never started
        // must not report a pairing session the phone can never see, and neither
        // start nor stop pairing can silently succeed. consentMode=warn so the
        // radio outage (not the enforce-default consent denial) is under test.
        let mut plugin = Plugin::ephemeral(false);
        let mut sink = VecSink::default();
        plugin
            .dispatch_command("settings.set", &json!({"consentMode": "warn"}), &mut sink)
            .unwrap();

        let err = plugin
            .dispatch_command("phone.startPairing", &Value::Null, &mut sink)
            .unwrap_err();
        assert!(err.message.contains("radio is not running"));
        assert!(
            sink.lines.is_empty(),
            "no phone.pairing.started event for a dead radio"
        );

        // AOK-BT-001: stopPairing without a radio is a typed outage (was previously
        // a "nothing was stopped" FL-CONN-001 stub — now unified with the gate).
        let err = plugin
            .dispatch_command("phone.stopPairing", &Value::Null, &mut sink)
            .unwrap_err();
        assert!(err.message.contains("radio is not running"));

        // removePaired is likewise gated on a running radio.
        let err = plugin
            .dispatch_command(
                "phone.removePaired",
                &json!({"address": "00:11:22:33:44:55"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("radio is not running"));

        // phone.disconnect (remote reconnect/unstick) is gated the same way.
        let err = plugin
            .dispatch_command(
                "phone.disconnect",
                &json!({"address": "00:11:22:33:44:55"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("radio is not running"));

        // phone.connect (HARD-001 outbound reconnect) is gated the same way.
        let err = plugin
            .dispatch_command(
                "phone.connect",
                &json!({"address": "00:11:22:33:44:55"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("radio is not running"));

        // Reads stay honest: config-backed status still answers (source: config),
        // and reports the radio is not in a pairing window.
        let data = plugin
            .dispatch_command("phone.status", &Value::Null, &mut sink)
            .unwrap();
        assert_eq!(data["source"], json!("config"));
        assert_eq!(data["pairingOpen"], json!(false));

        // PAIR-001: confirmPairing is gated on a running radio too.
        let err = plugin
            .dispatch_command(
                "phone.confirmPairing",
                &json!({"address": "00:11:22:33:44:55", "accept": true}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("radio is not running"));
    }

    #[test]
    fn phone_confirm_pairing_dev_mode_has_nothing_pending_and_validates_payload() {
        // PAIR-001: dev mode never holds an SSP confirmation, so the command is
        // a typed failure — the UI can't "confirm" a phantom device. A missing
        // or non-boolean `accept` is rejected before any radio interaction.
        let mut plugin = Plugin::ephemeral(true);
        let mut sink = VecSink::default();

        let err = plugin
            .dispatch_command(
                "phone.confirmPairing",
                &json!({"address": "00:11:22:33:44:55", "accept": true}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("no pairing confirmation is pending"));

        let err = plugin
            .dispatch_command(
                "phone.confirmPairing",
                &json!({"address": "00:11:22:33:44:55"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("boolean `accept`"));

        let err = plugin
            .dispatch_command(
                "phone.confirmPairing",
                &json!({"address": "00:11:22:33:44:55", "accept": "yes"}),
                &mut sink,
            )
            .unwrap_err();
        assert!(err.message.contains("boolean `accept`"));
    }

    #[test]
    fn phone_start_pairing_rejects_unknown_fields_but_allows_seconds() {
        // AOK-BT-001: {seconds} is the only accepted field (clamped by the handler).
        let mut plugin = Plugin::ephemeral(true); // dev mode so no radio is required
        let mut sink = VecSink::default();

        // A stray field is refused by the allowlist.
        let err = plugin
            .dispatch_command("phone.startPairing", &json!({"forever": true}), &mut sink)
            .unwrap_err();
        assert!(err.message.contains("unknown payload field"));

        // {seconds} is accepted (dev mode returns the simulated stub).
        let data = plugin
            .dispatch_command("phone.startPairing", &json!({"seconds": 60}), &mut sink)
            .unwrap();
        assert_eq!(data["status"], json!("pairing"));
        assert_eq!(data["simulated"], json!(true));
    }
}

#[cfg(test)]
mod daily_use_tests {
    use super::daily_use;
    use crate::config::DialLedger;

    fn ledger(date: &str, count: u32) -> DialLedger {
        DialLedger { date: date.into(), count }
    }

    // Review 11: a date that went backwards gave a fresh allowance.
    #[test]
    fn the_cap_holds_when_the_local_date_goes_back_and_resets_when_it_passes() {
        assert_eq!(daily_use(None, "2026-11-04"), (0, "2026-11-04".into()));
        assert_eq!(daily_use(Some(&ledger("2026-11-04", 20)), "2026-11-04"), (20, "2026-11-04".into()));
        // The clock put back, or a time zone further west: still the ledger's day.
        assert_eq!(daily_use(Some(&ledger("2026-11-05", 20)), "2026-11-04"), (20, "2026-11-05".into()));
        // A new day.
        assert_eq!(daily_use(Some(&ledger("2026-11-03", 20)), "2026-11-04"), (0, "2026-11-04".into()));
        // More than a day ahead, or unreadable: not honoured.
        assert_eq!(daily_use(Some(&ledger("2027-01-01", 20)), "2026-11-04"), (0, "2026-11-04".into()));
        assert_eq!(daily_use(Some(&ledger("not a date", 20)), "2026-11-04"), (0, "2026-11-04".into()));
    }
}
