//! Fixed, call-scoped validation for OpenAI Realtime appointment requests.
//!
//! The provider may propose bounded business fields, but it cannot choose the
//! call id, caller phone, transcript turn, event name, or idempotency key. A
//! request is accepted only when the quoted agreement is the exact latest
//! final caller transcript and the recent caller history contains an explicit
//! appointment intent. The resulting record is still only a staff-confirmed
//! `requested` appointment, never a confirmed booking.

use crate::calendar::{put_right, resolve, Selection};
use chrono::{Datelike, Duration, NaiveDate, NaiveTime, Timelike};
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedAppointmentRequest {
    pub request_id: String,
    pub caller_name: String,
    pub service: String,
    pub date: String,
    pub time: String,
    pub agreement_turn: u32,
}

fn bounded_plain(value: Option<&Value>, label: &str, max_chars: usize) -> Result<String, String> {
    let value = value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{label} is required"))?;
    if value.chars().count() > max_chars || value.chars().any(char::is_control) {
        return Err(format!("{label} is invalid"));
    }
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return Err(format!("{label} is required"));
    }
    Ok(normalized)
}

fn normalized_speech(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

const HOURS: [&str; 12] = [
    "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve",
];

/// `text` with its spoken times in digits: "one PM" and "1 p m" as "1 pm", "half past two" as "2:30". A transcriber
/// writes either, and so does the agent's own read-back; a time in words was held against nothing, and a read-back in
/// words confirmed nothing. A bare number is a time only after "at" and with nothing counted after it ("at one point").
fn time_digits(text: &str) -> String {
    static TIME: OnceLock<Regex> = OnceLock::new();
    let regex = TIME.get_or_init(|| {
        let hour = HOURS.join("|");
        Regex::new(&format!(
            r"(?ix)\b(?P<at>at\s+)?(?:(?P<part>half\s+past|quarter\s+past|quarter\s+to)\s+)?(?P<hour>{hour}|[01]?[0-9]|2[0-3])
            (?::(?P<digits>[0-5][0-9])|\s+(?P<words>fifteen|thirty|forty[-\s]five))?
            (?:\s*(?P<half>[ap])\.?\s?m\b\.?|\s*(?P<clock>o\s?['’]?\s?clock)\b)?"
        ))
        .expect("fixed spoken-hour regex")
    });
    regex
        .replace_all(text, |c: &regex::Captures<'_>| {
            let whole = c.get(0).expect("the match");
            let hour = c["hour"].to_ascii_lowercase();
            let hour = match HOURS.iter().position(|name| *name == hour) {
                Some(at) => at + 1,
                None => hour.parse().unwrap_or(0),
            };
            // (a quarter to one is 12:45; its "am" or "pm" is the one it is said with)
            let (hour, part) = match c.name("part").map(|part| part.as_str().to_ascii_lowercase()) {
                Some(part) if part.ends_with("to") => (if hour == 1 { 12 } else { hour.saturating_sub(1) }, Some(":45")),
                Some(part) => (hour, Some(if part.starts_with('h') { ":30" } else { ":15" })),
                None => (hour, None),
            };
            let suffix = match (c.name("half"), c.name("clock")) {
                (Some(half), _) => format!(" {}m", half.as_str().to_ascii_lowercase()),
                (None, Some(_)) => " o'clock".to_string(),
                (None, None) => {
                    let rest = text[whole.end()..].trim_start();
                    let ends = rest.is_empty()
                        || rest.starts_with(['.', ',', '?', '!'])
                        || ["on ", "in the ", "please", "tomorrow", "today", "next ", "this "]
                            .iter()
                            .any(|after| rest.starts_with(after));
                    if part.is_none() && (c.name("at").is_none() || !ends) {
                        return whole.as_str().to_string();
                    }
                    String::new()
                }
            };
            let minutes = match (c.name("digits"), c.name("words")) {
                _ if part.is_some() => part.unwrap_or_default().into(),
                (Some(digits), _) => format!(":{}", digits.as_str()),
                (None, Some(words)) => match words.as_str().as_bytes()[..2].to_ascii_lowercase().as_slice() {
                    b"fi" => ":15".into(),
                    b"th" => ":30".into(),
                    _ => ":45".into(),
                },
                (None, None) => String::new(),
            };
            // ("half past two" names a time without an "at", and is read as one)
            let at = c.name("at").map_or(if part.is_some() { "at " } else { "" }, |at| at.as_str());
            format!("{at}{hour}{minutes}{suffix}")
        })
        .into_owned()
}

/// Canonical token form for cross-transcriber comparison. The provider quotes
/// what its own audio model heard while the trusted transcript comes from a
/// separate transcription model, so formatting routinely diverges ("10 a.m."
/// vs "10am" vs "ten AM"). Punctuation becomes token boundaries, digit+am/pm
/// fusions split, spelled a.m./p.m./o'clock unify, and the number words
/// one..twelve map to digits.
fn canonical_agreement(value: &str) -> String {
    let lowered: String = value
        .to_lowercase()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                ' '
            }
        })
        .collect();
    let mut tokens: Vec<String> = Vec::new();
    for raw in lowered.split_whitespace() {
        let fused = raw
            .strip_suffix("am")
            .map(|digits| (digits, "am"))
            .or_else(|| raw.strip_suffix("pm").map(|digits| (digits, "pm")))
            .filter(|(digits, _)| {
                !digits.is_empty() && digits.chars().all(|character| character.is_ascii_digit())
            });
        if let Some((digits, suffix)) = fused {
            tokens.push(digits.to_string());
            tokens.push(suffix.to_string());
        } else {
            tokens.push(raw.to_string());
        }
    }
    let mut merged: Vec<String> = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        if index + 1 < tokens.len()
            && matches!(tokens[index].as_str(), "a" | "p")
            && tokens[index + 1] == "m"
        {
            merged.push(format!("{}m", tokens[index]));
            index += 2;
            continue;
        }
        if index + 1 < tokens.len() && tokens[index] == "o" && tokens[index + 1] == "clock" {
            merged.push("oclock".to_string());
            index += 2;
            continue;
        }
        merged.push(tokens[index].clone());
        index += 1;
    }
    let mapped: Vec<&str> = merged
        .iter()
        .map(|token| match token.as_str() {
            "one" => "1",
            "two" => "2",
            "three" => "3",
            "four" => "4",
            "five" => "5",
            "six" => "6",
            "seven" => "7",
            "eight" => "8",
            "nine" => "9",
            "ten" => "10",
            "eleven" => "11",
            "twelve" => "12",
            other => other,
        })
        .collect();
    mapped.join(" ")
}

/// The provider's quoted agreement must still be grounded in the trusted
/// latest caller turn, but exact string equality between two independent
/// transcribers is unachievable in practice. Accept the quote when its
/// canonical form equals the turn, is a token-bounded substring of it, or is
/// a substantial token subset of it — the provider still cannot fabricate an
/// agreement out of words the caller never said, and the semantic date/time/
/// agreement fences below run on the trusted transcript, never the quote.
fn agreement_matches_latest(agreement: &str, latest: &str) -> bool {
    let quoted = canonical_agreement(agreement);
    let trusted = canonical_agreement(latest);
    if quoted.is_empty() || trusted.is_empty() {
        return false;
    }
    if quoted == trusted {
        return true;
    }
    // A quote that is a token-bounded PREFIX of the trusted turn is always
    // aligned: callers split agreements across quick turns ("Yes." then
    // "Yes, that'd be good."), and the model may quote the first fragment
    // while the trusted latest turn carries the completed sentence. The
    // quote still cannot fabricate — it must literally lead the turn.
    if format!(" {trusted} ").starts_with(&format!(" {quoted} ")) {
        return true;
    }
    let quoted_tokens: Vec<&str> = quoted.split(' ').collect();
    let trusted_token_count = trusted.split(' ').count();
    let substantial =
        quoted_tokens.len() >= 3 || quoted_tokens.len().saturating_mul(2) >= trusted_token_count;
    if !substantial {
        return false;
    }
    if format!(" {trusted} ").contains(&format!(" {quoted} ")) {
        return true;
    }
    let trusted_tokens: std::collections::BTreeSet<&str> = trusted.split(' ').collect();
    quoted_tokens.len() >= 3
        && quoted_tokens
            .iter()
            .all(|token| trusted_tokens.contains(token))
}

fn contains_explicit_appointment_intent(value: &str) -> bool {
    let value = normalized_speech(value);
    [
        "appointment",
        "booking",
        "book me",
        "book an",
        "book a",
        "book one",
        "book us",
        "book it",
        "book that",
        "make a booking",
        "make an appointment",
        "schedule me",
        "schedule an",
        "schedule a",
        "can i book",
        "could i book",
        "to book",
        "reserve",
        "come in",
        "fit me in",
        "get me in",
        "put me in",
    ]
    .iter()
    .any(|needle| value.contains(needle))
}

/// The caller asks for a slot as people do, with a question: "Can I book for one PM on the sixth?" names it and wants it.
/// One that names no day or time ("Can I book online?") asks about booking.
fn asks_for_slot(value: &str, today: NaiveDate) -> bool {
    let speech = normalized_speech(value);
    ["can i book", "could i book", "can we book", "could we book", "can you book", "could you book"]
        .iter()
        .any(|ask| speech.contains(ask))
        && !contains_negative(value)
        && (resolve(value, today).day().is_some() || spoken_time(value).is_some())
}

fn looks_like_question(value: &str) -> bool {
    let value = normalized_speech(value);
    value.trim_end().ends_with('?')
        || [
            "is ", "are ", "am ", "do ", "does ", "did ", "can ", "could ", "would ", "will ",
            "what ", "when ", "where ", "how ", "have ", "has ",
        ]
        .iter()
        .any(|prefix| value.starts_with(prefix))
}

fn contains_negative(value: &str) -> bool {
    let value = normalized_speech(value);
    [
        "don't",
        "do not",
        "not yet",
        "not now",
        "no thanks",
        "never mind",
        "nevermind",
        "cancel",
        "maybe",
        "let me think",
        "i'm not sure",
        "i am not sure",
    ]
    .iter()
    .any(|needle| value.contains(needle))
}

const DAY_WORDS: [&str; 9] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
    "today",
    "tomorrow",
];

pub(crate) fn is_conservative_agreement(value: &str) -> bool {
    if contains_negative(value) {
        return false;
    }
    let value = time_digits(&normalized_speech(value));

    let direct_booking_request = [
        "can i book",
        "could i book",
        "book me",
        "book an",
        "book a",
        "book one",
        "book us",
        "book it",
        "book that",
        "book my",
        "make a booking",
        "make an appointment",
        "schedule me",
        "schedule an",
        "put me down",
        "put me in",
        "get me in",
        "fit me in",
        "come in",
        "lock it in",
        "lock in",
        "pencil me in",
    ]
    .iter()
    .any(|needle| value.contains(needle));

    let affirmative = [
        "yes",
        "yep",
        "yeah",
        "please",
        "go ahead",
        "do that",
        "book it",
        "book me",
        "make the appointment",
        "that works",
        "sounds good",
        "i'll ",
        "i’ll ",
        "i will ",
        "put me down",
    ]
    .iter()
    .any(|needle| value == *needle || value.contains(needle));

    // Supplying a concrete slot in direct response to an appointment question
    // is itself agreement ("Wednesday at 10"), even without a redundant
    // "yes". Questions remain read-only availability exploration.
    let has_day = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
        "today",
        "tomorrow",
    ]
    .iter()
    .any(|day| value.contains(day));
    let concrete_slot = has_day && value.chars().any(|character| character.is_ascii_digit());

    // A concrete slot the caller PROPOSES is agreement even when phrased as a
    // polite question: "How about tomorrow at 10?" and "Could you do Thursday
    // at 2?" select a slot, they do not explore availability. Exploration
    // shapes ("Is Wednesday at 10 available?", "Do you have anything at 3?")
    // stay read-only because they match none of these openers.
    let slot_proposal = value.starts_with("how about")
        || value.starts_with("what about")
        || value.starts_with("can we do")
        || value.starts_with("could we do")
        || value.starts_with("can you do")
        || value.starts_with("could you do");

    // Punctuation in automatic transcripts is not guaranteed. A lexical
    // availability question is never treated as agreement merely because it
    // contains a weekday and a number. A direct booking request is different:
    // "Could you book me Wednesday at 10?" is itself explicit approval.
    (concrete_slot && (!looks_like_question(&value) || direct_booking_request || slot_proposal))
        || (affirmative
            && (!value.ends_with('?') || value.starts_with("yes") || value.starts_with("yeah")))
}

/// The day the caller chose in `agreement` against the request's `date`.
///
/// An explicit date must be the date. Of the days named (weekdays, today,
/// tomorrow), the LAST one is the caller's choice — as for the time below, a
/// caller revises and reschedules within one turn: "cancel the one on
/// Thursday at 2 and make it Friday at 10" chooses Friday. Two days offered as
/// alternatives ("Thursday or Friday") are no choice yet. Each refusal says
/// what to do next: the agent is given it as the tool's answer, and given a
/// bare "does not match" it stalled ("Let me get that in for you now.") and
/// booked nothing.
fn validate_spoken_date(agreement: &str, date: NaiveDate, today: NaiveDate) -> Result<(), String> {
    let selection = resolve(agreement, today);
    match selection {
        Selection::NoDate => Ok(()),
        said if said.may_be(date, today) => Ok(()),
        Selection::Day(day) | Selection::Weekday(day, _) => Err(format!(
            "{} is a {}, but the caller selected {}: ask which day they mean, then call this tool again",
            date, date.format("%A"), day.format("%A %-d %B %Y")
        )),
        Selection::Month(..) | Selection::Range(..) | Selection::Either(..) | Selection::Clarify => {
            let days = normalized_speech(agreement)
                .split(|c: char| !c.is_ascii_alphabetic())
                .filter(|word| DAY_WORDS.contains(word)).take(2).collect::<Vec<_>>().join(" or ");
            Err(format!(
                "the caller's date is invalid or unclear ({days}): ask which exact day and month, then call this tool again"
            ))
        }
    }
}

/// The last time `text` names: the hour, the minute, and its "am", "pm" or "o'clock".
///
/// The MOST RECENT spoken time wins: the consent window spans a few turns and
/// the caller may have revised ("at 9... actually around 10").
fn spoken_time(text: &str) -> Option<(u32, u32, Option<String>)> {
    static SPOKEN_TIME: OnceLock<Regex> = OnceLock::new();
    let regex = SPOKEN_TIME.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:(?:at|around|about)\s+([01]?\d|2[0-3])(?::([0-5]\d))?\s*(a\.?m\.?|p\.?m\.?|o['’]?clock)?|([01]?\d|2[0-3])(?::([0-5]\d))?\s*(a\.?m\.?|p\.?m\.?))\b",
        )
        .expect("fixed spoken-time regex")
    });
    let text = time_digits(text);
    let captures = regex.captures_iter(&text).last()?;
    let either = |a: usize, b: usize| captures.get(a).or_else(|| captures.get(b)).map(|m| m.as_str());
    Some((
        either(1, 4)?.parse().ok()?,
        either(2, 5).and_then(|minute| minute.parse().ok()).unwrap_or(0),
        either(3, 6).map(|suffix| suffix.to_ascii_lowercase().replace('.', "")),
    ))
}

fn validate_spoken_time(agreement: &str, time: NaiveTime) -> Result<(), String> {
    let Some((spoken_hour, spoken_minute, suffix)) = spoken_time(agreement) else {
        return Ok(());
    };
    let hour_matches = match suffix.as_deref() {
        Some("am") => time.hour() == spoken_hour % 12,
        Some("pm") => time.hour() == spoken_hour % 12 + 12,
        _ if spoken_hour > 12 => time.hour() == spoken_hour,
        _ => time.hour() % 12 == spoken_hour % 12,
    };
    if !hour_matches || time.minute() != spoken_minute {
        return Err("appointment time does not match the caller's selected time".into());
    }
    Ok(())
}

/// The agent read the exact slot back to the caller and the caller's next
/// final turn is a plain affirmation. The read-back turns come from the
/// plugin's own transcript of what the assistant SPOKE, so together with the
/// affirmation they are consent evidence even when the caller never repeated
/// the details themselves — live call 1ce475b2 (2026-07-21): "was that July
/// 30 at 3:00 PM?" — "Yeah." could never satisfy the quote fence, and the
/// recovery attempts died on a transcription mishear ("lawn mowing" heard as
/// "oral mount"). The read-back must positively name the service, the day
/// number and the hour, and must not contradict the requested slot.
fn readback_confirms(
    assistant_recent: &[String],
    service: &str,
    date: NaiveDate,
    time: NaiveTime,
    today: NaiveDate,
) -> bool {
    let service_tokens: Vec<String> = normalized_speech(service)
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| token.len() > 2)
        .map(str::to_string)
        .collect();
    let hour = time.hour();
    let hour_12 = if hour % 12 == 0 { 12 } else { hour % 12 };
    assistant_recent.iter().take(3).any(|turn| {
        let speech = time_digits(&normalized_speech(turn));
        let digit_runs: Vec<&str> = speech
            .split(|character: char| !character.is_ascii_digit())
            .filter(|run| !run.is_empty())
            .collect();
        let service_named = !service_tokens.is_empty()
            && service_tokens
                .iter()
                .all(|token| speech.contains(token.as_str()));
        let day_named = resolve(turn, today).day().is_some()
            || digit_runs.iter().any(|run| *run == date.day().to_string());
        let hour_named = digit_runs
            .iter()
            .any(|run| *run == hour.to_string() || *run == hour_12.to_string());
        service_named
            && day_named
            && hour_named
            && validate_spoken_date(&speech, date, today).is_ok()
            && validate_spoken_time(&speech, time).is_ok()
    })
}

/// Validate one fixed `request_appointment` tool invocation.
///
/// Compatibility shape without the assistant read-back evidence — the fence
/// then relies purely on the caller's own recent turns.
pub fn validate(
    arguments: &Value,
    call_id: &str,
    latest_caller_turn: Option<(u32, &str)>,
    caller_history: &[String],
    today: NaiveDate,
) -> Result<ValidatedAppointmentRequest, String> {
    validate_with_readback(
        arguments,
        call_id,
        latest_caller_turn,
        caller_history,
        &[],
        today,
    )
}

/// Validate one fixed `request_appointment` tool invocation.
///
/// `latest_caller_turn` and `caller_history` must come from final transcript
/// events owned by the plugin; `assistant_recent` is the plugin's transcript
/// of the assistant's most recent spoken turns (newest first) so a read-back
/// affirmed by the caller counts as consent. The provider-supplied
/// `agreementPhrase` is an exact quote used only as a fence; it is never
/// included in the durable event.
pub fn validate_with_readback(
    arguments: &Value,
    call_id: &str,
    latest_caller_turn: Option<(u32, &str)>,
    caller_history: &[String],
    assistant_recent: &[String],
    today: NaiveDate,
) -> Result<ValidatedAppointmentRequest, String> {
    validate_transcript(
        arguments, call_id, latest_caller_turn, caller_history, assistant_recent, today, false,
    )
}

/// The live booking channel has a stronger source of explicit intent than a
/// prior mention of "appointment". A caller can ask only about availability,
/// hear the exact checked service offered and then explicitly accept that offer.
/// Never derive this flag from provider arguments or a partial transcript.
pub(crate) fn validate_transcript(
    arguments: &Value,
    call_id: &str,
    latest_caller_turn: Option<(u32, &str)>,
    caller_history: &[String],
    assistant_recent: &[String],
    today: NaiveDate,
    accepted_live_offer: bool,
) -> Result<ValidatedAppointmentRequest, String> {
    if call_id.is_empty() || call_id.len() > 256 || call_id.chars().any(char::is_control) {
        return Err("the trusted call identity is invalid".into());
    }
    let object = arguments
        .as_object()
        .ok_or_else(|| "appointment request arguments must be an object".to_string())?;
    const KEYS: [&str; 5] = ["callerName", "service", "date", "time", "agreementPhrase"];
    if object.len() != KEYS.len() || !KEYS.iter().all(|key| object.contains_key(*key)) {
        // Said field by field: OAIY passes on what its model wrote, and a model
        // told only that something is wrong guesses at what (a `phone` or a
        // `status` it added, a field it left out) and asks the caller again.
        let missing: Vec<&str> = KEYS.iter().copied().filter(|key| !object.contains_key(*key)).collect();
        let mut unsupported: Vec<String> = object
            .keys()
            .filter(|key| !KEYS.contains(&key.as_str()))
            .take(5)
            .map(|key| key.chars().take(40).filter(|c| !c.is_control()).collect())
            .collect();
        unsupported.sort();
        let mut wrong = Vec::new();
        if !missing.is_empty() {
            wrong.push(format!("missing {}", missing.join(", ")));
        }
        if !unsupported.is_empty() {
            wrong.push(format!("not supported: {}", unsupported.join(", ")));
        }
        return Err(format!(
            "appointment request must have exactly callerName, service, date, time and agreementPhrase ({}): call this tool again with those five alone",
            wrong.join("; ")
        ));
    }

    let caller_name = bounded_plain(object.get("callerName"), "caller name", 120)?;
    let caller_name_kind = normalized_speech(&caller_name);
    if matches!(
        caller_name_kind.as_str(),
        "unknown" | "caller" | "n/a" | "na"
    ) {
        return Err("a real caller name is required".into());
    }
    let service = bounded_plain(object.get("service"), "service", 160)?;
    // Read with room to spare, so that "10:00 AM" or "20 July 2026" is told
    // the form a date and a time take, not only that it is invalid; what is
    // kept is the parsed value in that form.
    let date = bounded_plain(object.get("date"), "date", 40)?;
    let time = bounded_plain(object.get("time"), "time", 40)?;
    let agreement = bounded_plain(object.get("agreementPhrase"), "agreement phrase", 500)?;

    let parsed_date = NaiveDate::parse_from_str(&date, "%Y-%m-%d")
        .map_err(|_| "date must be a real YYYY-MM-DD date".to_string())?;
    if parsed_date.to_string() != date {
        return Err("date must be a real YYYY-MM-DD date".into());
    }
    if parsed_date < today || parsed_date > today + Duration::days(730) {
        return Err("appointment date must be within the next two years".into());
    }
    let parsed_time = NaiveTime::parse_from_str(&time, "%H:%M")
        .map_err(|_| "time must be a real 24-hour HH:MM time".to_string())?;
    let date = parsed_date.format("%Y-%m-%d").to_string();
    let time = parsed_time.format("%H:%M").to_string();

    let (agreement_turn, latest_text) =
        latest_caller_turn.ok_or_else(|| "no final caller agreement is available".to_string())?;
    // Consent evidence spans the last few caller turns: real callers split a
    // booking across quick fragments ("book a gardening appointment for
    // Thursday" ... "Susan, and around 10 a.m."), and the provider may quote
    // any of them. All turns here come from the trusted final transcripts.
    // Five turns, not three (live call 1ce475b2): the service is often named
    // once when the booking starts and has scrolled past a 3-turn window by
    // the time the date/time/confirmation fragments finish.
    let mut recent_newest_first: Vec<&str> = vec![latest_text];
    for turn in caller_history {
        if recent_newest_first.len() >= 5 {
            break;
        }
        if turn != latest_text {
            recent_newest_first.push(turn.as_str());
        }
    }
    let joined_chronological = recent_newest_first
        .iter()
        .rev()
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    let quote_matches = recent_newest_first
        .iter()
        .any(|turn| agreement_matches_latest(&agreement, turn))
        || agreement_matches_latest(&agreement, &joined_chronological);
    let readback_affirmed = is_conservative_agreement(latest_text)
        && readback_confirms(assistant_recent, &service, parsed_date, parsed_time, today);
    if !quote_matches && !readback_affirmed {
        return Err(
            "the agreement phrase is not what the caller said: ask them to confirm in one short question (never to repeat exact words), then call this tool again quoting their answer".into(),
        );
    }
    // The caller's consent: either the latest turn is itself a clear
    // agreement, or it is a plain detail turn (names a time/date, no question,
    // no refusal) completing an explicit booking request made moments before.
    // The live app has already matched the entire answer against a short
    // list of positive responses to an exact spoken offer (e.g. "lock it in").
    let latest_is_agreement = accepted_live_offer || is_conservative_agreement(latest_text);
    let latest_normalized = normalized_speech(latest_text);
    let latest_is_detail = !looks_like_question(latest_text)
        && !contains_negative(latest_text)
        && (latest_normalized
            .chars()
            .any(|character| character.is_ascii_digit())
            || resolve(latest_text, today).day().is_some());
    let booking_request_nearby = recent_newest_first.iter().any(|turn| {
        asks_for_slot(turn, today)
            || (contains_explicit_appointment_intent(turn)
                && !looks_like_question(turn)
                && !contains_negative(turn))
    });
    if !(latest_is_agreement || (latest_is_detail && booking_request_nearby)) {
        return Err(
            "the caller has not clearly agreed to this time yet: ask them to confirm it in one short question, then call this tool again".into(),
        );
    }
    // A newer date-bearing turn supersedes an earlier selection. Keep multiple
    // choices within that turn conservative, so "Thursday or Friday" needs clarification.
    // ("Wednesday at ten?", then "no, the thirteenth": the thirteenth is theirs too.)
    if let Some(selected) = recent_newest_first.iter().find(|turn| {
        resolve(turn, today) != Selection::NoDate
    }) {
        if put_right(recent_newest_first.iter().copied(), today) != Some(parsed_date) {
            validate_spoken_date(selected, parsed_date, today)?;
        }
    }
    validate_spoken_time(&joined_chronological, parsed_time)?;
    if !accepted_live_offer && !caller_history
        .iter()
        .any(|turn| contains_explicit_appointment_intent(turn))
    {
        return Err("the caller did not explicitly request an appointment".into());
    }

    let identity = format!(
        "{}\n{}\n{}\n{}\n{}",
        call_id,
        normalized_speech(&caller_name),
        normalized_speech(&service),
        date,
        time
    );
    let digest: String = Sha256::digest(identity.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(ValidatedAppointmentRequest {
        request_id: format!("appt_{}", &digest[..32]),
        caller_name,
        service,
        date,
        time,
        agreement_turn,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn latest_date_correction_and_bare_time_are_grounded() {
        let latest = "Yes please, Friday 2pm instead.";
        let mut request = json!({"callerName":"Alex","service":"Gardening","date":"2026-07-24","time":"14:00","agreementPhrase":latest});
        let history = vec![latest.into(), "Book a gardening appointment Thursday at 10am.".into()];
        assert!(validate(&request, "call_correction", Some((3, latest)), &history, day()).is_ok());
        request["date"] = json!("2026-07-23");
        assert!(validate(&request, "call_correction", Some((3, latest)), &history, day()).is_err());
        request["date"] = json!("2026-07-24");
        request["time"] = json!("15:00");
        assert!(validate(&request, "call_correction", Some((3, latest)), &history, day()).is_err());
    }

    #[test]
    fn a_day_of_the_month_or_a_weekday_beyond_this_week_is_the_day_they_said() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(); // a Thursday
        let date = |s: &str| s.parse::<NaiveDate>().unwrap();
        for (said, booked) in [
            ("Wednesday the thirteenth, please", "2027-01-13"),
            ("Wednesday week at ten", "2027-01-13"),
            ("Thursday at nine", "2027-01-07"),
            ("Thursday at nine", "2026-12-31"),
            ("next Friday at nine", "2027-01-08"),
        ] {
            assert_eq!(validate_spoken_date(said, date(booked), today), Ok(()), "{said}");
        }
        for (said, booked) in [
            ("Wednesday the thirteenth, please", "2027-01-06"),
            ("Wednesday week at ten", "2027-01-06"),
            ("Wednesday morning, about seven", "2027-01-07"),
            ("Wednesday the seventh", "2027-01-07"),
            ("Wednesday at ten", "2027-01-13"),
            ("today at nine", "2027-01-07"),
        ] {
            assert!(validate_spoken_date(said, date(booked), today).is_err(), "{said}");
        }
    }

    #[test]
    fn explicit_date_must_match_and_two_choices_need_clarification() {
        let mut request = json!({"callerName":"Alex","service":"Gardening","date":"2026-09-12","time":"14:00","agreementPhrase":"Please book September 15 at 2pm."});
        let latest = "Please book September 15 at 2pm.";
        let today = chrono::NaiveDate::from_ymd_opt(2026,9,12).unwrap();
        let history = vec![latest.into(), "I want an appointment for gardening.".into()];
        assert!(validate(&request, "call_date", Some((3, latest)), &history, today).is_err());
        request["date"] = json!("2026-09-15");
        assert!(validate(&request, "call_date", Some((3, latest)), &history, today).is_ok());
        assert!(validate_spoken_date("Thursday or Friday please", day(), day()).is_err());
    }

    #[test]
    fn invalid_correction_blocks_the_old_day_and_a_weekday_can_label_an_explicit_date() {
        let caller = "Please book September 15th 2026 at 2pm.";
        let mut args = json!({"callerName":"Alex","service":"Gardening","date":"2026-09-15",
            "time":"14:00","agreementPhrase":caller});
        let history = [caller.to_string()];
        assert!(validate_spoken_date("Tuesday the fifteenth of September 2026",
            NaiveDate::from_ymd_opt(2026, 9, 15).unwrap(), day()).is_ok());
        for correction in ["Actually September 31 at 2pm.", "September 15 or September 20?",
            "Make it September 15th 2027 at 2pm."] {
            let history = [correction.to_string(), caller.to_string()];
            assert!(validate(&args, "call_date", Some((3, "Yes please.")), &history, day()).is_err());
        }
        args["date"] = json!("2026-9-15");
        assert!(validate(&args, "call_date", Some((1, caller)), &history, day()).is_err());
    }

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 7, 20).unwrap()
    }

    /// Review 2026-10: "Thursday" matched a Thursday a month or a year out.
    /// It is the coming one; "next Thursday" may be the one after.
    #[test]
    fn a_bare_weekday_is_the_coming_one() {
        let monday = day(); // Monday 20 July 2026
        let thursday = NaiveDate::from_ymd_opt(2026, 7, 23).unwrap();
        assert!(validate_spoken_date("Thursday at 10", thursday, monday).is_ok());
        let week_on = thursday + Duration::days(7);
        let far = validate_spoken_date("Thursday at 10", week_on, monday).unwrap_err();
        assert!(far.contains("Thursday 23 July"), "{far}");
        assert!(validate_spoken_date("Thursday at 10", thursday + Duration::days(364), monday).is_err());
        assert!(validate_spoken_date("next Thursday at 10", week_on, monday).is_ok());
        assert!(validate_spoken_date("next Thursday at 10", thursday, monday).is_ok());
        assert!(validate_spoken_date("next Thursday", week_on + Duration::days(7), monday).is_err());
        // Today's weekday is today, or a week on, which people mean by it more often. Which one is read back to them.
        assert!(validate_spoken_date("Monday at 4pm", monday, monday).is_ok());
        assert!(validate_spoken_date("Monday at 4pm", monday + Duration::days(7), monday).is_ok());
        assert!(validate_spoken_date("Monday at 4pm", monday + Duration::days(14), monday).is_err());
        assert!(validate_spoken_date("today at 4pm", monday + Duration::days(7), monday).is_err());
    }

    fn sam_request() -> Value {
        json!({
            "callerName": "Sam",
            "service": "Lawn mowing",
            "date": "2026-07-22",
            "time": "10:00",
            "agreementPhrase": "I'll be Wednesday at 10 o'clock."
        })
    }

    #[test]
    fn exact_live_call_language_is_a_bounded_request() {
        let request = validate(
            &sam_request(),
            "call_5685374790b241a1a48dd8549c0c6a4c",
            Some((6, "I'll be Wednesday at 10 o'clock.")),
            &[
                "Hi, I'd like to make an appointment, please.".into(),
                "Lawn mowing, my name is Sam as well.".into(),
                "I'll be Wednesday at 10 o'clock.".into(),
            ],
            day(),
        )
        .unwrap();
        assert_eq!(request.caller_name, "Sam");
        assert_eq!(request.date, "2026-07-22");
        assert_eq!(request.time, "10:00");
        assert_eq!(request.agreement_turn, 6);
        assert!(request.request_id.starts_with("appt_"));
        assert_eq!(request.request_id.len(), 37);
    }

    #[test]
    fn a_reschedule_that_names_the_old_day_books_the_new_one() {
        // A live call (Sun 11 Oct 2026): the caller cancels Thursday's and asks for Friday at 10 in one turn, then
        // agrees. Two weekdays in that turn read as "Thursday or Friday" and the booking was refused.
        let sunday = NaiveDate::from_ymd_opt(2026, 10, 11).unwrap();
        let request = json!({"callerName": "Sam", "service": "Lawn mowing", "date": "2026-10-16", "time": "10:00", "agreementPhrase": "Yes, please, that'd be great actually."});
        let history = [
            "Hi, I'd like to make a lawn mowing appointment, please.".to_string(),
            "Actually, I'd like to cancel my other appointment, which was on the Thursday at 2pm and make it a Friday at 10am.".to_string(),
            "Yes, please, that'd be great actually.".to_string(),
        ];
        let booked = validate(&request, "call_c6c658180f8b488cb99e64ca8e3f67f7", Some((3, "Yes, please, that'd be great actually.")), &history, sunday).unwrap();
        assert_eq!((booked.date.as_str(), booked.time.as_str()), ("2026-10-16", "10:00"));
        // the day they named last is their choice; days offered as alternatives are not, and the refusal says what to do
        assert!(validate_spoken_date("not Thursday, Friday please", NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(), sunday).is_ok());
        let offered = validate_spoken_date("Thursday or Friday please", NaiveDate::from_ymd_opt(2026, 10, 16).unwrap(), sunday).unwrap_err();
        assert!(offered.contains("thursday or friday") && offered.contains("call this tool again"), "{offered}");
        let wrong = validate_spoken_date("Friday at 10 please", NaiveDate::from_ymd_opt(2026, 10, 15).unwrap(), sunday).unwrap_err();
        assert!(wrong.contains("is a Thursday") && wrong.contains("call this tool again"), "{wrong}");
        assert!(validate_spoken_date("tomorrow at 9", NaiveDate::from_ymd_opt(2026, 10, 12).unwrap(), sunday).is_ok());
    }

    #[test]
    fn stable_business_identity_dedupes_provider_retries() {
        let first = validate(
            &sam_request(),
            "call_one",
            Some((6, "I'll be Wednesday at 10 o'clock.")),
            &["Please make an appointment.".into()],
            day(),
        )
        .unwrap();
        let second = validate(
            &sam_request(),
            "call_one",
            Some((9, "I'll be Wednesday at 10 o'clock.")),
            &["Please make an appointment.".into()],
            day(),
        )
        .unwrap();
        assert_eq!(first.request_id, second.request_id);
    }

    #[test]
    fn mismatch_uncertainty_and_missing_intent_fail_closed() {
        let mismatch = validate(
            &sam_request(),
            "call_one",
            Some((6, "Thursday would be better.")),
            &["Please make an appointment.".into()],
            day(),
        );
        assert!(mismatch.is_err());

        let mut uncertain = sam_request();
        uncertain["agreementPhrase"] = json!("Maybe Wednesday at 10.");
        assert!(validate(
            &uncertain,
            "call_one",
            Some((6, "Maybe Wednesday at 10.")),
            &["Please make an appointment.".into()],
            day(),
        )
        .is_err());

        assert!(validate(
            &sam_request(),
            "call_one",
            Some((6, "I'll be Wednesday at 10 o'clock.")),
            &["Is Wednesday at ten available?".into()],
            day(),
        )
        .is_err());

        let mut availability = sam_request();
        availability["agreementPhrase"] = json!("Is Wednesday at 10 available");
        assert!(validate(
            &availability,
            "call_one",
            Some((6, "Is Wednesday at 10 available")),
            &["Please make an appointment.".into()],
            day(),
        )
        .is_err());

        let mut direct_request = sam_request();
        direct_request["agreementPhrase"] = json!("Could you book me Wednesday at 10?");
        assert!(validate(
            &direct_request,
            "call_one",
            Some((6, "Could you book me Wednesday at 10?")),
            &["I'd like an appointment.".into()],
            day(),
        )
        .is_ok());
    }

    #[test]
    fn live_call_polite_question_bookings_are_accepted() {
        // call_051404a179974eb59f6685b0011db6aa turn 12: refused live with
        // "not a clear appointment agreement" before slot proposals counted.
        let tomorrow = json!({
            "callerName": "Sam",
            "service": "Lawn mowing",
            "date": "2026-07-21",
            "time": "10:00",
            "agreementPhrase": "How about tomorrow at 10 a.m.?"
        });
        let request = validate(
            &tomorrow,
            "call_051404a179974eb59f6685b0011db6aa",
            Some((12, "How about tomorrow at 10 a.m.?")),
            &["Hey, can you please check the appointments for me?".into()],
            day(),
        )
        .unwrap();
        assert_eq!(request.date, "2026-07-21");

        // Turn 14: "book one" was outside the needle list.
        let thursday = json!({
            "callerName": "Sam",
            "service": "Lawn mowing",
            "date": "2026-07-23",
            "time": "10:00",
            "agreementPhrase": "could you book one for Thursday then at 10 a.m.?"
        });
        validate(
            &thursday,
            "call_051404a179974eb59f6685b0011db6aa",
            Some((14, "could you book one for Thursday then at 10 a.m.?")),
            &["Hey, can you please check the appointments for me?".into()],
            day(),
        )
        .unwrap();
    }

    #[test]
    fn cross_transcriber_quote_divergence_is_tolerated_but_fabrication_is_not() {
        // The provider quotes its own hearing; the trusted transcript comes
        // from a different transcription model. Formatting must not refuse.
        let request = json!({
            "callerName": "Sam",
            "service": "Lawn mowing",
            "date": "2026-07-22",
            "time": "10:00",
            "agreementPhrase": "Yes, book it for Wednesday at 10am."
        });
        validate(
            &request,
            "call_one",
            Some((6, "Yes book it for Wednesday at ten a.m.")),
            &["I'd like an appointment.".into()],
            day(),
        )
        .unwrap();

        // A fragment of the turn is an acceptable quote.
        let fragment = json!({
            "callerName": "Sam",
            "service": "Lawn mowing",
            "date": "2026-07-22",
            "time": "10:00",
            "agreementPhrase": "book it for Wednesday at 10"
        });
        validate(
            &fragment,
            "call_one",
            Some((6, "Yes please, book it for Wednesday at 10.")),
            &["I'd like an appointment.".into()],
            day(),
        )
        .unwrap();

        // Words the caller never said still fail closed.
        let fabricated = json!({
            "callerName": "Sam",
            "service": "Lawn mowing",
            "date": "2026-07-22",
            "time": "10:00",
            "agreementPhrase": "Yes, book Wednesday at 10 for a full renovation quote."
        });
        assert!(validate(
            &fabricated,
            "call_one",
            Some((6, "Yes, book it for Wednesday at 10.")),
            &["I'd like an appointment.".into()],
            day(),
        )
        .is_err());
    }

    #[test]
    fn split_agreement_prefix_quote_is_accepted() {
        // Live Susan call: "Yes." (turn 6) then "Yes, that'd be good."
        // (turn 7) one second apart — the model quoted the first fragment
        // while the trusted latest turn carried the completed sentence.
        let request = json!({
            "callerName": "Susan",
            "service": "Gardening",
            "date": "2026-07-24",
            "time": "12:00",
            "agreementPhrase": "Yes."
        });
        validate(
            &request,
            "call_a635c87c5f1e46478250b0cda20d7124",
            Some((7, "Yes, that'd be good.")),
            &["I'd like to book a gardening appointment.".into()],
            day(),
        )
        .unwrap();

        // A quote that does not lead the turn still fails closed.
        let misleading = json!({
            "callerName": "Susan",
            "service": "Gardening",
            "date": "2026-07-24",
            "time": "12:00",
            "agreementPhrase": "good"
        });
        assert!(validate(
            &misleading,
            "call_one",
            Some((7, "Nothing good about Friday, cancel it all")),
            &["I'd like to book a gardening appointment.".into()],
            day(),
        )
        .is_err());
    }

    #[test]
    fn details_split_across_turns_complete_an_explicit_booking_request() {
        // Live Susan call 2: "I'd like to book a gardening appointment for
        // Thursday." then "Hello, this is" / "Susan, and around 10 a.m."
        // split across quick turns — the booking must assemble from the
        // recent window instead of demanding one perfect final sentence.
        let request = json!({
            "callerName": "Susan",
            "service": "Gardening",
            "date": "2026-07-23",
            "time": "10:00",
            "agreementPhrase": "Hello, this is Susan, and around 10 a.m."
        });
        let validated = validate(
            &request,
            "call_b76c4460a32e4312923f2ebf1954b4a5",
            Some((5, "Susan, and around 10 a.m.")),
            &[
                "Susan, and around 10 a.m.".into(),
                "Hello, this is".into(),
                "I'd like to book a gardening appointment for Thursday.".into(),
            ],
            day(),
        )
        .unwrap();
        assert_eq!(validated.date, "2026-07-23");
        assert_eq!(validated.time, "10:00");

        // A conflicting weekday in the window still fails closed.
        let mut wrong_day = request.clone();
        wrong_day["date"] = json!("2026-07-24");
        assert!(validate(
            &wrong_day,
            "call_one",
            Some((5, "Susan, and around 10 a.m.")),
            &[
                "Susan, and around 10 a.m.".into(),
                "I'd like to book a gardening appointment for Thursday.".into(),
            ],
            day(),
        )
        .is_err());

        // A conflicting spoken time in the window also fails closed.
        let mut wrong_time = request;
        wrong_time["time"] = json!("11:00");
        assert!(validate(
            &wrong_time,
            "call_one",
            Some((5, "Susan, and around 10 a.m.")),
            &[
                "Susan, and around 10 a.m.".into(),
                "I'd like to book a gardening appointment for Thursday.".into(),
            ],
            day(),
        )
        .is_err());
    }

    #[test]
    fn relative_day_phrases_validate_against_the_resolved_date() {
        // day() is Monday 2026-07-20: "this Thursday" resolves to 2026-07-23.
        let request = json!({
            "callerName": "Sam",
            "service": "Lawn mowing",
            "date": "2026-07-23",
            "time": "14:00",
            "agreementPhrase": "Yes, book me in for this Thursday at 2pm"
        });
        validate(
            &request,
            "call_one",
            Some((6, "Yes, book me in for this Thursday at 2pm")),
            &["I'd like an appointment.".into()],
            day(),
        )
        .unwrap();

        // The wrong weekday for the resolved date still fails closed.
        let mut wrong = json!({
            "callerName": "Sam",
            "service": "Lawn mowing",
            "date": "2026-07-24",
            "time": "14:00",
            "agreementPhrase": "Yes, book me in for this Thursday at 2pm"
        });
        assert!(validate(
            &wrong,
            "call_one",
            Some((6, "Yes, book me in for this Thursday at 2pm")),
            &["I'd like an appointment.".into()],
            day(),
        )
        .is_err());
        wrong["date"] = json!("2026-07-23");
        wrong["time"] = json!("15:00");
        assert!(validate(
            &wrong,
            "call_one",
            Some((6, "Yes, book me in for this Thursday at 2pm")),
            &["I'd like an appointment.".into()],
            day(),
        )
        .is_err());
    }

    #[test]
    fn availability_exploration_stays_read_only() {
        let exploration = json!({
            "callerName": "Sam",
            "service": "Lawn mowing",
            "date": "2026-07-22",
            "time": "10:00",
            "agreementPhrase": "Is Wednesday at 10 available?"
        });
        assert!(validate(
            &exploration,
            "call_one",
            Some((6, "Is Wednesday at 10 available?")),
            &["Please make an appointment.".into()],
            day(),
        )
        .is_err());

        let anything = json!({
            "callerName": "Sam",
            "service": "Lawn mowing",
            "date": "2026-07-22",
            "time": "10:00",
            "agreementPhrase": "Do you have anything Wednesday at 10?"
        });
        assert!(validate(
            &anything,
            "call_one",
            Some((6, "Do you have anything Wednesday at 10?")),
            &["Please make an appointment.".into()],
            day(),
        )
        .is_err());
    }

    #[test]
    fn invalid_or_remote_dates_and_extra_fields_are_rejected() {
        assert!(validate(
            &sam_request(),
            "",
            Some((6, "I'll be Wednesday at 10 o'clock.")),
            &["Please make an appointment.".into()],
            day(),
        )
        .is_err());

        for date in ["2026-02-30", "2026-07-19", "2029-01-01"] {
            let mut request = sam_request();
            request["date"] = json!(date);
            assert!(validate(
                &request,
                "call_one",
                Some((6, "I'll be Wednesday at 10 o'clock.")),
                &["Please make an appointment.".into()],
                day(),
            )
            .is_err());
        }

        let mut extra = sam_request();
        extra["status"] = json!("confirmed");
        assert!(validate(
            &extra,
            "call_one",
            Some((6, "I'll be Wednesday at 10 o'clock.")),
            &["Please make an appointment.".into()],
            day(),
        )
        .is_err());

        let mut wrong_weekday = sam_request();
        wrong_weekday["date"] = json!("2026-07-23");
        assert!(validate(
            &wrong_weekday,
            "call_one",
            Some((6, "I'll be Wednesday at 10 o'clock.")),
            &["Please make an appointment.".into()],
            day(),
        )
        .is_err());

        let mut wrong_time = sam_request();
        wrong_time["time"] = json!("11:00");
        assert!(validate(
            &wrong_time,
            "call_one",
            Some((6, "I'll be Wednesday at 10 o'clock.")),
            &["Please make an appointment.".into()],
            day(),
        )
        .is_err());
    }

    /// OAIY passes on the arguments its model wrote: a refusal of their shape
    /// names the fields, and a date or time in another form is told the form,
    /// so the model can put it right without asking the caller again.
    #[test]
    fn a_refused_shape_or_form_says_what_to_send() {
        let refusal = |request: &Value| {
            validate(
                request,
                "call_one",
                Some((6, "I'll be Wednesday at 10 o'clock.")),
                &["Please make an appointment.".into()],
                day(),
            )
            .unwrap_err()
        };
        let mut extra = sam_request();
        extra["phone"] = json!("0491 570 156");
        extra["status"] = json!("confirmed");
        let said = refusal(&extra);
        assert!(said.contains("not supported: phone, status"), "{said}");
        assert!(said.contains("callerName, service, date, time and agreementPhrase"), "{said}");
        assert!(!said.contains("0491"), "a value is never repeated: {said}");

        let mut missing = sam_request();
        missing.as_object_mut().unwrap().remove("agreementPhrase");
        let said = refusal(&missing);
        assert!(said.contains("missing agreementPhrase"), "{said}");
        assert!(!said.contains("not supported"), "{said}");

        let mut twelve_hour = sam_request();
        twelve_hour["time"] = json!("10:00 AM");
        assert_eq!(refusal(&twelve_hour), "time must be a real 24-hour HH:MM time");
        let mut spelled = sam_request();
        spelled["date"] = json!("Wednesday 22 July 2026");
        assert_eq!(refusal(&spelled), "date must be a real YYYY-MM-DD date");

        // A time is kept in one form, however the hour was written.
        let said = "Wednesday at 9 o'clock please.";
        let mut short_hour = sam_request();
        short_hour["time"] = json!("9:00");
        short_hour["agreementPhrase"] = json!(said);
        let mut padded = short_hour.clone();
        padded["time"] = json!("09:00");
        let heard = ["Please make an appointment Wednesday at 9 o'clock.".to_string()];
        let latest = Some((6, said));
        let short = validate(&short_hour, "call_one", latest, &heard, day());
        let full = validate(&padded, "call_one", latest, &heard, day()).expect("09:00 is booked");
        assert_eq!(full.time, "09:00");
        if let Ok(short) = short {
            assert_eq!((short.time.as_str(), short.request_id), ("09:00", full.request_id));
        }
    }

    #[test]
    fn a_readback_affirmed_by_the_caller_books_despite_a_transcription_mishear() {
        // Live call 1ce475b2 (2026-07-21): the caller's service words were
        // misheard ("lawn mowing" -> "oral mount") in every recent turn, but
        // the agent read the exact slot back and the caller said "Yeah.".
        let request = validate_with_readback(
            &json!({
                "callerName": "Sam",
                "service": "Lawn mowing",
                "date": "2026-07-30",
                "time": "15:00",
                "agreementPhrase": "Yes, book lawn mowing on July 30 at 3 PM."
            }),
            "call_1ce475b28b2b441fa00400639c783c40",
            Some((13, "Yeah.")),
            &[
                "Yeah.".into(),
                "Oral mount on July 30th, 3 p.m.".into(),
                "3 p.m.".into(),
                "Not the 23rd, the 30th.".into(),
                "Can you please book me an appointment for...".into(),
            ],
            &["Okay, so you want July 30 at 3:00 PM for lawn mowing. Was that right?".into()],
            NaiveDate::from_ymd_opt(2026, 7, 21).unwrap(),
        )
        .unwrap();
        assert_eq!(request.service, "Lawn mowing");
        assert_eq!(request.date, "2026-07-30");
    }

    #[test]
    fn an_affirmation_without_a_slot_readback_never_books() {
        assert!(validate_with_readback(
            &json!({
                "callerName": "Sam",
                "service": "Lawn mowing",
                "date": "2026-07-30",
                "time": "15:00",
                "agreementPhrase": "Yes, book lawn mowing on July 30 at 3 PM."
            }),
            "call_1ce475b28b2b441fa00400639c783c40",
            Some((13, "Yeah.")),
            &[
                "Yeah.".into(),
                "Oral mount on July 30th, 3 p.m.".into(),
                "Can you please book me an appointment for...".into(),
            ],
            &["Okay, let me get that request placed for you.".into()],
            NaiveDate::from_ymd_opt(2026, 7, 21).unwrap(),
        )
        .is_err());
    }

    #[test]
    fn a_readback_for_a_different_slot_never_books() {
        // The tool asks for 4 PM but the agent only ever read back 3 PM.
        assert!(validate_with_readback(
            &json!({
                "callerName": "Sam",
                "service": "Lawn mowing",
                "date": "2026-07-30",
                "time": "16:00",
                "agreementPhrase": "Yes, book lawn mowing on July 30 at 4 PM."
            }),
            "call_1ce475b28b2b441fa00400639c783c40",
            Some((13, "Yeah.")),
            &[
                "Yeah.".into(),
                "Can you please book me an appointment for...".into(),
            ],
            &["Okay, so you want July 30 at 3:00 PM for lawn mowing. Was that right?".into()],
            NaiveDate::from_ymd_opt(2026, 7, 21).unwrap(),
        )
        .is_err());
    }

    #[test]
    fn the_service_turn_four_back_is_still_quotable() {
        // The widened five-turn window: the booking request that names the
        // service often scrolls past three turns of date/time fragments.
        let request = validate(
            &json!({
                "callerName": "Sam",
                "service": "Lawn mowing",
                "date": "2026-07-30",
                "time": "15:00",
                "agreementPhrase": "Book me a lawn mowing appointment please."
            }),
            "call_1ce475b28b2b441fa00400639c783c40",
            Some((13, "Yeah.")),
            &[
                "Yeah.".into(),
                "3 p.m.".into(),
                "The 30th.".into(),
                "Book me a lawn mowing appointment please.".into(),
            ],
            NaiveDate::from_ymd_opt(2026, 7, 21).unwrap(),
        )
        .unwrap();
        assert_eq!(request.time, "15:00");
    }

    /// A call of 30 December 2026, a Wednesday: the caller asked for the Wednesday of the week after, and said so in every
    /// way there is. Each request for it was refused, because "Wednesday" was today. (Each `caller` line with the quote the
    /// agent gave for it; what the agent had said by then.)
    fn next_week_wednesday(caller: &[&str], quote: &str, date: &str, time: &str) -> Result<ValidatedAppointmentRequest, String> {
        let said = [
            "Wednesday January sixth is free all day, any time from eight in the morning to four in the afternoon. Would you like to book for then?",
            "I need you to confirm the time first. Would one pm on Wednesday January sixth work for you?",
            "Okay, Wednesday January sixth. Would one pm that day work for you?",
        ];
        let newest_first = |turns: &[&str]| turns.iter().rev().map(|turn| turn.to_string()).collect::<Vec<_>>();
        validate_with_readback(
            &json!({"callerName": "Pat", "service": "Lawn mowing", "date": date, "time": time, "agreementPhrase": quote}),
            "call_wednesday",
            Some((caller.len() as u32, caller[caller.len() - 1])),
            &newest_first(caller),
            &newest_first(&said[..(caller.len() / 2).min(3)]),
            NaiveDate::from_ymd_opt(2026, 12, 30).unwrap(),
        )
    }

    /// Sentences a second reader tried on the first go at "Wednesday the thirteenth", which took any "the thirteenth" for
    /// the day chosen and refused bookings that had gone through before.
    #[test]
    fn a_day_of_the_month_alone_never_overrules_and_only_puts_right() {
        let request = |caller: &[&str], today: &str, date: &str| {
            let newest_first = caller.iter().rev().map(|turn| turn.to_string()).collect::<Vec<_>>();
            validate(
                &json!({"callerName": "Pat", "service": "Lawn mowing", "date": date, "time": "10:00", "agreementPhrase": newest_first[0]}),
                "call_alone", Some((caller.len() as u32, caller[caller.len() - 1])), &newest_first, today.parse().unwrap(),
            )
        };
        for (caller, date) in [
            (&["Can I book the fourth at ten?", "No, the second at ten please."][..], "2027-01-02"),
            (&["Can I book the fourth at ten? No, sorry, the third at ten please."], "2027-01-03"),
            (&["Can I book Wednesday at ten? I'm away from the 15th.", "Yes please."], "2027-01-06"),
            (&["Can I book something in March?", "The thirteenth at ten please."], "2027-03-13"),
            (&["Can I book the 10th of March at ten?", "No, the thirteenth at ten please."], "2027-03-13"),
            (&["Can I book something in March 2027?", "The thirteenth at ten please."], "2027-03-13"),
            (&["Can I book next Friday, the 8th of January 2027 at ten please."], "2027-01-08"),
            (&["Can I book Wednesday at ten? No, sorry, the thirteenth."], "2027-01-13"),
            (&["Can I book the 6th or 7th at ten please."], "2027-01-07"),
            (&["Can I book Monday, the first session you have at ten please."], "2027-01-04"),
            (&["I'd like to book an appointment for Wednesday at ten.", "Yes, Wednesday the sixth at ten, not the thirteenth."], "2027-01-06"),
            (&["I'd like to book an appointment for Wednesday the thirteenth at ten."], "2027-01-13"),
            (&["I'd like to book an appointment for Wednesday at ten.", "No, the thirteenth please."], "2027-01-13"),
            (&["I'd like to book an appointment for Wednesday at ten.", "No, the thirteenth please.", "Sorry, the fourteenth please."], "2027-01-14"),
            (&["I'd like to book an appointment for the 13th at ten.", "Actually, Wednesday at ten please."], "2027-01-06"),
        ] {
            let booked = request(caller, "2026-12-31", date);
            assert!(booked.is_ok(), "{caller:?} {date}: {booked:?}");
        }
        for (caller, today, date) in [
            (&["Can I book Monday, the first session you have at ten please."][..], "2026-12-31", "2027-02-01"),
            (&["I'd like to book an appointment for Wednesday at ten.", "Yes, Wednesday the sixth at ten, not the thirteenth."], "2026-12-31", "2027-01-13"),
            (&["I'd like to book an appointment for Wednesday the thirteenth at ten."], "2026-12-31", "2027-01-06"),
            (&["I'd like to book an appointment for Wednesday at ten.", "I'm away after the thirteenth, yes please."], "2026-12-31", "2027-01-13"),
            (&["I'd like to book an appointment for Wednesday at ten.", "No, the thirteenth please.", "Sorry, the fourteenth please."], "2026-12-31", "2027-01-13"),
            (&["I'd like to book an appointment for the 13th at ten.", "Actually, Wednesday at ten please."], "2026-12-31", "2027-01-13"),
            (&["Can I book Wednesday at ten please, but I can't do the thirteenth."], "2026-12-31", "2027-01-13"),
            (&["Can I book Wednesday at ten please, I'm away on the 15th."], "2026-12-31", "2027-01-15"),
            (&["Can I book Wednesday at ten?", "Yes please, the thirteenth is no good."], "2026-12-31", "2027-01-13"),
            (&["Can I book Wednesday at ten?", "No, the thirteenth.", "Sorry, I can't do the thirteenth, yes to ten."], "2026-12-31", "2027-01-13"),
            (&["Can I book the 10th of March at ten?", "Yes, the tenth at ten please."], "2026-12-31", "2027-01-10"),
            (&["Can I book Thursday or Friday at ten?", "The second please."], "2026-12-31", "2027-01-02"),
            (&["Can I book Wednesday at ten? Wednesday's no good for me, why not Friday at ten?", "Yes please."], "2026-12-31", "2027-01-06"),
            (&["Can I book next Friday the 2nd of April at ten please."], "2027-03-22", "2027-03-26"),
            // "Tuesday the 13th" misheard: not booked a month late, on the thirteenth that is a Thursday.
            (&["I'd like to book an appointment for Thursday the 13th at ten."], "2027-04-05", "2027-05-13"),
        ] {
            let booked = request(caller, today, date);
            let why = booked.expect_err(&format!("{caller:?} {date}"));
            assert!(why.contains("but the caller selected") || why.contains("invalid or unclear"), "{caller:?} {date}: {why}");
        }
    }

    const AS_SAID: [&str; 9] = [
        "Hi, I'd like to make an appointment please.",
        "Um, next Wednesday probably.",
        "Not this Wednesday, I meant next week Wednesday.",
        "Yes please. Can I book for one PM on, um, next, um, week on the Wednesday, which is on the sixth of January?",
        "Yes, one PM, that's perfect.",
        "Wednesday, January the sixth.",
        "Yes.",
        "Keep them for January the sixth.",
        "Yes.",
    ];

    #[test]
    fn a_wednesday_next_week_is_booked_on_a_wednesday() {
        for (turns, quote) in [
            (2, "next Wednesday probably"),
            (3, "next week Wednesday"),
            (4, "Yes please. Can I book for one pm next week on Wednesday the sixth of January"),
            (5, "Yes, one pm, that's perfect"),
            (6, "Wednesday, January the sixth"),
            (7, "yes"),
            (9, "yes"),
        ] {
            let booked = next_week_wednesday(&AS_SAID[..turns], quote, "2027-01-06", "13:00");
            assert!(booked.is_ok(), "{turns} {quote}: {booked:?}");
        }
        // As a small speech model wrote the same call down.
        let misheard = [
            "hi i'd like to make an appointment please",
            "our next wednesday probably",
            "not",
            "for next wednesday met next week wednesday",
            "yes please can i look for one p m on um next um week on the wednesday fs on the sixth january day",
            "yes one thing that's perfect",
            "weds th generate the sixth",
            "yes",
            "keep them for generate the six",
            "yes",
        ];
        for (turns, quote) in [
            (6, "yes one pm that's perfect"),
            (8, "yes"),
            (10, "yes"),
        ] {
            let booked = next_week_wednesday(&misheard[..turns], quote, "2027-01-06", "13:00");
            assert!(booked.is_ok(), "{turns} {quote}: {booked:?}");
        }
    }

    #[test]
    fn a_day_or_a_time_the_caller_did_not_say_is_still_refused() {
        for (turns, date, time) in [
            // today, the day after, and the Wednesday after next
            (4, "2026-12-30", "13:00"),
            (5, "2027-01-07", "13:00"),
            (9, "2027-01-13", "13:00"),
            // "one PM", in words
            (4, "2027-01-06", "14:00"),
            (5, "2027-01-06", "01:00"),
            (9, "2027-01-06", "13:30"),
        ] {
            let booked = next_week_wednesday(&AS_SAID[..turns], AS_SAID[turns - 1], date, time);
            assert!(booked.is_err(), "{turns} {date} {time}: {booked:?}");
        }
        // A quote of words nobody said, where the caller's own name no slot; and a question that names none.
        let vague = ["I'd like to make an appointment please.", "Yes, that would be lovely."];
        assert!(next_week_wednesday(&vague, "Wednesday the sixth at one pm", "2027-01-06", "13:00").is_err());
        let asking = ["Can I book online?", "Wednesday, January the sixth."];
        assert!(next_week_wednesday(&asking, asking[1], "2027-01-06", "13:00").is_err());
    }

    #[test]
    fn a_time_is_read_in_words_as_in_digits() {
        for (said, time) in [
            ("Yes, one PM.", Some((1, 0, Some("pm")))),
            ("one p m on wednesday", Some((1, 0, Some("pm")))),
            ("Could we say two thirty p.m.?", Some((2, 30, Some("pm")))),
            ("at eleven o'clock then", Some((11, 0, Some("o'clock")))),
            ("tomorrow at ten.", Some((10, 0, None))),
            ("at 9 am, no, at half past ten am", Some((10, 30, Some("am")))),
            ("Could you do Tuesday the twelfth at half past three instead?", Some((3, 30, None))),
            ("quarter to one", Some((12, 45, None))),
            ("quarter past 4 pm", Some((4, 15, Some("pm")))),
            ("at 14:30", Some((14, 30, None))),
            ("two and a half hours", None),
            ("at one point I had two dogs", None),
            ("I have one more question about two hedges", None),
            ("My number is 0491 570 156", None),
        ] {
            let read = spoken_time(said);
            assert_eq!(read.as_ref().map(|(h, m, half)| (*h, *m, half.as_deref())), time, "{said}");
        }
    }
}
