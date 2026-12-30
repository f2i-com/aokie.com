//! `CallVoiceContext`: the per-call conversational state bundle.

#[allow(unused_imports)]
use super::*;

#[cfg(aokie_radio)]
pub(super) struct CallVoiceContext {
    /// Pin on first use, since the idle context can wait overnight for a call.
    #[cfg(feature = "voice")]
    calendar_day: std::sync::OnceLock<chrono::NaiveDate>,
    /// Volatile realtime captions lane (guide §9.2) — one per call epoch;
    /// `None` until the call id is known.
    pub(super) rt_lane: Option<crate::realtime::RealtimeLane>,
    /// [[WAIT]] streak breaker (live call 5824f759): at most ONE
    /// consecutive accepted WAIT.
    pub(super) consecutive_waits: u32,
    /// Post-hangup ghost-turn latch (live call 2f668ad4): once the agent
    /// finalizes the call, late turns are recorded but never answered.
    pub(super) agent_hung_up: bool,
    /// The previous caller turn's text: an explicit 'look it up' usually
    /// names its subject one turn earlier.
    pub(super) prev_caller_text: String,
    /// Conversation history for the agent (OpenAI chat messages).
    #[cfg(feature = "voice")]
    pub(super) history: Vec<serde_json::Value>,
    /// Monotonic transcript turn index (caller + bot share one sequence),
    /// 1-based to match the simulated-call convention.
    #[cfg(feature = "voice")]
    pub(super) turn_index: u32,
    /// Caller turn held open across STT utterances (audit AK-008).
    #[cfg(feature = "voice")]
    pub(super) pending_turn: Option<PendingTurn>,
    #[cfg(feature = "voice")]
    pub(super) capture_activity: super::capture_activity::CaptureActivity,
    #[cfg(feature = "voice")]
    pub(super) last_acknowledgement: std::time::Instant,
    /// Phase 3: the per-call manager PIN gate.
    #[cfg(feature = "voice")]
    pub(super) manager_gate: ManagerGate,
    /// §9.3 call-scoped agent overlay (persona/greeting bound to ONE call).
    #[cfg(feature = "voice")]
    pub(super) call_agent_overlay: Option<CallAgentOverlay>,
    /// The `call.dial` purpose and opening line of an agent-placed call.
    #[cfg(feature = "voice")]
    pub(super) outbound_intent: Option<OutboundIntent>,
    /// Call-local speaking pace, mutated live by "slower"/"faster".
    #[cfg(feature = "voice")]
    pub(super) pace: crate::speech_plan::PaceState,
    /// Duplex floor state (PausedByCaller = intentional silence).
    #[cfg(feature = "voice")]
    pub(super) dialogue: crate::duplex::DialogueState,
    /// AOK-CTRL-001 max-silence watchdog (armed by the greeting).
    #[cfg(feature = "voice")]
    pub(super) silence_timer: Option<SilenceTimer>,
    /// Aokie's last spoken line — the self-echo guard's reference.
    #[cfg(feature = "voice")]
    pub(super) last_bot_reply: String,
    /// The last bot line as clean SPEAKABLE text ("repeat that" replays it).
    #[cfg(feature = "voice")]
    pub(super) last_bot_speech: String,
    /// The nudge: an interrupted reply's UNSPOKEN tail, consumed by exactly
    /// one next generation.
    #[cfg(feature = "voice")]
    pub(super) last_cut_context: Option<String>,
    /// Split-utterance continuity: previous turn's audio + draft + flush
    /// instant (audioTranscript correction requests prepend it).
    #[cfg(feature = "voice")]
    pub(super) prev_heard: Option<(Vec<i16>, String, std::time::Instant)>,
    /// The current turn's OWN paired audio (sendAudio reply attach +
    /// audioTranscript correction source).
    #[cfg(feature = "voice")]
    pub(super) last_turn_audio: Vec<i16>,
    /// One volatile typed-help request for this exact caller/fence. It is
    /// parked with the caller context and destroyed at the call boundary.
    #[cfg(feature = "voice")]
    pub(super) pending_assistance: Option<PendingAssistanceCall>,
    /// This call's transfers to the owner on the OAIY route (`transfer_v1`).
    /// It lives here, not in the realtime lane: the lane's session stops the
    /// moment an owner endpoint takes the caller, but the request must stay
    /// open in the mailbox until the takeover is proved.
    #[cfg(feature = "voice")]
    pub(super) transfer: crate::transfer::call::TransferCall,
    #[cfg(feature = "voice")]
    pub(super) queued_appointments: Vec<String>,
    /// What the fresh session for this call is told of it after OAIY's
    /// stream dropped under it (review 3 #13): what was said, what was
    /// already requested, and whether the call was being finished. The
    /// session that took over had no memory of the call.
    #[cfg(feature = "voice")]
    pub(super) reconnect_note: Option<ReconnectNote>,
    /// The caller was assigned the Desktop Realtime responder. This travels
    /// with a parked caller even though its WebSocket never does: a restore
    /// therefore creates a fresh, call-fenced session instead of silently
    /// falling into the local legacy pipeline.
    #[cfg(feature = "voice")]
    pub(super) desktop_realtime_responder: bool,
}

#[cfg(aokie_radio)]
impl CallVoiceContext {
    #[cfg(feature = "voice")]
    pub(super) fn today(&self) -> chrono::NaiveDate {
        *self.calendar_day.get_or_init(|| chrono::Local::now().date_naive())
    }

    /// A brand-new caller's context — the same values every field was
    /// individually reset to at the old per-call boundary.
    pub(super) fn fresh(rt_lane: Option<crate::realtime::RealtimeLane>) -> Self {
        Self {
            rt_lane,
            #[cfg(feature = "voice")]
            calendar_day: std::sync::OnceLock::new(),
            consecutive_waits: 0,
            agent_hung_up: false,
            prev_caller_text: String::new(),
            #[cfg(feature = "voice")]
            history: Vec::new(),
            #[cfg(feature = "voice")]
            turn_index: 1,
            #[cfg(feature = "voice")]
            pending_turn: None,
            #[cfg(feature = "voice")]
            capture_activity: super::capture_activity::CaptureActivity::default(),
            #[cfg(feature = "voice")]
            last_acknowledgement: std::time::Instant::now(),
            #[cfg(feature = "voice")]
            manager_gate: ManagerGate::default(),
            #[cfg(feature = "voice")]
            call_agent_overlay: None,
            #[cfg(feature = "voice")]
            outbound_intent: None,
            // Pace + floor are strictly per-call: the next caller gets the
            // configured defaults, never the last caller's "slower".
            #[cfg(feature = "voice")]
            pace: crate::speech_plan::PaceState::from_env(),
            #[cfg(feature = "voice")]
            dialogue: crate::duplex::DialogueState::new(),
            #[cfg(feature = "voice")]
            silence_timer: None,
            #[cfg(feature = "voice")]
            last_bot_reply: String::new(),
            #[cfg(feature = "voice")]
            last_bot_speech: String::new(),
            #[cfg(feature = "voice")]
            last_cut_context: None,
            #[cfg(feature = "voice")]
            prev_heard: None,
            #[cfg(feature = "voice")]
            last_turn_audio: Vec::new(),
            #[cfg(feature = "voice")]
            pending_assistance: None,
            #[cfg(feature = "voice")]
            transfer: crate::transfer::call::TransferCall::default(),
            #[cfg(feature = "voice")]
            queued_appointments: Vec::new(),
            #[cfg(feature = "voice")]
            reconnect_note: None,
            #[cfg(feature = "voice")]
            desktop_realtime_responder: false,
        }
    }
}
