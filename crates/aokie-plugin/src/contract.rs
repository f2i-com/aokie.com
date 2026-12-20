//! The canonical aokie connector contract — the ONE in-repo source of
//! truth for event names, command names, and connector error codes
//! (AOKIE_PLUGIN_CONTRACT.md; audit INT-001).
//!
//! Every emit site in this crate MUST use the `events::*` constants —
//! never a raw `"aokie.*"` string literal — and `manifest.json` must
//! declare exactly [`events::ALL`] and [`commands::ALL`]. Both rules
//! are enforced by the tests at the bottom of this file, so an event
//! added at an emit site but missing from the manifest (which Desktop
//! would silently drop — audit C-03) fails `cargo test` instead of
//! failing on a live call.
//!
//! The FormLogic Desktop repo bundles a byte-for-byte copy of
//! `manifest.json` (`resources/plugins/aokie/manifest.json`) and the
//! pack's flow event catalog mirrors `events::ALL`; when this file
//! changes, ship those in the same change set.

/// Event names the plugin may emit (`DesktopEvent.name`).
pub mod events {
    // ── Dongle lifecycle ────────────────────────────────────────────
    pub const DONGLE_DETECTED: &str = "aokie.dongle.detected";
    pub const DONGLE_DRIVER_REQUIRED: &str = "aokie.dongle.driver_required";
    pub const DONGLE_READY: &str = "aokie.dongle.ready";
    pub const DONGLE_ERROR: &str = "aokie.dongle.error";
    // ── Phone link ──────────────────────────────────────────────────
    pub const PHONE_PAIRING_STARTED: &str = "aokie.phone.pairing_started";
    /// PAIR-001: SSP numeric comparison held for the operator — payload
    /// carries {address, numericValue}; answered via `phone.confirmPairing`.
    pub const PHONE_PAIRING_CONFIRM_REQUIRED: &str = "aokie.phone.pairing_confirm_required";
    pub const PHONE_PAIRED: &str = "aokie.phone.paired";
    pub const PHONE_CONNECTED: &str = "aokie.phone.connected";
    pub const PHONE_DISCONNECTED: &str = "aokie.phone.disconnected";
    // ── Call lifecycle ──────────────────────────────────────────────
    pub const CALL_INCOMING: &str = "aokie.call.incoming";
    pub const CALL_RINGING: &str = "aokie.call.ringing";
    pub const CALL_ANSWERED: &str = "aokie.call.answered";
    /// The caller's number the moment it is KNOWN — {callId, from, at}. With
    /// instant auto-answer the ringing-phase +CLIP usually loses the race, so
    /// `call.incoming` often carries `from: ""`; the AT+CLCC rescue delivers
    /// the number ~1s after answer and this event announces it (once per
    /// call) so flows can personalize the live call — e.g. match the caller
    /// against a Customers form and greet them by name.
    pub const CALL_CALLER_ID: &str = "aokie.call.caller_id";
    pub const CALL_REJECTED: &str = "aokie.call.rejected";
    pub const CALL_AUDIO_CONNECTED: &str = "aokie.call.audio.connected";
    pub const CALL_AUDIO_DISCONNECTED: &str = "aokie.call.audio.disconnected";
    pub const CALL_TURN_PARTIAL: &str = "aokie.call.turn.partial";
    pub const CALL_TURN_FINAL: &str = "aokie.call.turn.final";
    /// Optional audio-model transcript correction for an ALREADY-EMITTED
    /// caller turn — {callId, turn, text, sttText, at}. Emitted when
    /// `audioTranscript` is on: a small detached request asks the
    /// audio-capable model to correct the on-device STT
    /// from the turn's actual audio. `turn` names the turn.final it
    /// corrects; consumers UPDATE that record (never mint a new turn), and
    /// it must never be treated as a fresh caller turn (no replies).
    pub const CALL_TURN_CORRECTED: &str = "aokie.call.turn.corrected";
    /// Additive terminal transcript barrier. `call.ended` remains immediate;
    /// this event follows only after every detached correction for the call
    /// has completed, or after the bounded correction deadline. It repeats
    /// the ended payload and adds `{transcriptSettledAt,
    /// transcriptCorrectionTimedOut}` so transcript-consuming background
    /// flows can run once without racing a late correction.
    pub const CALL_TRANSCRIPT_SETTLED: &str = "aokie.call.transcript.settled";
    pub const CALL_ENDED: &str = "aokie.call.ended";
    /// Redacted durable typed-help lifecycle records. The request event is
    /// `{requestId, callId, outcome:"requested", urgency:"normal", at}`.
    /// The resolution event has outcome `answered|expired` and adds only the
    /// authenticated `responderDeviceId` for `answered`. Question, context,
    /// answer and transcript content are deliberately never event payloads.
    pub const CALL_ASSISTANCE_REQUESTED: &str = "aokie.call.assistance.requested";
    pub const CALL_ASSISTANCE_RESOLVED: &str = "aokie.call.assistance.resolved";
    /// Phase 4 call-waiting episode — {callId, from, waitingCallId, at}.
    /// `callId` is the ACTIVE foreground call and `waitingCallId` is the
    /// stable identity accepted by `call.activate`; `from` is empty when the
    /// network withheld it. Emitted once per negotiated waiting episode.
    /// Operator switchboard and optional auto-hold policy may later accept or
    /// queue the leg. If it remains unclaimed and gives up, the same stable ID
    /// receives an honest missed/gave_up_waiting terminal event; promotion to
    /// a normal incoming ring occurs only when no parked caller would be
    /// queue-jumped.
    pub const CALL_WAITING: &str = "aokie.call.waiting";
    /// Phase 2 (outbound calling): an OUTBOUND call attempt started —
    /// {callId, to, purpose?, at}. The rest of the outbound lifecycle rides
    /// the EXISTING family with the same callId (`call.ringing` = remote
    /// alerting, `call.answered` = remote pickup, `call.ended` with outcome
    /// completed / no_answer / failed + `direction: "outbound"`), so per-call
    /// serial queues, transcripts, captions and summary flows all just work.
    pub const CALL_OUTBOUND_DIALING: &str = "aokie.call.outbound.dialing";
    /// A caller-approved new appointment REQUEST captured during the exact
    /// live call — {requestId, callId, from, callerName, service, date, time,
    /// agreementTurn, at}. The plugin never writes business records itself;
    /// the pack's deterministic apply binding validates and idempotently
    /// creates the requested appointment/follow-up. This is never proof that
    /// staff confirmed the booking.
    pub const APPOINTMENT_REQUESTED: &str = "aokie.appointment.requested";
    /// Live query only. Never replay a stale reservation on reconnect.
    pub const DOG_WALK_REQUEST: &str = "aokie.dogWalk.request";
    pub const SLOT_REQUEST: &str = "aokie.slot.request";
    // ── SMS ─────────────────────────────────────────────────────────
    pub const SMS_RECEIVED: &str = "aokie.sms.received";
    pub const SMS_SENT: &str = "aokie.sms.sent";
    pub const SMS_FAILED: &str = "aokie.sms.failed";
    // ── Manager line (Phase 3) ──────────────────────────────────────
    /// A PIN-VERIFIED manager change, validated and composed by the
    /// manager-action-plan flow — {callId, summary, hasUpdate, updateId,
    /// update, at}. The manager-action-apply binding performs the record
    /// write; the plugin only emits this AFTER the spoken PIN verified
    /// (deterministic digit comparison — never the model).
    pub const MANAGER_ACTION: &str = "aokie.manager.action";
    // ── Hardware ────────────────────────────────────────────────────
    pub const HARDWARE_ERROR: &str = "aokie.hardware.error";

    /// Every event this plugin may emit — MUST equal `manifest.json`'s
    /// `events` array (order-insensitive; the test below enforces it).
    pub const ALL: &[&str] = &[
        DONGLE_DETECTED,
        DONGLE_DRIVER_REQUIRED,
        DONGLE_READY,
        DONGLE_ERROR,
        PHONE_PAIRING_STARTED,
        PHONE_PAIRING_CONFIRM_REQUIRED,
        PHONE_PAIRED,
        PHONE_CONNECTED,
        PHONE_DISCONNECTED,
        CALL_INCOMING,
        CALL_RINGING,
        CALL_ANSWERED,
        CALL_CALLER_ID,
        CALL_REJECTED,
        CALL_AUDIO_CONNECTED,
        CALL_AUDIO_DISCONNECTED,
        CALL_TURN_PARTIAL,
        CALL_TURN_FINAL,
        CALL_TURN_CORRECTED,
        CALL_TRANSCRIPT_SETTLED,
        CALL_ENDED,
        CALL_ASSISTANCE_REQUESTED,
        CALL_ASSISTANCE_RESOLVED,
        CALL_WAITING,
        CALL_OUTBOUND_DIALING,
        APPOINTMENT_REQUESTED,
        DOG_WALK_REQUEST,
        SLOT_REQUEST,
        SMS_RECEIVED,
        SMS_SENT,
        SMS_FAILED,
        MANAGER_ACTION,
        HARDWARE_ERROR,
    ];

    /// Declared events with no live emit site yet (kept declared because
    /// pack flow bindings / the mock surface may reference them; audited
    /// so a "declared but never emitted" drift is deliberate, not silent):
    /// `driver_required`, `dongle.error`, `phone.paired`, `turn.partial`
    /// — see AOKIE_PLUGIN_CONTRACT.md §events. (`sms.failed` gained its
    /// live emit site 2026-07-13: the radio surfaces abandoned outbound
    /// SMS sends instead of dropping them silently.)
    pub const DECLARED_NOT_YET_EMITTED: &[&str] = &[
        DONGLE_DRIVER_REQUIRED,
        DONGLE_ERROR,
        PHONE_PAIRED,
        CALL_TURN_PARTIAL,
    ];
}

/// Connector command names (`connector.request` `command` field).
pub mod commands {
    /// Host-internal Companion media adapter commands. They are deliberately
    /// not advertised as Flow/pack capabilities: the Desktop maps only
    /// authenticated gateway signalling and leases onto this surface, and
    /// raw audio is never representable here.
    pub const PRIVATE_COMPANION_MEDIA: &[&str] = &[
        "_companion.media.snapshot",
        "_companion.media.offer",
        "_companion.media.ice",
        "_companion.media.takeover",
        "_companion.media.renew",
        "_companion.media.revoke",
        "_companion.media.close",
        "_companion.media.events",
    ];

    /// Every command the dispatcher implements — MUST equal
    /// `manifest.json`'s `connectors[0].commands` (test-enforced).
    pub const ALL: &[&str] = &[
        "dongle.list",
        "dongle.getPreferred",
        "dongle.setPreferred",
        "dongle.installDriver",
        "dongle.restoreDriver",
        "dongle.removeCerts",
        "dongle.diagnostics",
        "dongle.reset",
        "phone.status",
        "phone.startPairing",
        "phone.stopPairing",
        "phone.confirmPairing",
        "phone.listPaired",
        "phone.removePaired",
        "phone.disconnect",
        "phone.connect",
        "call.current",
        "call.switchboard",
        "call.activate",
        "call.answer",
        "call.reject",
        "call.hangup",
        "call.operatorSpeak",
        "call.configureAgent",
        "call.dogWalkResult",
        "call.slotResult",
        "call.dial",
        "sms.threads",
        "sms.thread",
        "sms.send",
        "settings.get",
        "settings.set",
        "outbox.redrive",
        "consent.get",
        "consent.set",
        "consent.revoke",
    ];

    /// `dongle.reset`'s refusal (typed `command_failed`) while a call is
    /// ringing or active: the reset drops the link and with it the call.
    pub const DONGLE_RESET_DURING_CALL: &str =
        "a call is in progress: reset the dongle after it ends";
}

/// Typed connector error codes (`error.data.code`).
pub mod errors {
    pub const COMMAND_FAILED: &str = "command_failed";
    pub const CONNECTOR_MISSING: &str = "connector_missing";
    /// A call-control command named a `callId` that is not the plugin's
    /// current call (stale browser tab / raced lifecycle) — the phone
    /// state was NOT touched (audit C-01).
    pub const STALE_CALL: &str = "stale_call";
    /// §9.2 within-call staleness: the speech named the caller turn it
    /// answers (`inResponseTo`), but a NEWER caller turn exists — the
    /// conversation moved on. The reply was NOT spoken. Callers must treat
    /// this as a benign skip, never as a failure that triggers fallback
    /// speech (that would speak ANOTHER stale answer).
    pub const STALE_TURN: &str = "stale_turn";
}

/// Canonical `call.current` / event call states (audit C-02): the ONLY
/// values the `state` field may carry, shared by the real radio path,
/// the plugin mock, the browser mock, and the Live Call screen.
pub mod call_state {
    pub const RINGING: &str = "ringing";
    pub const ACTIVE: &str = "active";
    pub const ENDED: &str = "ended";
}

/// The default in-plugin voice-agent persona (audit CROSS-SCHEMA-001). Lives
/// in the always-compiled contract module — NOT behind the voice cfg — so
/// both the radio's agent and the shared cross-repo fixture
/// (`docs/contracts/aokie-persona.v1.json`, byte-identical in the FormLogic
/// repo where the pack's DEFAULT_PERSONA is locked to it) resolve to ONE
/// source. The in-plugin agent and the flow-based reply path can never drift.
///
/// It is business context only, the default for an install with no saved
/// `persona`. The agent that reads it brings its own rules: on the OAIY route
/// OAIY's call agent (for which this is "the receptionist brief"), and
/// elsewhere Aokie's own speech-style, booking and grounding instructions.
/// So it gives the agent no name, no sentence limits and no stock phrases.
pub const DEFAULT_AGENT_PERSONA: &str = "A small business answers this phone. People call to ask a \
question, to book a time, or to leave a message for the team. Bookings made on a call are requests: \
someone from the team confirms each one with the caller afterwards. When someone needs a call back, \
the team needs their name, what it is about, and a good number and time to reach them.";

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::Value;

    /// Audit CROSS-SCHEMA-001: the default persona matches the shared
    /// cross-repo fixture (byte-identical copy in the FormLogic repo, where
    /// the pack's DEFAULT_PERSONA is locked to it). Drift in either repo
    /// fails its own CI — the voice agent and the flow reply path stay one
    /// voice. Also guards against the mojibake em-dash this fixture fixed.
    #[test]
    fn persona_matches_the_shared_fixture() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../docs/contracts/aokie-persona.v1.json"
        ))
        .expect("persona fixture parses");
        assert_eq!(fixture["personaVersion"], 1);
        assert_eq!(
            fixture["persona"].as_str().expect("persona string"),
            super::DEFAULT_AGENT_PERSONA,
            "DEFAULT_AGENT_PERSONA drifted from the shared persona fixture"
        );
        assert!(
            !super::DEFAULT_AGENT_PERSONA.contains('\u{00e2}'),
            "persona contains a mojibake byte"
        );
    }

    /// Audit CROSS-COMPAT-001: the shared cross-repo contract fixture. A
    /// byte-identical copy lives in the FormLogic repo, test-locked there
    /// against the bundled manifest, flowEventCatalog and error codes —
    /// changing the contract is a coordinated two-repo PR set by design.
    #[test]
    fn cross_repo_contract_fixture_matches_this_contract() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../docs/contracts/aokie-connector-contract.v1.json"
        ))
        .expect("contract fixture parses");
        let arr = |key: &str| -> Vec<String> {
            fixture[key]
                .as_array()
                .unwrap_or_else(|| panic!("fixture {key} is an array"))
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(
            arr("events"),
            super::events::ALL,
            "fixture events drifted from contract.rs"
        );
        assert_eq!(
            arr("commands"),
            super::commands::ALL,
            "fixture commands drifted from contract.rs"
        );
        assert_eq!(
            arr("errors"),
            [
                super::errors::COMMAND_FAILED,
                super::errors::CONNECTOR_MISSING,
                super::errors::STALE_CALL,
                super::errors::STALE_TURN,
            ],
            "fixture errors drifted"
        );
        assert_eq!(
            arr("callStates"),
            [
                super::call_state::RINGING,
                super::call_state::ACTIVE,
                super::call_state::ENDED
            ],
            "fixture call states drifted"
        );
        assert_eq!(
            fixture["pluginApiVersion"],
            manifest()["pluginApiVersion"],
            "pluginApiVersion drifted"
        );
    }

    fn manifest() -> Value {
        serde_json::from_str(include_str!("../manifest.json")).expect("manifest.json parses")
    }

    fn string_set(v: &Value) -> BTreeSet<&str> {
        v.as_array()
            .expect("array")
            .iter()
            .map(|e| e.as_str().expect("string entry"))
            .collect()
    }

    /// INT-001/C-03 drift gate: the manifest declares exactly the events
    /// the contract knows. An event emitted under a name Desktop filters
    /// out can no longer ship.
    #[test]
    fn manifest_events_match_the_contract() {
        let m = manifest();
        let declared = string_set(&m["events"]);
        let ours: BTreeSet<&str> = super::events::ALL.iter().copied().collect();
        assert_eq!(
            declared, ours,
            "manifest.json events must equal contract::events::ALL"
        );
        assert_eq!(super::events::ALL.len(), declared.len(), "no duplicates");
    }

    /// The manifest's command list is exactly the contract's, and every
    /// command is capability-covered 1:1 (`connector.aokie.<command>`).
    #[test]
    fn manifest_commands_match_the_contract() {
        let m = manifest();
        let declared = string_set(&m["connectors"][0]["commands"]);
        let ours: BTreeSet<&str> = super::commands::ALL.iter().copied().collect();
        assert_eq!(
            declared, ours,
            "manifest.json connector commands must equal contract::commands::ALL"
        );
        let capabilities = string_set(&m["capabilities"]);
        for cmd in super::commands::ALL {
            let cap = format!("connector.aokie.{cmd}");
            assert!(
                capabilities.contains(cap.as_str()),
                "command {cmd} has no capability {cap}"
            );
        }
    }

    /// Emit sites must use the contract constants: no quoted `"aokie.*"`
    /// literal may appear anywhere in the event-emitting modules (source
    /// scan, tests included). New events start HERE, get declared in the
    /// manifest, and only then get an emit site.
    #[test]
    fn no_raw_event_literals_outside_the_contract() {
        let mut sources: Vec<(String, String)> = vec![
            ("connector.rs".into(), include_str!("connector.rs").into()),
            (
                "event_bridge.rs".into(),
                include_str!("event_bridge.rs").into(),
            ),
        ];
        // The radio module is a folder of submodules: scan every file in it so
        // a future submodule can never fall outside this guarantee.
        let radio_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/radio");
        for entry in std::fs::read_dir(&radio_dir).expect("read src/radio") {
            let path = entry.expect("src/radio entry").path();
            if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                let name = format!("radio/{}", path.file_name().unwrap().to_string_lossy());
                sources.push((name, std::fs::read_to_string(&path).expect("read radio source")));
            }
        }
        assert!(
            sources.len() > 20,
            "expected the split radio/ submodules in the scan set, found {} files",
            sources.len() - 2
        );
        for (file, src) in sources {
            // Line endings folded, like every source scan: a checkout with
            // core.autocrlf and one without must count the same.
            let src = src.replace("\r\n", "\n");
            let raw = src.matches("\"aokie.").count();
            assert_eq!(
                raw, 0,
                "{file} contains {raw} raw \"aokie.*\" string literal(s) — use crate::contract::events::* instead"
            );
        }
    }

    /// Second review F8. The tests that scan Rust sources read them as a checkout
    /// left them, and a checkout with core.autocrlf=true (this machine) has CRLF
    /// where the sources say LF. Every scan folds line endings, and the repository
    /// also says Rust sources are checked out with LF, so a fresh checkout is LF
    /// whatever the machine's setting.
    #[test]
    fn rust_sources_are_checked_out_with_lf_and_the_scans_fold_line_endings() {
        let attributes = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.gitattributes"),
        )
        .expect("the repository's .gitattributes");
        let attributes = attributes.replace("\r\n", "\n");
        assert!(
            attributes.lines().any(|line| line.trim() == "*.rs text eol=lf"),
            "Rust sources must be forced to LF in .gitattributes"
        );
        assert!(
            attributes.lines().any(|line| line.trim() == "*.sh text eol=lf"),
            "the shell scripts rule that was already there stays"
        );
    }

    #[test]
    fn declared_not_yet_emitted_is_a_subset_of_all() {
        for e in super::events::DECLARED_NOT_YET_EMITTED {
            assert!(super::events::ALL.contains(e), "{e} missing from ALL");
        }
    }
}
