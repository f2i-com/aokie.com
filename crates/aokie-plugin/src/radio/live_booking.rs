//! Live availability and booking for a single paired app. This channel intentionally bypasses the
//! durable appointment outbox. A late replay must never create a booking.
//! The paired app owns availability and commits under its own lock.
use super::{realtime_brief, CallVoiceContext, RealtimeCallLane, Sink};
use crate::host_rpc::HostRpc;
use crate::remote_media::{AokieOwnerFence, RemoteMediaHandle};
use chrono::{Datelike, Duration as Days, NaiveDate, NaiveTime, Timelike};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const WALK: &str = "[FormLogic Dog Walking v1: ";
const APPOINTMENT: &str = "[FormLogic Appointments v1: ";
const SERVICE: &str = "[Appointment service: ";
const RESOURCE: &str = "[Appointment resource: ";

#[derive(Debug, PartialEq)]
enum Schedule {
    Walk,
    Appointment { service: String, minutes: u8 },
}

#[derive(Debug, PartialEq)]
struct Desk {
    id: String,
    schedule: Schedule,
    // Echo the owner's exact binding. The provider cannot supply an asset ID.
    resource: Option<String>,
}

impl Desk {
    // Only the configured, bounded persona may supply these values. A
    // conflicting brief cannot silently select a different desk or service.
    fn parse(brief: &str) -> Option<Self> {
        let mut markers = brief
            .lines()
            .filter(|line| line.starts_with(WALK) || line.starts_with(APPOINTMENT));
        let marker = markers.next()?;
        if markers.next().is_some() {
            return None;
        }
        let walk = marker.starts_with(WALK);
        let id = marker
            .strip_prefix(if walk { WALK } else { APPOINTMENT })?
            .strip_suffix(']')?;
        let parsed = uuid::Uuid::parse_str(id).ok()?;
        if parsed.is_nil() || parsed.to_string() != id {
            return None;
        }
        let mut services = brief.lines().filter_map(|line| line.strip_prefix(SERVICE));
        let schedule = if walk {
            Schedule::Walk
        } else {
            let (label, duration) = services.next()?.strip_suffix(']')?.split_once(" | ")?;
            let minutes = duration.parse::<u8>().ok()?;
            if !(2..=64).contains(&label.chars().count())
                || label.trim() != label
                || label
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '[' | ']' | '|'))
                || !(10..=240).contains(&minutes)
                || minutes.to_string() != duration
            {
                return None;
            }
            Schedule::Appointment {
                service: label.to_owned(),
                minutes,
            }
        };
        if services.next().is_some() {
            return None;
        }
        let mut bindings = brief
            .lines()
            .filter(|line| line.starts_with("[Appointment resource"));
        let resource = if let Some(line) = bindings.next() {
            if walk || bindings.next().is_some() {
                return None;
            }
            let value = line.strip_prefix(RESOURCE)?.strip_suffix(']')?;
            let fields: Vec<_> = value.split(" | ").collect();
            if fields.len() != 5
                || !matches!(fields[0], "room" | "hire")
                || uuid::Uuid::parse_str(fields[1]).ok()?.to_string() != fields[1]
                || fields[2] == "-"
                || fields[2..].iter().any(|x| {
                    x.is_empty()
                        || x.len() > 96
                        || !x
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
                })
                || !brief
                    .lines()
                    .any(|l| l == format!("[Appointment app: {}]", fields[1]))
            {
                return None;
            }
            Some(value.to_owned())
        } else {
            None
        };
        Some(Self {
            id: id.to_owned(),
            schedule,
            resource,
        })
    }
}
type Completion = (String, String, bool, Value, bool);

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Slot {
    date: String,
    time: String,
    minutes: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    service: Option<String>,
}

impl Slot {
    fn parse(value: Value, today: NaiveDate, schedule: &Schedule) -> Result<Self, &'static str> {
        let slot: Self = serde_json::from_value(value).map_err(|_| "invalid slot")?;
        let date = NaiveDate::parse_from_str(&slot.date, "%Y-%m-%d").map_err(|_| "invalid date")?;
        let time = NaiveTime::parse_from_str(&slot.time, "%H:%M").map_err(|_| "invalid time")?;
        if slot.date != date.to_string()
            || slot.time != time.format("%H:%M").to_string()
            || !(today..=today + Days::days(730)).contains(&date)
            || match schedule {
                Schedule::Walk => slot.service.is_some() || !matches!(slot.minutes, 30 | 45 | 60),
                Schedule::Appointment { service, minutes } => {
                    slot.service.as_ref() != Some(service) || slot.minutes != *minutes
                }
            }
        {
            return Err("invalid service, date, time or duration");
        }
        Ok(slot)
    }

    fn output(&self, status: &str, reason: Option<&str>) -> Value {
        let mut output = json!(self);
        output["status"] = json!(status);
        if let Some(reason) = reason {
            output["reason"] = json!(reason);
        }
        output
    }
}

struct Waiting {
    media: RemoteMediaHandle,
    owner: AokieOwnerFence,
    event: Value,
    verified: bool,
    slot: Slot,
    booking: bool,
    until: Instant,
    sender: mpsc::Sender<Value>,
}

impl Waiting {
    fn live(&self) -> bool {
        Instant::now() < self.until && self.media.aokie_owner_fence().as_ref() == Some(&self.owner)
    }
}

/// Scoped to one plugin instance. Results cannot resolve JSON-RPC or
/// unrelated connector requests, even when the call id is known.
#[derive(Default)]
pub(crate) struct Replies(Mutex<HashMap<String, Waiting>>);

impl Replies {
    pub(crate) fn deliver(&self, command: &str, payload: &Value) -> Result<Value, &'static str> {
        let expected_prefix = match command {
            "call.dogWalkResult" => "walk_",
            "call.slotResult" => "slot_",
            _ => return Err("unknown reply channel"),
        };
        if !payload["queryId"]
            .as_str()
            .is_some_and(|id| id.starts_with(expected_prefix))
        {
            return Err("wrong booking reply channel");
        }
        if payload["verifyOnly"] == true {
            let mut data = payload.clone();
            let object = data.as_object_mut().ok_or("invalid booking verification")?;
            object.remove("verifyOnly");
            if object.remove("status") != Some(json!("booked")) {
                return Err("expected book verification");
            }
            let id = object
                .get("queryId")
                .and_then(Value::as_str)
                .ok_or("missing booking query")?;
            let mut requests = self.0.lock().unwrap();
            let waiting = requests.get_mut(id).ok_or("no matching booking query")?;
            object
                .entry("at")
                .or_insert_with(|| waiting.event["at"].clone());
            if !waiting.booking || data != waiting.event || !waiting.live() {
                return Err("reservation does not match the live booking request");
            }
            waiting.verified = true;
            return Ok(json!({"accepted":true, "verifyOnly":true}));
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Reply {
            call_id: String,
            query_id: String,
            date: String,
            time: String,
            minutes: u8,
            service: Option<String>,
            status: String,
            reason: Option<String>,
        }
        let reply: Reply =
            serde_json::from_value(payload.clone()).map_err(|_| "invalid booking reply")?;
        let mut requests = self.0.lock().unwrap();
        let waiting = requests
            .get(&reply.query_id)
            .ok_or("no matching booking query")?;
        if waiting.event["callId"] != reply.call_id
            || (reply.status == "booked" && !waiting.verified)
            || waiting.slot.date != reply.date
            || waiting.slot.time != reply.time
            || waiting.slot.minutes != reply.minutes
            || waiting.slot.service != reply.service
            || !waiting.live()
            || !matches!(
                (waiting.booking, reply.status.as_str()),
                (true, "booked")
                    | (false, "available")
                    | (_, "disabled" | "invalid" | "unknown" | "unavailable")
            )
            || reply
                .reason
                .as_deref()
                .is_some_and(|s| s.len() > 256 || s.chars().any(char::is_control))
        {
            return Err("unexpected or expired booking result");
        }
        let output = waiting.slot.output(&reply.status, reply.reason.as_deref());
        requests
            .remove(&reply.query_id)
            .unwrap()
            .sender
            .send(output)
            .map_err(|_| "booking query ended")?;
        Ok(json!({"accepted": true}))
    }
}

struct Pending {
    host: Arc<HostRpc>,
    id: String,
    tool_id: String,
    name: String,
    slot: Slot,
    from: String,
    until: Instant,
    receiver: mpsc::Receiver<Value>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.host.booking_replies.0.lock().unwrap().remove(&self.id);
    }
}

struct Checked {
    slot: Slot,
    from: String,
    offer_turn: Option<u32>,
}

#[derive(Default)]
pub(super) struct BookingState {
    desk: Option<Desk>,
    pending: Option<Pending>,
    available: Option<Checked>,
    // A timeout on a write leaves the outcome uncertain. Do not accept
    // another write on this call until a person has reconciled it.
    closed: bool,
}

impl BookingState {
    pub(super) fn configure(&mut self, persona: &str) {
        let brief = realtime_brief(persona);
        let desk = Desk::parse(&brief);
        if self.desk != desk {
            self.available = None;
            if self.pending.is_some() {
                self.closed = true;
            }
        }
        self.desk = desk;
    }

    pub(super) fn enabled(&self) -> bool {
        self.desk.is_some()
    }

    pub(super) fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn spoken(&mut self, turn: u32, speech: &str) {
        if let Some(checked) = &mut self.available {
            let binding = self.desk.as_ref().and_then(|d| d.resource.as_deref());
            checked.offer_turn = matches_offer(speech, &checked.slot, binding).then_some(turn);
        }
    }

    pub(super) fn poll(&mut self) -> Option<Completion> {
        let pending = self.pending.as_ref()?;
        let output = match pending.receiver.try_recv() {
            Ok(output) => output,
            Err(mpsc::TryRecvError::Empty) if Instant::now() < pending.until => return None,
            Err(_) => pending
                .slot
                .output("unknown", Some("Schedule did not reply in time")),
        };
        let pending = self.pending.take().unwrap();
        let status = output["status"].as_str().unwrap_or("unknown");
        if status == "available" {
            self.available = Some(Checked {
                slot: pending.slot.clone(),
                from: pending.from.clone(),
                offer_turn: None,
            });
        } else if pending.name == "request_appointment" && matches!(status, "booked" | "unknown") {
            self.closed = true;
        }
        let ok = matches!(status, "available" | "booked" | "unavailable");
        Some((
            pending.tool_id.clone(),
            pending.name.clone(),
            ok,
            output,
            true,
        ))
    }
}

fn words(text: &str) -> String {
    let normalized = text
        .to_lowercase()
        .replace("a.m.", "am")
        .replace("p.m.", "pm");
    let parts: Vec<_> = normalized
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    format!(" {} ", parts.join(" "))
}

// Match the whole normalized turn against OAIY's liveBooking.ts grammar.
// An initial "yes" cannot approve an earlier offer when the rest of the
// caller's answer asks for a change, even without ASR punctuation.
fn affirmative(text: &str) -> bool {
    use regex::Regex;
    use std::sync::OnceLock;
    static YES: OnceLock<Regex> = OnceLock::new();
    let yes = YES.get_or_init(|| {
        Regex::new(concat!(
            r"^(?:(?:please|okay|ok|sure|absolutely) )?",
            r"(?:yes|yeah|yep|book (?:it|that)|go ahead|that works|sounds good|lock it in|do that)",
            r"(?: (?:and )?(?:please|yes|go ahead|book (?:it|that)(?: (?:appointment|walk))?|",
            r"that (?:works|s (?:right|correct|fine|perfect))|sounds good|do (?:it|that)|",
            r"lock it in|thank you|thanks|for me|for us|that s it|okay|ok))*$",
        ))
        .expect("booking offer response")
    });
    !text.contains(['?', '？']) && yes.is_match(words(text).trim())
}

// The live agent reads the app's result in a fixed format. The speech
// engine expands calendar dates but leaves the clock and duration as digits.
// Only grant approval for the exact offer the caller actually heard.
#[cfg(test)]
fn readback_matches(speech: &str, slot: &Slot) -> bool {
    matches_offer(speech, slot, None)
}

fn matches_offer(speech: &str, slot: &Slot, binding: Option<&str>) -> bool {
    const ORDINALS: [&str; 32] = [
        "",
        "first",
        "second",
        "third",
        "fourth",
        "fifth",
        "sixth",
        "seventh",
        "eighth",
        "ninth",
        "tenth",
        "eleventh",
        "twelfth",
        "thirteenth",
        "fourteenth",
        "fifteenth",
        "sixteenth",
        "seventeenth",
        "eighteenth",
        "nineteenth",
        "twentieth",
        "twenty first",
        "twenty second",
        "twenty third",
        "twenty fourth",
        "twenty fifth",
        "twenty sixth",
        "twenty seventh",
        "twenty eighth",
        "twenty ninth",
        "thirtieth",
        "thirty first",
    ];
    let date = NaiveDate::parse_from_str(&slot.date, "%Y-%m-%d").expect("validated date");
    let time = NaiveTime::parse_from_str(&slot.time, "%H:%M").expect("validated time");
    let spoken = format!(
        "{} the {} of {}",
        date.format("%A"),
        ORDINALS[date.day() as usize],
        date.format("%B")
    );
    let numeric = date.format("%A %-d %B").to_string();
    let clock = time.format(if time.minute() == 0 {
        "%-I %p"
    } else {
        "%-I:%M %p"
    });
    let text = words(speech)
        .replace(" 00 am ", " am ")
        .replace(" 00 pm ", " pm ");
    if let Some(resource) = binding {
        let Some(service) = &slot.service else {
            return false;
        };
        return [spoken, numeric].iter().any(|day| {
            let when = format!("{day} at {clock} for {} minutes", slot.minutes);
            let offer = if resource.starts_with("hire | ") {
                format!("One {service} is available for a single day. Pickup is {when}. Would you like me to reserve it?")
            } else {
                format!("{service} is available on {when}. Would you like me to reserve it?")
            };
            text == words(&offer)
        });
    }
    let offer = match slot.service.as_deref() {
        Some(service) => format!("is available for your {service} appointment. Would you like me to book that appointment"),
        None => "is available. Would you like me to book that walk".into()
    };
    [spoken, numeric].iter().any(|day| {
        text.starts_with(&words(&format!(
            "{day} at {clock} for {} minutes {offer}",
            slot.minutes
        )))
    })
}

fn details(value: &Value, key: &str, optional: bool) -> Result<String, &'static str> {
    let text = match value.get(key) {
        Some(Value::String(text)) => text.trim(),
        None if optional => "",
        _ => return Err("missing booking details"),
    };
    if (!optional && text.is_empty())
        || text.len() > if optional { 500 } else { 120 }
        || text.chars().any(char::is_control)
    {
        return Err("invalid booking details");
    }
    Ok(text.to_string())
}

fn prepare(
    lane: &RealtimeCallLane,
    ctx: &CallVoiceContext,
    caller: Option<&str>,
    booking: bool,
    mut arguments: Value,
) -> Result<(Slot, String, Value), &'static str> {
    let desk = lane
        .live_booking
        .desk
        .as_ref()
        .ok_or("Live booking is disabled")?;
    let from = caller
        .filter(|phone| {
            (7..=15).contains(&phone.trim_start_matches('+').len())
                && phone
                    .strip_prefix('+')
                    .unwrap_or(phone)
                    .bytes()
                    .all(|c| c.is_ascii_digit())
        })
        .ok_or("inbound caller ID required")?;
    let (turn, text) = lane.latest_caller_turn.as_ref().ok_or("no caller speech")?;
    if lane.live_booking.closed {
        return Err("booking already submitted");
    }
    let (key, question, service) = match &desk.schedule {
        Schedule::Walk => ("dogWalk", "Dog walk availability", "Dog walking"),
        Schedule::Appointment { service, .. } => {
            ("appointment", "Appointment availability", service.as_str())
        }
    };
    let object = arguments.as_object_mut().ok_or("invalid booking request")?;
    let details_arg = object.remove(key).ok_or("missing booking details")?;
    let mut event = json!({
        "callId": lane.call_id, "deskId": desk.id, "from":from,
        "operation": if booking { "book" } else { "check" },
    });
    let slot = if !booking {
        if object.len() != 1 || object.get("question").and_then(Value::as_str) != Some(question) {
            return Err("invalid check");
        }
        let slot = Slot::parse(details_arg, lane.today, &desk.schedule)?;
        if !crate::calendar::matches_lookup(&slot.date, text, lane.today) {
            return Err("The slot date does not match the caller. Ask which date they mean.");
        }
        slot
    } else {
        let generic = matches!(desk.schedule, Schedule::Appointment { .. });
        if !details_arg.as_object().is_some_and(|o| {
            o.keys().all(|k| {
                matches!(k.as_str(), "minutes" | "notes")
                    || (!generic && matches!(k.as_str(), "dogName" | "suburb"))
            })
        }) || arguments["service"] != service
        {
            return Err("invalid booking fields");
        }
        let slot = Slot::parse(
            json!({
                "date":arguments["date"],"time":arguments["time"],"minutes":details_arg["minutes"],
                "service":generic.then_some(service)
            }),
            lane.today,
            &desk.schedule,
        )?;
        let checked = lane
            .live_booking
            .available
            .as_ref()
            .ok_or("check availability first")?;
        let offer = checked
            .offer_turn
            .ok_or("read back the checked slot first")?;
        if checked.slot != slot || checked.from != from || *turn <= offer || !affirmative(text) {
            return Err("confirm the available slot with the caller first");
        }
        let by_role = |role: &str, n| {
            ctx.history
                .iter()
                .rev()
                .filter(|entry| entry["role"] == role)
                .filter_map(|entry| entry["content"].as_str().map(str::to_owned))
                .take(n)
                .collect::<Vec<String>>()
        };
        let callers = by_role("user", 24);
        let readbacks = by_role("assistant", 3);
        if *turn - offer > 3
            || !callers
                .iter()
                .take((*turn - offer) as usize)
                .all(|line| affirmative(line))
        {
            return Err("caller changed their answer, check the slot again");
        }
        let req = crate::realtime_appointment::validate_transcript(
            &arguments,
            &lane.call_id,
            Some((*turn, text)),
            &callers,
            &readbacks,
            lane.today,
            true,
        )
        .map_err(|_| "caller has not agreed to this appointment")?;
        let speech = words(&callers.join(" "));
        let heard = |field: &str| {
            let tokens = words(field);
            !tokens.trim().is_empty() && speech.contains(&tokens)
        };
        if !heard(&req.caller_name) {
            return Err("check the caller name against their words");
        }
        if !generic {
            let dog = details(&details_arg, "dogName", false)?;
            let suburb = details(&details_arg, "suburb", false)?;
            if !heard(&dog) || !heard(&suburb) {
                return Err("check dog and suburb against the caller's words");
            }
            event["dogName"] = json!(dog);
            event["suburb"] = json!(suburb);
        }
        let mut identity = format!(
            "{}\n{}\n{}\n{}",
            lane.call_id, slot.date, slot.time, slot.minutes
        );
        if generic {
            identity.push_str(&format!("\n{}\n{service}", desk.id));
            if let Some(resource) = &desk.resource {
                identity.push_str(&format!("\n{resource}"));
            }
        }
        let digest = Sha256::digest(identity.as_bytes());
        let prefix = if generic { "slot" } else { "walk" };
        event["requestId"] = json!(format!(
            "{prefix}_{}",
            uuid::Uuid::from_slice(&digest[..16]).unwrap().simple()
        ));
        event["agreementTurn"] = json!(req.agreement_turn);
        event["callerName"] = json!(req.caller_name);
        event["notes"] = json!(details(&details_arg, "notes", true)?);
        slot
    };
    if let Some(service) = &slot.service {
        event["service"] = json!(service);
    }
    if let Some(resource) = &desk.resource {
        event["resource"] = json!(resource);
    }
    event["date"] = json!(slot.date);
    event["time"] = json!(slot.time);
    event["minutes"] = json!(slot.minutes);
    Ok((slot, from.to_string(), event))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn begin(
    lane: &mut RealtimeCallLane,
    ctx: &CallVoiceContext,
    host: &Arc<HostRpc>,
    media: &RemoteMediaHandle,
    sink: &mut dyn Sink,
    caller: Option<&str>,
    tool_id: String,
    name: String,
    arguments: Value,
) -> Option<Completion> {
    let booking = name == "request_appointment";
    if !booking {
        lane.live_booking.available = None;
    }
    let (slot, from, mut event) = match prepare(lane, ctx, caller, booking, arguments) {
        Ok(request) => request,
        Err(reason) => {
            let status = if lane.live_booking.enabled() {
                "invalid"
            } else {
                "disabled"
            };
            return Some((
                tool_id,
                name,
                false,
                json!({"status":status, "reason":reason}),
                true,
            ));
        }
    };
    if booking {
        let owner = lane
            .owner
            .as_ref()
            .and_then(|owner| media.linearize_aokie_action(owner).ok());
        if owner.is_none() {
            return Some((
                tool_id,
                name,
                false,
                slot.output("unknown", Some("call owner changed")),
                true,
            ));
        }
        lane.owner = owner;
        lane.live_booking.available = None;
    }

    let (prefix, step, event_name, timeout) = if slot.service.is_some() {
        (
            "slot",
            "slot.request",
            crate::contract::events::SLOT_REQUEST,
            14,
        )
    } else {
        (
            "walk",
            "dogWalk.request",
            crate::contract::events::DOG_WALK_REQUEST,
            10,
        )
    };
    let id = format!("{prefix}_{}", uuid::Uuid::new_v4().simple());
    event["queryId"] = json!(id);
    event["at"] = json!(aokie_core::events::now_iso8601());
    let envelope = aokie_core::events::aokie_event_with_step(
        event_name,
        &lane.call_id,
        &format!("{step}.{id}"),
        event.clone(),
    );
    let (sender, receiver) = mpsc::channel();
    let until = Instant::now() + Duration::from_secs(timeout);
    host.booking_replies.0.lock().unwrap().insert(
        id.clone(),
        Waiting {
            media: media.clone(),
            owner: lane
                .owner
                .clone()
                .expect("tool execution requires a current owner"),
            event,
            verified: false,
            slot: slot.clone(),
            booking,
            until,
            sender,
        },
    );
    lane.live_booking.pending = Some(Pending {
        id,
        tool_id,
        name,
        slot,
        from,
        receiver,
        until,
        host: host.clone(),
    });
    // Live-only, with no outbox replay. Never wait on the radio thread.
    super::emit(None, sink, envelope);
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spoken_confirmation_must_match_the_whole_offer() {
        let offer = "Monday the twenty first of December at 1 PM for 45 minutes is available. Would you like me to book that walk for Buddy?";
        let slot = Slot {
            date: "2026-12-21".into(),
            time: "13:00".into(),
            minutes: 45,
            service: None,
        };
        assert!(readback_matches(offer, &slot));
        assert!(readback_matches(&offer.replace("1 PM", "1:00 p.m."), &slot));
        assert!(!readback_matches(
            &offer.replace("twenty first", "twenty eighth"),
            &slot
        ));
        assert!(!readback_matches(&offer.replace("1 PM", "1 AM"), &slot));
        assert!(!readback_matches(
            &offer.replace("45 minutes", "30 minutes"),
            &slot
        ));
        assert!(!readback_matches(
            &offer.replace("book that walk", "ask the team"),
            &slot
        ));
        assert!(affirmative("Yes, please book it."));
        for line in [
            "No.",
            "Not yet",
            "Yes, but later.",
            "I'd say yes if Buddy was home.",
            "Yes, actually can we do noon?",
        ] {
            assert!(!affirmative(line), "{line}");
        }
    }

    #[test]
    fn caller_must_accept_the_offer_without_a_new_request() {
        for line in [
            "Yes.",
            "Yes please",
            "Yes, please book that appointment.",
            "Yes, please book it.",
            "YES, book it",
            "Yes, that's correct",
            "Yep, go ahead and book that walk. Thanks!",
            "Sure, go ahead",
            "That works for me.",
            "Lock it in.",
        ] {
            assert!(affirmative(line), "{line}");
        }
        for line in [
            "Yes, make it eleven",
            "Yes, can we do ten thirty",
            "Yes could we do tomorrow",
            "Yes move it",
            "Yes switch days",
            "Yeah I prefer Friday",
            "Yes book it for eleven",
            "Yes, book that appointment at 11:30",
            "Yes please and push it back an hour",
            "Yes if possible",
            "Yes please and",
            "Go ahead now",
            "Yes?",
            "Yes？",
            "Yes, please book it. No wait",
            "Yes I'm not sure",
            "That works unless you have earlier",
        ] {
            assert!(!affirmative(line), "{line}");
        }
    }

    #[test]
    fn desk_is_from_one_canonical_marker_line_only() {
        let marker = "[FormLogic Dog Walking v1: 39d6be73-7d35-431c-aaa9-8001e424a793]";
        let mut state = BookingState::default();
        for persona in [
            marker.to_uppercase(),
            format!("I said {marker}"),
            format!("{marker}\n{marker}"),
        ] {
            state.configure(&persona);
            assert!(!state.enabled());
        }
        state.configure(&format!("My business\n{marker}\nBusiness notes"));
        assert!(state.enabled());
    }

    #[test]
    fn resource_speech_and_owner_destination_must_match() {
        let desk = "39d6be73-7d35-431c-aaa9-8001e424a793";
        let app = "33a4616d-5734-4c9d-b0f1-98a491928c6c";
        let base = format!("[FormLogic Appointments v1: {desk}]\n[Appointment app: {app}]\n[Appointment service: Hammer drill | 30]");
        let marker = format!("[Appointment resource: hire | {app} | asset_1 | - | -]");
        let brief = format!("{base}\n{marker}");
        let parsed = Desk::parse(&brief).unwrap();
        assert!(Desk::parse(&format!("{brief}\n{marker}")).is_none());
        assert!(Desk::parse(&brief.replacen(app, desk, 1)).is_none());
        assert!(Desk::parse(&brief.replace("asset_1", "a/b")).is_none());
        let slot = Slot {
            date: "2026-12-21".into(),
            time: "10:00".into(),
            minutes: 30,
            service: Some("Hammer drill".into()),
        };
        let spoken = "One Hammer drill is available for a single day. Pickup is Monday the twenty first of December at 10 AM for 30 minutes. Would you like me to reserve it?";
        assert!(matches_offer(spoken, &slot, parsed.resource.as_deref()));
        for bad in ["two days", "a week", "an hour"] {
            assert!(!matches_offer(
                &spoken.replace("a single day", bad),
                &slot,
                parsed.resource.as_deref()
            ));
        }
        assert!(!matches_offer(spoken, &slot, Some("room | ")));
        let room = Slot {
            service: Some("Blue Room with Projector".into()),
            ..slot
        };
        let offer="Blue Room with Projector is available on Monday 21 December at 10 AM for 30 minutes. Would you like me to reserve it?";
        assert!(matches_offer(offer, &room, Some("room | ")));
        assert!(!matches_offer(
            &offer.replace(" with Projector", ""),
            &room,
            Some("room | ")
        ));
    }

    #[test]
    fn live_slot_brief_requires_exactly_one_service_with_a_fixed_duration() {
        let marker = "[FormLogic Appointments v1: 39d6be73-7d35-431c-aaa9-8001e424a793]";
        let label = "Print & copy (A4)";
        assert!(Desk::parse(marker).is_none());
        for minutes in [10, 35, 75, 240] {
            let brief = format!("{marker}\n[Appointment service: {label} | {minutes}]");
            assert!(matches!(Desk::parse(&brief).unwrap().schedule,
                Schedule::Appointment {service,minutes:m} if service==label && m==minutes));
        }
        for field in [
            "A | 30",
            "Cut | 09",
            "Cut | 9",
            "Cut | 241",
            "Cut | 30.5",
            "Cut | 20 | 30",
            "[Cut] | 30",
            "Cut\tstyle | 30",
            "Cut | 30]\n[Appointment service: More | 40",
            "Cut | 30]\n[FormLogic Dog Walking v1: 39d6be73-7d35-431c-aaa9-8001e424a793",
        ] {
            assert!(
                Desk::parse(&format!("{marker}\n[Appointment service: {field}]")).is_none(),
                "{field}"
            );
        }
    }

    #[test]
    fn lost_booking_result_is_unknown_and_prevents_rebooking() {
        let host = HostRpc::new();
        let (_tx, receiver) = mpsc::channel();
        let mut state = BookingState {
            pending: Some(Pending {
                host,
                receiver,
                tool_id: "turn".into(),
                id: "unused".into(),
                from: "0491570006".into(),
                slot: Slot {
                    date: "2026-12-21".into(),
                    time: "13:00".into(),
                    minutes: 45,
                    service: None,
                },
                name: "request_appointment".into(),
                until: Instant::now(),
            }),
            ..Default::default()
        };
        let (_, _, ok, answer, _) = state.poll().unwrap();
        assert!(!ok);
        assert_eq!(answer["status"], "unknown");
        assert!(state.closed);
        assert!(!state.pending());
    }
}
