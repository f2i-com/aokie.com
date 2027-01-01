//! `RadioStatus` shared state plus the switchboard/diagnostic snapshot types.

#[allow(unused_imports)]
use super::*;

/// Live radio status, shared (via `Arc`) between the radio thread (writer)
/// and the main RPC thread (reader) so `phone.status` / `dongle.diagnostics`
/// answer without round-tripping the radio thread.
#[derive(Default)]
pub struct RadioStatus {
    pub initialized: AtomicBool,
    /// Set by the radio thread as the last thing it does, after its backend
    /// is gone. A backend closes its USB transport when it is dropped, and
    /// off Windows that is what hands the dongle back to the system's own
    /// Bluetooth driver: a shutdown waits for this there
    /// (`RadioHandle::wait_thread_finished`).
    pub thread_finished: AtomicBool,
    /// Counts the controller's `Initialized` reports (first open, a replug,
    /// a software reset), so `dongle.reset` can tell the controller came
    /// back rather than never left.
    pub dongle_ready_epoch: AtomicU64,
    pub connected: AtomicBool,
    /// A text has a phone to go to (`RadioBackend::texts_phone_known`): the
    /// connected phone on the dongle; on Windows' own stack the bonded phone,
    /// whose idle hands-free line Windows drops between calls (review 3 #10:
    /// sms.send was refused then). Refreshed every pass of the radio loop.
    pub texts_phone_known: AtomicBool,
    pub call_active: AtomicBool,
    pub local_address: Mutex<Option<String>>,
    pub connected_address: Mutex<Option<String>>,
    pub current_caller: Mutex<Option<String>>,
    /// The current call's id (the `call_…` correlation id every event for
    /// this call carries). Set the moment a call starts ringing, cleared on
    /// termination — this is what lets `call.current` recover a live call
    /// after a page refresh and lets call controls verify a `callId`.
    pub current_call_id: Mutex<Option<String>>,
    /// Identity of the most recently started outbound call. Compare it with
    /// current_call_id instead of keeping a bare direction flag, so a new
    /// incoming call cannot inherit the previous call's outbound state.
    /// Unlike pending_dial this stays available after the callee answers.
    pub outbound_call_id: Mutex<Option<String>>,
    /// The settings revision in effect (audit AOK-CONFIG-002): stamped by the
    /// connector at spawn and on every settings.set, embedded in call.ended
    /// so a call record identifies exactly which configuration it ran under.
    pub config_version: AtomicU64,
    /// ISO-8601 instant the current call started RINGING (not answered) —
    /// the Live Call screen's timer runs from here.
    pub call_started_at: Mutex<Option<String>>,
    /// The call left ringing for the owner (the allowed list, lapsed
    /// consent), and whether the owner took it on the phone, as they take any
    /// call they answer there (auto-answer off, or before Aokie answered):
    /// what `call.current` tells the Overview, to say whose call it is.
    /// Cleared when the owner hands it to the receptionist; read against the
    /// current call's id.
    pub left_to_owner: Mutex<Option<(String, bool)>>,
    /// Devices seen connected during this radio session (the durable link
    /// keys live in the aokie pairing store; this is the live view).
    pub paired: Mutex<Vec<PairedDevice>>,
    /// (A radio started again begins with what stopped the one before it, until its dongle opens.)
    /// Last fatal reason the radio reported (no dongle, driver not bound, â€¦).
    pub last_error: Mutex<Option<String>>,
    /// Speech results that arrived for a call that was no longer current and
    /// were DROPPED instead of being attributed to the wrong caller (audit
    /// C-05). Observable via dongle.diagnostics.
    pub stale_stt_results: AtomicU64,
    /// AOK-BT-001: a lock-free handle to the radio's pairing window, set once the
    /// radio starts. Lets `phone.status` report pairing state (remaining seconds)
    /// without round-tripping the radio thread. `None` until the radio is up.
    pub pairing_window: Mutex<Option<aokie_dongle::bluetooth::PairingWindow>>,
    /// PAIR-001: a lock-free handle to the held SSP numeric comparison, set
    /// once the radio starts. Lets `phone.status` surface {address,
    /// numericValue} for the operator confirm prompt without an RPC.
    pub pairing_confirm: Mutex<Option<aokie_dongle::bluetooth::PairingConfirmSlot>>,
    /// AOK-VOICE-001: the last KNOWN speech-to-text failure (missing/corrupt
    /// model, ORT DLL gone, engine load error). `None` = no known failure.
    /// Seeded by the startup asset preflight, updated by live engine loads.
    /// A set value degrades plugin.health and blocks auto-answer (a
    /// receptionist that can't hear must not answer).
    pub stt_error: Mutex<Option<String>>,
    /// AOK-VOICE-001: the last KNOWN text-to-speech failure — same lifecycle
    /// as `stt_error`, additionally updated by every live speech attempt
    /// (zero-audio outcome sets it, audible speech clears it). A set value
    /// degrades plugin.health and blocks auto-answer (never answer into
    /// silence).
    pub tts_error: Mutex<Option<String>>,
    /// PROC-001: the last KNOWN LLM-reachability failure. Only meaningful when
    /// the IN-PLUGIN agent owns replies (`aiReceptionist` on): a background
    /// probe re-checks the resolved endpoint (aiEndpoint / llama :8080 /
    /// ollama :11434) every ~30s so a dead brain is visible BEFORE a call,
    /// degrades plugin.health, and blocks auto-answer — a receptionist that
    /// can hear and speak but cannot think must not pick up.
    pub llm_error: Mutex<Option<String>>,
    /// Desktop-brokered Realtime voice diagnostics. `ready` is call-scoped:
    /// it becomes true only after Desktop has proven the configured upstream
    /// origin for the current ringing call, and returns false at its boundary.
    pub realtime_selected: AtomicBool,
    pub realtime_ready: AtomicBool,
    pub realtime_destination: Mutex<Option<String>>,
    pub realtime_error: Mutex<Option<String>>,
    /// The OAIY route may offer a call the tool `transfer_to_owner`: the host
    /// announced `ringPlan` at init (it answers `oaiy.ring.plan`, so the owner's
    /// ring policy exists) and at least one Companion device is approved. Set
    /// by the connector; read per call, together with the call's consent.
    pub transfer_ready: AtomicBool,
    /// When the consent grant the radio runs on expires, as Unix seconds (0:
    /// none, or its expiry does not decide). Set by the connector; the radio
    /// takes no new call past it (review 3 #6), whether or not anything asks
    /// the plugin, whose next command stops it between calls.
    pub consent_expires_at: std::sync::atomic::AtomicI64,
    /// VOICE-001: the measured TTS→STT loopback self-test outcome. `None` =
    /// still running (auto-answer stays blocked until it lands — never arm on
    /// unproven engines); populated with ok/failed + duration once done.
    /// Skip cases (HTTP endpoints, env override, non-voice build) record an
    /// ok report with the skip reason so arming isn't held hostage.
    pub self_test: Mutex<Option<VoiceSelfTest>>,
    /// Duplex/floor tuning counters (round 4, content-free): how often each
    /// full-duplex mechanism fired — observable via dongle.diagnostics so
    /// live behaviour is tuned from numbers, not vibes.
    pub early_stt_hits: AtomicU64,
    pub probes_sent: AtomicU64,
    pub probe_commands: AtomicU64,
    pub boundary_yields: AtomicU64,
    /// Clause-level replanning (guide §7): substantive overlap content cut a
    /// span MID-SENTENCE (policy-aware soft barge) instead of waiting for the
    /// sentence boundary.
    pub mid_span_yields: AtomicU64,
    /// FloorManager SHADOW (guide §7.1/P1-8): what the fused evidence-driven
    /// decision-maker WOULD have done, logged only — the live threshold paths
    /// keep the floor. Transition counts per severity + span-end divergences
    /// (shadow said cut/yield but the span played out, or vice versa) are the
    /// promote-or-tune signal.
    pub floor_shadow_cuts: AtomicU64,
    pub floor_shadow_yields: AtomicU64,
    pub floor_shadow_ducks: AtomicU64,
    pub floor_shadow_divergences: AtomicU64,
    /// Speculative reply generation (guide phase 5): starts from a STABLE
    /// live-STT hypothesis while the caller is still speaking; kept when the
    /// final turn matched, cancelled (wasted) when it diverged.
    pub spec_llm_started: AtomicU64,
    pub spec_llm_kept: AtomicU64,
    pub spec_llm_wasted: AtomicU64,
    /// Phase-0 observability: run_loop liveness breadcrumbs — the iteration
    /// counter and the coarse phase the loop last entered (see
    /// [`loop_phase`]). The watchdog thread reports a stalled loop WITH its
    /// phase, so a live hang names its own location instead of needing a
    /// debugger on a production box.
    pub loop_beat: AtomicU64,
    pub loop_phase: std::sync::atomic::AtomicU8,
    pub gap_yields: AtomicU64,
    pub semantic_cuts: AtomicU64,
    pub barge_cuts: AtomicU64,
    /// §9.2 within-call staleness: the turn number of the NEWEST caller turn
    /// emitted for the current call (0 = none yet / call boundary). The
    /// connector validates `call.operatorSpeak`'s optional `inResponseTo`
    /// against this — a flow reply to an older turn gets a typed
    /// `stale_turn` instead of speaking into a conversation that moved on.
    pub last_caller_turn: AtomicU32,
    /// AOK-CTRL-001: whether the RUNNING radio's in-plugin agent owns replies
    /// (the env snapshot the radio actually started with, not the settings bag
    /// which may have changed since). The connector refuses `call.operatorSpeak`
    /// against this — the radio would silently drop it anyway (double-responder
    /// guard), and an accepted-then-dropped command is a lie.
    pub agent_enabled: AtomicBool,
    /// Phase 1 abuse auto-block hand-off: numbers the radio thread already
    /// blocked LIVE (policy + env) that still need persisting into the
    /// `blockedNumbers` setting. The connector drains this on every command
    /// dispatch (the desktop's health poll bounds the lag) — the radio never
    /// touches the settings store itself.
    pub pending_blocked_numbers: Mutex<Vec<String>>,
    /// Phase 2: the outbound dial in flight (set at ATD, cleared when its
    /// call goes ACTIVE). Lets the event mapper attach a late
    /// OutgoingDialing to the REAL dial (agent-owned, original call id) and
    /// refuse a stale CallTerminated that would otherwise kill the fresh
    /// attempt (live incident 2026-07-14: a held verdict from the
    /// just-missed inbound ring discharged 100ms after ATD — the callee
    /// answered a silent observed session while a spurious failed
    /// call.ended fired the apology-SMS flow).
    pub pending_dial: Mutex<Option<PendingDial>>,
    /// Phase 4 (observe-only): waiting episodes seen this radio session —
    /// dongle.diagnostics visibility for the live capability soak.
    pub call_waiting_episodes: AtomicU64,
    /// The call id whose CURRENT waiting episode already emitted
    /// `aokie.call.waiting` (one durable event per episode; cleared when
    /// the episode ends so a later second knock on the same call
    /// re-announces).
    pub call_waiting_announced: Mutex<Option<String>>,
    /// Last `callheld` indicator state (0 none / 1 held+active / 2 held
    /// only) — diagnostics only, nothing consumes it yet.
    pub call_held_state: AtomicU64,
    /// Phase 4 observe topology: the most recent AT+CLCC snapshot (one
    /// rendered line per current call) + when its burst started. Entries
    /// arriving within a short window belong to one response burst; a
    /// later entry starts a fresh snapshot. Bounded (a phone has at most a
    /// handful of concurrent legs). Exposed via dongle.diagnostics so a
    /// knock's topology is verifiable AFTER the log ring wraps.
    pub clcc_snapshot: Mutex<Option<(std::time::Instant, Vec<String>)>>,
    /// Structured twin of `clcc_snapshot` (same burst rules): the
    /// verified-swap machinery matches leg status/numbers programmatically
    /// against exactly the burst a post-CHLD `AT+CLCC` produced, instead of
    /// assuming a toggle took.
    pub clcc_calls: Mutex<Option<(std::time::Instant, Vec<ClccLeg>)>>,
    /// Phase 4 switchboard mirrors (connector-readable): the WAITING caller
    /// (identity minted at the knock — `call.activate`'s target before any
    /// session exists) and the PARKED caller (their real session + voice
    /// context live as radio-loop locals; this is the reporting/validation
    /// view). Max one of each in v1 — plain CHLD=2 is ambiguous with more.
    pub waiting_call: Mutex<Option<SwitchboardLeg>>,
    pub parked_call: Mutex<Option<SwitchboardLeg>>,
    /// Bumped on every topology change (knock start/end, park, restore,
    /// promotion) — `call.activate`'s optimistic-concurrency token.
    pub switchboard_revision: AtomicU64,
    /// A CHLD switch we sent that hasn't settled (label + when sent). One
    /// at a time; doubles as the suppression window for callheld-edge
    /// attribution (our own swap produces expected transitions).
    pub switch_in_flight: Mutex<Option<(String, std::time::Instant)>>,
    /// Waiting episodes that just ended, pending give-up classification
    /// (leg, when it ended, tracker generation at that moment). A QUEUE
    /// (bounded 8): during one long call several different callers can
    /// knock and give up in turn — EVERY unclaimed one becomes an honest
    /// MISSED `call.ended` under its waitingCallId so the missed-call
    /// flows queue a ring-back for each (user request 2026-07-15: multiple
    /// missed calls must all be called back, one after the other). Claimed
    /// entries (accepted under their minted id, or promoted under a fresh
    /// id with the same number) are dropped silently.
    pub gave_up_knock: Mutex<Vec<(SwitchboardLeg, std::time::Instant, u64)>>,
    /// The call the phone link took down with it (review 1 #4): whether the
    /// receptionist ran it, and when. A reconnect that finds a call still up
    /// on the phone (`CallActiveAtConnect`) gives it back to the receptionist
    /// only when it was hers and recent; any other call found up is the
    /// owner's, observed and never greeted into.
    pub lost_with_link: Mutex<Option<(bool, std::time::Instant)>>,
    /// The receptionist's call the phone link took down with it: its id and
    /// caller's number, for the call that takes it up again after the
    /// reconnect (`CallSession::resumes`, review 3 #35).
    pub lost_call: Mutex<Option<(String, Option<String>)>>,
    /// The texts handed to this radio that have no outcome yet, by message
    /// id, each with its attempt (review 4 #4, #17). A retry under the id
    /// while one is on its way is answered as a duplicate: not sent, and not
    /// counted against the daily cap. The attempt keys the text's definite
    /// failure (`aokie:<messageId>:sms.failed.<attempt>:v1`), so a text that
    /// failed for certain can be sent again under its id, and fail again.
    pub texts_in_flight: Mutex<std::collections::HashMap<String, String>>,
}

impl RadioStatus {
    /// Whether the consent grant the radio runs on has expired
    /// (`consent_expires_at`).
    pub fn consent_expired(&self) -> bool {
        let expires = self.consent_expires_at.load(Ordering::Relaxed);
        expires != 0 && chrono::Utc::now().timestamp() >= expires
    }

    /// The owner answered `call_id` on the phone (`CallSession::owner_took`):
    /// `left_to_owner` says "taken" for it, whether it was left ringing for
    /// them or just not answered here. Only that was said for a call left
    /// ringing, and the Overview called an ordinary call the owner picked up
    /// the receptionist's. True the first time, for the log.
    pub fn note_owner_took(&self, call_id: &str) -> bool {
        let mut left = self.left_to_owner.lock().unwrap();
        if left.as_ref().is_some_and(|(id, took)| id == call_id && *took) {
            return false;
        }
        *left = Some((call_id.to_string(), true));
        true
    }
}

/// One non-foreground switchboard leg (waiting or parked) — see
/// [`RadioStatus::waiting_call`].
#[derive(Debug, Clone)]
pub struct SwitchboardLeg {
    pub call_id: String,
    /// "" when the network withheld the number.
    pub from: String,
    pub since_iso: String,
}

/// One structured `+CLCC:` leg — see [`RadioStatus::clcc_calls`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClccLeg {
    pub index: u8,
    /// 0 active / 1 held / 2 dialing / 3 alerting / 4 incoming / 5 waiting.
    pub status: u8,
    pub number: Option<String>,
}

/// See [`RadioStatus::pending_dial`].
pub struct PendingDial {
    pub call_id: String,
    pub number: String,
    pub at: std::time::Instant,
}

/// VOICE-001: one loopback self-test outcome (always compiled — non-voice
/// builds just never populate it with a real run).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceSelfTest {
    pub ok: bool,
    /// ISO-8601 completion instant.
    pub at: String,
    /// Wall-clock cost of the whole loopback (engine loads + inference).
    pub duration_ms: u64,
    /// What was heard / why it failed / why it was skipped.
    pub detail: String,
}
