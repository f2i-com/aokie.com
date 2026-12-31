//! Resolve caller dates against one local calendar day. "No date" and
//! "unclear date" are deliberately distinct: a bad correction must supersede
//! an earlier date rather than silently authorising it.
use chrono::{Datelike, Days, NaiveDate, Weekday};
use regex::{Captures, Regex};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Selection {
    NoDate,
    Day(NaiveDate),
    Weekday(NaiveDate, bool), // nearest occurrence, with an explicit "next"
    Month(i32, u32),
    Range(NaiveDate, NaiveDate),
    /// Two days they would take ("Thursday or Friday"): both may be looked up, and neither booked until they say which.
    Either(NaiveDate, NaiveDate),
    Clarify,
}

impl Selection {
    pub(crate) fn day(self) -> Option<NaiveDate> {
        match self {
            Self::Day(day) | Self::Weekday(day, _) => Some(day),
            _ => None,
        }
    }

    /// Whether these words may mean `date`. "Next Thursday" may be the one after the coming one, and "Thursday" said on a
    /// Thursday is seldom today, which is called that.
    pub(crate) fn may_be(self, date: NaiveDate, today: NaiveDate) -> bool {
        match self {
            Self::Day(day) => day == date,
            Self::Weekday(day, next) => {
                let week_on = day.checked_add_days(Days::new(7)) == Some(date) && (date - today).num_days() <= 13;
                day == date || ((next || day == today) && week_on)
            }
            _ => false,
        }
    }
}

const MONTH: &str = r"jan(?:uary)?|feb(?:ruary)?|mar(?:ch)?|apr(?:il)?|may|jun(?:e)?|jul(?:y)?|aug(?:ust)?|sept?(?:ember)?|oct(?:ober)?|nov(?:ember)?|dec(?:ember)?";
const WEEKDAY: &str = r"monday|tuesday|wednesday|thursday|friday|saturday|sunday";
#[rustfmt::skip]
const ORDINALS: [&str; 31] = [
    "first", "second", "third", "fourth", "fifth", "sixth",
    "seventh", "eighth", "ninth", "tenth", "eleventh", "twelfth",
    "thirteenth", "fourteenth", "fifteenth", "sixteenth", "seventeenth", "eighteenth",
    "nineteenth", "twentieth", "twenty first", "twenty second", "twenty third", "twenty fourth",
    "twenty fifth", "twenty sixth", "twenty seventh", "twenty eighth", "twenty ninth", "thirtieth",
    "thirty first",
];
#[rustfmt::skip]
const NUMBERS: [&str; 31] = [
    "one", "two", "three", "four", "five", "six",
    "seven", "eight", "nine", "ten", "eleven", "twelve",
    "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen",
    "nineteen", "twenty", "twenty one", "twenty two", "twenty three", "twenty four",
    "twenty five", "twenty six", "twenty seven", "twenty eight", "twenty nine", "thirty",
    "thirty one",
];

fn calendar_words() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Longest first so "twenty one" isn't consumed as "twenty".
        let words = ORDINALS
            .iter()
            .chain(NUMBERS.iter().rev())
            .copied()
            .collect::<Vec<_>>()
            .join("|")
            .replace(' ', r"[-\s]+");
        let ordinals = ORDINALS.iter().rev().copied().collect::<Vec<_>>().join("|").replace(' ', r"[-\s]+");
        let number = format!(r"[0-9]{{1,2}}(?:st|nd|rd|th)?|{words}");
        let year = format!(r"[0-9]{{4}}|(?:twenty|two\s+thousand(?:\s+and)?)\s+(?:{words})");
        Regex::new(&format!(
            r"(?ix)\b(?:
            (?:(?:(?:next|this)\s+)?(?P<label>{WEEKDAY}),?\s+)?(?:the\s+)?
            (?:
                (?P<iso>[0-9]{{4}}[-/][0-9/-]+)
              | (?P<ambiguous>[0-9]{{1,2}}/[0-9]{{1,2}}(?:/[0-9]{{2,4}})?)
              | (?:
                    (?P<m1>{MONTH})\.?\s+(?:the\s+)?(?P<d1>{number})
                  | (?P<d2>{number})\s+(?:of\s+)?(?P<m2>{MONTH})
                )(?:,?\s+(?P<year>{year}))?
            )
          | (?P<month>{MONTH})\.?\s+(?P<month_year>{year})
          | (?P<week_from>(?:a|one)\s+week\s+from\s+)?(?P<relative>day\s+after\s+tomorrow|tomorrow|today)
          | in\s+(?P<ahead>[0-9]+|{words})\s+days?
          | (?:a|one)\s+week\s+(?:from|after)\s+(?:this\s+)?(?P<week_after>{WEEKDAY})
          | (?P<weekday_week>{WEEKDAY})\s+week
          | (?:(?P<nth_next>next)\s+|this\s+)?(?P<nth_label>{WEEKDAY}),?\s+(?:(?:the\s+)?(?P<nth_digits>[0-9]{{1,2}})(?:st|nd|rd|th)|the\s+(?P<nth_word>{ordinals}))
          | (?P<week_prefix>next\s+week\s+(?:on\s+)?)?(?P<next>next\s+)?(?P<weekday>{WEEKDAY})(?P<week_suffix>\s+(?:of\s+)?next\s+week)?
          | (?P<next_week>next\s+week)
        )\b"
        ))
        .expect("calendar words")
    })
}

fn number(raw: &str) -> Option<u32> {
    let text = raw
        .replace('-', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    text.trim_end_matches(|c: char| c.is_ascii_alphabetic())
        .parse()
        .ok()
        .or_else(|| {
            [ORDINALS, NUMBERS].iter().find_map(|names| {
                names
                    .iter()
                    .position(|name| *name == text)
                    .map(|i| i as u32 + 1)
            })
        })
}

fn spoken_year(raw: &str) -> Option<i32> {
    if let Ok(value) = raw.parse::<i32>() {
        return (value > 0).then_some(value);
    }
    // Accept both "twenty twenty-seven" and "two thousand and twenty seven".
    let tail = raw
        .split_whitespace()
        .skip(1)
        .skip_while(|word| matches!(*word, "thousand" | "and"))
        .collect::<Vec<_>>()
        .join(" ");
    Some(2000 + number(&tail)? as i32)
}

fn month(raw: &str) -> Option<u32> {
    Some(
        raw.get(..3)?
            .parse::<chrono::Month>()
            .ok()?
            .number_from_month(),
    )
}

/// The coming day with that number, today among them.
fn coming_nth(nth: u32, today: NaiveDate) -> Option<NaiveDate> {
    (0..62).filter_map(|n| today.checked_add_days(Days::new(n))).find(|d| d.day() == nth)
}

/// The coming day of that name, today among them unless it is the "next" one.
fn coming(weekday: &str, next: bool, today: NaiveDate) -> Option<Selection> {
    let mut gap = weekday.parse::<Weekday>().ok()?.days_since(today.weekday());
    if next && gap == 0 {
        gap = 7;
    }
    Some(Selection::Weekday(today.checked_add_days(Days::new(gap.into()))?, next))
}

fn resolve_one(c: &Captures<'_>, today: NaiveDate) -> Option<Selection> {
    let next_monday =
        || today.checked_add_days(Days::new(7 - today.weekday().num_days_from_monday() as u64));
    if c.name("next_week").is_some() {
        let monday = next_monday()?;
        return Some(Selection::Range(
            monday,
            monday.checked_add_days(Days::new(6))?,
        ));
    }
    // "Wednesday week", "a week from Wednesday": the one after the coming one.
    if let Some(word) = c.name("week_after").or(c.name("weekday_week")) {
        let gap = match word.as_str().parse::<Weekday>().ok()?.days_since(today.weekday()) {
            0 => 7,
            gap => gap,
        };
        return Some(Selection::Day(today.checked_add_days(Days::new((gap + 7).into()))?));
    }
    // "Wednesday the thirteenth", with no month: the coming one. Read as "Wednesday" alone, a right booking for the
    // thirteenth was refused as not the caller's day, and refused again once they had repeated it. Where the coming
    // one is another weekday they are asked: a "Tuesday" misheard as "Thursday" would fit a date a month later.
    if let Some(nth) = c.name("nth_digits").or(c.name("nth_word")) {
        let nth = number(nth.as_str())?;
        let label = c.name("nth_label")?.as_str().parse::<Weekday>().ok()?;
        return coming_nth(nth, today).filter(|d| d.weekday() == label).map(Selection::Day);
    }
    if let Some(word) = c.name("weekday") {
        let weekday = word.as_str().parse::<Weekday>().ok()?;
        if c.name("week_prefix").is_some() || c.name("week_suffix").is_some() {
            return Some(Selection::Day(next_monday()?.checked_add_days(
                Days::new(weekday.num_days_from_monday().into()),
            )?));
        }
        return coming(word.as_str(), c.name("next").is_some(), today);
    }
    if let Some(word) = c.name("month") {
        return Some(Selection::Month(
            spoken_year(&c["month_year"])?,
            month(word.as_str())?,
        ));
    }
    let day = if let Some(word) = c.name("relative") {
        let gap = match word.as_str() {
            "today" => 0,
            "tomorrow" => 1,
            _ => 2,
        };
        let week = if c.name("week_from").is_some() { 7 } else { 0 };
        today.checked_add_days(Days::new(gap + week))?
    } else if let Some(ahead) = c.name("ahead") {
        today.checked_add_days(Days::new(number(ahead.as_str())?.into()))?
    } else if let Some(iso) = c.name("iso") {
        let date = NaiveDate::parse_from_str(iso.as_str(), "%Y-%m-%d").ok()?;
        if date.year() < 1 || date.to_string() != iso.as_str() {
            return None;
        }
        date
    } else {
        let month = month(c.name("m1").or(c.name("m2"))?.as_str())?;
        let day = number(c.name("d1").or(c.name("d2"))?.as_str())?;
        if let Some(year) = c.name("year") {
            let year = spoken_year(year.as_str())?;
            NaiveDate::from_ymd_opt(year, month, day)?
        } else {
            // Eight years covers a leap day across a non-leap century.
            (0..=8)
                .filter_map(|n| NaiveDate::from_ymd_opt(today.year() + n, month, day))
                .find(|d| *d >= today)?
        }
    };
    if let Some(label) = c.name("label") {
        if label.as_str().parse::<Weekday>().ok()? != day.weekday() {
            return None;
        }
    }
    Some(Selection::Day(day))
}

/// Whether the ordinal after a weekday is its day of the month: not in "Wednesday, the first one you have".
fn is_day_of_month(c: &Captures<'_>, after: &str) -> bool {
    let Some(nth) = c.name("nth_word").or(c.name("nth_digits")) else { return true };
    let next = after.trim_start().split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("");
    if matches!(nth.as_str(), "first" | "second" | "third" | "1" | "2" | "3") {
        return matches!(
            next,
            "" | "at" | "around" | "about" | "after" | "before" | "from" | "for" | "please" | "then" | "instead" | "would" | "will" | "is" | "works"
                | "suits" | "sounds" | "if" | "or" | "and" | "to" | "in" | "morning" | "afternoon"
        );
    }
    !matches!(next, "one" | "thing" | "slot" | "spot" | "option" | "time" | "house" | "floor" | "street" | "avenue" | "birthday" | "anniversary" | "party")
}

/// The last day of the month `text` names alone, with no weekday or month ("no, the thirteenth"): `None` where it names
/// none, `Some(None)` where it is not a choice, as in "I can't do the thirteenth". With a day in the same breath
/// (`beside`) it is one only as a correction: "Wednesday, no, the thirteenth", not "Wednesday, I'm away on the fifteenth".
fn alone(text: &str, beside: bool) -> Option<Option<u32>> {
    static ALONE: OnceLock<Regex> = OnceLock::new();
    static RULED_OUT: OnceLock<Regex> = OnceLock::new();
    static CORRECTS: OnceLock<Regex> = OnceLock::new();
    let named = ALONE.get_or_init(|| {
        let words = ORDINALS.iter().rev().copied().collect::<Vec<_>>().join("|").replace(' ', r"[-\s]+");
        Regex::new(&format!(r"\bthe\s+(?:([0-9]{{1,2}})(?:st|nd|rd|th)|({words}))\b")).expect("a day of the month")
    });
    let ruled_out = RULED_OUT.get_or_init(|| {
        Regex::new(r"\b(?:not|cannot|instead\s+of|rather\s+than|except|other\s+than|away|busy|no\s+good|after|before|until|till|by|since|from|or)\b|n['’]t\b").expect("fixed words")
    });
    let corrects = CORRECTS.get_or_init(|| Regex::new(r"\b(?:no|sorry|actually|make\s+(?:it|that)|i\s+mean|i\s+meant)\b").expect("fixed words"));
    let text = text.to_ascii_lowercase();
    // (a day said with its weekday or month is read by `resolve`: only what follows the last of those counts)
    let rest = &text[calendar_words().find_iter(&text).last().map_or(0, |m| m.end())..];
    let c = named.captures_iter(rest).last()?;
    let chosen = !ruled_out.is_match(rest) && (!beside || corrects.is_match(&rest[..c.get(0)?.start()]));
    Some(chosen.then(|| number(c.get(1).or(c.get(2))?.as_str())).flatten())
}

/// The day a caller put right by its number alone, with or after the last day they chose: "Wednesday at ten", then "no, the
/// thirteenth". It never chooses a day: "the second" of two offers and "the fifth house" are said as often. It only
/// speaks for a date the earlier day would have refused.
pub(crate) fn put_right<'a>(newest_first: impl IntoIterator<Item = &'a str>, today: NaiveDate) -> Option<NaiveDate> {
    let mut nth = None;
    for text in newest_first {
        let chosen = resolve(text, today);
        nth = nth.or_else(|| alone(text, chosen != Selection::NoDate));
        let of = |year, month, nth| NaiveDate::from_ymd_opt(year, month, nth).filter(|d| *d >= today);
        return match chosen {
            Selection::NoDate => continue,
            // (in the month they were speaking of)
            Selection::Day(day) => nth.flatten().and_then(|n| of(day.year(), day.month(), n).or_else(|| coming_nth(n, today))),
            Selection::Month(year, month) => nth.flatten().and_then(|n| of(year, month, n)),
            Selection::Weekday(..) => nth.flatten().and_then(|n| coming_nth(n, today)),
            _ => None,
        };
    }
    None
}

#[cfg(any(test, feature = "voice"))]
pub(crate) fn mentions_date(text: &str) -> bool {
    static LOOSE: OnceLock<Regex> = OnceLock::new();
    calendar_words().is_match(text)
        || LOOSE
            .get_or_init(|| {
                Regex::new(&format!(r"(?i)\b(?:{MONTH}|[0-9]{{1,2}}(?:st|nd|rd|th))\b")).unwrap()
            })
            .is_match(text)
}

pub(crate) fn resolve(text: &str, today: NaiveDate) -> Selection {
    resolve_text(text, today, true)
}

fn resolve_text(text: &str, today: NaiveDate, allow_correction: bool) -> Selection {
    use Selection::*;
    let text = text.to_ascii_lowercase();
    let mut end = 0;
    let mut selected = NoDate;
    let mut turned_down = false;
    for c in calendar_words().captures_iter(&text) {
        let span = c.get(0).unwrap();
        let between = text[end..span.start()].trim();
        let mut words = between
            .split(|c: char| !c.is_ascii_alphabetic())
            .filter(|s| !s.is_empty());
        let current = match c.name("nth_label") {
            Some(label) if !is_day_of_month(&c, &text[span.end()..]) => coming(label.as_str(), c.name("nth_next").is_some(), today),
            _ => resolve_one(&c, today),
        }
        .unwrap_or(Clarify);
        // A trailing weekday can label a date beyond this week. Compare
        // weekdays without replacing the selected day with the nearest one.
        if let (Day(date), Weekday(label, false)) = (selected, current) {
            let link = between.trim_start_matches(',').trim();
            if matches!(
                link,
                "" | "a" | "which is" | "which is a" | "that's a" | "on a"
            ) && !text[span.end()..].trim_start().starts_with("instead")
            {
                if date.weekday() != label.weekday() {
                    selected = Clarify;
                }
                end = span.end();
                continue;
            }
        }
        // ("Friday, not Wednesday or Thursday": neither of those)
        if std::mem::take(&mut turned_down) && matches!(between.trim_matches(',').trim(), "" | "or" | "nor" | "and") {
            turned_down = true;
            end = span.end();
            continue;
        }
        selected = if words.clone().next_back() == Some("not") {
            // ("Wednesday the sixth, not Thursday" keeps the sixth. "Wednesday's no good, why not Friday?" does not.)
            let clause = between.rsplit([',', '.', ';']).next().unwrap_or("").trim();
            let before = &between[..between.rfind("not").unwrap_or(0)];
            let plain = matches!(clause, "not" | "and not" | "but not")
                && !before.contains(['?', '\'', '’'])
                && !["n't", "n’t", "cannot"].iter().any(|no| text[..span.start()].contains(no))
                && !before.split(|c: char| !c.is_ascii_alphabetic()).any(|w| matches!(w, "no" | "not" | "if" | "or" | "cannot" | "maybe" | "probably"));
            match (selected.day(), current.day()) {
                (Some(kept), Some(refused)) if plain && kept != refused => {
                    turned_down = true;
                    end = span.end();
                    continue;
                }
                _ => Clarify,
            }
        } else if selected == NoDate || selected == current {
            current
        } else if matches!(between, "to" | "through" | "until" | "-" | "–") {
            match (selected.day(), current.day()) {
                (Some(a), Some(b)) if a <= b => Range(a, b),
                _ => Clarify,
            }
        } else if words.any(|w| w == "or") || between == "and" {
            match (selected.day(), current.day()) {
                (Some(a), Some(b)) => Either(a, b),
                _ => Clarify,
            }
        } else if !allow_correction
            || (between.trim_matches(',').is_empty()
                && selected.day() != current.day()
                && selected != Clarify
                && !text[span.end()..].trim_start().starts_with("instead"))
        {
            Clarify
        } else {
            // The caller can correct themselves in one turn ("Thursday at
            // two, actually Friday at ten"). A later invalid day also wins.
            current
        };
        end = span.end();
    }
    selected
}

/// Whether a question that names no day needs one: what is free depends on the day, the opening hours and prices do not.
#[cfg(any(test, feature = "voice"))]
fn needs_a_day(question: &str) -> bool {
    static SLOTS: OnceLock<Regex> = OnceLock::new();
    mentions_date(question)
        || SLOTS
            .get_or_init(|| {
                Regex::new(r"(?i)\b(?:avail\w*|vacan\w*|free|slots?|openings|appointments?|book\w*|reserv\w*|spots?|spaces?|tables?|rooms?|schedule\w*|calendar|roster)\b")
                    .expect("fixed slot words")
            })
            .is_match(question)
}

/// Compare the caller's calendar selection with the actual lookup payload.
/// A valid ISO date can still be the wrong day. Do not repair or execute it.
#[cfg(any(test, feature = "voice"))]
pub(crate) fn matches_lookup(question: &str, caller: &str, today: NaiveDate) -> bool {
    use Selection::*;
    let asked = resolve_text(question, today, false);
    if asked == Clarify {
        return false;
    }
    // ("What time do you close on Friday?" looks up the opening hours, whatever day they said)
    if asked == NoDate && !needs_a_day(question) {
        return crate::speech_plan::lookup_matches_caller_year(question, caller);
    }
    match resolve(caller, today) {
        NoDate => crate::speech_plan::lookup_matches_caller_year(question, caller),
        Clarify => false,
        said @ (Day(_) | Weekday(..)) => asked.day().is_some_and(|day| said.may_be(day, today)),
        Range(a, b) => asked == Range(a, b),
        Either(a, b) => match asked {
            Range(x, y) | Either(x, y) => (x.min(y), x.max(y)) == (a.min(b), a.max(b)),
            _ => asked.day().is_some_and(|day| day == a || day == b),
        },
        Month(year, month) => {
            let in_month = |d: NaiveDate| (d.year(), d.month()) == (year, month);
            match asked {
                Range(a, b) => in_month(a) && in_month(b),
                Month(y, m) => (y, m) == (year, month),
                _ => asked.day().is_some_and(in_month),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_come_from_the_call_clock_including_new_year_and_leap_days() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        for (speech, expected) in [
            ("today", "2026-12-31"),
            ("tomorrow", "2027-01-01"),
            ("the day after tomorrow", "2027-01-02"),
            ("in three days", "2027-01-03"),
            ("in 4 days", "2027-01-04"),
            ("Thursday", "2026-12-31"),
            ("next Thursday", "2027-01-07"),
            ("Friday next week", "2027-01-08"),
            ("next week on Friday", "2027-01-08"),
            ("a week from today", "2027-01-07"),
            ("a week from tomorrow", "2027-01-08"),
            ("April first twenty twenty-eight", "2028-04-01"),
            (
                "the fifth of January two thousand and twenty nine",
                "2029-01-05",
            ),
            ("the twenty-first of January", "2027-01-21"),
            ("Jan the twenty first, 2028", "2028-01-21"),
            ("January twenty one", "2027-01-21"),
            ("Thursday the 21st of January 2027", "2027-01-21"),
            ("May 2, 2026", "2026-05-02"),
            ("February 29", "2028-02-29"),
            ("the 29th of Feb 2028", "2028-02-29"),
            ("tomorrow, actually make that January 4", "2027-01-04"),
            ("Wednesday week", "2027-01-13"),
            ("Can you do Wednesday week, at ten?", "2027-01-13"),
            ("a week from Wednesday", "2027-01-13"),
            ("Thursday week", "2027-01-14"),
            ("Wednesday the thirteenth", "2027-01-13"),
            ("Yes, Wednesday the 13th please", "2027-01-13"),
            ("Wednesday 13th at ten", "2027-01-13"),
            ("next Friday the eighth", "2027-01-08"),
            ("Wednesday first thing", "2027-01-06"),
            ("the first one on Wednesday", "2027-01-06"),
            ("Monday, the first session you have at ten please", "2027-01-04"),
            ("Yes, Wednesday, the first visit you have", "2027-01-06"),
            ("Yes, Wednesday the sixth at ten, not the thirteenth", "2027-01-06"),
            ("Wednesday the sixth, not Thursday", "2027-01-06"),
            ("Wednesday the sixth at ten, not Thursday", "2027-01-06"),
            ("No, Wednesday, not Thursday", "2027-01-06"),
            ("Friday, not Wednesday or Thursday", "2027-01-01"),
            ("Friday, not Wednesday, actually make it Saturday", "2027-01-02"),
            ("next Friday, the 8th of January 2027 at ten please", "2027-01-08"),
            ("Yes, this Wednesday the 6th of January 2027 at ten", "2027-01-06"),
            ("next Friday, January eighth", "2027-01-08"),
            ("next Friday the 2nd of April", "2027-04-02"),
            ("Saturday 21st birthday party at ten please", "2027-01-02"),
            ("the second, on Wednesday", "2027-01-06"),
            ("Wednesday, the first available", "2027-01-06"),
            ("Wednesday the first thing in the morning", "2027-01-06"),
            ("next Wednesday, the second slot", "2027-01-06"),
            ("Wednesday the thirteenth in the morning", "2027-01-13"),
            ("Wednesday the thirteenth's good", "2027-01-13"),
            ("Friday the first", "2027-01-01"),
            ("Wednesday next week, the sixth", "2027-01-06"),
            ("the 6th. No, the 13th of January", "2027-01-13"),
            ("Wednesday at the weekend place", "2027-01-06"),
            ("Wednesday, at the fifth house on the left", "2027-01-06"),
        ] {
            assert_eq!(
                resolve(speech, today).day(),
                Some(expected.parse().unwrap()),
                "{speech}"
            );
        }
        for speech in ["May I have the menu for 0400202600?", "I'll take the second.", "The 2nd, please", "the first one is fine", "It's the fifth house on the left", "the 12th floor", "the 32nd",
            "The fourth. No, sorry, the third at ten please.", "Between the 2nd and the 8th", "Do you have anything after the thirteenth?", "Have you got anything in March, the 13th?", "Is the 6th or 7th free?"] {
            assert_eq!(resolve(speech, today), Selection::NoDate, "{speech}");
        }
        for (question, needs) in [("What is the second option?", false), ("Who has the Fifth unit?", false), ("Is anyone in on the 13th?", true), ("What about Wednesday, the first appointment?", true), ("Are you open Wednesday?", true)] {
            assert_eq!(mentions_date(question), needs, "{question}");
        }
    }

    #[test]
    fn never_execute_on_an_impossible_day_or_pick_between_choices() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        for speech in [
            "2026-21-21",
            "2027-02-29",
            "Feb 29 2027",
            "February thirtieth",
            "03/04/2027",
            "Thursday, Friday or Saturday?",
            "tomorrow or February thirtieth",
            "not Thursday or Friday",
            "Monday January 21 2027",
            "tomorrow, Tuesday",
            "tomorrow, actually 2027-02-30",
            "Wednesday the seventh",
            "Monday the first",
            "not Wednesday",
            "Wednesday's no good for me, why not Friday at ten?",
            "Can you do Wednesday? If not, Friday at ten please",
            "Wednesday? Maybe not. Friday at ten please",
            "Wednesday, probably not. Friday at ten",
            "I can't do Wednesday, not Thursday either",
            "Wednesday the 7th at seven",
        ] {
            assert_eq!(resolve(speech, today), Selection::Clarify, "{speech}");
            assert!(!matches_lookup("availability 2027-01-01", speech, today));
        }
    }

    #[test]
    fn either_of_two_days_is_looked_up_and_a_question_of_no_day_needs_none() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap(); // a Wednesday
        for caller in ["Do you have anything Thursday or Friday?", "Is Friday at two or Thursday at ten free?", "Thursday and Friday?"] {
            assert!(matches!(resolve(caller, today), Selection::Either(..)), "{caller}");
            assert_eq!(resolve(caller, today).day(), None, "neither is chosen: {caller}");
            for right in ["availability 2026-12-31", "availability 2027-01-01", "availability 2026-12-31 to 2027-01-01", "availability 2026-12-31 and 2027-01-01", "availability Friday or Thursday"] {
                assert!(matches_lookup(right, caller, today), "{caller}: {right}");
            }
            for wrong in ["availability 2027-01-02", "availability 2026-12-31 to 2027-01-02", "availability"] {
                assert!(!matches_lookup(wrong, caller, today), "{caller}: {wrong}");
            }
        }
        assert_eq!(resolve("Thursday or Friday, actually make it Saturday", today).day(), NaiveDate::from_ymd_opt(2027, 1, 2));
        let caller = "What time do you close on Friday?";
        for right in ["opening hours", "What time do you close?", "What are your prices?", "opening hours 2027-01-01"] {
            assert!(matches_lookup(right, caller, today), "{right}");
        }
        for wrong in ["availability", "any appointments free?", "openings", "opening hours 2027-01-02", "anything on the 21st?"] {
            assert!(!matches_lookup(wrong, caller, today), "{wrong}");
        }
        assert!(!matches_lookup("opening hours in 2026", "Are you open at Easter 2027?", today));
    }

    #[test]
    fn a_lookup_may_be_for_any_day_their_words_may_mean() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(); // a Thursday
        for (caller, asked, right) in [
            ("Is Wednesday the thirteenth free?", "availability 2027-01-13", true),
            ("Is Wednesday the thirteenth free?", "availability 2027-01-06", false),
            ("Is Wednesday free?", "availability 2027-01-13", false),
            ("Is next Wednesday free?", "availability 2027-01-13", true),
            ("Is Thursday free?", "availability 2027-01-07", true),
            ("Is today free?", "availability 2027-01-07", false),
            ("Is Wednesday week free?", "availability 2027-01-13", true),
            ("Do you have anything after the thirteenth?", "availability 2027-01-14", true),
            ("Anything free between the 6th and 10th?", "availability 2027-01-06 to 2027-01-10", true),
            ("Is the 6th or 7th free?", "availability 2027-01-07", true),
            ("What about March, the 13th?", "availability 2027-03-13", true),
        ] {
            assert_eq!(matches_lookup(asked, caller, today), right, "{caller}: {asked}");
        }
    }

    #[test]
    fn check_the_day_month_and_both_ends_of_a_range() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let caller = "Check the 21st of January 2027";
        assert!(matches_lookup("availability 2027-01-21", caller, today));
        for wrong in [
            "2027-02-21",
            "2027-01-22",
            "2027-01-21 to 2027-02-21",
            "January 2027",
            "availability",
        ] {
            assert!(!matches_lookup(wrong, caller, today), "{wrong}");
        }
        assert!(!matches_lookup(
            "2027-02-01 actually 2027-01-21",
            caller,
            today
        ));
        assert!(matches_lookup(
            "2027-01-04 to 2027-01-10",
            "next week",
            today
        ));
        assert!(!matches_lookup("2027-01-04", "next week", today));
        let range = "December 31 to January 2";
        assert!(matches_lookup("2026-12-31 to 2027-01-02", range, today));
        assert!(!matches_lookup("2026-12-31 to 2027-01-03", range, today));
        assert!(!matches_lookup("2027-01-01 to 2027-01-02", range, today));
    }
}
