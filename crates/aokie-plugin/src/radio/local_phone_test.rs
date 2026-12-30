//! Opt-in local voice integration. Only the handset and the plugin host are
//! simulated. The audio, WebSocket, gateway recognition, speech and agent
//! replies are real. Run only against a disposable OAIY data directory.
//!
//! Set AOKIE_PHONE_TEST_DIR to a scratch folder with brief.json (brief, menu,
//! greeting) and audio/16k/*.wav (one PCM16 utterance per file in name order).
//! Supply an order, a correction, callback details and confirmation, or a dog
//! walk request, the details and agreement to a slot. A numbered final
//! _goodbye.wav is optional for a receptionist that leaves the line open.
//! For a walk, "menu" holds the business information. The call's scratch
//! directory gets its own SQLite outbox, never the installed plugin's.
//! Supply the isolated gateway's FORMLOGIC_AI_GATEWAY_TOKEN in the environment.
//! Saves event envelopes in events.json, the phone's outgoing audio in heard.wav
//! and the two sides together, on the simulated handset's clock, in call.wav.
//! Set AOKIE_PHONE_TEST_STREAM=1 to also flush each call event to stdout as
//! a line beginning with "AOKIE_TEST_EVENT " for an isolated host receiver.
//! With a trusted booking marker in the test persona, atomically write
//! reply-<queryId>.json here with call.dogWalkResult or call.slotResult data for each
//! live event. Before booking, write verify-<queryId>.json with the full
//! request and verifyOnly:true, status:"booked", and await a positive
//! verified-<queryId>.json. No installed host or plugin files are used.
//! cargo test -p aokie-plugin --features voice --lib local_food_order_audio -- --ignored --nocapture
//! cargo test -p aokie-plugin --features voice --lib local_dog_walk_audio -- --ignored --nocapture

use super::*;
use crate::contract::events::*;
use crate::event_bridge::EmitMode;
use crate::outbox::{Outbox, OutboxStatus};
use crate::speech_wire::{decode_wav_mono_i16, encode_wav_pcm16_mono};
use aokie_core::events::{aokie_event, now_iso8601};
use std::{fs, io::Write, path::PathBuf, time::Duration};

const RATE: u32 = 16_000;
const FRAME: usize = 320;
const PHONE: &str = "0491570006";
const GATEWAY: &str = "ws://127.0.0.1:17872/api/ai/providers/oaiy/v1/realtime/stream";

#[derive(Copy, Clone, PartialEq, Eq)]
enum Scenario {
    FoodOrder,
    DogWalk,
}

fn mix_into(recording: &mut Vec<i16>, offset: usize, samples: &[i16]) {
    let end = offset + samples.len();
    if recording.len() < end {
        recording.resize(end, 0);
    }
    for (dst, src) in recording[offset..end].iter_mut().zip(samples) {
        *dst = dst.saturating_add(*src);
    }
}

// Record the number of final caller turns at each clip boundary. A pause in
// a multi-sentence clip can legitimately give the recognizer several turns.
// Extra turns must never compensate for a different clip lost in transit.
fn all_clips_heard(scenario: Scenario, boundaries: &[usize]) -> bool {
    boundaries.first() == Some(&0)
        && boundaries.windows(2).all(|pair| match scenario {
            Scenario::FoodOrder => pair[1] == pair[0] + 1,
            Scenario::DogWalk => pair[1] > pair[0],
        })
}

#[test]
fn walk_clips_can_span_multiple_caller_turns_but_never_zero() {
    assert!(all_clips_heard(Scenario::DogWalk, &[0, 2, 5, 6]));
    assert!(!all_clips_heard(Scenario::DogWalk, &[0, 2, 2, 4]));
    assert!(!all_clips_heard(Scenario::DogWalk, &[1, 2, 3, 4]));
    assert!(all_clips_heard(Scenario::FoodOrder, &[0, 1, 2, 3, 4]));
    assert!(!all_clips_heard(Scenario::FoodOrder, &[0, 2, 3, 4, 5]));
}

/// No host is connected. A lookup has the same answer as an unavailable
/// business database. Nothing here dispatches a flow or writes to an app.
/// Consume each RPC exactly once even when requests interrupt notifications.
fn drain_phone_events(
    l: &mut Loop,
    call: &str,
    outbox: OutboxRef<'_>,
    mut stream: Option<&mut dyn Write>,
) -> Vec<Value> {
    let mut events = Vec::new();
    for line in std::mem::take(&mut l.sink.lines) {
        let rpc: Value = serde_json::from_str(&line).unwrap();
        let params = &rpc["params"];
        match rpc["method"].as_str() {
            Some("event.emit") => {
                let event = &params["event"];
                assert_eq!(event["source"], "aokie");
                assert_eq!(event["correlationId"], call);
                match event["name"].as_str() {
                    Some(
                        CALL_INCOMING
                        | CALL_ANSWERED
                        | CALL_TURN_FINAL
                        | CALL_ENDED
                        | CALL_TRANSCRIPT_SETTLED,
                    ) => {}
                    Some(DOG_WALK_REQUEST | SLOT_REQUEST) => {
                        let (prefix, step) = if event["name"] == SLOT_REQUEST {
                            ("slot_", "slot.request")
                        } else {
                            ("walk_", "dogWalk.request")
                        };
                        let data = &event["data"];
                        assert_eq!(data["callId"], call);
                        assert_eq!(data["from"], PHONE);
                        let id = data["queryId"].as_str().unwrap();
                        assert!(
                            id.len() == 37
                                && id.starts_with(prefix)
                                && id[5..].bytes().all(|b| b.is_ascii_hexdigit())
                        );
                        assert_eq!(
                            event["idempotencyKey"],
                            aokie_core::events::aokie_idempotency_key(
                                call,
                                &format!("{step}.{id}")
                            )
                        );
                    }
                    Some(APPOINTMENT_REQUESTED) => {
                        // Only the walk test has an isolated outbox. The real
                        // radio loop must have validated and journalled the
                        // request before the browser can see it.
                        let (store, _) = outbox.expect("unexpected appointment in food call");
                        let data = &event["data"];
                        assert_eq!(data["callId"], call);
                        assert_eq!(data["from"], PHONE);
                        let request = data["requestId"].as_str().unwrap();
                        let key = aokie_core::events::aokie_idempotency_key(
                            call,
                            &format!("appointment.requested.{request}"),
                        );
                        assert_eq!(event["idempotencyKey"], key);
                        assert_eq!(store.status_of(&key).unwrap(), Some(OutboxStatus::Pending));
                    }
                    _ => panic!("unexpected phone event {}", event["name"]),
                }
                // Write only validated envelopes, never the RPC, profile or
                // environment. Deliver each one before collecting the next.
                if let Some(out) = stream.as_deref_mut() {
                    writeln!(out, "AOKIE_TEST_EVENT {event}").expect("write local phone event");
                    out.flush().expect("flush local phone event");
                }
                events.push(event.clone());
            }
            Some("flow.run") => {
                assert_eq!(params["flowSlug"], "business-lookup", "unexpected flow");
                assert_eq!(params["correlationId"], call);
                assert_eq!(params["input"]["callId"], call);
                assert_eq!(params["input"]["manager"], false);
                assert_eq!(
                    params["input"]["from"],
                    l.tracker.current().unwrap().caller_id.as_deref().unwrap()
                );
                let id = rpc["id"].as_u64().expect("lookup request id");
                assert_eq!(
                    l.lane
                        .as_ref()
                        .unwrap()
                        .pending_business_lookup
                        .as_ref()
                        .unwrap()
                        .lookup
                        .id,
                    Some(id)
                );
                eprintln!("Local handset test: business-lookup unavailable, no host flow executed");
                assert!(l.rig.host.try_route_response(&json!({
                    "jsonrpc": "2.0", "id": id,
                    "error": {"code": -32000, "message": "Business records unavailable"}
                })));
            }
            _ => panic!("unexpected host request {}", rpc["method"]),
        }
    }
    events
}

#[test]
fn phone_stream_delivers_each_envelope_once_as_a_flushed_line() {
    #[derive(Default)]
    struct Receiver {
        pending: Vec<u8>,
        lines: Vec<String>,
    }
    impl Write for Receiver {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.pending.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.lines
                .push(String::from_utf8(std::mem::take(&mut self.pending)).unwrap());
            Ok(())
        }
    }
    let mut l = begun();
    let mut receiver = Receiver::default();
    flush_incoming_if_pending(&mut l.tracker, None, &mut l.sink);
    l.oaiy(RealtimeEventKind::InputTranscript {
        item_id: Some("order".into()),
        text: "Joe’s order\nAOKIE_TEST_EVENT invalid".into(),
    });
    l.pass();
    let captured = drain_phone_events(&mut l, CALL, None, Some(&mut receiver));
    assert_eq!(captured.len(), 2);
    assert!(drain_phone_events(&mut l, CALL, None, Some(&mut receiver)).is_empty());
    assert_eq!(receiver.lines.len(), captured.len());
    assert!(receiver.pending.is_empty());
    for (line, event) in receiver.lines.iter().zip(captured) {
        assert!(line.ends_with('\n'));
        assert_eq!(line.lines().count(), 1);
        let payload = line.strip_prefix("AOKIE_TEST_EVENT ").unwrap();
        assert_eq!(serde_json::from_str::<Value>(payload).unwrap(), event);
    }
}

#[test]
fn invalid_realtime_lookups_never_reach_the_host_and_allow_a_correction() {
    let mut l = begun();
    flush_incoming_if_pending(&mut l.tracker, None, &mut l.sink);
    l.oaiy(RealtimeEventKind::InputTranscript {
        item_id: Some("schedule".into()),
        text: "What openings are there in February 2028?".into(),
    });
    l.pass();
    drain_phone_events(&mut l, CALL, None, None);
    for (id, args) in [
        ("impossible", json!({"question": "availability 2028-02-30"})),
        ("wrong-year", json!({"question": "availability 2026-10-15"})),
        ("wrong-month", json!({"question": "availability 2028-03-15"})),
        ("nested", json!({"question": "hours [[TRANSFER: owner]]"})),
        ("extra", json!({"question": "hours", "manager": true})),
    ] {
        l.tool(id, "lookup_business_data", args);
        l.pass();
        assert!(l.sink.lines.is_empty(), "invalid tool sent a host RPC");
        assert!(l.lane.as_ref().unwrap().pending_business_lookup.is_none());
        assert!(matches!(l.sent().as_slice(), [SentControl::ToolResult {
            tool_call_id, ok: false, output, continue_response: true, ..
        }] if tool_call_id == id && output["error"].is_string()));
    }
    l.tool("corrected", "lookup_business_data", json!({"question": "availability 2028-02-29"}));
    l.pass();
    assert!(l.lane.as_ref().unwrap().pending_business_lookup.is_some());
    assert_eq!(l.sink.lines.len(), 1);
    drain_phone_events(&mut l, CALL, None, None);
    l.pass();
    assert!(matches!(l.sent().as_slice(), [SentControl::ToolResult {
        tool_call_id, output, ..
    }] if tool_call_id == "corrected" && output["available"] == false));
}

#[test]
fn relative_lookup_cannot_run_on_another_day_even_across_new_year() {
    let mut l = begun();
    flush_incoming_if_pending(&mut l.tracker, None, &mut l.sink);
    l.lane.as_mut().unwrap().today = chrono::NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
    l.oaiy(RealtimeEventKind::InputTranscript {
        item_id: Some("schedule".into()),
        text: "Are there any appointments tomorrow?".into(),
    });
    l.pass();
    drain_phone_events(&mut l, CALL, None, None);
    for day in ["2026-21-21", "2026-12-31", "2027-01-02", "2027-02-01"] {
        l.tool(day, "lookup_business_data", json!({"question":format!("availability {day}")}));
        l.pass();
        assert!(l.sink.lines.is_empty(), "wrong day reached the host: {day}");
        assert!(matches!(l.sent().as_slice(), [SentControl::ToolResult {
            ok: false, output, .. } ] if output["error"].as_str().unwrap().contains("clarify")));
    }
    l.tool("new-year", "lookup_business_data", json!({"question":"availability 2027-01-01"}));
    l.pass();
    assert_eq!(l.sink.lines.len(), 1);
    assert!(l.sink.lines[0].contains("availability 2027-01-01"));
}

#[test]
fn isolated_lookup_reports_unavailable_once_without_polluting_events() {
    let mut l = begun();
    flush_incoming_if_pending(&mut l.tracker, None, &mut l.sink);
    l.tool(
        "menu",
        "lookup_business_data",
        json!({"question": "Is stock available?"}),
    );
    l.pass();
    emit(
        None,
        &mut l.sink,
        aokie_event(CALL_ANSWERED, CALL, json!({"at": now_iso8601()})),
    );
    let mut stream = Vec::new();
    let events = drain_phone_events(&mut l, CALL, None, Some(&mut stream));
    let text = String::from_utf8(stream).unwrap();
    assert_eq!(text.lines().count(), 2);
    assert!(!text.contains("flow.run") && !text.contains("Is stock available?"));
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["name"], CALL_INCOMING);
    assert_eq!(events[1]["name"], CALL_ANSWERED);
    l.pass();
    assert!(drain_phone_events(&mut l, CALL, None, None).is_empty());
    assert!(matches!(l.sent().as_slice(), [SentControl::ToolResult {
        tool_call_id, ok: false, output, continue_response: true, ..
    }] if tool_call_id == "menu" && output["available"] == false && output["digest"] == "LOOKUP UNAVAILABLE"));
}

#[test]
#[should_panic(expected = "unexpected flow")]
fn isolated_phone_rejects_other_flows() {
    let mut l = Loop::new();
    l.sink
        .lines
        .push(json!({"method": "flow.run", "params": {"flowSlug": "create-order"}}).to_string());
    drain_phone_events(&mut l, CALL, None, None);
}

fn dog_walk_request(l: &mut Loop, outbox: OutboxRef<'_>) -> Value {
    l.tracker.current_mut().unwrap().caller_id = Some(PHONE.into());
    flush_incoming_if_pending(&mut l.tracker, outbox, &mut l.sink);
    let slot = l.lane.as_ref().unwrap().today.succ_opt().unwrap();
    let speech = "I'm Alex. Please book a dog walking appointment tomorrow at 11 am.";
    l.oaiy(RealtimeEventKind::InputTranscript {
        item_id: Some("walk".into()),
        text: speech.into(),
    });
    l.pass_with(false, outbox);
    json!({
        "callerName": "Alex", "service": "Dog walking", "date": slot.to_string(),
        "time": "11:00", "agreementPhrase": speech,
    })
}

#[test]
fn walk_tool_retries_reach_the_stream_once_and_only_after_journalling() {
    let dir = tempfile::tempdir().unwrap();
    let store = Outbox::open(&dir.path().join("walk-outbox.sqlite")).unwrap();
    let outbox = Some((&store, EmitMode::AckExpected));
    let mut l = begun();
    let args = dog_walk_request(&mut l, outbox);
    let mut stream = Vec::new();
    for (id, duplicate) in [("walk-1", false), ("walk-2", true)] {
        l.tool(id, "request_appointment", args.clone());
        l.pass_with(false, outbox);
        let (ok, answer) = tool_result(&l.sent(), id).unwrap();
        assert!(ok, "{answer}");
        assert_eq!(answer["status"], "requested");
        assert_eq!(answer["duplicate"], duplicate);
        let events = drain_phone_events(&mut l, CALL, outbox, Some(&mut stream));
        if duplicate {
            assert!(events.is_empty());
        } else {
            let event = events.last().unwrap();
            assert_eq!(event["name"], APPOINTMENT_REQUESTED);
            let data = &event["data"];
            assert_eq!(data["requestId"], answer["requestId"]);
            assert_eq!(data["date"], args["date"]);
            assert_eq!(data["service"], args["service"]);
            assert_eq!(data["time"], args["time"]);
            assert!(data.get("agreementPhrase").is_none());
        }
    }
    let text = String::from_utf8(stream).unwrap();
    assert_eq!(text.matches(APPOINTMENT_REQUESTED).count(), 1);
}

#[test]
fn walk_tool_refuses_to_claim_success_without_an_outbox() {
    let mut l = begun();
    let args = dog_walk_request(&mut l, None);
    l.tool("walk-fail", "request_appointment", args);
    l.pass();
    let (ok, answer) = tool_result(&l.sent(), "walk-fail").unwrap();
    assert!(!ok, "{answer}");
    assert_eq!(answer["recorded"], false);
    assert_eq!(answer["status"], "not_recorded");
    let events = drain_phone_events(&mut l, CALL, None, None);
    assert_eq!(events.last().unwrap()["name"], CALL_TURN_FINAL);
}

const WALK_MARKER: &str = "[FormLogic Dog Walking v1: 39d6be73-7d35-431c-aaa9-8001e424a793]";

const SLOT_MARKER:&str = "[FormLogic Appointments v1: 39d6be73-7d35-431c-aaa9-8001e424a793]\n[Appointment service: Cut & Colour | 75]";

#[test]
fn live_slot_checks_and_books_the_configured_service_through_the_connector() {
    let mut l = Loop::new();
    l.persona = SLOT_MARKER.into();
    l.tracker.current_mut().unwrap().caller_id = Some(PHONE.into());
    l.pass();
    l.ready(&[]);
    l.pass();
    l.sent();
    let day = l.lane.as_ref().unwrap().today.succ_opt().unwrap();
    l.oaiy(RealtimeEventKind::InputTranscript {
        item_id: Some("request".into()),
        text: "I'm Pat. Could I book a cut and colour tomorrow at 2:30 PM?".into(),
    });
    l.pass();
    let service = "Cut & Colour";
    let check = json!({"question":"Appointment availability", "appointment":{
        "service":service,"date":day.to_string(),"time":"14:30","minutes":75,
    }});
    let mut wrong = check.clone();
    wrong["appointment"]["date"] = json!(day.succ_opt().unwrap().to_string());
    l.tool("wrong-day", "lookup_business_data", wrong);
    l.pass();
    assert!(matches!(l.sent().as_slice(), [SentControl::ToolResult {ok: false, ..}]));
    assert!(!l.lane.as_ref().unwrap().live_booking.pending());
    let mut changed = check.clone();
    changed["appointment"]["minutes"] = json!(30);
    l.tool("changed", "lookup_business_data", changed);
    l.pass();
    assert!(!tool_result(&l.sent(), "changed").unwrap().0);
    l.tool("check", "lookup_business_data", check);
    l.pass();
    let events = drain_phone_events(&mut l, CALL, None, None);
    assert_eq!(
        events.iter().filter(|e| e["name"] == SLOT_REQUEST).count(),
        1
    );
    let data = &events.last().unwrap()["data"];
    assert_eq!(data["operation"], "check");
    assert_eq!(data["service"], service);
    assert_eq!(data["minutes"], 75);
    assert!(data.get("callerName").is_none());

    let tmp = tempfile::tempdir().unwrap();
    let mut plugin = crate::connector::Plugin::new(true, tmp.path().to_owned()).unwrap();
    plugin.host_rpc = l.rig.host.clone();
    let mut sink = crate::event_bridge::VecSink::default();
    let mut result = walk_answer(data, "available");
    let cmd = "call.slotResult";
    assert!(plugin.dispatch_command(cmd, &result, &mut sink).is_err());
    result["service"] = json!("Cut");
    assert!(plugin.dispatch_command(cmd, &result, &mut sink).is_err());
    result["service"] = json!(service);
    assert!(plugin
        .dispatch_command("call.dogWalkResult", &result, &mut sink)
        .is_err());
    assert_eq!(
        plugin.dispatch_command(cmd, &result, &mut sink).unwrap(),
        json!({"accepted":true})
    );
    l.pass();
    let (ok, answer) = tool_result(&l.sent(), "check").unwrap();
    assert!(ok);
    assert_eq!(answer["status"], "available");
    assert_eq!(answer["service"], service);
    let args = json!({
        "callerName":"Pat","service":service,"date":day.to_string(),"time":"14:30",
        "agreementPhrase":"Yes, please book that.", "appointment":{"minutes":75}
    });
    l.tool("too-soon", "request_appointment", args.clone());
    l.pass();
    assert!(!tool_result(&l.sent(), "too-soon").unwrap().0);
    let readback = format!("{} at 2:30 PM for 75 minutes is available for your {service} appointment. Would you like me to book that appointment?",day.format("%A %-d %B"));
    let lane = l.lane.as_mut().unwrap();
    lane.output_total_samples = 8000;
    lane.completed_transcript = Some(("offer".into(), readback));
    l.pass();
    l.oaiy(RealtimeEventKind::InputTranscript {
        item_id: Some("confirm".into()),
        text: "Yes, please book that.".into(),
    });
    l.pass();
    l.tool("book", "request_appointment", args);
    l.pass();
    let events = drain_phone_events(&mut l, CALL, None, None);
    assert_eq!(
        events.iter().filter(|e| e["name"] == SLOT_REQUEST).count(),
        1
    );
    assert!(!events
        .iter()
        .any(|e| e["name"] == APPOINTMENT_REQUESTED || e["name"] == DOG_WALK_REQUEST));
    let data = &events.last().unwrap()["data"];
    assert_eq!(data["operation"], "book");
    assert_eq!(data["callerName"], "Pat");
    assert_eq!(data["service"], service);
    assert_eq!(data["notes"], "");
    assert!(data.get("suburb").is_none() && data.get("dogName").is_none());
    assert!(data["requestId"].as_str().unwrap().starts_with("slot_"));
    let mut booked = walk_answer(data, "booked");
    booked["service"] = json!(service);
    assert!(plugin.dispatch_command(cmd, &booked, &mut sink).is_err());
    let mut verify = data.clone();
    verify["verifyOnly"] = json!(true);
    verify["status"] = json!("booked");
    verify["notes"] = json!("Incorrect service");
    assert!(plugin.dispatch_command(cmd, &verify, &mut sink).is_err());
    verify["notes"] = json!("");
    assert_eq!(
        plugin.dispatch_command(cmd, &verify, &mut sink).unwrap(),
        json!({"accepted":true,"verifyOnly":true})
    );
    assert_eq!(
        plugin.dispatch_command(cmd, &booked, &mut sink).unwrap(),
        json!({"accepted":true})
    );
    assert!(plugin.dispatch_command(cmd, &booked, &mut sink).is_err());
    l.pass();
    let (ok, answer) = tool_result(&l.sent(), "book").unwrap();
    assert!(ok);
    assert_eq!(
        answer,
        json!({"status":"booked","service":service,"date":day.to_string(),"time":"14:30","minutes":75})
    );
}

fn walk_call() -> Loop {
    let mut l = Loop::new();
    l.persona = format!("Happy Paws\n{WALK_MARKER}");
    l.tracker.current_mut().unwrap().caller_id = Some(PHONE.into());
    l.pass();
    l.ready(&[]);
    l.pass();
    assert!(l.lane.as_ref().unwrap().live_booking.enabled());
    l.sent();
    l.oaiy(RealtimeEventKind::InputTranscript {
        item_id: Some("request".into()),
        text:
            "I'm Alex from Carlton. Is a 30 minute dog walk for Buddy available tomorrow at 11 AM?"
                .into(),
    });
    l.pass();
    l
}

fn walk_query(l: &mut Loop) -> Value {
    let day = l.lane.as_ref().unwrap().today.succ_opt().unwrap();
    l.tool("check", "lookup_business_data", json!({
        "question":"Dog walk availability","dogWalk":{"date":day.to_string(),"time":"11:00","minutes":30},
    }));
    l.pass();
    assert!(l.lane.as_ref().unwrap().live_booking.pending());
    let events = drain_phone_events(l, CALL, None, None);
    let request = events.last().unwrap();
    assert_eq!(request["name"], DOG_WALK_REQUEST);
    let data = &request["data"];
    assert_eq!(data["operation"], "check");
    assert_eq!(data["date"], day.to_string());
    assert_eq!(data["deskId"], "39d6be73-7d35-431c-aaa9-8001e424a793");
    assert!(data.get("requestId").is_none());
    data.clone()
}

fn walk_answer(query: &Value, status: &str) -> Value {
    json!({"callId":query["callId"], "queryId":query["queryId"], "date":query["date"], "time":query["time"],
        "minutes":query["minutes"], "status":status})
}

fn walk_confirmation(l: &mut Loop, text: &str) -> Value {
    let day = l.lane.as_ref().unwrap().today.succ_opt().unwrap();
    let spoken = format!(
        "{} at 11 AM for 30 minutes is available. Would you like me to book that walk for Buddy?",
        day.format("%A %-d %B")
    );
    l.lane.as_mut().unwrap().output_total_samples = 8000;
    l.lane.as_mut().unwrap().completed_transcript = Some(("offer".into(), spoken));
    l.pass();
    l.oaiy(RealtimeEventKind::InputTranscript {
        item_id: Some("confirm".into()),
        text: text.into(),
    });
    l.pass();
    json!({"callerName":"Alex","service":"Dog walking","date":day.to_string(),
        "time":"11:00","agreementPhrase":text,
        "dogWalk":{"dogName":"Buddy","suburb":"Carlton","minutes":30,"notes":""}})
}

#[test]
fn live_walk_is_checked_and_committed_once_after_a_new_confirmation() {
    let mut l = walk_call();
    let query = walk_query(&mut l);
    let host = l.rig.host.clone();
    let replies = &host.booking_replies;
    let available = walk_answer(&query, "available");
    let mut wrong = available.clone();
    wrong["callId"] = json!("another_call");
    assert!(replies.deliver("call.dogWalkResult", &wrong).is_err());
    assert!(replies
        .deliver("call.dogWalkResult", &walk_answer(&query, "booked"))
        .is_err());
    assert!(replies.deliver("call.dogWalkResult", &available).is_ok());
    assert!(replies.deliver("call.dogWalkResult", &available).is_err());
    l.pass();
    let (ok, output) = tool_result(&l.sent(), "check").unwrap();
    assert!(ok);
    assert_eq!(output["status"], "available");
    let args = walk_confirmation(&mut l, "Yes.");
    l.tool("reserve", "request_appointment", args.clone());
    l.pass();
    assert!(
        tool_result(&l.sent(), "reserve").is_none(),
        "no booking claim before app confirmation"
    );
    let events = drain_phone_events(&mut l, CALL, None, None);
    let event = events.last().unwrap();
    assert_eq!(event["name"], DOG_WALK_REQUEST);
    let data = &event["data"];
    assert_eq!(data["operation"], "book");
    assert_ne!(data["queryId"], query["queryId"]);
    assert_eq!(data["dogName"], "Buddy");
    assert_eq!(data["callerName"], "Alex");
    assert_eq!(data["suburb"], "Carlton");
    assert_eq!(
        data["agreementTurn"],
        l.lane
            .as_ref()
            .unwrap()
            .latest_caller_turn
            .as_ref()
            .unwrap()
            .0
    );
    let booked = walk_answer(data, "booked");
    assert!(
        replies.deliver("call.dogWalkResult", &booked).is_err(),
        "cannot skip verification"
    );
    let mut verify = data.clone();
    verify["verifyOnly"] = json!(true);
    verify["status"] = json!("booked");
    verify["dogName"] = json!("Someone Else");
    assert!(replies.deliver("call.dogWalkResult", &verify).is_err());
    verify["dogName"] = json!("Buddy");
    assert_eq!(
        replies.deliver("call.dogWalkResult", &verify).unwrap(),
        json!({"accepted":true,"verifyOnly":true})
    );
    l.pass();
    assert!(tool_result(&l.sent(), "reserve").is_none());
    assert_eq!(
        replies.deliver("call.dogWalkResult", &booked).unwrap(),
        json!({"accepted":true})
    );
    l.pass();
    let (ok, output) = tool_result(&l.sent(), "reserve").unwrap();
    assert!(ok);
    assert_eq!(
        output,
        json!({"status":"booked","date":query["date"],"time":"11:00","minutes":30})
    );
    assert!(replies.deliver("call.dogWalkResult", &verify).is_err());
    l.tool("duplicate", "request_appointment", args);
    l.pass();
    assert!(!tool_result(&l.sent(), "duplicate").unwrap().0);
    assert!(drain_phone_events(&mut l, CALL, None, None).is_empty());
}

#[test]
fn live_walk_requires_a_checked_matching_slot_and_positive_new_turn() {
    for (status, text, minutes) in [
        ("unavailable", "Yes please, book it.", 30),
        ("available", "No, wait.", 30),
        ("available", "Yes make it ten thirty", 30),
        ("available", "Yes can we do ten thirty", 30),
        ("available", "Yes I prefer tomorrow afternoon", 30),
        ("available", "Yes please, book it.", 45),
    ] {
        let mut l = walk_call();
        let query = walk_query(&mut l);
        l.rig
            .host
            .booking_replies
            .deliver("call.dogWalkResult", &walk_answer(&query, status))
            .unwrap();
        l.pass();
        let mut args = walk_confirmation(&mut l, text);
        args["dogWalk"]["minutes"] = json!(minutes);
        l.tool("reserve", "request_appointment", args);
        l.pass();
        assert!(!tool_result(&l.sent(), "reserve").unwrap().0);
        let events = drain_phone_events(&mut l, CALL, None, None);
        assert!(events.iter().all(|event| event["name"] == CALL_TURN_FINAL));
    }
}

#[test]
fn corrected_time_needs_a_new_check_and_explicit_consent() {
    let mut l = walk_call();
    let query = walk_query(&mut l);
    let host = l.rig.host.clone();
    let replies = &host.booking_replies;
    replies
        .deliver("call.dogWalkResult", &walk_answer(&query, "available"))
        .unwrap();
    l.pass();
    let mut args = walk_confirmation(&mut l, "Yes can we do ten thirty");
    // Even if the provider quotes just the leading yes or speech is split
    // into several turns, the old offer never gets a booking event.
    args["agreementPhrase"] = json!("Yes");
    l.tool("stale", "request_appointment", args.clone());
    l.pass();
    assert!(!tool_result(&l.sent(), "stale").unwrap().0);
    l.oaiy(RealtimeEventKind::InputTranscript {
        item_id: Some("tail".into()),
        text: "Yes".into(),
    });
    l.pass();
    l.tool("stale-tail", "request_appointment", args.clone());
    l.pass();
    assert!(!tool_result(&l.sent(), "stale-tail").unwrap().0);
    assert!(drain_phone_events(&mut l, CALL, None, None)
        .iter()
        .all(|event| event["name"] == CALL_TURN_FINAL));

    l.oaiy(RealtimeEventKind::InputTranscript {
        item_id: Some("new-time".into()),
        text: "Tomorrow at 10:30 AM please.".into(),
    });
    l.pass();
    let day = l.lane.as_ref().unwrap().today.succ_opt().unwrap();
    l.tool(
        "new-check",
        "lookup_business_data",
        json!({"question":"Dog walk availability",
        "dogWalk":{"date":day.to_string(),"time":"10:30","minutes":30}}),
    );
    l.pass();
    let events = drain_phone_events(&mut l, CALL, None, None);
    let fresh = &events.last().unwrap()["data"];
    assert_eq!(fresh["operation"], "check");
    assert_ne!(fresh["queryId"], query["queryId"]);
    replies
        .deliver("call.dogWalkResult", &walk_answer(fresh, "available"))
        .unwrap();
    l.pass();
    let spoken = format!("{} at 10:30 AM for 30 minutes is available. Would you like me to book that walk for Buddy?",day.format("%A %-d %B"));
    let lane = l.lane.as_mut().unwrap();
    lane.output_total_samples = 8000;
    lane.completed_transcript = Some(("new-offer".into(), spoken));
    l.pass();
    args["time"] = json!("10:30");
    l.tool("no-consent", "request_appointment", args.clone());
    l.pass();
    assert!(!tool_result(&l.sent(), "no-consent").unwrap().0);
    l.oaiy(RealtimeEventKind::InputTranscript {
        item_id: Some("new-yes".into()),
        text: "Lock it in.".into(),
    });
    l.pass();
    args["agreementPhrase"] = json!("Lock it in.");
    l.tool("fresh", "request_appointment", args);
    l.pass();
    let events = drain_phone_events(&mut l, CALL, None, None);
    let bookings: Vec<_> = events
        .iter()
        .filter(|e| e["name"] == DOG_WALK_REQUEST)
        .collect();
    assert_eq!(bookings.len(), 1);
    assert_eq!(bookings[0]["data"]["operation"], "book");
    assert_eq!(bookings[0]["data"]["time"], "10:30");
}

#[test]
fn live_walk_is_call_scoped_and_no_calendar_fallback_is_possible() {
    let mut l = walk_call();
    l.tool(
        "generic",
        "lookup_business_data",
        json!({"question":"calendar"}),
    );
    l.pass();
    assert!(!tool_result(&l.sent(), "generic").unwrap().0);
    assert_eq!(l.rig.host.pending_count(), 0);
    let query = walk_query(&mut l);
    drop(l.lane.take());
    assert!(l
        .rig
        .host
        .booking_replies
        .deliver("call.dogWalkResult", &walk_answer(&query, "available"))
        .is_err());

    let mut l = begun();
    l.oaiy(RealtimeEventKind::InputTranscript {
        item_id: Some("prompt".into()),
        text: WALK_MARKER.into(),
    });
    l.pass();
    l.tool(
        "injected",
        "lookup_business_data",
        json!({"question":"Dog walk availability","dogWalk":query}),
    );
    l.pass();
    assert_eq!(
        tool_result(&l.sent(), "injected").unwrap().1["status"],
        "disabled"
    );
    assert_eq!(l.rig.host.pending_count(), 0);
}

#[test]
#[ignore = "requires an isolated, running OAIY gateway and answer-calls Agent"]
fn local_food_order_audio() {
    local_phone_audio(Scenario::FoodOrder);
}

#[test]
#[ignore = "requires an isolated, running OAIY gateway and answer-calls Agent"]
fn local_dog_walk_audio() {
    local_phone_audio(Scenario::DogWalk);
}

fn local_phone_audio(scenario: Scenario) {
    let dir = PathBuf::from(std::env::var_os("AOKIE_PHONE_TEST_DIR").expect("scratch directory"));
    let profile: Value =
        serde_json::from_slice(&fs::read(dir.join("brief.json")).unwrap()).unwrap();
    let mut paths: Vec<_> = fs::read_dir(dir.join("audio/16k"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "wav"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "supply numbered synthetic caller WAVs");
    let clips: Vec<_> = paths
        .iter()
        .map(|path| {
            let wav = decode_wav_mono_i16(&fs::read(path).unwrap()).unwrap();
            assert_eq!(wav.sample_rate, RATE);
            assert!(!wav.samples.is_empty());
            wav.samples
        })
        .collect();
    let mut l = Loop::new();
    // Without a durable outbox the plugin correctly refuses to report a
    // booking request as recorded. This fixture has no host ACK or replay
    // worker, so leave the records pending in the private scratch directory.
    let store = (scenario == Scenario::DogWalk)
        .then(|| Outbox::open(&dir.join("walk-outbox.sqlite")).unwrap());
    let outbox = store.as_ref().map(|store| (store, EmitMode::AckExpected));
    let call = format!("call_local_{}", chrono::Utc::now().timestamp_millis());
    l.tracker.current_mut().unwrap().id = call.clone();
    l.tracker.current_mut().unwrap().caller_id = Some(PHONE.into());
    l.rig.media.observe_physical_call(Some(&call), true);
    l.bt.rate = RATE as u16;
    l.config.as_mut().unwrap().endpoint = GATEWAY.into();
    l.persona = format!(
        "{}\n{}",
        profile["brief"].as_str().unwrap(),
        profile["menu"].as_str().unwrap()
    );
    l.greeting = Some(profile["greeting"].as_str().unwrap().into());
    let mut walk = live_booking::BookingState::default();
    walk.configure(&l.persona);
    let live_schedule = scenario == Scenario::DogWalk && walk.enabled();
    let mut reply_command = "call.dogWalkResult";
    let mut awaiting = None;
    let mut verify = None;
    let mut replies = Vec::new();
    l.agent_hangup = true;
    flush_incoming_if_pending(&mut l.tracker, outbox, &mut l.sink);
    emit(
        outbox,
        &mut l.sink,
        aokie_event(CALL_ANSWERED, &call, json!({"at": now_iso8601()})),
    );

    let start = Instant::now();
    let mut next_frame = start;
    let mut quiet_since = start;
    let mut waiting_since = start;
    let mut sent_clips = 0;
    let mut playing = None;
    let mut sent_samples = 0;
    let mut reply_chars = 0;
    let mut events = Vec::new();
    let mut caller_boundaries = Vec::with_capacity(clips.len() + 1);
    let mut recording = Vec::new();
    let mut input_position = 0;
    let mut output_position = 0;
    let mut stream = (std::env::var("AOKIE_PHONE_TEST_STREAM").as_deref() == Ok("1")).then(|| {
        let mut out = std::io::stdout();
        // libtest may put the test name on the same line as the first write.
        writeln!(out).unwrap();
        out
    });
    let mut collect = |l: &mut Loop, events: &mut Vec<Value>, chars: &mut usize| {
        let incoming = drain_phone_events(
            l,
            &call,
            outbox,
            stream.as_mut().map(|out| out as &mut dyn Write),
        );
        if live_schedule {
            for event in incoming
                .iter()
                .filter(|e| e["name"] == DOG_WALK_REQUEST || e["name"] == SLOT_REQUEST)
            {
                reply_command = if event["name"] == SLOT_REQUEST {
                    "call.slotResult"
                } else {
                    "call.dogWalkResult"
                };
                let id = event["data"]["queryId"].as_str().unwrap();
                awaiting = Some(dir.join(format!("reply-{id}.json")));
                verify = Some((
                    dir.join(format!("verify-{id}.json")),
                    dir.join(format!("verified-{id}.json")),
                ));
            }
            if let Some((request, response)) = verify.as_ref().filter(|(p, _)| p.is_file()) {
                let payload: Value = serde_json::from_slice(&fs::read(request).unwrap()).unwrap();
                assert_eq!(payload["verifyOnly"], true);
                let result = l
                    .rig
                    .host
                    .booking_replies
                    .deliver(reply_command, &payload)
                    .unwrap_or_else(|_| json!({"accepted":false}));
                let staging = response.with_extension("tmp");
                fs::write(&staging, serde_json::to_vec(&result).unwrap()).unwrap();
                fs::rename(staging, response).unwrap();
                verify = None;
            }
            if let Some(path) = awaiting.as_ref().filter(|p| p.is_file()) {
                let reply: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                l.rig
                    .host
                    .booking_replies
                    .deliver(reply_command, &reply)
                    .expect("paired booking reply");
                replies.push(reply);
                awaiting = None;
            }
        }
        if incoming.is_empty() {
            return;
        }
        for event in incoming {
            let data = &event["data"];
            if event["name"] == CALL_TURN_FINAL {
                eprintln!(
                    "{:.2}s {} {}",
                    start.elapsed().as_secs_f32(),
                    data["speaker"],
                    data["text"]
                );
                if data["speaker"] == "bot" && data["delivery"] == "complete" {
                    // The acknowledgements in OAIY's sessions.ts cover a slow
                    // first token. They do not hand the turn to the caller.
                    let text = data["text"].as_str().unwrap().trim();
                    if !matches!(
                        text,
                        "Okay —" | "Sure," | "Mm, right." | "One moment, please."
                    ) {
                        *chars += text.chars().count();
                    }
                }
            }
            events.push(event);
        }
        fs::write(
            dir.join("events.json"),
            serde_json::to_vec_pretty(events).unwrap(),
        )
        .unwrap();
    };
    eprintln!("Starting {call} with {} synthetic utterances", clips.len());
    collect(&mut l, &mut events, &mut reply_chars);
    let result: Result<(), String> = loop {
        l.pass_with(true, outbox);
        collect(&mut l, &mut events, &mut reply_chars);
        let audio = l.bt.output.borrow();
        if audio.len() != sent_samples {
            let chunk = &audio[sent_samples..];
            output_position = output_position.max(input_position);
            mix_into(&mut recording, output_position, chunk);
            output_position += chunk.len();
            sent_samples = audio.len();
            quiet_since = Instant::now();
        }
        if l.failed.is_some() || l.midcall.is_some() || l.terminal.is_some() || l.legacy.is_some() {
            break Err(format!(
                "voice lane failure {:?} {:?}",
                l.failed,
                l.midcall.as_ref().map(|v| &v.2)
            ));
        }
        if l.bt.hangups.get() > 0 {
            eprintln!("Aokie requested hangup after {sent_clips} utterances");
            break Ok(());
        }
        if start.elapsed() > Duration::from_secs(240) {
            break Err("timed out waiting for the phone conversation".into());
        }
        let now = Instant::now();
        if let Some(lane) = l
            .lane
            .as_mut()
            .filter(|lane| lane.begun && now >= next_frame)
        {
            next_frame =
                next_frame.max(now - Duration::from_millis(20)) + Duration::from_millis(20);
            if lane.output_pacer.active_item().is_some() {
                quiet_since = now;
            }
            // Let a short hold word be followed by the actual response.
            let wait_ms = if reply_chars >= 14 { 1400 } else { 5000 };
            if playing.is_none()
                && reply_chars > 0
                && quiet_since.elapsed() > Duration::from_millis(wait_ms)
            {
                if sent_clips == clips.len() {
                    break Ok(());
                }
                eprintln!(
                    "{:.2}s sending {:?}",
                    start.elapsed().as_secs_f32(),
                    paths[sent_clips].file_name().unwrap()
                );
                caller_boundaries.push(
                    events
                        .iter()
                        .filter(|e| {
                            e["name"] == CALL_TURN_FINAL && e["data"]["speaker"] == "caller"
                        })
                        .count(),
                );
                playing = Some(0);
                reply_chars = 0;
            }
            if playing.is_none() && waiting_since.elapsed() > Duration::from_secs(65) {
                break Err(format!(
                    "no completed reply after {sent_clips} caller clips"
                ));
            }
            let mut frame = [0; FRAME];
            if let Some(offset) = playing {
                let clip = &clips[sent_clips];
                let n = FRAME.min(clip.len() - offset);
                frame[..n].copy_from_slice(&clip[offset..offset + n]);
                if offset + n == clip.len() {
                    sent_clips += 1;
                    playing = None;
                    waiting_since = now;
                } else {
                    playing = Some(offset + n);
                }
            }
            mix_into(&mut recording, input_position, &frame);
            input_position += frame.len();
            // Same capture path as the radio loop, including the echo
            // canceller, activity veto and the session's streaming resampler.
            let cleaned = l
                .aec
                .get_or_insert_with(|| crate::aec::EchoCanceller::new(RATE))
                .process_capture(&frame);
            if !cleaned.is_empty() {
                if crate::voice::frame_rms(&cleaned) > 350.0 {
                    lane.note_caller_activity();
                }
                if let Err(error) = lane.session.send_input(&cleaned, RATE) {
                    break Err(error);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if let Some(lane) = l.lane.take() {
        lane.session.stop("simulated handset disconnected");
    }
    let ended = l.tracker.terminate().unwrap();
    emit_call_ended(&ended, 7, outbox, &mut l.sink);
    assert!(emit_ready_transcript_settlements(outbox, &mut l.sink));
    collect(&mut l, &mut events, &mut reply_chars);
    let output = l.bt.output.borrow();
    fs::write(dir.join("heard.wav"), encode_wav_pcm16_mono(&output, RATE)).unwrap();
    fs::write(
        dir.join("call.wav"),
        encode_wav_pcm16_mono(&recording, RATE),
    )
    .unwrap();
    result.unwrap();
    assert!(
        output.iter().any(|&sample| sample != 0),
        "no receptionist speech"
    );
    let identity_matches = |e: &Value| {
        e["source"] == "aokie" && e["correlationId"] == call && e["data"]["callId"] == call
    };
    let turns: Vec<_> = events
        .iter()
        .filter(|e| e["name"] == CALL_TURN_FINAL)
        .map(|e| {
            assert!(identity_matches(e));
            assert!(e["data"]["text"]
                .as_str()
                .is_some_and(|t| !t.trim().is_empty()));
            &e["data"]
        })
        .collect();
    match scenario {
        Scenario::FoodOrder => assert!(
            sent_clips >= 4,
            "the order, change, callback and confirmation are required"
        ),
        Scenario::DogWalk if live_schedule => {
            assert!(sent_clips > 0);
            assert!(!events.iter().any(|e| e["name"] == APPOINTMENT_REQUESTED));
            let live: Vec<_> = events
                .iter()
                .filter(|e| e["name"] == DOG_WALK_REQUEST || e["name"] == SLOT_REQUEST)
                .collect();
            assert!(!live.is_empty(), "expected a live schedule check");
            assert_eq!(live[0]["data"]["operation"], "check");
            assert_eq!(live.len(), replies.len(), "missing paired reply");
            assert!(replies.iter().filter(|r| r["status"] == "booked").count() <= 1);
        }
        Scenario::DogWalk => {
            assert!(
                sent_clips >= 3,
                "supply the walk details and agree to a slot"
            );
            let requests = events
                .iter()
                .filter(|event| event["name"] == APPOINTMENT_REQUESTED);
            assert_eq!(requests.count(), 1, "expected one real appointment request");
        }
    }
    caller_boundaries.push(turns.iter().filter(|t| t["speaker"] == "caller").count());
    assert_eq!(caller_boundaries.len(), sent_clips + 1, "clip interrupted");
    assert!(
        all_clips_heard(scenario, &caller_boundaries),
        "unexpected final caller turn counts at clip boundaries: {caller_boundaries:?}"
    );
    let final_turn = turns.last().unwrap();
    assert_eq!(final_turn["speaker"], "bot");
    assert_eq!(final_turn["delivery"], "complete");
    let mut settlements = events
        .iter()
        .filter(|e| e["name"] == CALL_TRANSCRIPT_SETTLED);
    let settled = settlements.next().expect("a settled transcript");
    assert!(settlements.next().is_none());
    assert!(identity_matches(settled));
    assert_eq!(settled["data"]["callerPhone"], PHONE);
    assert_eq!(settled["data"]["outcome"], "completed");
    assert_eq!(settled["data"]["transcriptCorrectionTimedOut"], false);
    // Aokie can release the line immediately after it plays the receptionist's
    // goodbye to the caller's confirmation. Do not replay a farewell into a
    // disconnected phone. Any other missing clip or interrupted turn fails.
    if sent_clips != clips.len() {
        assert_eq!(sent_clips + 1, clips.len());
        let farewell = match scenario {
            Scenario::FoodOrder => "05_goodbye.wav".to_string(),
            Scenario::DogWalk => format!("{:02}_goodbye.wav", sent_clips + 1),
        };
        assert_eq!(
            paths[sent_clips].file_name().unwrap().to_str().unwrap(),
            farewell
        );
        assert!(playing.is_none(), "hangup during caller speech");
        assert!(l.bt.hangups.get() > 0, "phone received no hangup command");
        assert_eq!(settled["data"]["reason"], "agent_hangup");
    }
}
