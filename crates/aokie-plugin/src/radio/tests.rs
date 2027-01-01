use super::*;

#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn realtime_prompt_never_inherits_legacy_action_markers() {
    let prompt = realtime_safe_instructions(
        "Friendly shop. [[BOOK: table]] [[LOOKUP: records]] [[END_CALL]]",
        true,
        chrono::NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
    );
    assert!(prompt.contains("Tomorrow is 2027-01-01"));
    assert!(!prompt.contains("[["));
    assert!(!prompt.contains("]]"));
    for marker in ["BOOK:", "LOOKUP:", "MANAGER:", "ASSISTANCE:", "TRANSFER:"] {
        assert!(
            !prompt.contains(&format!("[[{marker}")),
            "legacy tool marker escaped into direct-speech prompt"
        );
    }
    assert!(prompt.contains("use lookup_business_data"));
    assert!(prompt.contains("call request_appointment WITHOUT speaking first"));
    assert!(prompt.contains("do not ask a redundant second confirmation"));
    assert!(prompt.contains("booking REQUEST"));
    assert!(prompt.contains("call finish_call without speaking first"));
}

#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn realtime_appointment_request_is_minimal_essential_and_durable() {
    let dir = tempfile::tempdir().unwrap();
    let outbox = crate::outbox::Outbox::open(&dir.path().join("outbox.sqlite")).unwrap();
    let mut sink = crate::event_bridge::VecSink::default();
    let request = crate::realtime_appointment::ValidatedAppointmentRequest {
        request_id: "appt_0123456789abcdef0123456789abcdef".into(),
        caller_name: "Sam".into(),
        service: "Lawn mowing".into(),
        date: "2026-07-22".into(),
        time: "10:00".into(),
        agreement_turn: 6,
    };

    emit_realtime_appointment_request(
        Some((&outbox, crate::event_bridge::EmitMode::AckExpected)),
        &mut sink,
        "call_5685374790b241a1a48dd8549c0c6a4c",
        "+61400000000",
        &request,
    )
    .unwrap();
    assert_eq!(sink.lines.len(), 1);
    let line: serde_json::Value = serde_json::from_str(&sink.lines[0]).unwrap();
    let event = &line["params"]["event"];
    assert_eq!(
        event["name"],
        crate::contract::events::APPOINTMENT_REQUESTED
    );
    assert_eq!(event["data"]["requestId"], request.request_id);
    assert_eq!(event["data"]["agreementTurn"], 6);
    assert!(event["data"].get("agreementPhrase").is_none());
    assert!(event["idempotencyKey"]
        .as_str()
        .is_some_and(|key| key.contains(&request.request_id)));
    assert_eq!(
        outbox
            .status_of(event["idempotencyKey"].as_str().unwrap())
            .unwrap(),
        Some(crate::outbox::OutboxStatus::Pending)
    );
    assert!(crate::event_bridge::is_essential(
        crate::contract::events::APPOINTMENT_REQUESTED
    ));

    // A stable key can never make different appointment content look
    // durable merely because the older row is still pending.
    let mut collision = request.clone();
    collision.service = "Tree trimming".into();
    assert!(emit_realtime_appointment_request(
        Some((&outbox, crate::event_bridge::EmitMode::AckExpected)),
        &mut sink,
        "call_5685374790b241a1a48dd8549c0c6a4c",
        "+61400000000",
        &collision,
    )
    .unwrap_err()
    .contains("collided"));

    // Once the exact event is in the outbox, a broken host write is a
    // truthful queued result: replay owns delivery under the same key.
    let failed_dir = tempfile::tempdir().unwrap();
    let failed_outbox =
        crate::outbox::Outbox::open(&failed_dir.path().join("outbox.sqlite")).unwrap();
    let mut failed_sink = crate::event_bridge::VecSink {
        fail: true,
        ..Default::default()
    };
    let mut retryable = request.clone();
    retryable.request_id = "appt_11111111111111111111111111111111".into();
    emit_realtime_appointment_request(
        Some((&failed_outbox, crate::event_bridge::EmitMode::AckExpected)),
        &mut failed_sink,
        "call_retryable",
        "+61400000001",
        &retryable,
    )
    .unwrap();
    let retry_key = aokie_core::events::aokie_idempotency_key(
        "call_retryable",
        &format!("appointment.requested.{}", retryable.request_id),
    );
    assert_eq!(
        failed_outbox.status_of(&retry_key).unwrap(),
        Some(crate::outbox::OutboxStatus::Failed)
    );

    let held_dir = tempfile::tempdir().unwrap();
    let held_outbox =
        crate::outbox::Outbox::open(&held_dir.path().join("outbox.sqlite")).unwrap();
    let mut held_sink = crate::event_bridge::VecSink::default();
    let mut held = request.clone();
    held.request_id = "appt_22222222222222222222222222222222".into();
    emit_realtime_appointment_request(
        Some((&held_outbox, crate::event_bridge::EmitMode::RequireAck)),
        &mut held_sink,
        "call_held",
        "+61400000002",
        &held,
    )
    .unwrap();
    assert!(held_sink.lines.is_empty());
    let held_key = aokie_core::events::aokie_idempotency_key(
        "call_held",
        &format!("appointment.requested.{}", held.request_id),
    );
    assert_eq!(
        held_outbox.status_of(&held_key).unwrap(),
        Some(crate::outbox::OutboxStatus::Pending)
    );

    let mut no_outbox = crate::event_bridge::VecSink::default();
    assert!(emit_realtime_appointment_request(
        None,
        &mut no_outbox,
        "call_missing",
        "",
        &request,
    )
    .is_err());
    assert!(no_outbox.lines.is_empty());
}

#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn realtime_business_lookup_poll_is_nonblocking_and_delivers_result() {
    let host = crate::host_rpc::HostRpc::new();
    let (id, _line, rx) = host.begin("flow.run", serde_json::json!({}));
    let mut pending = PendingBusinessLookup {
        host: Arc::clone(&host),
        id: Some(id),
        rx,
        deadline: Instant::now() + Duration::from_secs(5),
    };

    // The old recv_timeout paused the radio loop for the whole host
    // request. Repeated pending polls must remain immediate.
    let started = Instant::now();
    for _ in 0..512 {
        assert!(poll_business_lookup(&mut pending, Instant::now()).is_none());
    }
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "pending host lookup blocked the simulated SCO ingress loop"
    );

    assert!(host.try_route_response(&serde_json::json!({
        "id": id,
        "result": {
            "status": "done",
            "result": { "digest": "OPEN 10:00", "spoken": "Ten is open." }
        }
    })));
    let (digest, spoken) = poll_business_lookup(&mut pending, Instant::now())
        .expect("completed host response becomes ready on the next poll");
    assert_eq!(digest, "OPEN 10:00");
    assert_eq!(spoken.as_deref(), Some("Ten is open."));
    assert_eq!(host.pending_count(), 0);
}

#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn abandoned_realtime_business_lookup_forgets_its_host_request() {
    let host = crate::host_rpc::HostRpc::new();
    let (id, _line, rx) = host.begin("flow.run", serde_json::json!({}));
    let mut pending = PendingBusinessLookup {
        host: Arc::clone(&host),
        id: Some(id),
        rx,
        deadline: Instant::now(),
    };
    let (digest, spoken) = poll_business_lookup(&mut pending, Instant::now())
        .expect("expired lookup resolves without blocking");
    assert_eq!(digest, "LOOKUP UNAVAILABLE (timed out)");
    assert!(spoken.is_none());
    assert_eq!(host.pending_count(), 1);
    drop(pending);
    assert_eq!(host.pending_count(), 0);
}

#[cfg(feature = "voice")]
#[test]
fn realtime_finish_requires_unchanged_caller_floor_and_an_audible_non_question_goodbye() {
    assert!(!realtime_tool_invalidated_by_caller(
        "request_appointment",
        4,
        4
    ));
    assert!(realtime_tool_invalidated_by_caller(
        "request_appointment",
        4,
        5
    ));
    // Read-only lookups are never voided by caller speech — discarding
    // them left the caller in dead air while the data was already fetched.
    assert!(!realtime_tool_invalidated_by_caller(
        "lookup_business_data",
        4,
        5
    ));
    assert!(!realtime_tool_invalidated_by_caller("finish_call", 4, 5));
    assert!(realtime_finish_call_allowed(true, true, 4, 4));
    assert!(!realtime_finish_call_allowed(false, true, 4, 4));
    assert!(!realtime_finish_call_allowed(true, false, 4, 4));
    assert!(!realtime_finish_call_allowed(true, true, 4, 5));

    assert!(realtime_finish_attempt_allowed(true, true, false, true, 0));
    assert!(!realtime_finish_attempt_allowed(true, true, false, true, 3));
    assert!(!realtime_finish_attempt_allowed(true, true, true, true, 0));
    assert!(!realtime_finish_attempt_allowed(false, true, false, true, 0));

    // Courtesy over the farewell proceeds; a resumed turn cancels.
    for courtesy in [
        "Hi.",
        "Bye",
        "Goodbye!",
        "Thank you so much",
        "thanks",
        "Take care",
        "you too",
        "Um",
    ] {
        assert!(
            !realtime_caller_turn_resumes_conversation(courtesy),
            "courtesy must not cancel the hangup: {courtesy}"
        );
    }
    for resumed in [
        "Wait",
        "No, hang on",
        "Actually one more thing",
        "Can you also book Monday",
        "What time was that?",
        "Hold on a second please",
        "Sorry, quick question",
    ] {
        assert!(
            realtime_caller_turn_resumes_conversation(resumed),
            "a resumed turn must cancel the hangup: {resumed}"
        );
    }

    let oversized = format!("{}{}", "\"é".repeat(8_000), "👋".repeat(8_000));
    let output = realtime_lookup_tool_output(true, &oversized, Some(&oversized));
    assert!(
        serde_json::to_vec(&output).unwrap().len()
            <= crate::realtime_voice::MAX_TOOL_OUTPUT_BYTES
    );

    assert!(realtime_farewell_can_arm(
        "item_1",
        "item_1",
        "Thanks for calling. Goodbye.",
        16_000,
        16_000,
        Duration::from_secs(1),
    ));
    assert!(!realtime_farewell_can_arm(
        "item_1",
        "item_2",
        "Goodbye.",
        16_000,
        16_000,
        Duration::from_secs(1),
    ));
    assert!(!realtime_farewell_can_arm(
        "item_1",
        "item_1",
        "Is there anything else?",
        16_000,
        16_000,
        Duration::from_secs(1),
    ));
    assert!(!realtime_farewell_can_arm(
        "item_1",
        "item_1",
        "Goodbye.",
        0,
        16_000,
        Duration::from_secs(1),
    ));
    assert!(!realtime_farewell_can_arm(
        "item_1",
        "item_1",
        "Goodbye.",
        1_000,
        16_000,
        Duration::from_secs(1),
    ));
}

#[cfg(feature = "voice")]
#[test]
fn realtime_responder_ownership_is_exact_and_never_implied_by_mode_alone() {
    assert!(!realtime_owns_call(false, None, Some("call_a")));
    assert!(realtime_owns_call(true, None, Some("call_a")));
    assert!(!realtime_owns_call(true, Some("call_a"), Some("call_a")));
    assert!(realtime_owns_call(
        true,
        Some("call_manager"),
        Some("call_customer")
    ));
    assert!(!realtime_owns_call(true, None, None));
}

#[cfg(feature = "voice")]
#[test]
fn realtime_waits_for_late_identity_before_beginning_or_reclassifying() {
    assert!(!realtime_identity_settled(
        false,
        ANSWER_ID_WAIT - std::time::Duration::from_millis(1)
    ));
    assert!(realtime_identity_settled(false, ANSWER_ID_WAIT));
    assert!(realtime_identity_settled(true, std::time::Duration::ZERO));
}

/// A reject the phone does not act on falls back to answering the call so
/// that it is refused at the greeting. On the realtime route a call can be
/// answered that way only once the route has let it go to the local voice,
/// which for a screened caller is when the personalization hold has run out:
/// until then the answer waits on "still preparing", and the caller would ring
/// through. So the fall-back must come later than that hold.
#[cfg(feature = "voice")]
#[test]
fn a_reject_the_phone_ignores_falls_back_only_after_the_realtime_route_let_the_call_go() {
    use crate::screen::{RING_REJECT_TRIES, RING_REJECT_WAIT};
    assert!(RING_REJECT_WAIT * u32::from(RING_REJECT_TRIES) > ANSWER_OVERLAY_WAIT);
    assert!(ANSWER_OVERLAY_WAIT > ANSWER_ID_WAIT);
}

#[cfg(feature = "voice")]
#[test]
fn realtime_failure_policy_never_hangs_up_under_human_ownership() {
    assert_eq!(
        realtime_failure_disposition(false, false, false),
        RealtimeFailureDisposition::RingThrough
    );
    assert_eq!(
        realtime_failure_disposition(true, true, false),
        RealtimeFailureDisposition::FailSafe
    );
    assert_eq!(
        realtime_failure_disposition(true, false, true),
        RealtimeFailureDisposition::ResumeAfterHuman
    );
    assert_eq!(
        realtime_failure_disposition(true, false, false),
        RealtimeFailureDisposition::ResumeAfterHuman
    );
}

#[cfg(feature = "voice")]
#[test]
fn realtime_failsafe_never_waits_on_unproven_local_tts() {
    let proven = VoiceSelfTest {
        ok: true,
        at: "now".into(),
        duration_ms: 1,
        detail: "loopback ok - heard test".into(),
    };
    let skipped = VoiceSelfTest {
        detail: "skipped: Desktop realtime selected".into(),
        ..proven.clone()
    };
    assert!(realtime_failsafe_can_speak(None, Some(&proven)));
    assert!(!realtime_failsafe_can_speak(
        Some("TTS down"),
        Some(&proven)
    ));
    assert!(!realtime_failsafe_can_speak(None, Some(&skipped)));
    assert!(!realtime_failsafe_can_speak(None, None));
    assert!(!realtime_failsafe_answer_settled(None));
    assert!(!realtime_failsafe_answer_settled(Some(
        std::time::Duration::from_millis(899)
    )));
    assert!(realtime_failsafe_answer_settled(Some(
        std::time::Duration::from_millis(900)
    )));
}

#[cfg(feature = "voice")]
#[test]
fn oaiy_route_is_told_by_the_provider_id_like_the_receptionist_screen() {
    let oaiy = "ws://127.0.0.1:17872/api/ai/providers/oaiy/v1/realtime/stream";
    let other = "ws://127.0.0.1:17872/api/ai/providers/openai-realtime/v1/realtime/stream";
    assert!(oaiy_route_selected(true, Some(oaiy)));
    assert!(!oaiy_route_selected(false, Some(oaiy)));
    assert!(!oaiy_route_selected(true, Some(other)));
    assert!(!oaiy_route_selected(true, None));
    assert!(!oaiy_route_selected(
        true,
        Some("ws://127.0.0.1:17873/api/ai/providers/oaiy/v1/realtime/stream")
    ));
}

#[cfg(feature = "voice")]
#[test]
fn oaiy_route_never_leaves_a_caller_to_aokies_missing_voice() {
    // Screening: elsewhere a set message still holds the answer until TTS
    // works; on the OAIY route a screened caller never rings through — the
    // message is spoken only by Aokie's own voice, else a silent refusal.
    assert!(screened_answer_waits_for_tts(false, "This number is blocked.", false));
    assert!(!screened_answer_waits_for_tts(true, "This number is blocked.", false));
    assert!(screened_answer_waits_for_tts(true, "This number is blocked.", true));
    assert!(!screened_answer_waits_for_tts(true, "  ", true));
    assert!(!screened_answer_waits_for_tts(false, "", false));

    // Managers: the local PIN line elsewhere, OAIY on its route.
    assert!(manager_line_is_local(false, true));
    assert!(!manager_line_is_local(true, true));
    assert!(!manager_line_is_local(false, false));

    // The owner's handset dials are only observed on every route; answered
    // and promoted callers keep Aokie's voice elsewhere, OAIY on its route.
    assert!(local_voice_before_identity(true, true, false, false));
    assert!(local_voice_before_identity(false, false, true, false));
    assert!(local_voice_before_identity(false, false, false, true));
    assert!(!local_voice_before_identity(true, false, true, false));
    assert!(!local_voice_before_identity(true, false, false, true));
    assert!(!local_voice_before_identity(false, false, false, false));

    // Hold announcements need a voice, on every route.
    assert!(!auto_hold_has_voice(false));
    assert!(auto_hold_has_voice(true));

    // An agent dial with no session: legacy fallback elsewhere, ended on OAIY.
    assert!(outbound_falls_back_to_local_voice(false));
    assert!(!outbound_falls_back_to_local_voice(true));
}

#[cfg(feature = "voice")]
#[test]
fn oaiy_failure_apologises_with_any_voice_and_other_routes_still_need_proof() {
    let skipped = VoiceSelfTest {
        ok: true,
        at: "now".into(),
        duration_ms: 0,
        detail: "skipped: Desktop realtime selected".into(),
    };
    let proven = VoiceSelfTest {
        detail: "loopback ok - heard test".into(),
        ..skipped.clone()
    };
    assert!(realtime_apology_can_speak(true, 16_000, None, Some(&skipped)));
    assert!(realtime_apology_can_speak(true, 8_000, None, None));
    assert!(!realtime_apology_can_speak(true, 16_000, Some("TTS model missing"), Some(&skipped)));
    assert!(!realtime_apology_can_speak(true, 0, None, Some(&skipped)));
    assert!(!realtime_apology_can_speak(false, 16_000, None, Some(&skipped)));
    assert!(realtime_apology_can_speak(false, 16_000, None, Some(&proven)));
    assert!(!realtime_apology_can_speak(false, 0, None, Some(&proven)));
}

#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn oaiy_gets_the_persona_as_its_brief_and_other_providers_keep_the_wrapper() {
    let persona = "  A small hair salon. Cuts take 45 minutes. [[BOOK: x]]  ";
    let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
    let brief = realtime_instructions(true, persona, true, today);
    assert_eq!(brief, "A small hair salon. Cuts take 45 minutes. (BOOK: x)");
    for rule in [
        "finish_call",
        "one or two short sentences",
        "Safety rules",
        "Appointment rules",
        "request_appointment",
        "phone receptionist",
    ] {
        assert!(!brief.contains(rule), "the OAIY brief must not carry {rule:?}");
    }
    assert!(realtime_instructions(true, &"x".repeat(9_000), true, today).chars().count() <= 8_000);
    // Other providers speak model output directly: the wrapper stays.
    let wrapped = realtime_instructions(false, persona, true, today);
    assert_eq!(wrapped, realtime_safe_instructions(persona, true, today));
    assert!(wrapped.contains("finish_call"));
    assert!(wrapped.contains("A small hair salon."));
}

#[cfg(feature = "voice")]
#[test]
fn an_agent_dial_gives_oaiy_no_outbound_rules_of_aokies_own() {
    let persona = "A small hair salon.";
    // Elsewhere: the persona, Aokie's outbound rules and the introduction.
    let local = outbound_overlay_persona(
        false,
        persona,
        "+61400000000",
        Some("Confirm Tuesday"),
        "Hi, it's the salon.",
    )
    .unwrap();
    assert!(local.starts_with(persona));
    assert!(local.contains("OUTBOUND CALL"));
    assert!(local.contains("Purpose of this call: Confirm Tuesday"));
    assert!(local.contains("Hi, it's the salon."));
    // OAIY route: no overlay persona, so the saved persona stays the brief;
    // purpose and opening line travel as start fields instead.
    assert_eq!(
        outbound_overlay_persona(true, persona, "+61400000000", Some("x"), "Hi"),
        None
    );
}

#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn fixed_lines_use_oaiys_speak_mode_on_its_route_and_the_local_voice_elsewhere() {
    let config = RealtimeRuntimeConfig {
        endpoint: "ws://127.0.0.1:17872/api/ai/providers/oaiy/v1/realtime/stream".into(),
        destination: "https://oaiy.localhost".into(),
        voice: "marin".into(),
        turn_detection: crate::realtime_voice::TurnDetection::ServerVad,
        max_output_tokens: 4_096,
    };
    // Elsewhere: no voice at all (Aokie has none of its own), whatever the config.
    let own = LineVoice::for_route(false, Some(&config), false);
    assert!(own.oaiy.is_none() && !own.own_tts && !own.can_speak());
    // OAIY route: OAIY's voice, with the local TTS only as a fallback.
    let oaiy = LineVoice::for_route(true, Some(&config), false);
    assert!(oaiy.oaiy.is_some() && !oaiy.own_tts && oaiy.can_speak());
    assert!(LineVoice::for_route(true, Some(&config), true).own_tts);
    // No config, no own TTS: no voice, so the hold juggle stays off.
    let none = LineVoice::for_route(true, None, false);
    assert!(!none.can_speak());
    assert!(!auto_hold_has_voice(none.can_speak()));
    assert!(auto_hold_has_voice(oaiy.can_speak()));
    assert!(!auto_hold_has_voice(own.can_speak()));

    // A speak session: the line as the greeting, speak mode, nothing else.
    let say = oaiy_say_config(&config, "call_1", 9, "Please hold for a moment.");
    assert!(say.speak_only);
    assert_eq!(say.greeting, "Please hold for a moment.");
    assert_eq!(say.call_id, "call_1");
    assert!(say.instructions.is_empty());
    assert!(!say.allow_business_lookup && !say.allow_request_appointment && !say.allow_finish_call);
    assert_eq!(say.call, crate::realtime_voice::CallFacts::default());
    assert_eq!(say.expected_destination, "https://oaiy.localhost");

    // A line that played (or was cut by the operator) is never repeated in
    // another voice; one that never sounded falls back.
    let silent = OaiySaid {
        dur: Duration::ZERO,
        cancelled: false,
        error: Some("no audio from OAIY within 2500 ms".into()),
    };
    assert!(!silent.settled());
    assert!(OaiySaid {
        dur: Duration::from_millis(40),
        ..silent.clone()
    }
    .settled());
    assert!(OaiySaid {
        cancelled: true,
        ..silent.clone()
    }
    .settled());
    assert!(OAIY_APOLOGY_FIRST_AUDIO < OAIY_SAY_FIRST_AUDIO);
}

#[cfg(feature = "voice")]
#[test]
fn a_mid_call_oaiy_failure_says_in_whose_voice_the_caller_heard_the_apology() {
    let with_oaiy = realtime_failed_payload("call_1", "stream closed", Some("oaiy"));
    assert_eq!(with_oaiy["code"], "realtime_failed");
    assert_eq!(with_oaiy["callId"], "call_1");
    assert_eq!(with_oaiy["route"], "oaiy");
    assert_eq!(with_oaiy["apologized"], true);
    assert_eq!(with_oaiy["apologizedWith"], "oaiy");
    let silent = realtime_failed_payload("call_1", "stream closed", None);
    assert_eq!(silent["apologized"], false);
    assert!(silent.get("apologizedWith").is_none());
}

#[cfg(feature = "voice")]
#[test]
fn realtime_start_facts_go_only_to_oaiy_and_carry_what_aokie_knows() {
    let mut tracker = crate::call_session::SessionTracker::new();
    tracker.dial(
        "call_out".into(),
        Some("+61400000000".into()),
        "2026-09-29T00:00:00Z".into(),
        true,
    );
    let intent = OutboundIntent {
        call_id: "call_out".into(),
        purpose: Some("Confirm Tuesday".into()),
        opening_line: "Hi, it's the lawn crew.".into(),
    };
    let call = tracker.current().unwrap();
    let facts = realtime_call_facts(true, call, Some(&intent));
    assert_eq!(facts.direction, Some("outbound"));
    assert_eq!(facts.from.as_deref(), Some("+61400000000"));
    assert_eq!(facts.purpose.as_deref(), Some("Confirm Tuesday"));
    assert_eq!(facts.opening_line.as_deref(), Some("Hi, it's the lawn crew."));
    assert_eq!(facts.caller_name, None);
    // Another provider gets exactly the start it always had.
    assert_eq!(
        realtime_call_facts(false, call, Some(&intent)),
        crate::realtime_voice::CallFacts::default()
    );
    // Another call's intent never leaks into this one.
    let stale = OutboundIntent {
        call_id: "call_old".into(),
        ..intent.clone()
    };
    let facts = realtime_call_facts(true, call, Some(&stale));
    assert_eq!(facts.purpose, None);
    assert_eq!(facts.opening_line, None);

    let mut inbound = crate::call_session::SessionTracker::new();
    inbound.ring("call_in".into(), "2026-09-29T00:00:00Z".into());
    let facts = realtime_call_facts(true, inbound.current().unwrap(), Some(&intent));
    assert_eq!(facts.direction, Some("inbound"));
    assert_eq!(facts.from, None, "the caller id is not known yet");
    assert_eq!(facts.purpose, None);
    inbound.caller_id("0400111222".into());
    let facts = realtime_call_facts(true, inbound.current().unwrap(), None);
    assert_eq!(facts.from.as_deref(), Some("0400111222"));
}

#[cfg(feature = "voice")]
#[test]
fn realtime_keeps_local_audio_and_unsupported_backends_out_of_normal_lane() {
    assert!(!should_prepare_local_speech(true, false));
    assert!(should_prepare_local_speech(true, true));
    assert!(realtime_backend_error(true, false, "native").is_some());
    assert!(realtime_backend_error(true, true, "dongle").is_none());
    assert!(!should_send_answer_tone(true, true));
    assert!(should_send_answer_tone(true, false));
    assert!(!should_speak_legacy_resume(true, true));
    assert!(should_speak_legacy_resume(true, false));
    assert!(!screened_call_needs_tts("  "));
    assert!(screened_call_needs_tts("This number is blocked."));
    assert!(!realtime_error_is_terminal(false));
    assert!(realtime_error_is_terminal(true));
    assert!(should_resume_realtime_after_owner_loss(true));
    assert!(!should_resume_realtime_after_owner_loss(false));
    assert!(exact_failure_call(
        Some("call_a"),
        [None, Some("call_a"), None]
    ));
    assert!(!exact_failure_call(
        Some("call_b"),
        [None, Some("call_a"), None]
    ));
}

#[cfg(feature = "voice")]
#[test]
fn late_cancelled_output_is_tombstoned_until_exact_done() {
    let now = Instant::now();
    let mut pacer = crate::realtime_voice::OutputPacer::new(16_000);
    pacer.start_item("item_1", now).unwrap();
    pacer.push("item_1", &[1; 320]).unwrap();
    pacer.clear();
    let mut cancelled = realtime_retain_abandoned_output(None, Some("item_1".to_string()));

    // This is the integration event sequence after speech_started: late
    // PCM/transcript for the exact cancelled item are dropped, not pushed
    // into the now-cleared pacer (which would otherwise be a stale-item
    // terminal error).
    assert!(realtime_output_is_cancelled(cancelled.as_deref(), "item_1"));
    assert!(pacer.take_ready(now, usize::MAX).is_empty());
    assert!(!realtime_output_is_cancelled(
        cancelled.as_deref(),
        "item_2"
    ));
    // A second recoverable response error without an active provider item
    // must not erase the existing exact cancellation tombstone.
    cancelled = realtime_retain_abandoned_output(cancelled, None);
    assert_eq!(cancelled.as_deref(), Some("item_1"));
    if realtime_output_is_cancelled(cancelled.as_deref(), "item_1") {
        cancelled = None;
    }
    assert!(cancelled.is_none());
}

#[cfg(feature = "voice")]
#[test]
fn late_manager_requires_every_legacy_dependency() {
    assert!(legacy_manager_readiness_error(None, None, None).is_none());
    assert_eq!(
        legacy_manager_readiness_error(None, None, Some("LLM probe pending".into())),
        Some("LLM probe pending".into())
    );
    assert_eq!(
        legacy_manager_readiness_error(Some("TTS missing".into()), None, None),
        Some("TTS missing".into())
    );
}

#[test]
fn manager_terminal_flag_is_number_classification_not_outbound_authority() {
    assert!(manager_classification_flag(false, true));
    assert!(!manager_classification_flag(false, false));
    assert!(!manager_classification_flag(true, true));
}

#[test]
fn transcript_settlement_waits_for_every_correction() {
    let t0 = std::time::Instant::now();
    let mut tracker = TranscriptSettleTracker::default();
    tracker.correction_started("call_a");
    tracker.correction_started("call_a");
    tracker.call_ended("call_a", json!({"callId": "call_a"}), t0);

    assert!(tracker.take_ready(t0).is_empty());
    tracker.correction_finished("call_a");
    assert!(tracker.take_ready(t0).is_empty());
    tracker.correction_finished("call_a");

    let ready = tracker.take_ready(t0);
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].call_id, "call_a");
    assert!(!ready[0].correction_timed_out);
    assert!(tracker.take_ready(t0).is_empty(), "settlement is one-shot");
}

#[test]
fn transcript_settlement_is_immediate_without_corrections_and_bounded_when_stuck() {
    let t0 = std::time::Instant::now();
    let mut tracker = TranscriptSettleTracker::default();
    tracker.call_ended("call_none", json!({"callId": "call_none"}), t0);
    let ready = tracker.take_ready(t0);
    assert_eq!(ready.len(), 1);
    assert!(!ready[0].correction_timed_out);

    tracker.correction_started("call_stuck");
    tracker.call_ended("call_stuck", json!({"callId": "call_stuck"}), t0);
    assert!(tracker
        .take_ready(t0 + TRANSCRIPT_SETTLE_TIMEOUT - std::time::Duration::from_millis(1))
        .is_empty());
    let timed_out = tracker.take_ready(t0 + TRANSCRIPT_SETTLE_TIMEOUT);
    assert_eq!(timed_out.len(), 1);
    assert!(timed_out[0].correction_timed_out);

    // A worker can still return and emit its corrected-turn event later,
    // but it cannot produce a second settlement.
    tracker.correction_finished("call_stuck");
    assert!(tracker
        .take_ready(t0 + TRANSCRIPT_SETTLE_TIMEOUT)
        .is_empty());
}

#[test]
fn transcript_shutdown_drain_emits_one_timed_out_barrier() {
    use crate::event_bridge::VecSink;

    TRANSCRIPT_SETTLEMENTS.with(|tracker| {
        let mut tracker = tracker.borrow_mut();
        *tracker = TranscriptSettleTracker::default();
        tracker.correction_started("call_shutdown");
        tracker.call_ended(
            "call_shutdown",
            json!({"callId": "call_shutdown", "outcome": "completed"}),
            std::time::Instant::now(),
        );
    });

    let mut sink = VecSink {
        fail: true,
        ..Default::default()
    };
    assert!(!emit_forced_transcript_settlements(None, &mut sink));
    assert!(sink.lines.is_empty(), "failed write emitted nothing");

    // A failed durable/write attempt retains the exact settlement; a
    // later graceful-shutdown pass can complete it before acknowledging.
    sink.fail = false;
    assert!(emit_forced_transcript_settlements(None, &mut sink));
    assert_eq!(sink.lines.len(), 1);
    let event: serde_json::Value = serde_json::from_str(&sink.lines[0]).unwrap();
    assert_eq!(
        event["params"]["event"]["name"],
        json!(crate::contract::events::CALL_TRANSCRIPT_SETTLED)
    );
    assert_eq!(
        event["params"]["event"]["data"]["transcriptCorrectionTimedOut"],
        json!(true)
    );

    assert!(emit_forced_transcript_settlements(None, &mut sink));
    assert_eq!(sink.lines.len(), 1, "shutdown drain is one-shot");
}

#[test]
fn transcript_settlement_outbox_quarantine_is_not_durable_success() {
    use crate::event_bridge::{EmitMode, VecSink};
    use crate::outbox::{OutboxStatus, PayloadProtection};

    let outbox = Outbox::open_in_memory_with_protection(PayloadProtection::Unavailable)
        .expect("in-memory outbox");
    let event = aokie_core::events::aokie_event(
        crate::contract::events::CALL_TRANSCRIPT_SETTLED,
        "call_quarantined",
        json!({"callId": "call_quarantined"}),
    );
    let mut sink = VecSink::default();

    assert!(!emit_transcript_settlement_durably(
        Some((&outbox, EmitMode::Legacy)),
        &mut sink,
        &event,
    ));
    assert!(sink.lines.is_empty(), "a quarantined payload must not emit");
    assert_eq!(
        outbox.status_of(&event.idempotency_key).unwrap(),
        Some(OutboxStatus::Dead)
    );
}

#[test]
fn transcript_settlement_outbox_payload_collision_is_not_durable_success() {
    use crate::event_bridge::{EmitMode, VecSink};
    use crate::outbox::{InsertOutcome, TARGET_DESKTOP};

    let outbox = Outbox::open_in_memory().expect("in-memory outbox");
    let first = aokie_core::events::aokie_event(
        crate::contract::events::CALL_TRANSCRIPT_SETTLED,
        "call_collision",
        json!({"callId": "call_collision", "revision": 1}),
    );
    assert_eq!(
        outbox.insert_pending(&first, TARGET_DESKTOP).unwrap(),
        InsertOutcome::Inserted
    );
    let conflicting = aokie_core::events::aokie_event(
        crate::contract::events::CALL_TRANSCRIPT_SETTLED,
        "call_collision",
        json!({"callId": "call_collision", "revision": 2}),
    );
    assert_eq!(first.idempotency_key, conflicting.idempotency_key);
    let mut sink = VecSink::default();

    assert!(!emit_transcript_settlement_durably(
        Some((&outbox, EmitMode::Legacy)),
        &mut sink,
        &conflicting,
    ));
    assert!(
        sink.lines.is_empty(),
        "the conflicting payload must not emit"
    );
    assert_eq!(outbox.collision_count().unwrap(), 1);
}

#[test]
fn transcript_settlement_is_durable_when_delivery_fails_after_insert() {
    use crate::event_bridge::{EmitMode, VecSink};
    use crate::outbox::OutboxStatus;

    let outbox = Outbox::open_in_memory().expect("in-memory outbox");
    let event = aokie_core::events::aokie_event(
        crate::contract::events::CALL_TRANSCRIPT_SETTLED,
        "call_delivery_pending",
        json!({"callId": "call_delivery_pending"}),
    );
    let mut sink = VecSink {
        fail: true,
        ..Default::default()
    };

    assert!(emit_transcript_settlement_durably(
        Some((&outbox, EmitMode::AckExpected)),
        &mut sink,
        &event,
    ));
    assert!(sink.lines.is_empty());
    assert_eq!(
        outbox.status_of(&event.idempotency_key).unwrap(),
        Some(OutboxStatus::Failed),
        "the durable row remains owned by outbox replay"
    );
}

#[cfg(aokie_radio)]
struct CompanionEndCallerFixture {
    tracker: crate::call_session::SessionTracker,
    status: Arc<RadioStatus>,
    media: crate::remote_media::RemoteMediaHandle,
    request: CompanionEndCallerRequest,
}

#[cfg(aokie_radio)]
fn companion_end_caller_fixture() -> CompanionEndCallerFixture {
    use aokie_media::{MediaMode, SessionBinding};

    let media = crate::remote_media::RemoteMediaHandle::spawn().unwrap();
    media.set_remote_consent(crate::remote_media::RemoteConsentGate {
        policy_id: crate::remote_media::REMOTE_CONSENT_POLICY_ID.into(),
        policy_version: crate::consent::CURRENT_CONSENT_VERSION,
        enabled: true,
        acknowledged: true,
        acknowledged_at: Some("2026-07-19T00:00:00Z".into()),
        expires_at: Some("2999-01-01T00:00:00Z".into()),
        captions_enabled: true,
        assistance_enabled: true,
        monitor_enabled: true,
        consult_enabled: true,
        takeover_enabled: true,
    });
    media.observe_physical_call(Some("call_end_a"), true);

    let prepared = SessionBinding {
        rtc_session_id: "rtc_end_a".into(),
        call_id: "call_end_a".into(),
        call_epoch: 1,
        owner_epoch: 0,
        device_id: "device_end_a".into(),
        mode: MediaMode::PreparedTalk,
        lease_id: Some("lease_end_a".into()),
        fence: 17,
    };
    media
        .install_test_prepared_peer(prepared.clone(), 20_000)
        .unwrap();
    media.ack_prepare_human(&prepared).unwrap();
    media
        .close_peer(&prepared.rtc_session_id, "active_rebind")
        .unwrap();
    let active = SessionBinding {
        owner_epoch: 1,
        mode: MediaMode::Talk,
        ..prepared
    };
    media
        .install_test_active_talk_peer(active.clone(), 20_000)
        .unwrap();
    let remote = media.snapshot();
    assert_eq!(
        remote.service_mode,
        crate::remote_media::ServiceMode::HumanActive
    );

    let mut tracker = crate::call_session::SessionTracker::new();
    tracker.ring(active.call_id.clone(), aokie_core::events::now_iso8601());
    tracker.answered();
    let status = Arc::new(RadioStatus::default());
    status.connected.store(true, Ordering::Release);
    status.call_active.store(true, Ordering::Release);
    *status.current_call_id.lock().unwrap() = Some(active.call_id.clone());

    let request = CompanionEndCallerRequest {
        call_id: active.call_id,
        call_epoch: active.call_epoch,
        owner_epoch: active.owner_epoch,
        switchboard_revision: status.switchboard_revision.load(Ordering::Acquire),
        remote_revision: remote.remote_revision,
        device_id: active.device_id,
        lease_id: active.lease_id.unwrap(),
        fence: active.fence,
    };
    CompanionEndCallerFixture {
        tracker,
        status,
        media,
        request,
    }
}

#[cfg(aokie_radio)]
#[test]
fn companion_end_caller_enqueue_is_not_completion_and_timeout_fails_back() {
    let mut fixture = companion_end_caller_fixture();
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    let mut pending = None;
    let now = Instant::now();
    assert!(start_companion_end_caller(
        fixture.request.clone(),
        reply_tx,
        &mut fixture.tracker,
        fixture.status.as_ref(),
        &fixture.media,
        &mut pending,
        now,
        || Ok(()),
    ));
    assert!(matches!(
        reply_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));

    poll_companion_end_caller(
        &mut pending,
        &fixture.tracker,
        fixture.status.as_ref(),
        &fixture.media,
        now + COMPANION_END_CALL_CONFIRM_TIMEOUT - Duration::from_millis(1),
    );
    assert!(matches!(
        reply_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    poll_companion_end_caller(
        &mut pending,
        &fixture.tracker,
        fixture.status.as_ref(),
        &fixture.media,
        now + COMPANION_END_CALL_CONFIRM_TIMEOUT,
    );
    let failure = reply_rx.recv().unwrap().unwrap_err();
    assert_eq!(failure.code, "physical_hangup_timeout");
    assert_eq!(
        fixture.media.snapshot().service_mode,
        crate::remote_media::ServiceMode::ReturningToAokie
    );
    assert!(pending.is_none());
}

#[cfg(aokie_radio)]
#[test]
fn companion_end_caller_exact_termination_completes_once() {
    let mut fixture = companion_end_caller_fixture();
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    let mut pending = None;
    assert!(start_companion_end_caller(
        fixture.request.clone(),
        reply_tx,
        &mut fixture.tracker,
        fixture.status.as_ref(),
        &fixture.media,
        &mut pending,
        Instant::now(),
        || Ok(()),
    ));
    resolve_companion_end_caller_termination(
        &mut pending,
        &fixture.media,
        "call_end_other",
        true,
    );
    assert!(matches!(
        reply_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    resolve_companion_end_caller_termination(
        &mut pending,
        &fixture.media,
        &fixture.request.call_id,
        true,
    );
    assert_eq!(reply_rx.recv().unwrap(), Ok(()));
    complete_companion_end_caller(&mut pending, &fixture.request.call_id);
    assert!(matches!(
        reply_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    ));
}

#[cfg(aokie_radio)]
#[test]
fn companion_end_caller_link_loss_never_counts_as_completion() {
    let mut fixture = companion_end_caller_fixture();
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    let mut pending = None;
    assert!(start_companion_end_caller(
        fixture.request.clone(),
        reply_tx,
        &mut fixture.tracker,
        fixture.status.as_ref(),
        &fixture.media,
        &mut pending,
        Instant::now(),
        || Ok(()),
    ));
    resolve_companion_end_caller_termination(
        &mut pending,
        &fixture.media,
        &fixture.request.call_id,
        false,
    );
    let failure = reply_rx.recv().unwrap().unwrap_err();
    assert_eq!(failure.code, "physical_proof_lost");
    assert_eq!(
        fixture.media.snapshot().service_mode,
        crate::remote_media::ServiceMode::ReturningToAokie
    );
}

#[cfg(aokie_radio)]
#[test]
fn companion_end_caller_write_failure_and_state_change_fail_back() {
    let mut write_fixture = companion_end_caller_fixture();
    let (write_tx, write_rx) = std::sync::mpsc::channel();
    let mut write_pending = None;
    assert!(start_companion_end_caller(
        write_fixture.request.clone(),
        write_tx,
        &mut write_fixture.tracker,
        write_fixture.status.as_ref(),
        &write_fixture.media,
        &mut write_pending,
        Instant::now(),
        || Ok(()),
    ));
    fail_companion_end_caller(
        &mut write_pending,
        &write_fixture.media,
        "radio_hangup_failed",
        "hangup: ACL write failed",
    );
    assert_eq!(
        write_rx.recv().unwrap().unwrap_err().code,
        "radio_hangup_failed"
    );
    assert_eq!(
        write_fixture.media.snapshot().service_mode,
        crate::remote_media::ServiceMode::ReturningToAokie
    );

    let mut changed_fixture = companion_end_caller_fixture();
    let (changed_tx, changed_rx) = std::sync::mpsc::channel();
    let mut changed_pending = None;
    assert!(start_companion_end_caller(
        changed_fixture.request.clone(),
        changed_tx,
        &mut changed_fixture.tracker,
        changed_fixture.status.as_ref(),
        &changed_fixture.media,
        &mut changed_pending,
        Instant::now(),
        || Ok(()),
    ));
    *changed_fixture.status.current_call_id.lock().unwrap() = Some("call_end_b".into());
    poll_companion_end_caller(
        &mut changed_pending,
        &changed_fixture.tracker,
        changed_fixture.status.as_ref(),
        &changed_fixture.media,
        Instant::now(),
    );
    assert_eq!(
        changed_rx.recv().unwrap().unwrap_err().code,
        "physical_call_changed"
    );
    assert_eq!(
        changed_fixture.media.snapshot().service_mode,
        crate::remote_media::ServiceMode::ReturningToAokie
    );
}

#[cfg(aokie_radio)]
#[test]
fn companion_end_caller_duplicate_is_refused_without_disturbing_first_reply() {
    let mut fixture = companion_end_caller_fixture();
    let (first_tx, first_rx) = std::sync::mpsc::channel();
    let (second_tx, second_rx) = std::sync::mpsc::channel();
    let mut pending = None;
    assert!(start_companion_end_caller(
        fixture.request.clone(),
        first_tx,
        &mut fixture.tracker,
        fixture.status.as_ref(),
        &fixture.media,
        &mut pending,
        Instant::now(),
        || Ok(()),
    ));
    assert!(!start_companion_end_caller(
        fixture.request.clone(),
        second_tx,
        &mut fixture.tracker,
        fixture.status.as_ref(),
        &fixture.media,
        &mut pending,
        Instant::now(),
        || panic!("a duplicate must never enqueue another physical hangup"),
    ));
    assert_eq!(
        second_rx.recv().unwrap().unwrap_err().code,
        "end_caller_pending"
    );
    assert!(matches!(
        first_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    complete_companion_end_caller(&mut pending, &fixture.request.call_id);
    assert_eq!(first_rx.recv().unwrap(), Ok(()));
}

// ── AOK-CTRL-001: fake-clock deadline / silence / hangup-policy tests ──
// Every decision function takes `now` (the clock seam): tests fabricate
// instants by offsetting one base Instant — fully deterministic.

#[cfg(feature = "voice")]
use std::time::{Duration as D, Instant};

#[cfg(feature = "voice")]
#[test]
fn reply_side_effect_fence_rejects_an_actual_call_transition() {
    let remote = crate::remote_media::RemoteMediaHandle::spawn().unwrap();
    remote.observe_physical_call(Some("call_reply_a"), true);
    let owner = remote
        .aokie_owner_fence()
        .expect("the active Aokie call has an owner fence");
    assert!(aokie_owner_for_call(&remote, "call_reply_a").is_some());
    assert!(
        aokie_owner_for_call(&remote, "call_reply_b").is_none(),
        "a reply can never borrow authority from a different foreground leg"
    );
    assert!(reply_owner_is_current(&remote, Some(&owner)));

    // Drive the same public physical transition used by the radio loop.
    remote.observe_physical_call(Some("call_reply_b"), true);
    assert!(!reply_owner_is_current(&remote, Some(&owner)));
    let next = remote
        .aokie_owner_fence()
        .expect("the replacement Aokie call has its own fence");
    assert!(reply_owner_is_current(&remote, Some(&next)));
    assert!(!reply_owner_is_current(&remote, None));
}

/// Auto-answer's answer to the call that rings, as the radio loop sends it
/// (`send_auto_answer`): what the phone's answer then finds.
fn aokie_answers(tracker: &mut crate::call_session::SessionTracker) {
    send_auto_answer(tracker.current_mut().expect("a call rings"), || Ok(())).unwrap();
}

/// review 1 #2: the no-SCO watchdog acts only on a call the receptionist
/// runs. The owner's own call (answered on the handset after it was left
/// ringing, or with nobody in Aokie answering it, or dialed there) keeps its
/// audio on the earpiece: no AT+BCC, no dead-air hangup.
#[test]
fn no_sco_watchdog_leaves_the_owners_own_calls_alone() {
    let mut tracker = crate::call_session::SessionTracker::new();
    tracker.ring("call_left".into(), "2026-10-18T01:00:00Z".into());
    assert_eq!(dead_air_watch_call(tracker.current()), None, "still ringing");
    tracker.current_mut().unwrap().left_ringing = true;
    tracker.answered();
    assert_eq!(dead_air_watch_call(tracker.current()), None, "the owner answered on the handset");
    tracker.terminate();

    tracker.ring("call_picked_up".into(), "2026-10-18T01:00:30Z".into());
    tracker.answered();
    assert_eq!(dead_air_watch_call(tracker.current()), None, "picked up on the phone before Aokie answered");
    tracker.terminate();

    tracker.dial("call_handset".into(), Some("0491 570 156".into()), "2026-10-18T01:01:00Z".into(), false);
    tracker.answered();
    assert_eq!(dead_air_watch_call(tracker.current()), None, "the owner dialed on the handset");
    tracker.terminate();

    tracker.ring("call_ours".into(), "2026-10-18T01:02:00Z".into());
    aokie_answers(&mut tracker);
    tracker.answered();
    assert_eq!(dead_air_watch_call(tracker.current()).as_deref(), Some("call_ours"));
    tracker.terminate();

    tracker.dial("call_agent".into(), Some("0400111222".into()), "2026-10-18T01:03:00Z".into(), true);
    tracker.answered();
    assert_eq!(dead_air_watch_call(tracker.current()).as_deref(), Some("call_agent"));
}

/// Review 3 #1: the owner moves the receptionist's live call to the handset
/// (its audio closes with reason 0x13, the call goes on). The no-audio
/// watchdog leaves it alone, as an owner's call: no AT+BCC pulling the
/// audio back, no hang-up at 8 s as `device_lost`. When the audio comes back
/// to the dongle the call is the receptionist's again. Audio that drops for
/// another reason keeps the watchdog.
#[test]
fn audio_moved_to_the_handset_is_left_there() {
    use aokie_dongle::bluetooth::BluetoothEvent as E;
    let status = std::sync::Arc::new(RadioStatus::default());
    let mut tracker = crate::call_session::SessionTracker::new();
    let mut sink = crate::event_bridge::VecSink::default();
    let audio_up = || E::AudioConnected { codec: "mSBC".into(), sample_rate: 16_000, armed: true };
    handle_event(E::DeviceConnected("AA:BB:CC:00:00:01".into()), &mut tracker, None, &mut sink, &status);
    handle_event(E::CallIncoming, &mut tracker, None, &mut sink, &status);
    aokie_answers(&mut tracker);
    handle_event(E::CallAnswered, &mut tracker, None, &mut sink, &status);
    handle_event(audio_up(), &mut tracker, None, &mut sink, &status);
    let id = tracker.call_id().unwrap().to_string();
    assert_eq!(dead_air_watch_call(tracker.current()).as_deref(), Some(id.as_str()));

    // Another reason: the watchdog still watches.
    handle_event(E::AudioDisconnected, &mut tracker, None, &mut sink, &status);
    assert_eq!(dead_air_watch_call(tracker.current()).as_deref(), Some(id.as_str()));
    // The phone moved it to the handset.
    handle_event(E::AudioOnHandset, &mut tracker, None, &mut sink, &status);
    assert!(tracker.current().unwrap().audio_on_handset());
    assert_eq!(dead_air_watch_call(tracker.current()), None, "the owner has it on the handset");
    assert!(tracker.current().unwrap().receptionist_owns(), "the call is still hers to take back");
    // The audio comes back: hers again, watched again.
    handle_event(audio_up(), &mut tracker, None, &mut sink, &status);
    assert!(!tracker.current().unwrap().audio_on_handset());
    assert_eq!(dead_air_watch_call(tracker.current()).as_deref(), Some(id.as_str()));

    // Our own call switch bounces the audio: not the handset.
    *status.switch_in_flight.lock().unwrap() = Some((id.clone(), std::time::Instant::now()));
    handle_event(E::AudioDisconnected, &mut tracker, None, &mut sink, &status);
    handle_event(E::AudioOnHandset, &mut tracker, None, &mut sink, &status);
    assert!(!tracker.current().unwrap().audio_on_handset());
}

#[cfg(feature = "voice")]
#[test]
fn no_sco_watchdog_times_the_continuous_outage_not_total_call_age() {
    let t0 = Instant::now();
    let mut watchdog = NoScoWatchdog::default();

    assert_eq!(
        watchdog.check(Some("call_a"), false, false, true, false, t0),
        None
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            t0 + D::from_millis(2_499),
        ),
        None
    );
    // The AT+BCC self-heal fires once per outage, well before the hangup.
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            t0 + D::from_millis(2_500),
        ),
        Some(NoScoAction::NudgeCodecConnection)
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            t0 + D::from_millis(7_999),
        ),
        None
    );

    // Recovery erases the old outage. A later drop gets a full grace
    // period even though the call itself is now much older than eight seconds.
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            true,
            false,
            true,
            false,
            t0 + D::from_secs(100),
        ),
        None
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            t0 + D::from_secs(200),
        ),
        None
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            t0 + D::from_millis(202_600),
        ),
        Some(NoScoAction::NudgeCodecConnection),
        "the fresh outage re-arms the nudge"
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            t0 + D::from_secs(208),
        ),
        Some(NoScoAction::HangUp)
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            t0 + D::from_secs(220),
        ),
        None,
        "one outage emits at most one CHUP request"
    );
}

#[cfg(feature = "voice")]
#[test]
fn no_sco_owner_race_starts_a_fresh_aokie_grace_period() {
    let t0 = Instant::now();
    let mut watchdog = NoScoWatchdog::default();

    assert_eq!(
        watchdog.check(Some("call_a"), false, false, true, false, t0),
        None
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            t0 + D::from_secs(3),
        ),
        Some(NoScoAction::NudgeCodecConnection)
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            t0 + D::from_secs(8),
        ),
        Some(NoScoAction::HangUp)
    );

    // The physical action lost its exact-owner race because a complete
    // Companion claim-and-return crossed it. The replacement Aokie owner
    // must receive a whole new eight-second SCO recovery window.
    let returned_at = t0 + D::from_millis(8_250);
    watchdog.rearm_after_owner_race(returned_at);
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            returned_at + D::from_millis(2_600),
        ),
        Some(NoScoAction::NudgeCodecConnection),
        "the fresh owner window re-arms the audio self-heal too"
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            returned_at + D::from_millis(7_999),
        ),
        None
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            returned_at + D::from_secs(8),
        ),
        Some(NoScoAction::HangUp)
    );
}

#[cfg(feature = "voice")]
#[test]
fn no_sco_watchdog_returns_remote_owner_then_grants_fresh_aokie_grace() {
    let t0 = Instant::now();
    let mut watchdog = NoScoWatchdog::default();

    assert_eq!(
        watchdog.check(Some("call_a"), false, false, false, true, t0),
        Some(NoScoAction::RequestRemoteReturn)
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            false,
            true,
            t0 + D::from_secs(30),
        ),
        None,
        "remote ownership is never ended by the hardware watchdog"
    );

    // The authoritative return completed after a long outage. Its first
    // Aokie-owned tick starts a new grace period instead of hanging up.
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            t0 + D::from_secs(31),
        ),
        None
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            t0 + D::from_secs(34),
        ),
        Some(NoScoAction::NudgeCodecConnection),
        "the fresh grace window includes a fresh audio self-heal"
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            t0 + D::from_secs(38),
        ),
        None
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            t0 + D::from_secs(39),
        ),
        Some(NoScoAction::HangUp)
    );

    // An expected CHLD bounce resets rather than merely pauses the clock.
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            true,
            true,
            false,
            t0 + D::from_secs(40),
        ),
        None
    );
    assert_eq!(
        watchdog.check(
            Some("call_a"),
            false,
            false,
            true,
            false,
            t0 + D::from_secs(100),
        ),
        None
    );
}

/// sendAudio and audioTranscript are INDEPENDENT (2026-07-17): either
/// alone must arm the shared per-turn audio capture; the attach gate
/// stays sendAudio-only and the correction gate audioTranscript-only.
#[cfg(feature = "voice")]
#[test]
fn audio_lanes_are_independently_selectable() {
    // (agent, sendAudio env, audioTranscript env) → (attach, correct, capture)
    assert_eq!(audio_lane_gates(true, false, false), (false, false, false));
    // Direct audio only: attach + capture, NO side-run corrections.
    assert_eq!(audio_lane_gates(true, true, false), (true, false, true));
    // Corrections only (text-only reply model): capture still runs so
    // the correction lane has PCM to hear — no reply attach.
    assert_eq!(audio_lane_gates(true, false, true), (false, true, true));
    assert_eq!(audio_lane_gates(true, true, true), (true, true, true));
    // Both are agent-mode features: nothing arms without the agent.
    assert_eq!(audio_lane_gates(false, true, true), (false, false, false));
}

/// The reply watchdog names WHICH deadline expired: first-activity (the
/// endpoint accepted but never produced stream data), idle (mid-stream
/// stall — the per-read deadline VOICE-001 deferred), or total.
#[cfg(feature = "voice")]
#[test]
fn reply_deadlines_fire_by_phase_and_stay_quiet_on_progress() {
    let cfg = ReplyDeadlines {
        first_activity: D::from_secs(10),
        idle: D::from_secs(8),
        total: D::from_secs(60),
    };
    let t0 = Instant::now();

    // Healthy: fresh activity, inside every window.
    assert_eq!(
        reply_deadline_exceeded(&cfg, t0, Some(t0 + D::from_secs(29)), t0 + D::from_secs(30)),
        None
    );
    // No first token yet, but still inside the first-activity window.
    assert_eq!(
        reply_deadline_exceeded(&cfg, t0, None, t0 + D::from_secs(9)),
        None
    );
    // First-activity deadline.
    let msg = reply_deadline_exceeded(&cfg, t0, None, t0 + D::from_secs(10)).unwrap();
    assert!(msg.contains("first-activity"), "{msg}");
    // Idle (per-read) deadline: activity happened, then the stream stalled.
    let msg =
        reply_deadline_exceeded(&cfg, t0, Some(t0 + D::from_secs(5)), t0 + D::from_secs(13))
            .unwrap();
    assert!(msg.contains("idle deadline"), "{msg}");
    // Total deadline wins even with fresh activity (a stream that trickles
    // forever must still end).
    let msg =
        reply_deadline_exceeded(&cfg, t0, Some(t0 + D::from_secs(59)), t0 + D::from_secs(60))
            .unwrap();
    assert!(msg.contains("total deadline"), "{msg}");
}

/// The max-silence timer: first expiry prompts, a second silent window
/// hangs up, any activity resets BOTH the window and the prompt state,
/// and a zero window disables the timer entirely.
#[cfg(feature = "voice")]
#[test]
fn silence_timer_prompts_then_hangs_up_and_activity_resets() {
    let t0 = Instant::now();
    let mut timer = SilenceTimer::new(D::from_secs(30), t0);

    assert_eq!(timer.check(t0 + D::from_secs(29)), None);
    assert_eq!(
        timer.check(t0 + D::from_secs(30)),
        Some(SilenceAction::Prompt)
    );
    // The prompt restarted the window — not an instant hangup.
    assert_eq!(timer.check(t0 + D::from_secs(31)), None);
    assert_eq!(
        timer.check(t0 + D::from_secs(60)),
        Some(SilenceAction::HangUp)
    );

    // Activity after a prompt forgives it: the next expiry prompts again.
    let mut timer = SilenceTimer::new(D::from_secs(30), t0);
    assert_eq!(
        timer.check(t0 + D::from_secs(30)),
        Some(SilenceAction::Prompt)
    );
    timer.note_activity(t0 + D::from_secs(40));
    assert_eq!(timer.check(t0 + D::from_secs(69)), None);
    assert_eq!(
        timer.check(t0 + D::from_secs(70)),
        Some(SilenceAction::Prompt)
    );

    // Zero window = disabled.
    let mut off = SilenceTimer::new(D::ZERO, t0);
    assert_eq!(off.check(t0 + D::from_secs(3600)), None);
}

/// A human/consult route owns the conversational clock. Repeated reserved
/// passes reset both the elapsed window and an already-issued check-in, so
/// returning the caller to Aokie can never inherit a stale second-window
/// hangup.
#[cfg(feature = "voice")]
#[test]
fn silence_timer_gets_a_full_new_window_after_remote_ownership() {
    let t0 = Instant::now();
    let mut timer = SilenceTimer::new(D::from_secs(30), t0);
    assert_eq!(
        timer.check(t0 + D::from_secs(30)),
        Some(SilenceAction::Prompt)
    );

    // These note_activity calls model each main-loop pass while the radio
    // is reserved. The final one is immediately before Return to Aokie.
    timer.note_activity(t0 + D::from_secs(45));
    timer.note_activity(t0 + D::from_secs(90));

    assert_eq!(timer.check(t0 + D::from_secs(119)), None);
    assert_eq!(
        timer.check(t0 + D::from_secs(120)),
        Some(SilenceAction::Prompt),
        "return starts with a prompt window, never the stale hangup phase"
    );
}

/// The agent-hangup POLICY: the LLM's marker is only a request — barge,
/// operator ownership, the fail-safe, an unproven farewell and a farewell
/// that ASKS A QUESTION all veto it; a valid request waits out the
/// farewell's computed playout drain.
#[cfg(feature = "voice")]
#[test]
fn agent_hangup_policy_vetoes_and_computes_the_drain() {
    let t0 = Instant::now();
    let dur = D::from_secs(2);

    // No request → skip.
    assert!(matches!(
        agent_hangup_verdict(false, true, false, false, false, true, false, t0, dur, t0),
        HangupVerdict::Skip(_)
    ));
    // A stale/remote-owned route vetoes an otherwise valid request.
    let HangupVerdict::Skip(reason) =
        agent_hangup_verdict(true, false, false, false, false, true, false, t0, dur, t0)
    else {
        panic!("a stale Aokie owner fence must veto autonomous hangup");
    };
    assert!(reason.contains("owner fence"), "{reason}");
    // Barge / operator / fail-safe veto.
    for (barged, operator, failsafe) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        assert!(matches!(
            agent_hangup_verdict(
                true, true, barged, operator, failsafe, true, false, t0, dur, t0
            ),
            HangupVerdict::Skip(_)
        ));
    }
    // Farewell never played → the dead-air fail-safe owns the ending.
    assert!(matches!(
        agent_hangup_verdict(
            true,
            true,
            false,
            false,
            false,
            false,
            false,
            t0,
            D::ZERO,
            t0
        ),
        HangupVerdict::Skip(_)
    ));
    // Live report 2026-07-13: "Is there anything else I can help you
    // with? [[END_CALL]]" hung up on its own question — a farewell that
    // asks anything must WAIT for the answer instead.
    let verdict =
        agent_hangup_verdict(true, true, false, false, false, true, true, t0, dur, t0);
    let HangupVerdict::Skip(reason) = verdict else {
        panic!("a questioning farewell must not hang up");
    };
    assert!(
        reason.contains("question"),
        "reason names the cause: {reason}"
    );
    // Valid: the wait is the REMAINING playout + margin (queued 2s, 1s
    // already elapsed → ~1.4s), bounded.
    let HangupVerdict::Proceed { wait } = agent_hangup_verdict(
        true,
        true,
        false,
        false,
        false,
        true,
        false,
        t0,
        dur,
        t0 + D::from_secs(1),
    ) else {
        panic!("expected Proceed");
    };
    assert_eq!(wait, D::from_millis(1400));
}

/// Drain math: remaining playout + margin, zero once already drained,
/// capped for pathological durations.
#[cfg(feature = "voice")]
#[test]
fn playout_drain_wait_is_remaining_playout_bounded() {
    let t0 = Instant::now();
    // 3s queued, 1s elapsed → 2s remaining + 400ms margin.
    assert_eq!(
        playout_drain_wait(t0, D::from_secs(3), t0 + D::from_secs(1)),
        D::from_millis(2400)
    );
    // Fully drained long ago → zero (no blind sleep).
    assert_eq!(
        playout_drain_wait(t0, D::from_secs(1), t0 + D::from_secs(10)),
        D::ZERO
    );
    // Pathological queue → capped.
    assert_eq!(
        playout_drain_wait(t0, D::from_secs(120), t0),
        D::from_secs(8)
    );
}

/// The control probe: hangup/reject stop playback and are recorded (sticky);
/// every other control parks in arrival order for the main loop.
#[cfg(feature = "voice")]
#[test]
fn control_probe_catches_urgent_actions_and_parks_the_rest() {
    let (tx, rx) = std::sync::mpsc::channel::<RadioControl>();
    let mut parked = std::collections::VecDeque::new();
    let mut probe = ControlProbe::new(&rx, &mut parked, None);

    assert!(!probe.poll(), "no controls yet");

    tx.send(RadioControl::StopPairing).unwrap();
    tx.send(RadioControl::Hangup {
        op: Some("op_1".into()),
        call_id: Some("call_a".into()),
    })
    .unwrap();
    tx.send(RadioControl::StartPairing { seconds: 30 }).unwrap();

    assert!(probe.poll(), "hangup must stop playback");
    assert_eq!(
        probe.action,
        Some(CancelAction::Hangup {
            op: Some("op_1".into()),
            call_id: Some("call_a".into()),
        })
    );
    // Sticky once set, and the pre-hangup control was parked in order.
    assert!(probe.poll());
    drop(probe);
    assert!(matches!(parked.front(), Some(RadioControl::StopPairing)));

    // Reject is urgent too.
    let mut parked = std::collections::VecDeque::new();
    let mut probe = ControlProbe::new(&rx, &mut parked, None);
    // The StartPairing sent above is still queued — it parks first.
    tx.send(RadioControl::Reject { op: None, call_id: None }).unwrap();
    assert!(probe.poll());
    assert_eq!(probe.action, Some(CancelAction::Reject { op: None, call_id: None }));
    drop(probe);
    assert!(matches!(
        parked.front(),
        Some(RadioControl::StartPairing { seconds: 30 })
    ));
}

/// Review 11: a hang-up or reject accepted for another call (the one before the
/// switchboard brought this caller forward) does not stop this caller's speech,
/// nor reads as the operator ending this call: it parks, and the control loop
/// refuses it. One for this call still stops the speech. One caught during a
/// hold or resume line is handed back, not dropped.
#[cfg(feature = "voice")]
#[test]
fn control_probe_parks_a_cancel_for_another_call_and_a_caught_one_is_handed_back() {
    let (tx, rx) = std::sync::mpsc::channel::<RadioControl>();
    let mut parked = std::collections::VecDeque::new();
    let mut probe = ControlProbe::new(&rx, &mut parked, Some("call_b"));
    tx.send(RadioControl::Hangup {
        op: Some("op_a".into()),
        call_id: Some("call_a".into()),
    })
    .unwrap();
    tx.send(RadioControl::Reject {
        op: None,
        call_id: Some("call_a".into()),
    })
    .unwrap();
    assert!(!probe.poll(), "another call's hang-up and reject do not stop this speech");
    tx.send(RadioControl::Hangup {
        op: Some("op_b".into()),
        call_id: Some("call_b".into()),
    })
    .unwrap();
    assert!(probe.poll(), "this call's hang-up does");
    assert_eq!(
        probe.action,
        Some(CancelAction::Hangup {
            op: Some("op_b".into()),
            call_id: Some("call_b".into()),
        })
    );
    drop(probe);
    assert_eq!(parked.len(), 2, "the other call's two are parked for the control loop");
    assert!(matches!(parked.front(), Some(RadioControl::Hangup { call_id: Some(id), .. }) if id == "call_a"));

    requeue_cancel(
        CancelAction::Reject {
            op: Some("op_c".into()),
            call_id: Some("call_b".into()),
        },
        &mut parked,
    );
    assert!(matches!(parked.back(), Some(RadioControl::Reject { op: Some(op), .. }) if op == "op_c"));
}

/// VOICE-001: the dead-air decision — the fail-safe (apologise + hang up)
/// fires ONLY when nothing audibly played and nothing else explains the
/// silence. A barge means the caller is talking; an operator action means
/// a human owns the call; any audible sentence = transient, keep going.
#[cfg(feature = "voice")]
#[test]
fn dead_air_fires_only_on_unexplained_total_silence() {
    assert!(
        reply_left_dead_air(false, false, false),
        "total silence = dead air"
    );
    assert!(
        !reply_left_dead_air(true, false, false),
        "partial reply is transient"
    );
    assert!(
        !reply_left_dead_air(false, true, false),
        "barge = caller talking"
    );
    assert!(
        !reply_left_dead_air(false, false, true),
        "operator owns the call"
    );
    assert!(!reply_left_dead_air(true, true, true));
    // The canned apology must be non-trivial speech, not a stub.
    assert!(FALLBACK_LINE.len() > 40 && FALLBACK_LINE.contains("sorry"));
}

#[test]
fn spoofable_ani_never_grants_manager_access_without_pin() {
    assert!(!manager_access_allowed(false, true));
    assert!(!manager_access_allowed(true, false));
    assert!(!manager_access_allowed(false, false));
    assert!(manager_access_allowed(true, true));
}

/// Phase 1 abuse handling: the notice is fixed ASCII speech (straight to
/// TTS), the standing instruction teaches EXACTLY the marker the pump
/// detects, and it explicitly protects ordinary frustration from being
/// flagged. The prompt composer must always carry the rule.
#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn abuse_notice_and_instruction_are_wired() {
    assert!(ABUSE_LINE.len() > 30 && ABUSE_LINE.contains("abusive"));
    assert!(ABUSE_LINE.is_ascii(), "the notice goes straight to TTS");
    assert!(ABUSE_INSTRUCTION.contains("[[ABUSE]]"));
    assert!(ABUSE_INSTRUCTION.contains("NOT abuse"));
    let p = compose_agent_system_prompt("persona", false, None, false);
    assert!(p.contains("[[ABUSE]]"), "prompt must teach the marker");
    let p2 = compose_agent_system_prompt("persona", true, None, false);
    assert!(p2.contains("[[ABUSE]]"));
    // The MANAGER marker is taught ONLY on manager-number calls: an
    // ordinary caller's prompt must never mention it (live calls
    // 8c689f13 + 0576e7eb: own-bookings questions kept getting marked
    // manager-only despite ever-sharper challenge wording).
    assert!(
        !p.contains("[[MANAGER"),
        "ordinary calls must not be taught the manager marker"
    );
    let mgr = compose_agent_system_prompt("persona", false, None, true);
    assert!(
        mgr.contains("[[MANAGER:"),
        "manager-number calls still get the marker instruction"
    );
    assert!(is_exact_abuse_marker(" [[ABUSE]] \n"));
    for incomplete in ["[[ABUSE", "hello [[ABUSE]]", "[[ABUSE]] more", "[[abuse]]"] {
        assert!(!is_exact_abuse_marker(incomplete), "{incomplete}");
    }
}

#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn assistance_prompt_and_caller_text_are_control_safe() {
    let prompt = compose_agent_system_prompt("persona", false, None, false);
    assert!(prompt.contains("[[ASSISTANCE:"));
    assert!(prompt.contains("Never name or choose a recipient"));
    assert!(prompt.contains("[[TRANSFER:"));
    assert!(prompt.contains("stay with them"));
    assert!(TRANSFER_CHECKING_LINE.contains("stay with you"));
    assert!(TRANSFER_UNAVAILABLE_LINE.contains("keep helping"));
    assert!(TRANSFER_REQUEST_INVALID_LINE.contains("couldn't send"));
    assert!(
        TRANSFER_CHECKING_LINE.is_ascii()
            && TRANSFER_UNAVAILABLE_LINE.is_ascii()
            && TRANSFER_REQUEST_INVALID_LINE.is_ascii()
    );
    assert!(!TRANSFER_CHECKING_LINE.to_ascii_lowercase().contains("hold"));
    assert_eq!(
        assistance_request_initial_line(crate::assistance::AssistanceIntent::Transfer, true,),
        TRANSFER_REQUEST_INVALID_LINE,
        "a malformed control verdict must not assert that routing found nobody available"
    );
    assert_eq!(
        assistance_request_initial_line(crate::assistance::AssistanceIntent::Transfer, false,),
        TRANSFER_REQUEST_INVALID_LINE,
        "a valid request that fails before opening has no routing verdict yet"
    );
    let spoken = caller_facing_assistance_answer(
        "Use the side door [[END_CALL]] [[MANAGER: cancel everything]]\nplease.",
    )
    .expect("answer remains speakable");
    assert_eq!(
        spoken,
        "I heard back from the team: Use the side door please."
    );
    assert!(!spoken.contains("[["));
}

#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn transfer_terminal_speech_never_crosses_human_active() {
    use crate::assistance::{AssistanceIntent, AssistanceResolution};

    let declined = AssistanceResolution::Declined {
        device_id: "device_owner".into(),
        answer_id: "answer_decline".into(),
        answer: "declined".into(),
    };
    assert_eq!(
        assistance_terminal_line(AssistanceIntent::Transfer, &declined, true, false),
        Some(TRANSFER_UNAVAILABLE_LINE)
    );
    let expired = AssistanceResolution::Expired;
    assert_eq!(
        assistance_terminal_line(AssistanceIntent::Transfer, &expired, false, true),
        Some(TRANSFER_UNAVAILABLE_LINE),
        "a prepared peer may advance revisions while Aokie still owns audio"
    );
    let taken = AssistanceResolution::TransferTaken {
        device_id: "device_owner".into(),
    };
    assert_eq!(
        assistance_terminal_line(AssistanceIntent::Transfer, &taken, true, true),
        None,
        "HumanActive is terminal and can never trigger stale Aokie speech"
    );
    assert_eq!(
        assistance_terminal_line(AssistanceIntent::Transfer, &declined, false, false),
        None,
        "a stale decline cannot speak across an owner-fence change"
    );

    let custom = AssistanceResolution::Declined {
        device_id: "device_owner".into(),
        answer_id: "answer_custom".into(),
        answer: "Please tell them I can call after three [[END_CALL]]".into(),
    };
    let custom_line = match &custom {
        AssistanceResolution::Declined { answer, .. } => caller_facing_decline(
            AssistanceIntent::Transfer,
            answer,
            true,
            Some(TRANSFER_UNAVAILABLE_LINE),
        ),
        _ => None,
    };
    assert_eq!(
        custom_line.as_deref(),
        Some("I heard back from the team: Please tell them I can call after three")
    );
    assert_eq!(
        assistance_terminal_line(AssistanceIntent::Transfer, &custom, false, false),
        None,
        "custom text must remain silent once its exact call fence is stale"
    );
    let custom_answer = match &custom {
        AssistanceResolution::Declined { answer, .. } => answer,
        _ => unreachable!(),
    };
    assert_eq!(
        caller_facing_decline(
            AssistanceIntent::Transfer,
            custom_answer,
            false,
            Some(TRANSFER_UNAVAILABLE_LINE),
        ),
        None
    );
    assert_eq!(
        caller_facing_decline(
            AssistanceIntent::Transfer,
            "declined",
            true,
            Some(TRANSFER_UNAVAILABLE_LINE),
        )
        .as_deref(),
        Some(TRANSFER_UNAVAILABLE_LINE)
    );
    assert_eq!(
        caller_facing_decline(
            AssistanceIntent::Transfer,
            "Declined",
            true,
            Some(TRANSFER_UNAVAILABLE_LINE),
        )
        .as_deref(),
        Some("I heard back from the team: Declined"),
        "only the exact protocol sentinel suppresses user-authored wording"
    );
}

#[test]
fn assistance_audit_lifecycle_is_redacted_durable_and_one_shot() {
    let (mut answered_lifecycle, requested) =
        AssistanceAuditLifecycle::opened("assist_safe", "call_safe");
    assert_eq!(
        requested.name,
        crate::contract::events::CALL_ASSISTANCE_REQUESTED
    );
    assert_eq!(requested.correlation_id, "call_safe");
    assert_eq!(
        requested.idempotency_key,
        "aokie:call_safe:assistance.requested.assist_safe:v1"
    );
    assert_eq!(requested.data["requestId"], json!("assist_safe"));
    assert_eq!(requested.data["callId"], json!("call_safe"));
    assert_eq!(requested.data["outcome"], json!("requested"));
    assert_eq!(requested.data["urgency"], json!("normal"));
    assert!(requested.data["at"].is_string());
    assert_eq!(requested.data.as_object().expect("object").len(), 5);

    let answered = answered_lifecycle
        .resolve(AssistanceAuditResolution::Answered("device_staff_1"))
        .expect("first resolution emits");
    assert_eq!(
        answered.name,
        crate::contract::events::CALL_ASSISTANCE_RESOLVED
    );
    assert_eq!(
        answered.idempotency_key,
        "aokie:call_safe:assistance.resolved.assist_safe:v1"
    );
    assert_eq!(answered.data["outcome"], json!("answered"));
    assert_eq!(answered.data["responderDeviceId"], json!("device_staff_1"));
    assert!(answered_lifecycle
        .resolve(AssistanceAuditResolution::Answered("device_staff_1"))
        .is_none());

    let (mut expired_lifecycle, _) =
        AssistanceAuditLifecycle::opened("assist_expired", "call_safe");
    let expired = expired_lifecycle
        .resolve(AssistanceAuditResolution::Expired)
        .expect("expiry emits");
    assert_eq!(expired.data["outcome"], json!("expired"));
    assert!(expired.data.get("responderDeviceId").is_none());
    assert!(expired_lifecycle
        .resolve(AssistanceAuditResolution::Expired)
        .is_none());

    let (mut transferred_lifecycle, _) =
        AssistanceAuditLifecycle::opened("assist_transfer", "call_safe");
    let transferred = transferred_lifecycle
        .resolve(AssistanceAuditResolution::Transferred("device_owner"))
        .expect("transfer emits once");
    assert_eq!(transferred.data["outcome"], json!("transferred"));
    assert_eq!(transferred.data["responderDeviceId"], json!("device_owner"));

    let (mut declined_lifecycle, _) =
        AssistanceAuditLifecycle::opened("assist_declined", "call_safe");
    let declined = declined_lifecycle
        .resolve(AssistanceAuditResolution::Declined("device_owner"))
        .expect("decline emits once");
    assert_eq!(declined.data["outcome"], json!("declined"));
    assert_eq!(declined.data["responderDeviceId"], json!("device_owner"));

    let (mut unavailable_lifecycle, _) =
        AssistanceAuditLifecycle::opened("assist_unavailable", "call_safe");
    let unavailable = unavailable_lifecycle
        .resolve(AssistanceAuditResolution::Unavailable)
        .expect("unavailable emits once");
    assert_eq!(unavailable.data["outcome"], json!("unavailable"));
    assert!(unavailable.data.get("responderDeviceId").is_none());

    // The audit constructor has no sensitive-text input and its exact
    // payload allow-list excludes every real-time assistance content key.
    for event in [
        &requested,
        &answered,
        &expired,
        &transferred,
        &declined,
        &unavailable,
    ] {
        let data = event.data.as_object().expect("object");
        for forbidden in ["question", "context", "answer", "transcript", "text"] {
            assert!(
                !data.contains_key(forbidden),
                "{forbidden} leaked into {}: {data:?}",
                event.name
            );
        }
    }
}

/// The agent-hangup end-call marker must be stripped from spoken/recorded
/// text (tolerant to small-model bracket/case variants) and its presence
/// detected so the plugin knows to hang up after the goodbye.
#[cfg(feature = "voice")]
#[test]
fn end_call_marker_stripping() {
    let (t, f) = strip_end_call_marker("Thanks, goodbye! [[END_CALL]]");
    assert_eq!(t, "Thanks, goodbye!");
    assert!(f);
    // bare + lowercase variant
    let (t, f) = strip_end_call_marker("See you soon. end_call");
    assert_eq!(t, "See you soon.");
    assert!(f);
    // single brackets, mixed case
    let (t, f) = strip_end_call_marker("Bye now [End_Call]");
    assert_eq!(t, "Bye now");
    assert!(f);
    // a marker-only sentence collapses to empty (nothing is spoken)
    let (t, f) = strip_end_call_marker("[[END_CALL]]");
    assert_eq!(t, "");
    assert!(f);
    // no marker: text is unchanged and the flag stays false
    let (t, f) = strip_end_call_marker("How else can I help?");
    assert_eq!(t, "How else can I help?");
    assert!(!f);
}

/// The bare tokens are a SUBSTRING of ordinary English, and an unanchored
/// search hung callers up mid-sentence while mangling the words on the way out:
/// "I'd recommend calling back" was spoken as "I'd recomming back" and then the
/// line dropped. Every phrase below is something a receptionist says.
#[cfg(feature = "voice")]
#[test]
fn an_ordinary_sentence_is_never_mistaken_for_the_end_call_marker() {
    for phrase in [
        "I'd recommend calling back tomorrow.",
        "We had a weekend call about that.",
        "A friend called earlier.",
        "I can attend calls until five.",
        "Please recommend calling the office.",
    ] {
        let (text, hangup) = strip_end_call_marker(phrase);
        assert_eq!(text, phrase, "the words must reach the caller unaltered");
        assert!(!hangup, "{phrase:?} must not hang up the call");
    }

    // The marker still works when it stands on its own, whatever punctuation
    // or bracketing surrounds it.
    for (input, want) in [
        ("Thanks, goodbye. END_CALL", "Thanks, goodbye."),
        ("Thanks, goodbye. end call", "Thanks, goodbye."),
        ("Bye! (END_CALL)", "Bye! ()"),
        ("Bye now [[end_call]]", "Bye now"),
    ] {
        let (text, hangup) = strip_end_call_marker(input);
        assert_eq!(text, want, "input {input:?}");
        assert!(hangup, "{input:?} must still end the call");
    }
}

/// AK-008: the barge scan must CAPTURE the audio it inspects and remember
/// where speech started, so the caller's words spoken over Aokie are
/// prepended to their turn instead of being consumed by detection.
#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn barge_scan_captures_audio_and_marks_speech_start() {
    let frame = 80usize; // 10 ms @ 8 kHz
    let mut speech_frames = 0u32;
    let mut captured: Vec<i16> = Vec::new();
    let mut speech_start: Option<usize> = None;

    // 1) Silence first: captured grows, no speech start, no trip.
    let silence = vec![0i16; frame * 5];
    let tripped = scan_barge_frames(
        &silence,
        frame,
        350.0,
        500.0,
        true,
        &mut speech_frames,
        3,
        &mut captured,
        &mut speech_start,
    );
    assert!(!tripped);
    assert_eq!(captured.len(), frame * 5);
    assert_eq!(speech_start, None);
    assert_eq!(speech_frames, 0);

    // 2) Loud speech: start is marked at ITS offset (after the silence),
    //    and 3 sustained frames trip the barge.
    let loud = vec![8000i16; frame * 3];
    let tripped = scan_barge_frames(
        &loud,
        frame,
        350.0,
        500.0,
        true,
        &mut speech_frames,
        3,
        &mut captured,
        &mut speech_start,
    );
    assert!(tripped);
    assert_eq!(
        speech_start,
        Some(frame * 5),
        "speech starts where the loud audio began"
    );
    // The loud chunk was captured too — nothing was consumed by detection.
    assert_eq!(captured.len(), frame * 8);

    // 3) QUIET speech (above the capture gate, below the trip threshold —
    //    the AEC-suppressed-overlap band): marked + captured for the
    //    scratchpad, but never barges.
    let mut frames2 = 0u32;
    let mut cap2: Vec<i16> = Vec::new();
    let mut start2: Option<usize> = None;
    let quiet = vec![420i16; frame * 6];
    let tripped = scan_barge_frames(
        &quiet,
        frame,
        350.0,
        500.0,
        true,
        &mut frames2,
        3,
        &mut cap2,
        &mut start2,
    );
    assert!(!tripped, "sub-trip speech never barges");
    assert_eq!(start2, Some(0), "but the scratchpad hears it");
}

/// Span interrupt policy: a Yield span stops the instant the barge trips;
/// a FinishSpan span (phone number, [[important]] detail) keeps playing
/// through its bounded extension and then stops; an urgent control
/// (hangup/reject) stops everything regardless of policy.
#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn playback_policy_yield_vs_finish_span() {
    use std::time::{Duration, Instant};
    let now = Instant::now();
    // Yield: barge = stop now.
    let mut p = TtsChunkPlayback::new(8000, None);
    assert!(!p.stop_playback_now(now), "nothing happened yet");
    p.barged = true;
    p.barged_at = Some(now);
    assert!(p.stop_playback_now(now), "yield stops on the trip");

    // FinishSpan: barge = keep going until the budget is spent.
    let mut p = TtsChunkPlayback::new(8000, Some(Duration::from_millis(1500)));
    p.barged = true;
    p.barged_at = Some(now);
    assert!(!p.stop_playback_now(now), "inside the finish budget");
    assert!(
        p.stop_playback_now(now + Duration::from_millis(1600)),
        "budget spent — yield"
    );

    // Cancelled (urgent control) always stops, policy notwithstanding.
    let mut p = TtsChunkPlayback::new(8000, Some(Duration::from_secs(5)));
    p.cancelled = true;
    assert!(p.stop_playback_now(now), "hangup/reject beats protection");

    // A spoken floor command (probe lane) also beats protection — the
    // caller's explicit "stop" cuts even an [[important]] span instantly.
    let mut p = TtsChunkPlayback::new(8000, Some(Duration::from_secs(5)));
    p.barged = true;
    p.barged_at = Some(now);
    assert!(
        !p.stop_playback_now(now),
        "ordinary overlap rides the budget"
    );
    p.semantic = Some(crate::duplex::CallerIntent::StopSpeaking);
    assert!(p.stop_playback_now(now), "spoken command beats protection");
}

/// Guide phase 5: hypothesis stability + adoption rules for speculative
/// reply generation — stable = the previous partial stayed a (near-)prefix
/// and carries intent; covers = the final turn matched what the model was
/// answering, with at most a short unseen tail.
#[cfg(feature = "voice")]
#[test]
fn speculative_hypothesis_rules() {
    // Stability: prefix held across two partials, >=4 words.
    assert!(hypothesis_stable(
        "do you have any tables",
        "do you have any tables free on Friday"
    ));
    assert!(
        !hypothesis_stable("do you", "do you have any tables"),
        "too short to speculate"
    );
    assert!(
        !hypothesis_stable(
            "can I change my booking",
            "can I cancel the whole thing and"
        ),
        "a rewritten head is NOT stable"
    );
    // One mid-prefix STT wobble is tolerated.
    assert!(hypothesis_stable(
        "do you have any tables",
        "do you have eny tables free"
    ));
    // Head-focused (2026-07-14 tune): a 3-word stable head speculates,
    // and a long prev whose TAIL flickers still counts — only the head
    // must hold.
    assert!(hypothesis_stable("book a table", "book a table for two"));
    assert!(hypothesis_stable(
        "do you have any tables free maybe Friday",
        "do you have any tables free on Friday night"
    ));

    // Adoption: the final said what the hypothesis said (+ short tail).
    assert!(hypothesis_covers(
        "do you have any tables free on Friday",
        "Do you have any tables free on Friday night?"
    ));
    assert!(
        !hypothesis_covers(
            "do you have any tables free on Friday",
            "do you have any tables free on Friday actually make that Saturday around six"
        ),
        "a long unseen tail is a material revision"
    );
    assert!(
        !hypothesis_covers("book me for Friday", "cancel my booking for Friday"),
        "a diverged head must regenerate"
    );
    // Case/punctuation never break the match.
    assert!(hypothesis_covers(
        "what time do you open tomorrow",
        "What time do you open tomorrow?"
    ));
}

/// Only the exact FormLogic Codex live-call routes disable interim-STT
/// generation. Equivalent loopback spellings and one-pass encoded route
/// ids reach the same handler; unrelated providers keep speculation even
/// when their hostname, path or query merely contains "codex".
#[cfg(feature = "voice")]
#[test]
fn speculative_llm_route_gate_is_exact() {
    for endpoint in [
        crate::connector::CODEX_LIVE_CALL_ENDPOINT_NONE,
        crate::connector::CODEX_LIVE_CALL_ENDPOINT_LOW,
        crate::connector::CODEX_LIVE_CALL_ENDPOINT_LUNA_LOW,
        crate::connector::CODEX_LIVE_CALL_ENDPOINT_LUNA_LOW_FAST,
        "http://localhost:17872/api/ai/providers/openai-codex-agent-none/v1/chat/completions?request=1#ignored",
        "https://[::1]:17872/api/ai/providers/openai-codex-agent-low/v1/chat/completions",
        "http://127.0.0.2:17872/api/ai/providers/openai%2Dcodex-agent-none/v1/chat/completions",
        "http://[::ffff:127.0.0.1]:17872/api/ai/providers/%6fpenai-codex-agent-luna-low%2Dfast/v1/chat/completions",
    ] {
        assert!(
            !llm_endpoint_allows_speculative_reply(endpoint),
            "reserved route must not speculate: {endpoint}"
        );
    }

    for endpoint in [
        "http://127.0.0.1:8080/v1/chat/completions?model=codex",
        "https://codex.example.com/v1/chat/completions",
        "http://127.0.0.1:17872/api/ai/providers/my-codex-model/v1/chat/completions",
        "http://127.0.0.1:17872/api/ai/providers/openai-codex-agent-none/v1/chat/completions/",
        "http://127.0.0.1:17873/api/ai/providers/openai-codex-agent-low/v1/chat/completions",
        "http://127.0.0.1:17872/api/ai/providers/openai%252Dcodex-agent-none/v1/chat/completions",
    ] {
        assert!(
            llm_endpoint_allows_speculative_reply(endpoint),
            "ordinary/near-miss provider must keep speculation: {endpoint}"
        );
    }
}

/// Ring-time personalization window: auto-answer waits for +CLIP (short)
/// and then the overlay (bounded), and the overlay's arrival always wins.
#[cfg(feature = "voice")]
#[test]
fn auto_answer_waits_one_ring_for_personalization() {
    use std::time::Duration as D3;
    // No caller id yet: wait, but only inside the short id window.
    assert!(hold_auto_answer(false, false, D3::from_millis(300)));
    assert!(
        !hold_auto_answer(false, false, D3::from_millis(1300)),
        "withheld numbers answer after ~one ring"
    );
    // Id known, flow still running: wait up to the overlay budget.
    assert!(hold_auto_answer(true, false, D3::from_millis(1800)));
    assert!(
        !hold_auto_answer(true, false, D3::from_millis(2600)),
        "the budget is hard"
    );
    // Overlay ready: answer NOW.
    assert!(!hold_auto_answer(true, true, D3::from_millis(100)));
}

/// Who takes a call to us that still rings, for OAIY's session: the
/// receptionist only when she will answer it (auto-answer on, on a link that
/// can give OAIY the call's audio, the screening and the allowed list say
/// answer, the consent grant current), or she has it already (the owner
/// handed it to her in Aokie, or Aokie's answer went out). Decided once the
/// number is known or the answer stopped waiting for one; the owner's ring
/// and the expiry come first.
#[cfg(feature = "voice")]
#[test]
fn a_ringing_call_is_the_receptionists_only_when_she_will_answer_it() {
    use crate::screen::RingAction::{Answer, Leave, Refuse, Wait};
    use RingResponder::{Owner, Receptionist, Screened, Undecided};
    // (action, auto_answers, consent_expired, taken, screened, identity_known, id_wait_over)
    let r = ring_responder;
    assert_eq!(r(Answer, true, false, false, false, true, false), Receptionist, "the number is known: at once");
    assert_eq!(r(Answer, true, false, false, false, false, false), Undecided, "a number may still come");
    assert_eq!(r(Answer, true, false, false, false, false, true), Receptionist, "none came: as the answer goes");
    assert_eq!(r(Answer, false, false, false, false, true, false), Owner, "auto-answer off: the owner answers");
    assert_eq!(r(Answer, false, false, true, false, true, false), Receptionist, "handed over in Aokie");
    assert_eq!(r(Leave, true, false, false, false, true, false), Owner, "left ringing for the owner");
    assert_eq!(r(Leave, true, false, true, false, true, false), Receptionist, "the owner handed it over");
    assert_eq!(r(Wait, true, false, false, false, false, true), Owner, "the allowed list waits for the number");
    assert_eq!(r(Answer, true, true, false, false, true, false), Owner, "past the consent grant's expiry");
    assert_eq!(r(Answer, true, true, true, false, true, false), Receptionist, "handed over before it expired");
    assert_eq!(r(Refuse("blocked"), true, false, false, true, true, false), Screened, "refused while it rings");
    assert_eq!(r(Answer, true, false, false, true, true, false), Screened, "answered and refused at the greeting");
    assert_eq!(r(Refuse("blocked"), false, false, false, true, true, false), Screened, "with auto-answer off too");
    assert_eq!(r(Answer, true, true, false, true, true, false), Owner, "the expiry first: it rings for the owner");
    // Auto-answer on, on a link that cannot give OAIY the call's audio
    // (realtime_backend_error): it answers nothing, as if off.
    assert_eq!(r(Answer, false, false, false, false, true, true), Owner, "it rings through: nothing for OAIY");
    // Aokie's answer went out, then the expiry or a late number not on the
    // allowed list: the answer stands.
    assert_eq!(r(Answer, true, true, true, false, true, false), Receptionist, "answered before it expired");
    assert_eq!(r(Leave, true, false, true, false, true, false), Receptionist, "answered before the number came");
}

/// Auto-answer's answer marks the call Aokie's before it goes out (the
/// phone's confirmation finds it so, whatever is decided meanwhile), and an
/// answer that could not be sent marks nothing: a pickup on the phone after
/// it is the owner's. Either way it is not sent again.
#[test]
fn auto_answer_marks_its_answer_before_sending_it_and_only_if_it_went() {
    let mut tracker = crate::call_session::SessionTracker::new();
    tracker.ring("call_a".into(), "2026-10-19T01:00:00Z".into());
    tracker.caller_id("0491 570 156".into());
    let sent = send_auto_answer(tracker.current_mut().unwrap(), || Ok(()));
    assert!(sent.is_ok());
    let s = tracker.current().unwrap();
    assert!(s.answered_by_aokie && s.auto_answered);
    // Left ringing after it went (a late decision): the answer stands.
    tracker.current_mut().unwrap().left_ringing = true;
    tracker.answered();
    assert!(tracker.current().unwrap().receptionist_owns());
    tracker.terminate();

    // Not sent: not Aokie's answer, and the owner's pickup is theirs.
    tracker.ring("call_c".into(), "2026-10-19T01:02:00Z".into());
    tracker.caller_id("0491 570 157".into());
    let sent = send_auto_answer(tracker.current_mut().unwrap(), || Err("no phone link".into()));
    assert!(sent.is_err());
    let s = tracker.current().unwrap();
    assert!(!s.answered_by_aokie && s.auto_answered, "not sent again");
    tracker.answered();
    assert!(tracker.current().unwrap().owner_took);
}

/// §9.3: the greeting hold waits for the overlay only while the caller
/// id is known, the overlay is missing, and the bounded cap has time left.
/// Live call 085ce239: a PIN said digit by digit split across STT turns
/// and each fragment was judged (and failed) alone. Partial fragments must
/// COLLECT; a full-length total (or a no-digit turn) judges.
#[cfg(feature = "voice")]
#[test]
fn pin_gate_collects_split_digit_fragments_until_full_length() {
    let mut acc = String::new();
    // "one two" … "three" … "four" against a 4-digit PIN.
    assert!(matches!(pin_gate_step(&mut acc, "12", 4), PinStep::Collect));
    assert!(matches!(pin_gate_step(&mut acc, "3", 4), PinStep::Collect));
    match pin_gate_step(&mut acc, "4", 4) {
        PinStep::Judge(given) => assert_eq!(given, "1234"),
        PinStep::Collect => panic!("full-length attempt must judge"),
    }
    assert!(acc.is_empty(), "judged attempt consumes the accumulator");

    // A single full-length utterance judges immediately (no regression).
    match pin_gate_step(&mut acc, "1234", 4) {
        PinStep::Judge(given) => assert_eq!(given, "1234"),
        PinStep::Collect => panic!("exact-length attempt must judge"),
    }

    // A digit-free turn judges whatever accumulated (an "I don't know"
    // still consumes the attempt — same as before).
    assert!(matches!(pin_gate_step(&mut acc, "12", 4), PinStep::Collect));
    match pin_gate_step(&mut acc, "", 4) {
        PinStep::Judge(given) => assert_eq!(given, "12"),
        PinStep::Collect => panic!("no-digit turn must judge"),
    }

    // Over-long stream judges (and fails downstream) instead of growing forever.
    match pin_gate_step(&mut acc, "123456", 4) {
        PinStep::Judge(given) => assert_eq!(given, "123456"),
        PinStep::Collect => panic!("overshoot must judge"),
    }

    // A blank configured PIN never collects (the gate refuses separately).
    assert!(matches!(
        pin_gate_step(&mut acc, "12", 0),
        PinStep::Judge(_)
    ));
}

/// The bare-PIN fast path must accept a turn that is ONLY the PIN (with
/// harmless filler) and reject ordinary sentences whose incidental digits
/// happen to add up to the right count.
#[cfg(feature = "voice")]
#[test]
fn bare_pin_detector_accepts_pin_only_turns_and_rejects_sentences() {
    assert!(looks_like_bare_pin("One, two, three, four.", 4));
    assert!(looks_like_bare_pin(
        "my manager pin is one two three four",
        4
    ));
    assert!(looks_like_bare_pin("1234", 4));
    // Real content words reject — this has digits "4322" but is a booking.
    assert!(!looks_like_bare_pin("yes 4 people at 3 pm on the 22nd", 4));
    // Wrong length rejects (judged only via the prompted gate).
    assert!(!looks_like_bare_pin("one two three", 4));
    // No PIN configured never matches.
    assert!(!looks_like_bare_pin("1234", 0));
    // A plain sentence with no digits never matches.
    assert!(!looks_like_bare_pin("what appointments are booked", 4));
}

/// Live call 8576ba9e (2026-07-18): an overlap estimate that overshoots
/// to (or past) the interrupted bot line's own speech start flips the
/// visible transcript order — the clamp keeps the caller turn strictly
/// after the line it was spoken over.
#[cfg(feature = "voice")]
#[test]
fn overlap_backdate_never_reaches_the_interrupted_lines_start() {
    // Estimate overshoots the whole playback window: clamped to margin.
    assert_eq!(
        overlap_backdate_ms(5000, 5000),
        5000 - OVERLAP_ORDER_MARGIN_MS
    );
    // Estimate deeper than the window (pre-roll/noise pollution): clamped.
    assert_eq!(
        overlap_backdate_ms(9000, 4000),
        4000 - OVERLAP_ORDER_MARGIN_MS
    );
    // A genuine mid-line interruption keeps its honest estimate.
    assert_eq!(overlap_backdate_ms(1200, 5000), 1200);
    // Degenerate tiny window never underflows.
    assert_eq!(overlap_backdate_ms(500, 30), 0);
}

/// AOKIE_GREETING_SETTLE_MS parse: default 700, 0 disables, capped 3000.
#[cfg(feature = "voice")]
#[test]
fn greeting_settle_env_parses_with_default_and_cap() {
    assert_eq!(parse_greeting_settle_ms(None), 700);
    assert_eq!(parse_greeting_settle_ms(Some("garbage")), 700);
    assert_eq!(parse_greeting_settle_ms(Some("")), 700);
    assert_eq!(parse_greeting_settle_ms(Some("0")), 0);
    assert_eq!(parse_greeting_settle_ms(Some(" 500 ")), 500);
    assert_eq!(parse_greeting_settle_ms(Some("99999")), 3000);
}

#[cfg(feature = "voice")]
#[test]
fn greeting_holds_briefly_for_the_personalization_overlay() {
    use std::time::Duration as D2;
    let cap = D2::from_millis(1500);
    // Known caller, no overlay yet, inside the cap: hold.
    assert!(hold_greeting_for_overlay(
        false,
        true,
        D2::from_millis(200),
        cap
    ));
    // Overlay arrived: speak NOW (personalized).
    assert!(!hold_greeting_for_overlay(
        true,
        true,
        D2::from_millis(200),
        cap
    ));
    // Cap spent: speak the default — a slow flow never buys dead air.
    assert!(!hold_greeting_for_overlay(
        false,
        true,
        D2::from_millis(1600),
        cap
    ));
    // Caller id withheld: no push is coming — never hold.
    assert!(!hold_greeting_for_overlay(
        false,
        false,
        D2::from_millis(200),
        cap
    ));
}

/// §6.3 delivery-truth v1: the audible-prefix estimator UNDERCLAIMS —
/// duration-weighted against exact totals when synthesis finished,
/// capped by a chars-per-second ceiling, floored to a word boundary.
#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn audible_prefix_estimate_is_conservative() {
    let text = "Your appointment is on Thursday at ten in the morning";
    // Cut ~40% through a 4s span whose synthesis finished: claims a
    // word-floored prefix, never the whole sentence, flagged uncertain.
    let (prefix, uncertain) = estimate_audible_prefix(
        text,
        1.0,
        &CutEstimate {
            audible_ms: 1600,
            queued_ms: 1800,
            synthesized_ms: Some(4000),
        },
    );
    assert!(uncertain);
    assert!(text.starts_with(&prefix), "estimate must be a prefix");
    assert!(
        prefix.len() < text.len(),
        "a mid-span cut must not claim everything"
    );
    assert!(!prefix.is_empty(), "1.6s of audio heard something");
    assert!(!prefix.ends_with(char::is_whitespace));
    // The prefix always ends on a WORD boundary of the original text.
    assert!(
        text[prefix.len()..].starts_with(' '),
        "must cut at a word boundary"
    );

    // The cut landed after everything played out: the whole span was
    // plausibly heard — full text, certain.
    let (all, uncertain) = estimate_audible_prefix(
        text,
        1.0,
        &CutEstimate {
            audible_ms: 4000,
            queued_ms: 4000,
            synthesized_ms: Some(4000),
        },
    );
    assert_eq!(all, text);
    assert!(!uncertain);

    // Synthesis NOT finished (total unknown): the chars-per-second
    // ceiling alone drives it — 300ms at rate 1.0 is a couple of words
    // at most, never half the sentence.
    let (short, uncertain) = estimate_audible_prefix(
        text,
        1.0,
        &CutEstimate {
            audible_ms: 300,
            queued_ms: 500,
            synthesized_ms: None,
        },
    );
    assert!(uncertain);
    assert!(
        short.len() <= 5,
        "300ms cannot claim more than ~4 chars, got {short:?}"
    );

    // Nothing audible = nothing claimed.
    let (none, _) = estimate_audible_prefix(
        text,
        1.0,
        &CutEstimate {
            audible_ms: 0,
            queued_ms: 0,
            synthesized_ms: None,
        },
    );
    assert!(none.is_empty());

    // A slower span rate lowers the ceiling proportionally.
    let (slow, _) = estimate_audible_prefix(
        text,
        0.5,
        &CutEstimate {
            audible_ms: 1000,
            queued_ms: 1200,
            synthesized_ms: None,
        },
    );
    let (fast, _) = estimate_audible_prefix(
        text,
        1.0,
        &CutEstimate {
            audible_ms: 1000,
            queued_ms: 1200,
            synthesized_ms: None,
        },
    );
    assert!(slow.len() <= fast.len());
}

/// Phase 2 pacing: the first chunk always goes (it starts the playout
/// clock); after that the queued total may lead real playout by at most
/// the configured lead — cancel latency is bounded by that lead.
#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn playout_pacing_bounds_the_queue_lead() {
    use std::time::Duration;
    let lead = Duration::from_millis(200);
    // First chunk: always allowed.
    assert!(may_queue_more(true, 0, 8000, Duration::ZERO, lead));
    // 1s queued, 900ms played: 100ms ahead — under the lead, may queue.
    assert!(may_queue_more(
        false,
        8000,
        8000,
        Duration::from_millis(900),
        lead
    ));
    // 1s queued, 700ms played: 300ms ahead — over the lead, must wait.
    assert!(!may_queue_more(
        false,
        8000,
        8000,
        Duration::from_millis(700),
        lead
    ));
    // Exactly at the boundary: not strictly under — wait.
    assert!(!may_queue_more(
        false,
        8000,
        8000,
        Duration::from_millis(800),
        lead
    ));
}

/// AK-008: un-armed frames (AEC convergence grace / pre-first-audio) are
/// still captured AND marked for the scratchpad — they may hold the
/// caller's first words — but never trip the barge.
#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn barge_scan_unarmed_captures_but_never_trips() {
    let frame = 80usize;
    let mut speech_frames = 0u32;
    let mut captured: Vec<i16> = Vec::new();
    let mut speech_start: Option<usize> = None;
    let loud = vec![8000i16; frame * 10];
    let tripped = scan_barge_frames(
        &loud,
        frame,
        350.0,
        500.0,
        false,
        &mut speech_frames,
        3,
        &mut captured,
        &mut speech_start,
    );
    assert!(!tripped);
    assert_eq!(captured.len(), frame * 10);
    assert_eq!(
        speech_start,
        Some(0),
        "the scratchpad hears pre-audio speech"
    );
    assert_eq!(speech_frames, 0, "but the barge counter never arms");
}

/// Audit AK-008: the continuation heuristic must hold a turn open exactly
/// when the caller sounds mid-number — digit groups, spoken digits, and
/// the connectives that announce one — and never for a finished sentence.
#[cfg(feature = "voice")]
#[test]
fn unfinished_number_heuristic() {
    // The live failure: a phone number read in groups with pauses.
    assert!(ends_with_unfinished_number("my number is 0412"));
    assert!(ends_with_unfinished_number("it's 0412 345"));
    assert!(ends_with_unfinished_number("zero four one two"));
    assert!(ends_with_unfinished_number("you can reach me on 0412, 345"));
    assert!(ends_with_unfinished_number("double four"));
    assert!(ends_with_unfinished_number("my number is"));
    assert!(ends_with_unfinished_number("you can call me on"));
    // Finished turns must flush immediately — no added latency.
    assert!(!ends_with_unfinished_number("I'd like to book a haircut"));
    assert!(!ends_with_unfinished_number("yes that's right"));
    assert!(!ends_with_unfinished_number("my name is Sam"));
    assert!(!ends_with_unfinished_number(""));
    assert!(!ends_with_unfinished_number("   "));
    // A word after the digits releases the hold.
    assert!(!ends_with_unfinished_number("nine thirty tomorrow"));
    assert!(!ends_with_unfinished_number("0412 345 678 thanks"));
}

/// Plan §6.2 (live 2026-07-13): the general turn-completion hold — number
/// tails (as before), bare hesitations, trailing connectives and short
/// filler-opened fragments all hold for a continuation; complete answers
/// still flush instantly.
#[cfg(feature = "voice")]
#[test]
fn general_turn_completion_hold() {
    // The live failure: "Um no" + "That's all really" split into two turns.
    assert!(turn_looks_unfinished("Um no"));
    assert!(turn_looks_unfinished("Uh"));
    assert!(turn_looks_unfinished("Well"));
    assert!(turn_looks_unfinished("I want to change it but"));
    assert!(turn_looks_unfinished("we could do Tuesday or"));
    // Number tails still hold (the original AK-008 behaviour).
    assert!(turn_looks_unfinished("my number is 0412"));
    // Complete answers flush immediately.
    assert!(!turn_looks_unfinished("That's good."));
    assert!(!turn_looks_unfinished("No, that's all really"));
    assert!(!turn_looks_unfinished(
        "I'd like to book a haircut for Tuesday"
    ));
    assert!(!turn_looks_unfinished("yes"));
}

/// Bare hesitations are the caller THINKING: recorded, never answered.
#[cfg(feature = "voice")]
#[test]
fn hesitations_are_silence_not_turns() {
    for s in ["Uh", "um", "Well...", "hmm", "uh um"] {
        assert!(crate::duplex::is_hesitation(s), "{s:?}");
    }
    for s in ["Um no", "well yes", "no", "that's all", ""] {
        assert!(!crate::duplex::is_hesitation(s), "{s:?}");
    }
}

/// Phase 2, the 2026-07-14 silent-callback incident replayed: the
/// previous ring's STALE CallTerminated (held verdict discharging after
/// our ATD) must not kill the fresh dial session, the setup indicator
/// attaches to the REAL dial (agent-owned, ORIGINAL call id) when the
/// session was lost anyway, and a terminate after ANSWER is real again.
#[test]
fn stale_terminate_never_kills_a_fresh_dial_and_setup_reattaches() {
    use crate::event_bridge::VecSink;
    use aokie_dongle::bluetooth::BluetoothEvent as E;

    let status = Arc::new(RadioStatus::default());
    let mut sink = VecSink::default();
    let mut tracker = crate::call_session::SessionTracker::new();

    // The Dial arm's work: agent-owned session + in-flight context.
    tracker.dial(
        "call_dial1".into(),
        Some("0491570156".into()),
        "x".into(),
        true,
    );
    *status.pending_dial.lock().unwrap() = Some(PendingDial {
        call_id: "call_dial1".into(),
        number: "0491570156".into(),
        at: std::time::Instant::now(),
    });

    // The stale terminate (100ms after ATD in the incident): IGNORED —
    // the session survives and no call.ended is emitted.
    handle_event(E::CallTerminated, &mut tracker, None, &mut sink, &status);
    assert_eq!(
        tracker.call_id(),
        Some("call_dial1"),
        "dial session survives"
    );
    assert!(
        !sink
            .lines
            .iter()
            .any(|l| l.contains(crate::contract::events::CALL_ENDED)),
        "no spurious call.ended: {:?}",
        sink.lines
    );

    // Even if the session HAD been lost, the setup indicator re-attaches
    // to the pending dial instead of minting an observed session.
    let mut lost = crate::call_session::SessionTracker::new();
    handle_event(E::OutgoingDialing, &mut lost, None, &mut sink, &status);
    let s = lost.current().expect("session re-created");
    assert_eq!(
        s.id, "call_dial1",
        "ORIGINAL call id (overlay + event correlation)"
    );
    assert!(s.agent_owned, "agent owns the re-attached call");
    assert_eq!(s.caller_id.as_deref(), Some("0491570156"));
    assert_eq!(
        status.outbound_call_id.lock().unwrap().as_deref(),
        Some("call_dial1")
    );

    // Answer clears the in-flight context — a terminate is REAL now.
    handle_event(E::CallAnswered, &mut lost, None, &mut sink, &status);
    assert!(
        status.pending_dial.lock().unwrap().is_none(),
        "context consumed"
    );
    assert_eq!(
        status.outbound_call_id.lock().unwrap().as_deref(),
        Some("call_dial1")
    );
    handle_event(E::CallTerminated, &mut lost, None, &mut sink, &status);
    assert!(
        lost.current().is_none(),
        "post-answer terminate ends the call"
    );
}

/// Audit C-01/C-02/AK-001: the radio publishes the current call's identity
/// (`callId` + `startedAt`) into the shared status the moment it rings
/// and clears it on termination — `call.current` and the call-control
/// `callId` guard read exactly these fields — and the session state
/// machine decides the ended outcome.
#[test]
fn handle_event_tracks_shared_call_identity() {
    use crate::event_bridge::VecSink;
    use aokie_dongle::bluetooth::BluetoothEvent as E;

    let status = Arc::new(RadioStatus::default());
    let mut sink = VecSink::default();
    let mut tracker = crate::call_session::SessionTracker::new();

    macro_rules! apply {
        ($ev:expr) => {
            handle_event($ev, &mut tracker, None, &mut sink, &status)
        };
    }

    assert!(status.current_call_id.lock().unwrap().is_none());

    apply!(E::CallIncoming);
    let call_id = status.current_call_id.lock().unwrap().clone();
    assert_eq!(
        call_id.as_deref(),
        tracker.call_id(),
        "shared id mirrors the session"
    );
    assert!(call_id.as_deref().unwrap().starts_with("call_"));
    assert!(status.call_started_at.lock().unwrap().is_some());
    assert!(
        !status.call_active.load(Ordering::Relaxed),
        "ringing, not active"
    );
    let first_gen = tracker.generation();
    assert_eq!(first_gen, 1);

    // Phones re-emit the ring indicator — the id must not change mid-call.
    apply!(E::CallIncoming);
    assert_eq!(*status.current_call_id.lock().unwrap(), call_id);
    assert_eq!(tracker.generation(), first_gen);

    apply!(E::CallerId("+61400000001".to_string()));
    assert_eq!(
        status.current_caller.lock().unwrap().as_deref(),
        Some("+61400000001")
    );

    apply!(E::CallAnswered);
    assert!(status.call_active.load(Ordering::Relaxed));
    assert_eq!(*status.current_call_id.lock().unwrap(), call_id);

    sink.lines.clear();
    apply!(E::CallTerminated);
    // Production emits the transcript barrier at the loop tail, after
    // any generation-change boundary turn has been flushed.
    emit_ready_transcript_settlements(None, &mut sink);
    assert!(status.current_call_id.lock().unwrap().is_none());
    assert!(status.call_started_at.lock().unwrap().is_none());
    assert!(status.current_caller.lock().unwrap().is_none());
    assert!(!status.call_active.load(Ordering::Relaxed));
    assert_eq!(tracker.generation(), 0, "idle after termination");
    // The ended event carried the SAME call id the whole call used, and
    // an ANSWERED call is completed even when it lasted under a second.
    let v: serde_json::Value = serde_json::from_str(&sink.lines[0]).unwrap();
    assert_eq!(
        v["params"]["event"]["name"],
        json!(crate::contract::events::CALL_ENDED)
    );
    assert_eq!(v["params"]["event"]["data"]["callId"], json!(call_id));
    assert_eq!(v["params"]["event"]["data"]["outcome"], json!("completed"));
    assert_eq!(v["params"]["event"]["data"]["from"], json!("+61400000001"));
    let settled: serde_json::Value = serde_json::from_str(&sink.lines[1]).unwrap();
    assert_eq!(
        settled["params"]["event"]["name"],
        json!(crate::contract::events::CALL_TRANSCRIPT_SETTLED)
    );
    assert_eq!(settled["params"]["event"]["data"]["callId"], json!(call_id));
    assert_eq!(
        settled["params"]["event"]["data"]["transcriptCorrectionTimedOut"],
        json!(false)
    );

    // The next call gets a FRESH id and a FRESH generation.
    apply!(E::CallIncoming);
    let second = status.current_call_id.lock().unwrap().clone();
    assert!(second.is_some());
    assert_ne!(second, call_id);
    assert_eq!(tracker.generation(), 2);
}

#[cfg(feature = "voice")]
#[test]
fn second_caller_hold_line_names_the_queue_position() {
    // Nobody waiting ahead = the very next caller.
    assert!(super::second_caller_hold_line(0).ends_with("You're next in the queue."));
    // One ahead (a parked caller) = number 2, and so on.
    assert!(super::second_caller_hold_line(1).ends_with("You're number 2 in the queue."));
    assert!(super::second_caller_hold_line(2).ends_with("You're number 3 in the queue."));
    // Every line starts with the ask and is ASCII (TTS-safe).
    let line = super::second_caller_hold_line(0);
    assert!(line.starts_with("Thank you for calling!"));
    assert!(
        line.is_ascii(),
        "hold line must be ASCII for the synthesizer"
    );
}

/// Phase 4 observe lane: a waiting knock emits ONE aokie.call.waiting
/// per episode (correlated to the ACTIVE call), never disturbs the
/// session, and a fresh episode later in the same call re-announces.
#[test]
fn handle_event_call_waiting_episode_emits_once_and_preserves_the_call() {
    use crate::event_bridge::VecSink;
    use aokie_dongle::bluetooth::BluetoothEvent as E;

    let status = Arc::new(RadioStatus::default());
    let mut sink = VecSink::default();
    let mut tracker = crate::call_session::SessionTracker::new();

    handle_event(E::CallIncoming, &mut tracker, None, &mut sink, &status);
    handle_event(E::CallAnswered, &mut tracker, None, &mut sink, &status);
    let call_id = tracker.call_id().unwrap().to_string();
    sink.lines.clear();

    // Anonymous knock (callsetup-first ordering), then the +CCWA that
    // names the caller: still exactly ONE durable event.
    handle_event(
        E::CallWaiting { number: None },
        &mut tracker,
        None,
        &mut sink,
        &status,
    );
    handle_event(
        E::CallWaiting {
            number: Some("0491570157".to_string()),
        },
        &mut tracker,
        None,
        &mut sink,
        &status,
    );
    let events: Vec<serde_json::Value> = sink
        .lines
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let waiting: Vec<_> = events
        .iter()
        .filter(|v| {
            v["params"]["event"]["name"] == json!(crate::contract::events::CALL_WAITING)
        })
        .collect();
    assert_eq!(
        waiting.len(),
        1,
        "one durable event per episode: {events:?}"
    );
    assert_eq!(
        waiting[0]["params"]["event"]["data"]["callId"],
        json!(call_id)
    );
    assert_eq!(waiting[0]["params"]["event"]["data"]["from"], json!(""));
    // The active session is untouched by the whole episode.
    assert_eq!(tracker.call_id(), Some(call_id.as_str()));
    assert!(status.call_active.load(Ordering::Relaxed));
    assert_eq!(status.call_waiting_episodes.load(Ordering::Relaxed), 1);

    // Episode ends; a SECOND knock later in the same call re-announces —
    // number known from the start this time, so it rides the event.
    handle_event(E::CallWaitingEnded, &mut tracker, None, &mut sink, &status);
    // The ended episode is STASHED for give-up classification: if no
    // session claims the knock (accept mints under its id; promotion
    // under a fresh id with the same number), the run_loop records an
    // honest MISSED call so follow-ups ring the caller back.
    {
        let stash = status.gave_up_knock.lock().unwrap().clone();
        assert_eq!(stash.len(), 1, "ended episode queued for give-up check");
        let (leg, _at, gen_at_end) = &stash[0];
        assert!(leg.call_id.starts_with("call_"));
        assert_eq!(*gen_at_end, tracker.generation());
        status.gave_up_knock.lock().unwrap().clear();
    }
    sink.lines.clear();
    handle_event(
        E::CallWaiting {
            number: Some("0491570157".to_string()),
        },
        &mut tracker,
        None,
        &mut sink,
        &status,
    );
    let v: serde_json::Value = serde_json::from_str(&sink.lines[0]).unwrap();
    assert_eq!(
        v["params"]["event"]["name"],
        json!(crate::contract::events::CALL_WAITING)
    );
    assert_eq!(v["params"]["event"]["data"]["from"], json!("0491570157"));
    assert_eq!(status.call_waiting_episodes.load(Ordering::Relaxed), 2);

    // callheld transitions are diagnostics-only.
    handle_event(
        E::CallHeld { state: 1 },
        &mut tracker,
        None,
        &mut sink,
        &status,
    );
    assert_eq!(status.call_held_state.load(Ordering::Relaxed), 1);
    assert!(tracker.current().is_some(), "session survives callheld");

    // A knock with NO tracked call is ignored (no panic, no event).
    let mut idle = crate::call_session::SessionTracker::new();
    sink.lines.clear();
    handle_event(
        E::CallWaiting {
            number: Some("0491570157".to_string()),
        },
        &mut idle,
        None,
        &mut sink,
        &status,
    );
    assert!(sink.lines.is_empty(), "no event without a tracked call");

    // CLCC entries fold into ONE snapshot burst (diagnostics-visible),
    // and the waiting leg renders with its status name + number.
    handle_event(
        E::CallListEntry {
            index: 1,
            direction: 1,
            status: 0,
            multiparty: false,
            number: Some("0491570156".to_string()),
        },
        &mut tracker,
        None,
        &mut sink,
        &status,
    );
    handle_event(
        E::CallListEntry {
            index: 2,
            direction: 1,
            status: 5,
            multiparty: false,
            number: Some("0491570157".to_string()),
        },
        &mut tracker,
        None,
        &mut sink,
        &status,
    );
    let snapshot = status.clcc_snapshot.lock().unwrap().clone();
    let (_, lines) = snapshot.expect("snapshot recorded");
    assert_eq!(
        lines,
        vec![
            "idx=1 dir=1 status=active number=0491570156".to_string(),
            "idx=2 dir=1 status=waiting number=0491570157".to_string(),
        ]
    );
    // The STRUCTURED twin folds the same burst — the verified-swap
    // machinery judges numbers/status off exactly these.
    let calls = status.clcc_calls.lock().unwrap().clone();
    let (_, legs) = calls.expect("structured snapshot recorded");
    assert_eq!(
        legs,
        vec![
            ClccLeg {
                index: 1,
                status: 0,
                number: Some("0491570156".to_string())
            },
            ClccLeg {
                index: 2,
                status: 5,
                number: Some("0491570157".to_string())
            },
        ]
    );
}

/// Phase 4 verified swaps: the pure accept judge — every observed shape
/// maps to exactly one convergence path.
#[cfg(feature = "voice")]
#[test]
fn judge_accept_covers_every_topology() {
    use super::{judge_accept, AcceptVerdict, SwapSnapshot};
    let snap = |callheld: u64, waiting: Option<&str>, alive: bool| SwapSnapshot {
        callheld,
        waiting_id: waiting.map(str::to_string),
        current_alive: alive,
        clcc: None,
    };
    // Knock resolved + held/active pair = the newcomer has the line.
    assert_eq!(
        judge_accept(&snap(1, None, true), "w1"),
        AcceptVerdict::Accepted
    );
    // The primary died mid-accept beats everything else.
    assert_eq!(
        judge_accept(&snap(1, None, false), "w1"),
        AcceptVerdict::PrimaryGone
    );
    // Held with NOBODY active — retrieve territory (even if the knock
    // is somehow still showing).
    assert_eq!(
        judge_accept(&snap(2, Some("w1"), true), "w1"),
        AcceptVerdict::HeldAlone
    );
    assert_eq!(
        judge_accept(&snap(2, None, true), "w1"),
        AcceptVerdict::HeldAlone
    );
    // Knock still up, nothing held: the phone ignored the CHLD.
    assert_eq!(
        judge_accept(&snap(0, Some("w1"), true), "w1"),
        AcceptVerdict::NothingChanged
    );
    // A DIFFERENT knock id is a new episode, not this accept resolving.
    assert_eq!(
        judge_accept(&snap(0, Some("w2"), true), "w1"),
        AcceptVerdict::KnockGone
    );
    // Knock vanished without a pair forming: the waiting caller gave up.
    assert_eq!(
        judge_accept(&snap(0, None, true), "w1"),
        AcceptVerdict::KnockGone
    );
}

/// Phase 4 verified swaps: the pure swap-back judge. CLCC numbers name
/// review 1 #7: the phone dropping during the swap-back settle (the
/// newcomer's session ended, callheld left stale at 1) must never reach an
/// arm that parks a session that is not there — the radio thread panicked
/// on "newcomer was active" and phone service stopped until restart.
#[cfg(feature = "voice")]
#[test]
fn a_swap_back_without_the_newcomer_never_parks_a_missing_session() {
    use super::{
        resolve_swap_back_by_indicator, swap_back_verdict_for_tracker, SwapBackVerdict,
        SwapSnapshot,
    };
    let stale = SwapSnapshot {
        callheld: 1,
        waiting_id: None,
        current_alive: false,
        clcc: None,
    };
    assert_eq!(resolve_swap_back_by_indicator(&stale), SwapBackVerdict::AllGone);
    // With the newcomer still tracked the indicator keeps its old reading.
    let live = SwapSnapshot {
        current_alive: true,
        ..stale
    };
    assert_eq!(resolve_swap_back_by_indicator(&live), SwapBackVerdict::Swapped);
    // Verdicts that work on the newcomer's session map to the same topology
    // without them; the rest stand.
    for (verdict, without_newcomer) in [
        (SwapBackVerdict::Swapped, SwapBackVerdict::SwappedNewcomerGone),
        (SwapBackVerdict::StayedOnNewcomer, SwapBackVerdict::ActiveDied),
        (SwapBackVerdict::NewcomerAlone, SwapBackVerdict::AllGone),
        (SwapBackVerdict::SwappedNewcomerGone, SwapBackVerdict::SwappedNewcomerGone),
        (SwapBackVerdict::ActiveDied, SwapBackVerdict::ActiveDied),
        (SwapBackVerdict::AllGone, SwapBackVerdict::AllGone),
        (SwapBackVerdict::StrangerActive, SwapBackVerdict::StrangerActive),
    ] {
        assert_eq!(swap_back_verdict_for_tracker(verdict, true), verdict);
        assert_eq!(swap_back_verdict_for_tracker(verdict, false), without_newcomer);
    }
}

/// review 1 #7: the phone link's end takes the phone's call topology with it.
#[test]
fn a_lost_link_clears_the_held_and_waiting_state() {
    let status = std::sync::Arc::new(RadioStatus::default());
    let mut tracker = crate::call_session::SessionTracker::new();
    let mut sink = crate::event_bridge::VecSink::default();
    status.call_held_state.store(1, Ordering::Relaxed);
    *status.call_waiting_announced.lock().unwrap() = Some("call_a".into());
    *status.waiting_call.lock().unwrap() = Some(SwitchboardLeg {
        call_id: "call_w".into(),
        from: String::new(),
        since_iso: "2026-10-18T01:00:00Z".into(),
    });
    tracker.ring("call_a".into(), "2026-10-18T01:00:00Z".into());
    aokie_answers(&mut tracker);
    tracker.answered();
    handle_event(
        aokie_dongle::bluetooth::BluetoothEvent::DeviceDisconnected("AA:BB:CC:00:00:01".into()),
        &mut tracker,
        None,
        &mut sink,
        &status,
    );
    assert!(tracker.current().is_none());
    assert_eq!(status.call_held_state.load(Ordering::Relaxed), 0);
    assert!(status.call_waiting_announced.lock().unwrap().is_none());
    assert!(status.waiting_call.lock().unwrap().is_none());
    assert!(
        status.lost_with_link.lock().unwrap().is_some_and(|(hers, _)| hers),
        "the receptionist's call is remembered for a reconnect"
    );
}

/// review 1 #9: a dial the phone refuses ends its session as failed — it
/// never sits "dialing", refusing every later call.dial and leaving the next
/// call to us without a session. Other refusals touch no session.
#[test]
fn a_refused_dial_ends_its_session_as_failed() {
    use aokie_dongle::bluetooth::BluetoothEvent as E;
    let status = std::sync::Arc::new(RadioStatus::default());
    let mut tracker = crate::call_session::SessionTracker::new();
    let mut sink = crate::event_bridge::VecSink::default();
    tracker.dial("call_out".into(), Some("0491570157".into()), "2026-10-18T01:00:00Z".into(), true);
    *status.pending_dial.lock().unwrap() = Some(PendingDial {
        call_id: "call_out".into(),
        number: "0491570157".into(),
        at: std::time::Instant::now(),
    });
    // A refused AT+CHUP or a dial that merely timed out ends nothing.
    handle_event(E::CommandRejected { command: "AT+CHUP".into(), timed_out: false }, &mut tracker, None, &mut sink, &status);
    handle_event(E::CommandRejected { command: "ATD".into(), timed_out: true }, &mut tracker, None, &mut sink, &status);
    assert!(tracker.current().is_some());
    handle_event(E::CommandRejected { command: "ATD".into(), timed_out: false }, &mut tracker, None, &mut sink, &status);
    assert!(tracker.current().is_none(), "the refused dial is over");
    assert!(status.pending_dial.lock().unwrap().is_none());
    let ended = sink
        .lines
        .iter()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v.to_string().contains("call.ended"))
        .expect("call.ended emitted");
    assert!(ended.to_string().contains("failed"), "{ended}");
    // No hardware error for a refusal.
    assert!(!sink.lines.iter().any(|l| l.contains("hardware")));
}

/// review 2 #11: a call still up when the plugin stops is closed with its
/// own outcome and the reason "plugin_stopped".
#[test]
fn a_call_closed_by_the_plugin_stopping_says_so() {
    use crate::call_session::{SessionTracker, TerminationIntent};
    let mut tracker = SessionTracker::new();
    tracker.ring("call_up".into(), "2026-10-18T01:00:00Z".into());
    tracker.answered();
    tracker.note_intent(TerminationIntent::PluginStopped);
    let ended = tracker.terminate().unwrap();
    assert_eq!((ended.outcome, ended.reason), ("completed", "plugin_stopped"));
    tracker.ring("call_ringing".into(), "2026-10-18T01:01:00Z".into());
    tracker.note_intent(TerminationIntent::PluginStopped);
    let ended = tracker.terminate().unwrap();
    assert_eq!((ended.outcome, ended.reason), ("missed", "plugin_stopped"));
    tracker.dial("call_out".into(), Some("0491570157".into()), "2026-10-18T01:02:00Z".into(), true);
    tracker.note_intent(TerminationIntent::PluginStopped);
    let ended = tracker.terminate().unwrap();
    assert_eq!((ended.outcome, ended.reason), ("failed", "plugin_stopped"));
}

/// review 1 #9: a cancelled dial the phone sends no edge for is settled by
/// its call list: listed, the edges will end it; not listed, it ends here.
#[test]
fn a_cancelled_dial_with_no_call_on_the_phone_ends_here() {
    let t0 = std::time::Instant::now();
    let mut follow_up = DialCancelFollowUp {
        call_id: "call_out".into(),
        cancel_sent: t0,
        calls_asked: None,
    };
    let grace = DialCancelFollowUp::CANCEL_GRACE;
    assert_eq!(follow_up.step(false, t0 + std::time::Duration::from_secs(1)), DialCancelStep::Wait);
    assert_eq!(follow_up.step(false, t0 + grace), DialCancelStep::AskCalls);
    follow_up.calls_asked = Some(t0 + grace);
    let asked = t0 + grace;
    assert_eq!(follow_up.step(false, asked + std::time::Duration::from_secs(1)), DialCancelStep::Wait);
    // The phone listed a call: its edges end it, nothing ends here.
    assert_eq!(
        follow_up.step(true, asked + DialCancelFollowUp::LIST_GRACE),
        DialCancelStep::Wait
    );
    // It listed none.
    assert_eq!(
        follow_up.step(false, asked + DialCancelFollowUp::LIST_GRACE),
        DialCancelStep::EndHere
    );
}

/// review 1 #4: a reconnect that finds a call up on the phone gives it back
/// to the receptionist only when it was hers when the link dropped; any
/// other call found up is the owner's, observed and never greeted into.
#[test]
fn a_call_found_at_connect_is_the_receptionists_only_if_it_was() {
    use aokie_dongle::bluetooth::BluetoothEvent as E;
    let status = std::sync::Arc::new(RadioStatus::default());
    let mut tracker = crate::call_session::SessionTracker::new();
    let mut sink = crate::event_bridge::VecSink::default();
    handle_event(E::DeviceConnected("AA:BB:CC:00:00:01".into()), &mut tracker, None, &mut sink, &status);
    // Nothing was lost with a link: the call is the owner's.
    handle_event(E::CallActiveAtConnect, &mut tracker, None, &mut sink, &status);
    let s = tracker.current().expect("tracked");
    assert!(s.is_active() && !s.receptionist_owns(), "the owner's call");
    handle_event(E::CallTerminated, &mut tracker, None, &mut sink, &status);

    // The receptionist's call drops with the link, and is up after it.
    handle_event(E::CallIncoming, &mut tracker, None, &mut sink, &status);
    aokie_answers(&mut tracker);
    handle_event(E::CallAnswered, &mut tracker, None, &mut sink, &status);
    handle_event(E::DeviceDisconnected("AA:BB:CC:00:00:01".into()), &mut tracker, None, &mut sink, &status);
    assert!(tracker.current().is_none());
    handle_event(E::DeviceConnected("AA:BB:CC:00:00:01".into()), &mut tracker, None, &mut sink, &status);
    handle_event(E::CallActiveAtConnect, &mut tracker, None, &mut sink, &status);
    let s = tracker.current().expect("rebuilt");
    assert!(s.is_active() && s.receptionist_owns(), "hers again");
    // A second at-connect announcement on a tracked call changes nothing.
    let id = s.id.clone();
    handle_event(E::CallActiveAtConnect, &mut tracker, None, &mut sink, &status);
    assert_eq!(tracker.call_id(), Some(id.as_str()));
}

/// WHO is active (the indicator cannot); the indicator is the fallback.
#[cfg(feature = "voice")]
#[test]
fn judge_swap_back_names_the_active_leg() {
    use super::{judge_swap_back, ClccLeg, SwapBackVerdict, SwapSnapshot};
    let leg = |status: u8, number: Option<&str>| ClccLeg {
        index: 1,
        status,
        number: number.map(str::to_string),
    };
    let snap = |callheld: u64, alive: bool, clcc: Option<Vec<ClccLeg>>| SwapSnapshot {
        callheld,
        waiting_id: None,
        current_alive: alive,
        clcc,
    };
    let a = Some("0491570156");
    let b = Some("0491570157");
    // CLCC: primary active + newcomer held = the swap took.
    assert_eq!(
        judge_swap_back(&snap(1, true, Some(vec![leg(0, a), leg(1, b)])), a, b),
        SwapBackVerdict::Swapped
    );
    // CLCC: newcomer still active = the toggle was ignored.
    assert_eq!(
        judge_swap_back(&snap(1, true, Some(vec![leg(0, b), leg(1, a)])), a, b),
        SwapBackVerdict::StayedOnNewcomer
    );
    // CLCC: primary active ALONE = swap took, newcomer's leg vanished.
    assert_eq!(
        judge_swap_back(&snap(0, true, Some(vec![leg(0, a)])), a, b),
        SwapBackVerdict::SwappedNewcomerGone
    );
    // CLCC: newcomer active ALONE = the primary's held leg vanished.
    assert_eq!(
        judge_swap_back(&snap(0, true, Some(vec![leg(0, b)])), a, b),
        SwapBackVerdict::NewcomerAlone
    );
    // CLCC: nobody active but someone held = retrieve — ONLY when the
    // callheld indicator agrees (2 = held-only).
    assert_eq!(
        judge_swap_back(&snap(2, true, Some(vec![leg(1, a)])), a, b),
        SwapBackVerdict::ActiveDied
    );
    // The same list with callheld=1 is a MID-TRANSITION capture (the
    // live round-2 incident: judging it killed the wrong session).
    assert_eq!(
        judge_swap_back(&snap(1, true, Some(vec![leg(1, a)])), a, b),
        SwapBackVerdict::Inconclusive
    );
    // CLCC: empty list = the z49 signature, everything gone — only when
    // the indicator agrees nothing is held.
    assert_eq!(
        judge_swap_back(&snap(0, false, Some(vec![])), a, b),
        SwapBackVerdict::AllGone
    );
    assert_eq!(
        judge_swap_back(&snap(1, true, Some(vec![])), a, b),
        SwapBackVerdict::Inconclusive
    );
    // A lone active leg while the indicator still reports a held call is
    // transitional too — even with a matching number.
    assert_eq!(
        judge_swap_back(&snap(1, true, Some(vec![leg(0, a)])), a, b),
        SwapBackVerdict::Inconclusive
    );
    // A KNOWN number matching NEITHER party = the CHLD collided with a
    // fresh knock and answered a STRANGER (live round 6: assuming
    // "Swapped" here bound the primary's session to the stranger's leg).
    let stranger = Some("0491570158");
    assert_eq!(
        judge_swap_back(
            &snap(1, true, Some(vec![leg(0, stranger), leg(1, b)])),
            a,
            b
        ),
        SwapBackVerdict::StrangerActive
    );
    assert_eq!(
        judge_swap_back(&snap(0, true, Some(vec![leg(0, stranger)])), a, b),
        SwapBackVerdict::StrangerActive
    );
    // With one of OUR numbers unknown the stranger read is unprovable —
    // never fires (falls through to the safer reads).
    assert_ne!(
        judge_swap_back(
            &snap(1, true, Some(vec![leg(0, stranger), leg(1, b)])),
            None,
            b
        ),
        SwapBackVerdict::StrangerActive
    );
    // Withheld numbers + one lone active leg: keep the tracker's
    // session (no further CHLD needed) — NewcomerAlone.
    assert_eq!(
        judge_swap_back(&snap(0, true, Some(vec![leg(0, None)])), a, None),
        SwapBackVerdict::NewcomerAlone
    );
    // Dark numbers with a full pair fall through to the indicator.
    assert_eq!(
        judge_swap_back(
            &snap(1, true, Some(vec![leg(0, None), leg(1, None)])),
            None,
            None
        ),
        SwapBackVerdict::Swapped
    );
    // Indicator-only fallbacks (no fresh CLCC at all).
    assert_eq!(
        judge_swap_back(&snap(1, true, None), a, b),
        SwapBackVerdict::Swapped
    );
    assert_eq!(
        judge_swap_back(&snap(2, true, None), a, b),
        SwapBackVerdict::ActiveDied
    );
    assert_eq!(
        judge_swap_back(&snap(0, true, None), a, b),
        SwapBackVerdict::NewcomerAlone
    );
    assert_eq!(
        judge_swap_back(&snap(0, false, None), a, b),
        SwapBackVerdict::AllGone
    );
}

/// Audit AK-001/AK-01: an operator-rejected ring ends "rejected", a
/// remote-abandoned ring ends "missed" — the two are no longer conflated.
#[test]
fn handle_event_rejected_is_not_missed() {
    use crate::event_bridge::VecSink;
    use aokie_dongle::bluetooth::BluetoothEvent as E;

    let status = Arc::new(RadioStatus::default());
    let mut sink = VecSink::default();
    let mut tracker = crate::call_session::SessionTracker::new();

    // Operator rejects the ringing call (RadioControl::Reject notes the
    // intent, then the phone reports termination).
    // CallTerminated force-flushes the pending incoming first (AOK-LIF-001),
    // so locate the terminal event by NAME, not position.
    let ended_event = |sink: &VecSink| -> serde_json::Value {
        sink.lines
            .iter()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .find(|v| {
                v["params"]["event"]["name"] == json!(crate::contract::events::CALL_ENDED)
            })
            .expect("a call.ended event")
    };
    handle_event(E::CallIncoming, &mut tracker, None, &mut sink, &status);
    tracker.note_intent(crate::call_session::TerminationIntent::OperatorReject);
    sink.lines.clear();
    handle_event(E::CallTerminated, &mut tracker, None, &mut sink, &status);
    let v = ended_event(&sink);
    assert_eq!(v["params"]["event"]["data"]["outcome"], json!("rejected"));
    assert_eq!(
        v["params"]["event"]["data"]["reason"],
        json!("operator_reject")
    );

    // Remote abandons the next ring: genuinely missed.
    handle_event(E::CallIncoming, &mut tracker, None, &mut sink, &status);
    sink.lines.clear();
    handle_event(E::CallTerminated, &mut tracker, None, &mut sink, &status);
    let v = ended_event(&sink);
    assert_eq!(v["params"]["event"]["data"]["outcome"], json!("missed"));
}

/// Audit AOK-LIF-001: `incoming` always precedes the rest of its call's
/// lifecycle. The caller-ID enrichment hold must not let an instant
/// answer (or termination) overtake the canonical start-of-call event.
#[test]
fn handle_event_incoming_always_precedes_answered() {
    use crate::event_bridge::VecSink;
    use aokie_dongle::bluetooth::BluetoothEvent as E;

    let status = Arc::new(RadioStatus::default());
    let mut sink = VecSink::default();
    let mut tracker = crate::call_session::SessionTracker::new();

    // The phone answers within the enrichment hold — no run_loop flush
    // tick has happened between the two events.
    handle_event(E::CallIncoming, &mut tracker, None, &mut sink, &status);
    handle_event(E::CallAnswered, &mut tracker, None, &mut sink, &status);

    let names: Vec<String> = sink
        .lines
        .iter()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            v["params"]["event"]["name"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect();
    let incoming_at = names
        .iter()
        .position(|n| n == crate::contract::events::CALL_INCOMING);
    let answered_at = names
        .iter()
        .position(|n| n == crate::contract::events::CALL_ANSWERED);
    assert!(
        incoming_at.is_some(),
        "incoming must be emitted (forced flush)"
    );
    assert!(
        incoming_at < answered_at,
        "incoming must precede answered, got order {names:?}"
    );

    // An instantly-abandoned ring still gets incoming before ended.
    sink.lines.clear();
    handle_event(E::CallTerminated, &mut tracker, None, &mut sink, &status);
    handle_event(E::CallIncoming, &mut tracker, None, &mut sink, &status);
    sink.lines.clear();
    handle_event(E::CallTerminated, &mut tracker, None, &mut sink, &status);
    let names: Vec<String> = sink
        .lines
        .iter()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            v["params"]["event"]["name"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect();
    let incoming_at = names
        .iter()
        .position(|n| n == crate::contract::events::CALL_INCOMING);
    let ended_at = names
        .iter()
        .position(|n| n == crate::contract::events::CALL_ENDED);
    assert!(
        incoming_at.is_some() && incoming_at < ended_at,
        "incoming precedes ended, got {names:?}"
    );
}

/// `aokie.call.caller_id` announces the number the FIRST time this call
/// learns it (fed by +CLIP or the AT+CLCC rescue) — exactly once per call
/// (+CLIP repeats per ring; the idempotency key is corr-scoped), never for
/// an empty number, and always AFTER the call's `incoming`.
#[test]
fn caller_id_event_fires_once_per_call_with_the_number() {
    use crate::event_bridge::VecSink;
    use aokie_dongle::bluetooth::BluetoothEvent as E;

    let status = Arc::new(RadioStatus::default());
    let mut sink = VecSink::default();
    let mut tracker = crate::call_session::SessionTracker::new();

    handle_event(E::CallIncoming, &mut tracker, None, &mut sink, &status);
    handle_event(E::CallAnswered, &mut tracker, None, &mut sink, &status);
    sink.lines.clear();

    // The number lands (CLCC rescue) → announced once, with the number.
    handle_event(
        E::CallerId("0491570156".to_string()),
        &mut tracker,
        None,
        &mut sink,
        &status,
    );
    let events: Vec<serde_json::Value> = sink
        .lines
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let caller_id: Vec<&serde_json::Value> = events
        .iter()
        .filter(|v| {
            v["params"]["event"]["name"] == json!(crate::contract::events::CALL_CALLER_ID)
        })
        .collect();
    assert_eq!(caller_id.len(), 1, "announced exactly once: {events:?}");
    assert_eq!(
        caller_id[0]["params"]["event"]["data"]["from"],
        json!("0491570156")
    );
    assert_eq!(
        caller_id[0]["params"]["event"]["data"]["callId"].as_str(),
        tracker.call_id()
    );

    // A repeated +CLIP for the same call must NOT re-announce (the
    // corr-scoped idempotency key may only be minted once).
    sink.lines.clear();
    handle_event(
        E::CallerId("0491570156".to_string()),
        &mut tracker,
        None,
        &mut sink,
        &status,
    );
    assert!(sink.lines.is_empty(), "no re-announce: {:?}", sink.lines);

    // An empty caller id (withheld) never announces.
    handle_event(E::CallTerminated, &mut tracker, None, &mut sink, &status);
    handle_event(E::CallIncoming, &mut tracker, None, &mut sink, &status);
    sink.lines.clear();
    handle_event(
        E::CallerId(String::new()),
        &mut tracker,
        None,
        &mut sink,
        &status,
    );
    assert!(
        !sink.lines.iter().any(|l| l.contains("caller_id")),
        "withheld id stays silent: {:?}",
        sink.lines
    );
}

/// AOK-CTRL-001: an ANSWER landing on an idle tracker while the phone is
/// still connected rebuilds a session (the live-call deafness bug: a
/// misread terminate killed the session, the late answer was a no-op and
/// every frame of a real call was dropped). After a device loss the same
/// stale answer must NOT build a phantom session (AOK-LIF-003).
#[test]
fn orphaned_answer_recovers_a_session_only_while_connected() {
    use crate::event_bridge::VecSink;
    use aokie_dongle::bluetooth::BluetoothEvent as E;

    let status = Arc::new(RadioStatus::default());
    let mut sink = VecSink::default();
    let mut tracker = crate::call_session::SessionTracker::new();

    // Connected phone, no session (a terminate was misread earlier).
    status.connected.store(true, Ordering::Relaxed);
    handle_event(E::CallAnswered, &mut tracker, None, &mut sink, &status);
    assert!(tracker.current().is_some(), "session rebuilt");
    assert!(tracker.current().unwrap().is_active(), "and answered");
    assert!(status.call_active.load(Ordering::Relaxed));
    assert_eq!(
        status.current_call_id.lock().unwrap().as_deref(),
        tracker.call_id()
    );
    let names: Vec<String> = sink
        .lines
        .iter()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            v["params"]["event"]["name"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect();
    let incoming_at = names
        .iter()
        .position(|n| n == crate::contract::events::CALL_INCOMING);
    let answered_at = names
        .iter()
        .position(|n| n == crate::contract::events::CALL_ANSWERED);
    assert!(
        incoming_at.is_some() && incoming_at < answered_at,
        "recovered session still emits incoming before answered: {names:?}"
    );
    // Clean up: terminate the recovered call normally.
    handle_event(E::CallTerminated, &mut tracker, None, &mut sink, &status);

    // Disconnected: the stale answer is dropped — no phantom session.
    status.connected.store(false, Ordering::Relaxed);
    sink.lines.clear();
    handle_event(E::CallAnswered, &mut tracker, None, &mut sink, &status);
    assert!(
        tracker.current().is_none(),
        "no phantom session on a dead link"
    );
    assert!(sink.lines.is_empty(), "and no events");
    assert!(
        !status.call_active.load(Ordering::Relaxed),
        "an unrecovered orphan answer never reads as an active call"
    );
}

/// Audit AOK-LIF-003: losing the phone/radio link under a live call
/// synthesizes exactly ONE terminal `call.ended` (reason device_lost),
/// clears the shared call identity, and a late real CallTerminated is a
/// no-op — the UI can never stay "live" on hardware that is gone.
#[test]
fn handle_event_device_loss_terminates_the_active_call_once() {
    use crate::event_bridge::VecSink;
    use aokie_dongle::bluetooth::BluetoothEvent as E;

    let status = Arc::new(RadioStatus::default());
    let mut sink = VecSink::default();
    let mut tracker = crate::call_session::SessionTracker::new();

    handle_event(E::CallIncoming, &mut tracker, None, &mut sink, &status);
    handle_event(E::CallAnswered, &mut tracker, None, &mut sink, &status);
    assert!(status.call_active.load(Ordering::Relaxed));
    sink.lines.clear();

    handle_event(
        E::DeviceDisconnected("AA:BB:CC:DD:EE:FF".into()),
        &mut tracker,
        None,
        &mut sink,
        &status,
    );

    let events: Vec<serde_json::Value> = sink
        .lines
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let ended: Vec<&serde_json::Value> = events
        .iter()
        .filter(|v| v["params"]["event"]["name"] == json!(crate::contract::events::CALL_ENDED))
        .collect();
    assert_eq!(ended.len(), 1, "exactly one terminal event");
    assert_eq!(
        ended[0]["params"]["event"]["data"]["reason"],
        json!("device_lost")
    );
    assert_eq!(
        ended[0]["params"]["event"]["data"]["outcome"],
        json!("completed")
    );
    assert!(!status.call_active.load(Ordering::Relaxed));
    assert!(
        status.current_call_id.lock().unwrap().is_none(),
        "call identity cleared"
    );
    assert!(tracker.current().is_none(), "session consumed");

    // The phone reports the (now stale) termination later: no duplicate.
    sink.lines.clear();
    handle_event(E::CallTerminated, &mut tracker, None, &mut sink, &status);
    assert!(
        sink.lines
            .iter()
            .all(|l| !l.contains(crate::contract::events::CALL_ENDED)),
        "late real termination after synthesized one is a no-op"
    );
}

#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn overlap_capture_initializes_without_a_greeting_and_survives_phrases() {
    let mut aec = None;
    assert!(!ensure_overlap_capture(&mut aec, true, 0));
    assert!(!ensure_overlap_capture(&mut aec, false, 8000));
    assert!(aec.is_none());
    // The audio channel becomes ready without ever invoking the greeting.
    assert!(ensure_overlap_capture(&mut aec, true, 8000));
    assert!(aec.is_some());
    assert!(!ensure_overlap_capture(&mut aec, true, 8000));
    // Teardown/takeover clears the session; the next channel reinitializes.
    aec = None;
    assert!(ensure_overlap_capture(&mut aec, true, 16000));
}

#[test]
fn observed_outgoing_dial_publishes_direction_for_current_call() {
    use crate::event_bridge::VecSink;
    use aokie_dongle::bluetooth::BluetoothEvent as E;
    let status = Arc::new(RadioStatus::default());
    let mut sink = VecSink::default();
    let mut tracker = crate::call_session::SessionTracker::new();
    handle_event(E::OutgoingDialing, &mut tracker, None, &mut sink, &status);
    let outbound = tracker.current().unwrap();
    assert!(outbound.outbound);
    assert!(
        !outbound.agent_owned,
        "observing the dial cannot give the AI ownership"
    );
    assert_eq!(
        status.outbound_call_id.lock().unwrap().as_deref(),
        Some(outbound.id.as_str())
    );
    handle_event(E::CallAnswered, &mut tracker, None, &mut sink, &status);
    assert_eq!(
        status.outbound_call_id.lock().unwrap().as_deref(),
        tracker.call_id()
    );
    handle_event(E::CallTerminated, &mut tracker, None, &mut sink, &status);
    handle_event(E::CallIncoming, &mut tracker, None, &mut sink, &status);
    assert_ne!(
        status.outbound_call_id.lock().unwrap().as_deref(),
        tracker.call_id()
    );
}

/// A phone link with a queue of events, that says, as it is stopped, what a
/// stopping radio says: each text it still held, failed.
#[cfg(aokie_radio)]
struct StoppingBackend {
    events: std::collections::VecDeque<aokie_dongle::bluetooth::BluetoothEvent>,
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Its thread is over by itself (no dongle).
    ended: bool,
}

#[cfg(aokie_radio)]
impl crate::backend::RadioBackend for StoppingBackend {
    fn has_ended(&self) -> bool {
        self.ended
    }
    fn try_recv_event(&mut self) -> Option<aokie_dongle::bluetooth::BluetoothEvent> {
        self.events.pop_front()
    }
    fn try_recv_audio(&mut self) -> Option<aokie_dongle::bluetooth::AudioData> {
        None
    }
    fn send_audio(&self, _samples: &[i16]) -> bool {
        true
    }
    fn flush_tx_audio(&self) {}
    fn send_sms(&self, _id: String, _to: String, _body: String, _kind: Option<String>) -> Result<(), String> {
        Ok(())
    }
    fn answer_call(&self) -> Result<(), String> {
        Ok(())
    }
    fn reject_call(&self) -> Result<(), String> {
        Ok(())
    }
    fn hangup(&self) -> Result<(), String> {
        Ok(())
    }
    fn dial(&self, _number: String) -> Result<(), String> {
        Ok(())
    }
    fn hold_swap(&self) -> Result<(), String> {
        Ok(())
    }
    fn query_calls(&self) -> Result<(), String> {
        Ok(())
    }
    fn stop_within(&mut self, _within: std::time::Duration) -> bool {
        self.stopped.store(true, Ordering::Relaxed);
        self.events.push_back(aokie_dongle::bluetooth::BluetoothEvent::SmsSendFailed {
            message_id: "sms_open".into(),
            recipient_phone: "0400111222".into(),
            reason: "the Bluetooth radio stopped before the phone took the text".into(),
            outcome_unknown: false,
        });
        true
    }
    fn open_pairing_window(&self, _seconds: u64) {}
    fn close_pairing_window(&self) {}
    fn pairing_window(&self) -> aokie_dongle::bluetooth::PairingWindow {
        aokie_dongle::bluetooth::PairingWindow::default()
    }
    fn pairing_confirm_slot(&self) -> aokie_dongle::bluetooth::PairingConfirmSlot {
        aokie_dongle::bluetooth::PairingConfirmSlot::default()
    }
    fn bonded_devices(&self) -> Vec<(String, Option<String>)> {
        Vec::new()
    }
    fn connected_name(&self) -> Option<String> {
        None
    }
    fn remove_paired(&self, _address: &str) -> Result<bool, String> {
        Ok(false)
    }
    fn disconnect(&self, _address: &str) -> Result<bool, String> {
        Ok(false)
    }
    fn connect(&self, _address: &str) -> Result<bool, String> {
        Ok(false)
    }
    fn confirm_pairing(&self, _address: &str, _accept: bool) -> Result<(), String> {
        Ok(())
    }
    fn is_connected(&self) -> bool {
        true
    }
    fn get_sample_rate(&self) -> u16 {
        0
    }
    fn realtime_call_audio_supported(&self) -> bool {
        true
    }
    fn sco_dead_air_watchdog(&self) -> bool {
        false
    }
    fn backend_name(&self) -> &'static str {
        "test backend"
    }
}

/// Review 3 #7: a text the phone link still holds when the plugin stops gets
/// its outcome before the stop is acknowledged: the link is stopped, and the
/// failure it reports as it ends is read and emitted (before, it went into a
/// channel nobody read, and the text stayed "queued" for good).
#[cfg(aokie_radio)]
#[test]
fn a_stop_answers_the_texts_the_phone_link_still_held_before_it_is_acknowledged() {
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut bt = StoppingBackend {
        events: std::collections::VecDeque::new(),
        stopped: stopped.clone(),
        ended: false,
    };
    let (control_tx, control_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    control_tx
        .send(RadioControl::Shutdown { completion: Some(done_tx) })
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut sink = crate::event_bridge::VecSink::default();
    run_loop(
        &mut bt,
        None,
        &mut sink,
        control_rx,
        std::sync::Arc::new(RadioStatus::default()),
        false,
        false,
        None,
        crate::host_rpc::HostRpc::new(),
        dir.path(),
        crate::remote_media::RemoteMediaHandle::spawn().unwrap(),
    );
    assert!(done_rx.try_recv().is_ok(), "the stop was acknowledged");
    assert!(stopped.load(Ordering::Relaxed), "the phone link was stopped first");
    let failed = sink
        .lines
        .iter()
        .find(|line| line.contains(crate::contract::events::SMS_FAILED))
        .expect("the text the link held got its outcome");
    assert!(failed.contains("sms_open"), "{failed}");
}

/// A phone link whose dongle was not there when the plugin started is over: the loop says why and ends, so the plugin
/// starts the radio again. It used to go on polling the dead link, and the line stayed down until the plugin was
/// restarted by hand (1 January 2027: the dongle had dropped off USB as OAIY closed). Each new try that fails for the
/// same reason is the same incident, not a new one.
#[cfg(aokie_radio)]
#[test]
fn a_phone_link_that_ended_by_itself_ends_the_loop_and_is_told_once() {
    use aokie_dongle::bluetooth::BluetoothEvent as E;
    let tried = |stopped_by: Option<&str>, events: Vec<E>| {
        let mut bt = StoppingBackend { events: events.into(), stopped: Default::default(), ended: true };
        // (held: a loop that does not end by itself must not end for want of anyone to control it)
        let (control_tx, control_rx) = std::sync::mpsc::channel();
        let status = std::sync::Arc::new(RadioStatus {
            last_error: std::sync::Mutex::new(stopped_by.map(str::to_string)),
            ..RadioStatus::default()
        });
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let seen = status.clone();
        std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let mut sink = crate::event_bridge::VecSink::default();
            run_loop(
                &mut bt,
                None,
                &mut sink,
                control_rx,
                status,
                false,
                false,
                None,
                crate::host_rpc::HostRpc::new(),
                dir.path(),
                crate::remote_media::RemoteMediaHandle::spawn().unwrap(),
            );
            let _ = done_tx.send(sink.lines);
        });
        let lines = done_rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the loop ends with its link");
        drop(control_tx);
        let told = lines.iter().filter(|l| l.contains(crate::contract::events::HARDWARE_ERROR)).count();
        let why = seen.last_error.lock().unwrap().clone();
        (told, why)
    };
    let missing = || E::Error("no dongle found".into());
    let why = |text: &str| Some(text.to_string());
    assert_eq!(tried(None, vec![missing()]), (1, why("no dongle found")));
    assert_eq!(tried(Some("no dongle found"), vec![missing()]), (0, why("no dongle found")), "the same again is not told again");
    assert_eq!(tried(Some("the dongle is in use"), vec![missing()]), (1, why("no dongle found")), "another reason is");
    // (a dongle that opened, and then failed the same way, is a new incident)
    assert_eq!(tried(Some("no dongle found"), vec![E::Initialized("AA:BB".into()), missing()]), (1, why("no dongle found")));
}

/// Review 3 #21: refusing a screened caller while the phone rings is the
/// screening's, whether or not auto-answer is on. With it off a screened
/// caller who has a message to hear is refused at ring too (nobody answers to
/// say it), once the number is known; the reject only ever goes while the
/// phone has no other call up, waiting or on hold.
#[test]
fn screened_callers_are_refused_at_ring_whether_or_not_auto_answer_is_on() {
    use crate::screen::RingAction;
    assert_eq!(ring_action_for(RingAction::Answer, true, true, Some("blocked")), RingAction::Answer);
    assert_eq!(ring_action_for(RingAction::Answer, false, true, Some("blocked")), RingAction::Refuse("blocked"));
    assert_eq!(
        ring_action_for(RingAction::Answer, false, false, Some("private")),
        RingAction::Answer,
        "a number that is only late is not refused"
    );
    assert_eq!(ring_action_for(RingAction::Refuse("blocked"), false, true, Some("blocked")), RingAction::Refuse("blocked"));
    assert_eq!(ring_action_for(RingAction::Answer, false, true, None), RingAction::Answer);
    assert_eq!(ring_action_for(RingAction::Leave, false, true, None), RingAction::Leave);
    assert!(ring_refusal_safe(false, false, false));
    assert!(!ring_refusal_safe(true, false, false), "a live call");
    assert!(!ring_refusal_safe(false, true, false), "a caller waiting");
    assert!(!ring_refusal_safe(false, false, true), "a caller on hold");

    // The loop's shape: the refusal is decided before, and outside, the
    // auto-answer block, and with auto-answer off a phone that does not act
    // on the rejects leaves the call ringing rather than answering it.
    let source = include_str!("run_loop.rs").replace("\r\n", "\n");
    let refused_at = source.find("refuse_at_ring = Some((reason, 1));").expect("the first reject");
    let again_at = source.find("refuse_at_ring = Some((r.reason, r.tries));").expect("the next reject");
    let auto_answer_at = source.find("\n        if auto_answer {\n").expect("the auto-answer block");
    assert!(refused_at < auto_answer_at && again_at < auto_answer_at);
    assert!(source.contains("crate::screen::RingStep::AnswerInstead if auto_answer => {"));
    assert!(source.contains("crate::screen::RingStep::RejectAgain if refusal_safe => {"));
}

/// Review 3 #22: on a manager call only a turn that offers the PIN has its
/// digits judged as one; a time or a phone number said in passing is no
/// attempt (it counted as a wrong PIN, and five of them locked the line for
/// up to a day). A lockout that begins tells the owner.
#[cfg(feature = "voice")]
#[test]
fn only_a_turn_that_offers_the_pin_is_judged_as_one_and_a_lockout_is_told() {
    assert!(turn_offers_pin("my manager pin is 7 3 1 9 0 5, cancel Friday"));
    assert!(turn_offers_pin("PIN: 731905"));
    assert!(turn_offers_pin("the pass code is 731905"));
    assert!(turn_offers_pin("my passcode, 731905"));
    assert!(!turn_offers_pin("move the 12:30 booking to 4:15 on the 18th"));
    assert!(!turn_offers_pin("call me back on 0491 570 157"));
    assert!(!turn_offers_pin("the spinning class at 6"), "a word with pin in it is not the PIN");
    let payload = pin_lockout_payload("call_mgr", 15 * 60);
    assert_eq!(payload["code"], "manager_pin_locked");
    assert_eq!(payload["retryAfterSecs"], 900);
    assert!(payload["message"].as_str().unwrap().contains("15 minutes"));

    // The throttle says which attempt began the lockout, once.
    let dir = tempfile::tempdir().unwrap();
    let mut began = 0;
    for _ in 0..7 {
        if let crate::manager_auth::Decision::Locked { began: true, .. } =
            crate::manager_auth::verify(dir.path(), "731905", "000000")
        {
            began += 1;
        }
    }
    assert_eq!(began, 1, "only the attempt that locks it begins the lockout");
}

/// Review 3 #35: the receptionist's call the phone link went down under is
/// closed then (`device_lost`: a live record never outlives its link), and
/// the call that takes it up after the reconnect names it and keeps its
/// caller's number, so the two records of one phone call read as one.
#[test]
fn a_call_taken_up_after_a_lost_link_names_the_call_it_resumes() {
    use aokie_dongle::bluetooth::BluetoothEvent as E;
    let status = std::sync::Arc::new(RadioStatus::default());
    let mut tracker = crate::call_session::SessionTracker::new();
    let mut sink = crate::event_bridge::VecSink::default();
    handle_event(E::DeviceConnected("AA:BB:CC:00:00:01".into()), &mut tracker, None, &mut sink, &status);
    handle_event(E::CallIncoming, &mut tracker, None, &mut sink, &status);
    handle_event(E::CallerId("0491570157".into()), &mut tracker, None, &mut sink, &status);
    aokie_answers(&mut tracker);
    handle_event(E::CallAnswered, &mut tracker, None, &mut sink, &status);
    let lost = tracker.call_id().unwrap().to_string();
    handle_event(E::DeviceDisconnected("AA:BB:CC:00:00:01".into()), &mut tracker, None, &mut sink, &status);
    handle_event(E::DeviceConnected("AA:BB:CC:00:00:01".into()), &mut tracker, None, &mut sink, &status);
    sink.lines.clear();
    handle_event(E::CallActiveAtConnect, &mut tracker, None, &mut sink, &status);
    let s = tracker.current().expect("taken up again");
    assert_ne!(s.id, lost);
    assert_eq!(s.resumes.as_deref(), Some(lost.as_str()));
    assert_eq!(s.caller_id.as_deref(), Some("0491570157"), "the caller's number is kept");
    let incoming: serde_json::Value = sink
        .lines
        .iter()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|v| v["params"]["event"]["name"] == json!(crate::contract::events::CALL_INCOMING))
        .expect("the resumed call's record starts");
    assert_eq!(incoming["params"]["event"]["data"]["resumesCall"], json!(lost));
    assert_eq!(incoming["params"]["event"]["data"]["from"], json!("0491570157"));
    assert!(status.lost_call.lock().unwrap().is_none(), "taken once");
}

/// Review 4 #31: a realtime booking's "tomorrow" is checked against the day
/// the session was told it is ("Today is …", fixed when it began), not a
/// clock that has passed midnight since: just after midnight the caller's
/// "tomorrow" was refused.
#[cfg(all(aokie_radio, feature = "voice"))]
#[test]
fn a_realtime_booking_is_checked_against_the_day_its_session_was_told() {
    let (session, _detached) = crate::realtime_voice::RealtimeVoiceSession::detached("call_1", 7);
    let lane = RealtimeCallLane::new(session);
    assert_eq!(lane.today, chrono::Local::now().date_naive());
    let source = include_str!("realtime_service.rs").replace("\r\n", "\n");
    let at = source.find("validate_with_readback(").expect("the service validates bookings");
    let call = &source[at..at + 500];
    assert!(call.contains("lane.today") && !call.contains("Local::now()"), "{call}");
    // What that day decides: the session began on Sunday 18 October, and
    // the caller's "tomorrow" (said at 00:05 on the 19th) is the 19th.
    let told = chrono::NaiveDate::from_ymd_opt(2026, 10, 18).unwrap();
    let latest = "Tomorrow at 10 please, it's Sam for a haircut.";
    let request = json!({"callerName": "Sam", "service": "Haircut", "date": "2026-10-19", "time": "10:00", "agreementPhrase": latest});
    let history = vec![latest.to_string(), "Hi, I'd like to make an appointment, please.".to_string()];
    let check = |today| crate::realtime_appointment::validate(&request, "call_1", Some((3, latest)), &history, today);
    assert!(check(told).is_ok(), "{:?}", check(told));
    assert!(check(told + chrono::Duration::days(1)).is_err(), "the live clock's day reads it as the 20th");
}

/// Review 4 #21: the hold juggle takes no knocking caller past the consent
/// grant's expiry: the check comes before the first caller is told to hold.
#[test]
fn the_hold_juggle_takes_no_new_caller_past_the_consent_expiry() {
    let source = include_str!("juggle.rs").replace("\r\n", "\n");
    let check = source.find("} else if status.consent_expired() {").expect("the juggle checks the expiry");
    let ask = source.find("HOLD_PRIMARY_ASK_LINE").expect("the hold announcement");
    let screen = source.find("knocking caller is screened").expect("the screening refusal");
    assert!(screen < check && check < ask, "checked with the other refusals, before anything is said");
    let status = RadioStatus::default();
    status.consent_expires_at.store(1, Ordering::Relaxed);
    assert!(status.consent_expired());
}

/// Review 4 #1: the owner took the receptionist's call on the handset, the
/// link went and came back: the call still up on the phone is the owner's,
/// observed (no AT+BCC pulling the audio back, no hang-up, no greeting). An
/// audio close only moments before the link went is the link going: that
/// call is still the receptionist's.
#[test]
fn a_call_the_owner_took_to_the_handset_stays_theirs_after_a_lost_link() {
    use aokie_dongle::bluetooth::BluetoothEvent as E;
    for (on_handset_for, hers) in [(std::time::Duration::from_secs(5), false), (std::time::Duration::ZERO, true)] {
        let status = std::sync::Arc::new(RadioStatus::default());
        let mut tracker = crate::call_session::SessionTracker::new();
        let mut sink = crate::event_bridge::VecSink::default();
        handle_event(E::DeviceConnected("AA:BB:CC:00:00:01".into()), &mut tracker, None, &mut sink, &status);
        handle_event(E::CallIncoming, &mut tracker, None, &mut sink, &status);
        aokie_answers(&mut tracker);
        handle_event(E::CallAnswered, &mut tracker, None, &mut sink, &status);
        handle_event(E::AudioOnHandset, &mut tracker, None, &mut sink, &status);
        tracker.current_mut().unwrap().audio_on_handset_since = Instant::now().checked_sub(on_handset_for);
        handle_event(E::DeviceDisconnected("AA:BB:CC:00:00:01".into()), &mut tracker, None, &mut sink, &status);
        handle_event(E::DeviceConnected("AA:BB:CC:00:00:01".into()), &mut tracker, None, &mut sink, &status);
        handle_event(E::CallActiveAtConnect, &mut tracker, None, &mut sink, &status);
        let s = tracker.current().expect("the call is tracked");
        assert_eq!(s.receptionist_owns(), hers, "on the handset for {on_handset_for:?}");
        assert_eq!(s.resumes.is_some(), hers);
        assert_eq!(dead_air_watch_call(tracker.current()).is_some(), hers, "the watchdog leaves the owner's call alone");
    }
}

/// Review 3 #35: a setting taken away no longer leaves its last value for
/// the next radio start in this process: every variable a setting writes
/// only when it is set goes back to what OAIY started the process with.
#[test]
fn every_env_a_setting_writes_only_when_set_is_put_back() {
    let source = include_str!("../connector.rs").replace("\r\n", "\n");
    for var in [
        "AOKIE_STT_ENDPOINT_MS",
        "AOKIE_MAX_SILENCE_SECS",
        "AOKIE_AI_RECEPTIONIST",
        "AOKIE_AI_MODEL",
        "AOKIE_AI_PERSONA",
        "AOKIE_BARGE_RMS",
        "AOKIE_HFP_CODEC",
        "AOKIE_AGENT_HANGUP",
    ] {
        assert!(source.contains(&format!("    \"{var}\",\n")), "{var} is not kept as launched");
        assert!(source.contains(&format!("restore_launch_env(\"{var}\")")), "{var} is never put back");
    }
    for var in ["AOKIE_SPEECH_RATE_PCT", "AOKIE_DETAIL_RATE_PCT", "AOKIE_PROTECTED_MAX_MS"] {
        assert!(source.contains(&format!("    \"{var}\",\n")), "{var} is not kept as launched");
    }
    assert!(source.contains("restore_launch_env(var);"), "the speech pacing ones are put back");
}
