//! What the names inside a downloaded payload claim about the event, judged against the stored
//! event and the part that was picked.
//!
//! A payload name is not a release title, so this is a scanner of its own over the words of a
//! fragment. It looks only for positive claims, anywhere in the fragment, and ignores everything
//! it does not recognise. It does not read the league out of the fragment and does not call the
//! release matcher.
//!
//! # What it recognises (and, by design, nothing else)
//!
//! A name in a form outside this list claims nothing and is tolerated: that is a stated residual.
//!
//! - **Dates.** Numeric with a four-digit year in any order and with `.`, `-`, `_`, space or no
//!   separator, the year first, in the middle or last (`2026.01.01`, `01.2026.01`, `01-01-2026`,
//!   `20260101`, `01202601`, `01012026`, `01_02_2026`); numeric with a two-digit year
//!   (`01.01.26`); English month names and three-letter abbreviations as day, month, year or
//!   month, day, year (`1 January 2026`, `Jan.01.2026`; a year before the month's name is not
//!   recognised). A season span (`2026-27`, `2026-2027`) is never a date. Where day and month
//!   are ambiguous
//!   the name contradicts only if NO reading falls within a day of the event (outside the
//!   tournament, for golf). A number beside a date (`Ligue.1.2026.05.09`, `Round.5.2026.05.09`,
//!   `AAC.5.1.2026.05.09`, `09.05.2026.20.45`) is not part of it: see `without_misreadings`.
//!   Not dates: a token labelled as a checksum or id (`CRC32.20240101`,
//!   `[ABCD1234]`, a hex run), anything inside a resolution, codec or audio token, a lone year.
//! - **Card numbers and serials** (fight cards): every `<league or series word> <number>` in the
//!   name, not only the first (`UFC.334.UFC.333` contradicts), found in each path component alone
//!   and across a boundary only where a component ends with a league or series word and the next
//!   is a number and nothing else (`UFC/333/video.mkv`). A stored name without a number cannot be
//!   compared, so one number is tolerated there; two different ones are not.
//! - **Pairs.** `vs`, `v`, `versus`, `x` and a spaced hyphen between two name runs (a run ends at
//!   the next separator), judged side by
//!   side, each side first cleaned of league, series, date, part, round and technical words at
//!   either end. A club that resolves to another team of the league contradicts, even if the
//!   other side is right; a fighter does when the last word of the side is the surname (the last
//!   word of a stored participant's name) of a fighter in another stored event of the league
//!   within a year and not of this event (`Gane.vs.Lopes`, `Oliveira.x.Lopes`), or that of one
//!   of this event behind another given name or initial (`Michel.Pereira` for Alex Pereira). A
//!   side that resolves to nobody, given names and initials alone included, is tolerated. Absence of shared
//!   words is never a contradiction by itself.
//! - **Parts** (fight cards only; golf has rounds): English part words and common variants
//!   (prelims, prelim, preliminary card, preliminaries, early prelims, early preliminary card,
//!   main card, main event as a single bout, full event, full card, complete) and the Spanish and
//!   Portuguese forms (preliminares, cartelera preliminar, cartelera principal, estelar, card
//!   principal, card preliminar). Any part other than the one picked contradicts, whole event
//!   included in both directions, and two different parts in one name contradict. "Full HD" is a
//!   picture size. For golf a round number, or a day from 1 to 4, must be the round picked, and a
//!   date beside it must be the day of that round, give or take one.
//!   For team sports `Round 12`, `Matchweek 9` and the like are
//!   a competition round, compared with the stored round when there is one and tolerated
//!   otherwise, never a part.
//! - **Non-event markers**: the single shoulder words and the multi-word sequences the release
//!   parser has (`Press Conference`, `Weigh In`, `Post Fight`, ...) over adjacent words across
//!   any separator, non-event words, and season-and-episode patterns (`S01E02`, `S01.E02`,
//!   `S01 E02`, `1x02`, `Episode 2`, `Ep 2`).
//! - **Other competitions** (catalogue aliases that are not part of the event's own name, nor the
//!   code of one of its teams in a pair with the other: see `own_teams_code`), other sports' labels
//!   (soccer, basketball, golf, mma), and, for golf, a known major that is not the event's own.
//!
//! Component boundaries are hard: a date, a season or a pair never runs from one path component
//! into the next. Every folder of every entry is judged (a folder holding only text files too);
//! the base name only of a video. Videos are counted over every extension the code knows as
//! video, importable or not. A `Sample/` folder holding a video is a second video and refuses in
//! this cut.

use super::Part;
use super::catalog::{self, Sport};
use super::data::{self, EventRow, TeamRow};
use super::names;
use super::reason::{Claim, Reason};
use super::release;
use anyhow::Result;
use rusqlite::Connection;
use time::{Date, OffsetDateTime};

/// What a payload's names are judged against besides the event itself: the league's known teams
/// and the fighters of the league's other stored events within a year either side.
#[derive(Debug, Default, Clone)]
pub struct Known {
    pub teams: Vec<TeamRow>,
    /// The SURNAMES of each other event's fighters, one list per event: the last word of each
    /// stored participant name (the whole of a one-word name). Given names and middle words never
    /// identify a fighter.
    pub others: Vec<Vec<String>>,
}

/// A word that is not part of a name: a rematch ordinal (digits or `II`, `III`, `IV`, as in
/// "Kasanganay 2") or a generational suffix (`Jr`, `Sr`; phase C's `suffix_of` list). These come
/// after a surname and are taken off before it is read.
fn after_surname(w: &str) -> bool {
    is_num(w, 1, 2) || matches!(w, "ii" | "iii" | "iv" | "jr" | "sr")
}

/// A participant's words with trailing ordinals and suffixes taken off.
fn trimmed(words: &[String]) -> &[String] {
    let mut n = words.len();
    while n > 1 && after_surname(&words[n - 1]) {
        n -= 1;
    }
    &words[..n]
}

/// The surnames of the participants an event's name gives ("UFC Fight Night: Josh Emmett vs.
/// Kevin Vallejos" is `emmett` and `vallejos`): the name after any colon, split at `vs`/`v`; in
/// each part a trailing rematch ordinal ("Kasanganay 2", "Kasanganay II") and generational suffix
/// ("Volkanovski Jr") are taken off and the LAST word is the surname. For a multi-word surname
/// ("dos Santos", "de la Rosa", "Cortes Acosta") that is its last word (`santos`, `rosa`,
/// `acosta`); the picked event's own fighters never contradict by any of their words (see
/// `participant_words`).
pub fn surnames_of(name: &str) -> Vec<String> {
    let after = name.rsplit_once(':').map_or(name, |(_, x)| x);
    let words = names::tokens(after);
    let mut out = vec![];
    for part in words.split(|w| matches!(w.as_str(), "vs" | "v" | "versus")) {
        if let Some(last) = trimmed(part).last()
            && last.len() >= 3
        {
            out.push(last.clone());
        }
    }
    out
}

/// Every word of the participants an event's name gives: the picked event's own fighters pass
/// by any of these.
pub fn participant_words(name: &str) -> Vec<String> {
    let after = name.rsplit_once(':').map_or(name, |(_, x)| x);
    names::tokens(after)
}

/// Loads `Known` for an event, once per import.
pub fn known_for(c: &Connection, ev: &EventRow) -> Result<Known> {
    let teams = data::teams_of(c, &ev.league)?;
    let rfc = &time::format_description::well_known::Rfc3339;
    let mut others = vec![];
    if let Ok(start) = OffsetDateTime::parse(&ev.starts_at, rfc) {
        let (lo, hi) = (
            crate::import::rfc3339(start - time::Duration::days(365)),
            crate::import::rfc3339(start + time::Duration::days(365)),
        );
        let mut stmt = c.prepare(
            "SELECT name FROM sport_events WHERE league = ?1 AND id != ?2 AND starts_at_utc >= ?3 AND starts_at_utc <= ?4 LIMIT 3000",
        )?;
        let rows = stmt.query_map(rusqlite::params![ev.league, ev.id, lo, hi], |r| {
            r.get::<_, String>(0)
        })?;
        for name in rows {
            let w = surnames_of(&name?);
            if !w.is_empty() {
                others.push(w);
            }
        }
    }
    Ok(Known { teams, others })
}

/// A word that can tell people apart: not a stop word, not a number, not a short code.
fn distinctive(x: &str) -> bool {
    x.len() >= 3 && !STOP.contains(&x) && !x.bytes().all(|b| b.is_ascii_digit())
}

/// Words that say nothing about who plays.
const STOP: &[&str] = &[
    "ufc",
    "fight",
    "night",
    "vs",
    "versus",
    "the",
    "of",
    "and",
    "card",
    "main",
    "prelims",
    "early",
    "full",
    "event",
    "pfl",
    "bellator",
    "one",
    "championship",
    "los",
    "las",
    "del",
    "new",
    "city",
    "united",
];

/// The majors the words name, longest phrase first at one place, by the same identities the
/// matcher uses (`matcher::claims::major_of`): "The Open", "Open Championship" and "British Open"
/// are one, "U.S. Open" and "US Open" are one, "Masters" and "Masters Tournament" are one.
fn majors_in(words: &[String]) -> Vec<&'static str> {
    let mut out = vec![];
    let mut i = 0;
    while i < words.len() {
        let mut hit = None;
        for len in (1..=4.min(words.len() - i)).rev() {
            if let Some(m) = super::matcher::claims::major_of(&words[i..i + len]) {
                hit = Some((len, m));
                break;
            }
        }
        match hit {
            Some((len, m)) => {
                out.push(m);
                i += len;
            }
            None => i += 1,
        }
    }
    out
}

fn is_num(s: &str, min: usize, max: usize) -> bool {
    s.len() >= min && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit())
}

/// Removes what is an id or a checksum, not a name: a label (`crc32`, `md5`, `id` ...) with the
/// word after it, and a hex run that mixes letters and digits (`ABCD1234`).
fn without_ids(words: Vec<String>) -> Vec<String> {
    const LABELS: &[&str] = &[
        "crc", "crc32", "md5", "sha1", "sha256", "hash", "id", "imdb", "tmdb", "tvdb", "checksum",
    ];
    let mut out = vec![];
    let mut skip_next = false;
    for w in words {
        if skip_next {
            skip_next = false;
            continue;
        }
        if LABELS.contains(&w.as_str()) {
            skip_next = true;
            continue;
        }
        let hex = w.len() >= 8
            && w.bytes().all(|b| b.is_ascii_hexdigit())
            && w.bytes().any(|b| b.is_ascii_digit())
            && w.bytes().any(|b| b.is_ascii_alphabetic());
        if !hex {
            out.push(w);
        }
    }
    out
}

fn is_episode(w: &[&str]) -> bool {
    let sxe = |s: &str| {
        let Some(rest) = s.strip_prefix('s') else {
            return false;
        };
        let Some((a, b)) = rest.split_once('e') else {
            return false;
        };
        is_num(a, 1, 2) && is_num(b.split('e').next().unwrap_or(""), 1, 3)
    };
    let season = |s: &str| s.strip_prefix('s').is_some_and(|r| is_num(r, 1, 2));
    let episode = |s: &str| s.strip_prefix('e').is_some_and(|r| is_num(r, 1, 3));
    let nxm = |s: &str| {
        s.split_once('x')
            .is_some_and(|(a, b)| is_num(a, 1, 2) && is_num(b, 2, 3))
    };
    w.iter().enumerate().any(|(i, x)| {
        sxe(x)
            || nxm(x)
            || (season(x) && w.get(i + 1).is_some_and(|n| episode(n)))
            || (matches!(*x, "episode" | "ep" | "episodes")
                && w.get(i + 1).is_some_and(|n| is_num(n, 1, 3)))
            || (x.starts_with("ep") && is_num(&x[2..], 1, 3))
    })
}

fn month_num(s: &str) -> Option<u8> {
    Some(match s {
        "jan" | "january" => 1,
        "feb" | "february" => 2,
        "mar" | "march" => 3,
        "apr" | "april" => 4,
        "may" => 5,
        "jun" | "june" => 6,
        "jul" | "july" => 7,
        "aug" | "august" => 8,
        "sep" | "sept" | "september" => 9,
        "oct" | "october" => 10,
        "nov" | "november" => 11,
        "dec" | "december" => 12,
        _ => return None,
    })
}

fn date_of(y: i32, m: u32, d: u32) -> Option<Date> {
    if !(1990..=2099).contains(&y) {
        return None;
    }
    Date::from_calendar_date(
        y,
        time::Month::try_from(u8::try_from(m).ok()?).ok()?,
        u8::try_from(d).ok()?,
    )
    .ok()
}

/// Removes season spans ("2026 27", "2026 2027"), which are never dates.
fn without_seasons(w: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut i = 0;
    while i < w.len() {
        if is_num(w[i], 4, 4)
            && let Ok(y) = w[i].parse::<u32>()
            && let Some(n) = w.get(i + 1)
            && ((is_num(n, 2, 2) && n.parse::<u32>().ok() == Some((y + 1) % 100))
                || (is_num(n, 4, 4) && n.parse::<u32>().ok() == Some(y + 1)))
        {
            i += 2;
            continue;
        }
        out.push(w[i].to_string());
        i += 1;
    }
    out
}

/// Which words are numbers that are never part of a date where the date can be told from them: the
/// one a competition's name ends with ("Ligue 1", "Top 14") and audio channels ("AAC 5.1",
/// "DDP5.1", and a bare "5.1" right before a date with its year first).
fn not_dates(w: &[&str]) -> Vec<bool> {
    const CODECS: &[&str] = &[
        "aac", "dd", "ddp", "dts", "ac3", "eac3", "truehd", "flac", "opus", "ma", "atmos", "pcm",
        "lpcm",
    ];
    let mut out = vec![false; w.len()];
    for alias in catalog::LEAGUES.iter().flat_map(|l| l.aliases) {
        let a = crate::title::tokens(alias);
        if a.len() < 2 || !a.last().is_some_and(|x| is_num(x, 1, 2)) {
            continue;
        }
        for i in a.len()..=w.len() {
            if w[i - a.len()..i].iter().zip(&a).all(|(x, y)| x == y) {
                out[i - 1] = true;
            }
        }
    }
    for i in 1..w.len() {
        let channels = |front: &str| matches!((front, w[i]), ("2", "0") | ("5" | "7", "1"));
        let joined = CODECS
            .iter()
            .any(|c| w[i - 1].strip_prefix(c).is_some_and(channels));
        let apart = channels(w[i - 1])
            && (i >= 2 && CODECS.contains(&w[i - 2])
                || w.get(i + 1..i + 4)
                    .and_then(numeric_date)
                    .is_some_and(|(form, _)| form == Form::YearFirst));
        out[i] |= joined || apart;
        out[i - 1] |= apart;
    }
    out
}

/// How a date is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    YearFirst,
    YearMiddle,
    YearLast,
    /// With a month's name.
    Named,
    ShortYear,
    /// Eight digits in one word.
    Compact,
}

/// One date of a name: where it starts, how it is written, and its valid readings.
#[derive(Debug, Clone)]
struct Written {
    at: usize,
    form: Form,
    days: Vec<Date>,
}

impl Written {
    /// The words it is written with.
    fn words(&self) -> std::ops::Range<usize> {
        let n = if self.form == Form::Compact { 1 } else { 3 };
        self.at..self.at + n
    }
}

/// Whether two words are the time of a day ("20 45").
fn is_time(w: &[&str]) -> bool {
    matches!(w, [h, m, ..] if is_num(h, 1, 2) && is_num(m, 2, 2)
        && h.parse::<u32>().is_ok_and(|h| h < 24) && m.parse::<u32>().is_ok_and(|m| m < 60))
}

/// Three numbers in a row can be read from more than one place ("Round 5 2026 05 09",
/// "2026 05 26 12 30"). A reading is left out only where another one that shares words with it is
/// the date beyond doubt; everywhere else both stay, and both have to fit the event. A date with
/// its year first stays whatever stands before it: only the time after a date with a month's
/// name ("9 May 2026 12 30") is read as one and left out.
fn without_misreadings(w: &[&str], dates: &[Written]) -> Vec<Written> {
    // A number after one of these may be its own ("Round 5", "PFL 7") and not the day.
    const NUMBERED: &[&str] = &[
        "round",
        "rd",
        "matchweek",
        "gameweek",
        "gw",
        "mw",
        "matchday",
        "md",
        "week",
        "wk",
        "day",
        "game",
        "match",
        "leg",
        "night",
        "ufc",
        "pfl",
    ];
    let never = not_dates(w);
    let other = |d: &Written| d.words().any(|i| never[i]);
    let numbered = |d: &Written| other(d) || d.at > 0 && NUMBERED.contains(&w[d.at - 1]);
    let same_year = |a: &Written, b: &Written| {
        a.days
            .iter()
            .any(|x| b.days.iter().any(|y| x.year() == y.year()))
    };
    // Whether `c` is no date, because `d` is one.
    let gives_way = |c: &Written, d: &Written| {
        let whole = match d.form {
            Form::YearFirst => !other(d),
            Form::YearLast => !numbered(d),
            Form::Named => !other(d),
            Form::YearMiddle | Form::ShortYear | Form::Compact => false,
        };
        let time_after = c.at == d.at + 2 && is_time(&w[c.at + 1..]);
        match c.form {
            Form::YearFirst => whole && d.form == Form::Named && time_after,
            Form::YearLast => d.form == Form::YearFirst && whole && other(c),
            Form::YearMiddle => whole,
            // (the number of "Game 3 05 26 2026" and the day of its year are not a date in 2026)
            Form::ShortYear if whole => {
                !same_year(c, d)
                    || other(c)
                    || d.form == Form::YearFirst && time_after
                    || d.form == Form::YearLast && d.at == c.at + 1 && numbered(c)
            }
            Form::ShortYear | Form::Named | Form::Compact => false,
        }
    };
    let without = |dates: &[Written], gives_way: &dyn Fn(&Written, &Written) -> bool| {
        dates
            .iter()
            .filter(|c| {
                !dates
                    .iter()
                    .any(|d| c.at != d.at && c.at.abs_diff(d.at) < 3 && gives_way(c, d))
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    // Between two with a short year, the one that takes in another number gives way; but only to
    // one that is still a date ("Week 28 05 26 05 2026" can be the 28th).
    without(&without(dates, &gives_way), &|c, d| {
        c.form == Form::ShortYear && d.form == Form::ShortYear && numbered(c) && !numbered(d)
    })
}

/// The readings of a day and a month, either way round, in a year.
fn with_year(y: u32, p: u32, q: u32) -> Vec<Date> {
    [(p, q), (q, p)]
        .into_iter()
        .filter_map(|(m, d)| date_of(y as i32, m, d))
        .collect()
}

/// Three numbers that are a date, if they are.
fn numeric_date(w: &[&str]) -> Option<(Form, Vec<Date>)> {
    let &[x, b, c] = w else { return None };
    if ![x, b, c].iter().all(|s| is_num(s, 1, 4)) {
        return None;
    }
    let n = |s: &str| s.parse::<u32>().unwrap_or(0);
    let (form, days) = match (x.len(), b.len(), c.len()) {
        (4, 1..=2, 1..=2) => (Form::YearFirst, with_year(n(x), n(b), n(c))),
        (1..=2, 4, 1..=2) => (Form::YearMiddle, with_year(n(b), n(x), n(c))),
        (1..=2, 1..=2, 4) => (Form::YearLast, with_year(n(c), n(x), n(b))),
        (first @ 1..=2, 1..=2, 2) => {
            let mut days = with_year(2000 + n(c), n(x), n(b));
            // YY MM DD (the first two digits are the year)
            if first == 2 {
                days.extend(with_year(2000 + n(x), n(b), n(c)));
            }
            (Form::ShortYear, days)
        }
        _ => return None,
    };
    (!days.is_empty()).then_some((form, days))
}

/// Every date the words (season spans taken out: `without_seasons`) write, each with the list of
/// its valid readings (ambiguous ones have more than one). Three numbers where one has four
/// digits (the year, first, in the middle or last) and the other two are a day and a month in
/// either order; the same with a two-digit year (and `YY MM DD`); eight digits in one word with
/// the year first, in the middle or last (`YYYYMMDD`, `DDYYYYMM`, `DDMMYYYY` and the swapped
/// day/month forms); and a month's name with a day and a four-digit year in either order. A
/// number that only stands beside a date is not read as part of it (`without_misreadings`).
fn dates_in(w: &[&str]) -> Vec<Written> {
    let n = |s: &str| s.parse::<u32>().unwrap_or(0);
    let mut out: Vec<Written> = vec![];
    for (i, x) in w.iter().enumerate() {
        let at = |k: usize| w.get(i + k).copied();
        let mut add = |form: Form, days: Vec<Date>| {
            if !days.is_empty() {
                out.push(Written { at: i, form, days });
            }
        };
        if is_num(x, 8, 8) {
            let seg = |a: usize, b: usize| n(&x[a..b]);
            let mut days = with_year(seg(0, 4), seg(4, 6), seg(6, 8)); // YYYYMMDD, YYYYDDMM
            days.extend(with_year(seg(2, 6), seg(0, 2), seg(6, 8))); // DDYYYYMM, MMYYYYDD
            days.extend(with_year(seg(4, 8), seg(0, 2), seg(2, 4))); // DDMMYYYY, MMDDYYYY
            add(Form::Compact, days);
        }
        if let Some((form, days)) = w.get(i..i + 3).and_then(numeric_date) {
            add(form, days);
        }
        // Day, month's name, year; month's name, day, year.
        if let (true, Some(m), Some(y)) = (
            is_num(x, 1, 2),
            at(1).and_then(month_num),
            at(2).filter(|y| is_num(y, 4, 4)),
        ) {
            let day = date_of(n(y) as i32, u32::from(m), n(x));
            add(Form::Named, day.into_iter().collect());
        }
        if let (Some(m), Some(d), Some(y)) = (
            month_num(x),
            at(1).filter(|d| is_num(d, 1, 2)),
            at(2).filter(|y| is_num(y, 4, 4)),
        ) {
            let day = date_of(n(y) as i32, u32::from(m), n(d));
            add(Form::Named, day.into_iter().collect());
        }
    }
    without_misreadings(w, &out)
}

/// Every `<league or series word> <number>` in the words.
fn card_numbers(w: &[&str], aliases: &[&str]) -> Vec<u32> {
    let mut leads: Vec<Vec<String>> = aliases.iter().map(|a| crate::title::tokens(a)).collect();
    leads.push(vec!["fight".into(), "night".into()]);
    let mut out = vec![];
    for i in 0..w.len() {
        for lead in &leads {
            let n = lead.len();
            if n == 0 || i + n >= w.len() {
                continue;
            }
            if w[i..i + n].iter().zip(lead).all(|(a, b)| *a == b.as_str()) && is_num(w[i + n], 1, 3)
            {
                out.extend(w[i + n].parse::<u32>().ok());
            }
        }
    }
    out
}

/// A part word or phrase and what it says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Say {
    Part(Part),
    Bout,
}

/// The part phrases of a fight card, longest first at one place (English, Spanish, Portuguese).
fn card_parts(w: &[&str]) -> Vec<Say> {
    const PRELIM: &[&str] = &["prelims", "prelim", "preliminaries", "preliminares"];
    let mut out = vec![];
    let mut i = 0;
    while i < w.len() {
        let at = |k: usize| w.get(i + k).copied().unwrap_or("");
        let prelim = |s: &str| PRELIM.contains(&s);
        let prelim_card = |k: usize| at(k) == "preliminary" && at(k + 1) == "card";
        let (len, say) = match w[i] {
            "early" if prelim(at(1)) => (2, Say::Part(Part::EarlyPrelims)),
            "early" if prelim_card(1) => (3, Say::Part(Part::EarlyPrelims)),
            "main" if at(1) == "card" && at(2) == "and" && prelim(at(3)) => {
                (4, Say::Part(Part::Whole))
            }
            "main" if at(1) == "card" && at(2) == "and" && prelim_card(3) => {
                (5, Say::Part(Part::Whole))
            }
            "main" if at(1) == "card" && prelim(at(2)) => (3, Say::Part(Part::Whole)),
            "main" if at(1) == "card" => (2, Say::Part(Part::Main)),
            "main" => (if at(1) == "event" { 2 } else { 1 }, Say::Bout),
            "co" if at(1) == "main" => (2, Say::Bout),
            "comain" | "bout" | "bouts" => (1, Say::Bout),
            "full" if at(1) == "fight" => (2, Say::Bout),
            "fight" if is_num(at(1), 1, 2) => (2, Say::Bout),
            // (a picture size, not a part)
            "full" if at(1) == "hd" => {
                i += 2;
                continue;
            }
            "full" if matches!(at(1), "event" | "card") => (2, Say::Part(Part::Whole)),
            "full" | "complete" => (1, Say::Part(Part::Whole)),
            "whole" if at(1) == "event" => (2, Say::Part(Part::Whole)),
            "preliminary" if at(1) == "card" => (2, Say::Part(Part::Prelims)),
            p if prelim(p) => (1, Say::Part(Part::Prelims)),
            "cartelera" if at(1) == "preliminar" => (2, Say::Part(Part::Prelims)),
            "cartelera" if at(1) == "principal" => (2, Say::Part(Part::Main)),
            "card" if at(1) == "preliminar" => (2, Say::Part(Part::Prelims)),
            "card" if at(1) == "principal" => (2, Say::Part(Part::Main)),
            "estelar" => (1, Say::Part(Part::Main)),
            _ => {
                i += 1;
                continue;
            }
        };
        out.push(say);
        i += len;
    }
    out
}

/// Whether the words say something of a different sport.
fn label_sport(w: &[&str]) -> Option<Sport> {
    w.iter().find_map(|x| match *x {
        "soccer" => Some(Sport::Soccer),
        "basketball" => Some(Sport::Basketball),
        "golf" => Some(Sport::Golf),
        "mma" => Some(Sport::Mma),
        _ => None,
    })
}

const TECH: &[&str] = &[
    "480p", "576p", "720p", "1080p", "2160p", "4k", "web", "dl", "webrip", "hdtv", "bluray",
    "x264", "x265", "h264", "h265", "hevc", "aac", "ac3", "mkv", "mp4", "avi", "ts", "hd", "uhd",
    "proper", "repack", "internal", "remux", "dd5", "ddp5", "fps", "60fps",
];

/// Words at the ends of a side that are not part of a name: league words, series words, months,
/// part words, round words and technical words.
fn noise(x: &str) -> bool {
    static ALIAS: std::sync::LazyLock<std::collections::HashSet<String>> =
        std::sync::LazyLock::new(|| {
            catalog::LEAGUES
                .iter()
                .flat_map(|l| l.aliases.iter())
                .flat_map(|a| crate::title::tokens(a))
                .filter(|t| t.len() >= 2)
                .collect()
        });
    const WORDS: &[&str] = &[
        "fight",
        "night",
        "main",
        "card",
        "prelims",
        "prelim",
        "early",
        "full",
        "event",
        "complete",
        "preliminary",
        "preliminaries",
        "round",
        "rd",
        "matchweek",
        "matchday",
        "md",
        "mw",
        "week",
        "wk",
        "game",
        "leg",
        "group",
        "stage",
        "day",
        "quarter",
        "semi",
        "final",
        "finals",
        "qf",
        "sf",
        "playoffs",
        "playoff",
        "season",
        "the",
    ];
    TECH.contains(&x) || WORDS.contains(&x) || month_num(x).is_some() || ALIAS.contains(x)
}

/// A side with what is not a name taken off both ends: league words, series words, months, part
/// words, round words and technical words. A round word takes its letter with it ("Group H", in
/// front of the name or behind it). At most three words are kept, those nearest the separator.
fn clean_side(side: &[String], left_side: bool) -> Vec<String> {
    clean_side_of(side, left_side, &noise)
}

/// `clean_side`, with what counts as no name.
fn clean_side_of(side: &[String], left_side: bool, noise: &dyn Fn(&str) -> bool) -> Vec<String> {
    let round = |x: &str| {
        matches!(
            x,
            "round"
                | "rd"
                | "matchweek"
                | "matchday"
                | "md"
                | "mw"
                | "week"
                | "wk"
                | "game"
                | "leg"
                | "group"
                | "stage"
                | "day"
        )
    };
    let mut v: Vec<String> = side.to_vec();
    loop {
        let before = v.len();
        // the front
        if let Some(x) = v.first().cloned()
            && noise(&x)
        {
            v.remove(0);
            if round(&x) && v.first().is_some_and(|n| n.len() == 1) {
                v.remove(0);
            }
        }
        // the back: an ordinal or a suffix, a noise word, or a round word and its letter
        if let Some(x) = v.last().cloned() {
            if (v.len() > 1 && after_surname(&x)) || noise(&x) {
                v.pop();
            } else if x.len() == 1 && v.len() >= 2 && round(&v[v.len() - 2]) {
                v.truncate(v.len() - 2);
            }
        }
        if v.len() == before {
            break;
        }
    }
    if left_side {
        let n = v.len();
        v.split_off(n.saturating_sub(3))
    } else {
        v.truncate(3);
        v
    }
}

/// The two sides of every pair separator in the words: up to five words each way, stopping at a
/// technical word, a number or the next separator (cleaned by `clean_side`). A `v` or an `x`
/// right after another separator is an initial ("Jones vs V. Pereira"); so is one behind a word
/// that stands before a fighter's name (`before_names`; `None` for a game), on a card that has
/// another separator between two names ("Perth V. Pereira vs Jones"). An `x` between two numbers
/// is a picture size.
fn pairs_of(
    w: &[&str],
    before_names: Option<&dyn Fn(&str) -> bool>,
) -> Vec<(Vec<String>, Vec<String>)> {
    let number = |x: &str| x.bytes().all(|b| b.is_ascii_digit());
    let written = |i: usize| {
        matches!(w[i], "vs" | "versus" | "v" | "x")
            && !(i > 0 && number(w[i - 1]) && w.get(i + 1).is_some_and(|x| number(x)))
    };
    // (a rematch numeral after a fighter's name does not end it: "Pereira 2 vs Jones")
    let name_end = |i: usize| match before_names {
        Some(before) if i > 1 && is_num(w[i - 1], 1, 1) && !before(w[i - 2]) => i - 1,
        _ => i,
    };
    let between_names = |i: usize| {
        let stop =
            |j: &usize| TECH.contains(&w[*j]) || number(w[*j]) || written(*j) && w[*j].len() > 1;
        let words = |j: usize| w[j].to_string();
        let mut left: Vec<String> = (0..name_end(i))
            .rev()
            .take_while(|j| !stop(j))
            .map(words)
            .collect();
        left.reverse();
        let right: Vec<String> = (i + 1..w.len())
            .take_while(|j| !stop(j))
            .map(words)
            .collect();
        !clean_side(&left, true).is_empty() && !clean_side(&right, false).is_empty()
    };
    let separator = |i: usize| {
        let initial = w[i].len() == 1
            && (i > 0 && matches!(w[i - 1], "vs" | "versus")
                || before_names.is_some_and(|before| {
                    let front = name_end(i).checked_sub(1).map(|p| w[p]);
                    front.is_none_or(|x| number(x) || before(x))
                        && (0..w.len()).any(|j| j != i && written(j) && between_names(j))
                }));
        written(i) && !initial
    };
    let single = |i: Option<usize>| {
        i.and_then(|i| w.get(i))
            .is_some_and(|x| x.len() == 1 && x.as_bytes()[0].is_ascii_alphabetic())
    };
    let stop = |i: usize| {
        let x = w[i];
        TECH.contains(&x)
            || x.bytes().all(|b| b.is_ascii_digit())
            // (a `v` or an `x` beside another letter may be an initial: "P.S.V.")
            || separator(i) && (x.len() > 1 || !single(i.checked_sub(1)) && !single(Some(i + 1)))
    };
    let mut out = vec![];
    for i in 0..w.len() {
        if !separator(i) {
            continue;
        }
        let mut left: Vec<String> = (0..name_end(i))
            .rev()
            .take_while(|j| !stop(*j))
            .take(5)
            .map(|j| w[j].to_string())
            .collect();
        left.reverse();
        let right: Vec<String> = (i + 1..w.len())
            .take_while(|j| !stop(*j))
            .take(5)
            .map(|j| w[j].to_string())
            .collect();
        if !left.is_empty() && !right.is_empty() {
            out.push((left, right));
        }
    }
    out
}

/// Whether `word`, a competition's name ("LIV"), is the stored code of one of the event's own two
/// teams here: it is there once, as the whole of one side of a pair whose other side is the other
/// team, by its code or in full, and the name has no other pair. ("LIV.vs.CHE" is Liverpool and
/// Chelsea. "LIV.Adelaide", "LIV.vs.EVE" and "LIV.vs.EVE - CHE.vs.ARS" are not that game,
/// whatever they are.) Or it is the team's feed, behind the two: "Liverpool vs Chelsea DAZN LIV".
fn own_teams_code(word: &str, w: &[&str], ev: &EventRow, known: &Known) -> bool {
    let (Some(home), Some(away)) = (&ev.home_id, &ev.away_id) else {
        return false;
    };
    let code = |id: &String| names::code_of(&known.teams, id);
    let other = match (code(home), code(away)) {
        (Some(c), _) if c == word => away,
        (_, Some(c)) if c == word => home,
        _ => return false,
    };
    let keys = names::team_keys(&known.teams, ev);
    // What a side is: the word alone, the other team, nothing, or something else.
    #[derive(PartialEq)]
    enum Side {
        Word,
        Other,
        Nothing,
        Else,
    }
    // (a channel or a format word beside a team is no part of its name, "Chelsea 50fps", unless it
    // is the other team's code: "NFO")
    let other_code = code(other);
    let no_name =
        |x: &str| other_code.as_deref() != Some(x) && (noise(x) || release::not_a_name(x));
    let clean_side = |side: &[String], left: bool| clean_side_of(side, left, &no_name);
    // (the word is a league's, which `clean_side` takes off: it is looked for first)
    let side_of = |side: &[String], left: bool| {
        let (beside, rest) = if left {
            (side.last(), &side[..side.len() - 1])
        } else {
            (side.first(), &side[1..])
        };
        let clean = clean_side(side, left);
        if beside.is_some_and(|x| x == word) && clean_side(rest, left).is_empty() {
            Side::Word
        } else if clean.is_empty() && !side.iter().any(|x| x == word) {
            Side::Nothing
        } else if clean.len() == 1 && other_code.as_ref() == clean.first()
            || names::resolve_side(&clean, &keys, false) == names::Resolved::Team(other.clone())
        {
            Side::Other
        } else {
            Side::Else
        }
    };
    let mut at = (0..w.len()).filter(|i| w[*i] == word);
    let (Some(i), None) = (at.next(), at.next()) else {
        return false;
    };
    if i > 0 && w[i - 1] == "dazn" && w.get(i + 1) != Some(&"golf") {
        let team = |side: &[String], left: bool| match names::resolve_side(
            &clean_side(side, left),
            &keys,
            false,
        ) {
            names::Resolved::Team(id) => Some(id),
            _ => None,
        };
        let of_the_two = pairs_of(&w[..i - 1], None).iter().any(|(l, r)| {
            let (l, r) = (team(l, true), team(r, false));
            l.is_some()
                && r.is_some()
                && l != r
                && [&l, &r]
                    .iter()
                    .all(|t| t.as_ref() == Some(home) || t.as_ref() == Some(away))
        });
        if of_the_two {
            return true;
        }
    }
    let pairs: Vec<_> = pairs_of(w, None)
        .iter()
        .map(|(l, r)| (side_of(l, true), side_of(r, false)))
        .filter(|(l, r)| *l != Side::Nothing && *r != Side::Nothing)
        .collect();
    matches!(
        pairs.as_slice(),
        [(Side::Word, Side::Other) | (Side::Other, Side::Word)]
    )
}

/// Whether a side has the surname of one of the event's fighters behind a given name or an initial
/// that is not theirs ("Michel Pereira" for the stored "Alex Pereira"), by the matcher's own
/// rule (`names::same_fighter`). The surname alone fits, and so does anything before it where the
/// stored name is only a surname. Words that stand before the names of a card (`before_names`: a
/// place, a channel) are not a given name.
fn same_surname_only(side: &[String], event: &str, before_names: &dyn Fn(&str) -> bool) -> bool {
    let side = names::fold_initials(side.to_vec());
    let fighters = event.rsplit_once(':').map_or(event, |(_, x)| x);
    let fighters = names::tokens(fighters);
    let fighters: Vec<&[String]> = fighters
        .split(|w| matches!(w.as_str(), "vs" | "v" | "versus"))
        .map(trimmed)
        .collect();
    let Some((end, same)) = (0..side.len()).rev().find_map(|i| {
        let same: Vec<_> = fighters
            .iter()
            .filter(|f| f.last() == Some(&side[i]))
            .collect();
        (!same.is_empty()).then_some((i, same))
    }) else {
        return false;
    };
    let from = side[..end].iter().take_while(|w| before_names(w)).count();
    let said = &side[from..=end];
    // (a given name cut short or in full is the same one: "Alex" and "Alexander")
    let short_form = |f: &[String]| {
        let (Some(a), Some(b)) = (said.first(), f.first()) else {
            return false;
        };
        said.len() > 1
            && f.len() > 1
            && said[1..] == f[1..]
            && a.len().min(b.len()) >= 3
            && (a.starts_with(b.as_str()) || b.starts_with(a.as_str()))
    };
    !same
        .iter()
        .any(|f| names::same_fighter(said, f) || short_form(f))
}

/// What one name inside a payload claims about this event, compared with the stored event and the
/// part picked (see the module's list). `None`: nothing in it contradicts.
pub fn payload_claims(ev: &EventRow, known: &Known, name: &str, expected: Part) -> Option<Reason> {
    let league = catalog::find(&ev.league)?;
    // (a spaced hyphen between two runs is a pair separator)
    let text = name.replace(" - ", " vs ").replace(" \u{2013} ", " vs ");
    let words = without_ids(crate::title::tokens(&text));
    if words.is_empty() {
        return None;
    }
    let w: Vec<&str> = words.iter().map(String::as_str).collect();
    let says = |claim: Claim| Some(Reason::NamesNotEvent { claim });
    let sport = league.sport;

    // Markers: shows, sequences of words, games, episodes.
    if w.iter().any(|x| release::SHOULDER_WORDS.contains(x)) {
        return says(Claim::Show);
    }
    for (seq, _) in release::SHOULDER_SEQUENCES {
        if w.windows(seq.len()).any(|x| x == *seq) {
            return says(Claim::Show);
        }
    }
    if w.iter().any(|x| release::NON_EVENT_WORDS.contains(x)) {
        return says(Claim::NonEvent);
    }
    if is_episode(&w) {
        return says(Claim::Episode);
    }

    let unspanned = without_seasons(&w);
    let dated: Vec<&str> = unspanned.iter().map(String::as_str).collect();
    let dates = dates_in(&dated);
    let rfc = &time::format_description::well_known::Rfc3339;
    let start = OffsetDateTime::parse(&ev.starts_at, rfc).ok();

    // Parts, by sport.
    match sport {
        Sport::Mma => {
            let mut claimed: Vec<Part> = vec![];
            for s in card_parts(&w) {
                match s {
                    Say::Bout => return says(Claim::OneFight),
                    Say::Part(p) if !claimed.contains(&p) => claimed.push(p),
                    Say::Part(_) => {}
                }
            }
            if claimed.len() > 1 {
                return says(Claim::TwoParts);
            }
            if let Some(p) = claimed.first()
                && *p != expected
            {
                return Some(Reason::WrongPart {
                    said: (*p).into(),
                    expected: expected.into(),
                });
            }
        }
        Sport::Golf => {
            // (a number of a date is not a day or a round: "Opening Day 02.05.2026")
            let mut undated = dated.clone();
            for i in dates.iter().flat_map(Written::words) {
                undated[i] = "";
            }
            let (hints, _) = release::scan_parts(&undated, true);
            let mut rounds: Vec<Part> = vec![];
            for h in hints {
                // (day N is round N, as the release matcher has it)
                let n = match h {
                    release::PartHint::Round(n) => n,
                    release::PartHint::Day(n) if (1..=4).contains(&n) => n,
                    _ => continue,
                };
                if !rounds.contains(&Part::Round(n)) {
                    rounds.push(Part::Round(n));
                }
            }
            if rounds.len() > 1 {
                return says(Claim::TwoRounds);
            }
            if let Some(p) = rounds.first()
                && *p != expected
            {
                return Some(Reason::WrongPart {
                    said: (*p).into(),
                    expected: expected.into(),
                });
            }
            // A day or a round and a date have to be of one day of the tournament.
            let of_a_round = !rounds.is_empty()
                || dated
                    .windows(2)
                    .zip(undated.windows(2))
                    .any(|(a, b)| matches!(a[0], "day" | "round" | "rd") && a[1] != b[1]);
            if let (true, Part::Round(n), Some(start)) = (of_a_round, expected, start) {
                let want = start.date() + time::Duration::days(i64::from(n) - 1);
                let near = |d: &Date| (*d - want).whole_days().abs() <= 1;
                if dates.iter().any(|d| !d.days.iter().any(near)) {
                    return says(Claim::AnotherDay);
                }
            }
        }
        Sport::Soccer | Sport::Basketball | Sport::RugbyUnion | Sport::RugbyLeague => {
            // A round of the competition, not a part: compared with the stored one when there
            // is one, tolerated otherwise.
            let stored: Option<u32> = ev
                .round
                .as_deref()
                .and_then(|r| {
                    r.split(|c: char| !c.is_ascii_digit())
                        .find(|d| !d.is_empty())
                })
                .and_then(|d| d.parse().ok());
            if let Some(m) = stored {
                for (i, x) in w.iter().enumerate() {
                    if matches!(*x, "round" | "matchweek" | "gameweek" | "week" | "mw")
                        && let Some(n) = w
                            .get(i + 1)
                            .filter(|n| is_num(n, 1, 2))
                            .and_then(|n| n.parse::<u32>().ok())
                        && n != m
                    {
                        return says(Claim::AnotherRound);
                    }
                }
            }
        }
    }

    // Dates.
    if let Some(start) = start {
        let first = start.date() - time::Duration::days(1);
        let last = ev
            .ends_at
            .as_deref()
            .and_then(|e| OffsetDateTime::parse(e, rfc).ok())
            .map_or_else(
                // (a tournament without a stored end still lasts its four days)
                || match sport {
                    Sport::Golf => start.date() + time::Duration::days(3),
                    _ => start.date(),
                },
                |e| e.date(),
            )
            + time::Duration::days(1);
        if dates
            .iter()
            .any(|written| written.days.iter().all(|d| *d < first || *d > last))
        {
            return says(Claim::AnotherDay);
        }
    }

    // Other competitions and sports.
    let own: Vec<String> = names::tokens(&ev.name);
    let inside_event = |seq: &[String]| !seq.is_empty() && own.windows(seq.len()).any(|x| x == seq);
    for l in catalog::LEAGUES.iter().filter(|l| l.slug != league.slug) {
        for a in l.aliases {
            let seq = crate::title::tokens(a);
            if seq.is_empty() || inside_event(&seq) {
                continue;
            }
            if league.aliases.iter().any(|m| {
                let mine = crate::title::tokens(m);
                mine.windows(seq.len()).any(|x| x == seq.as_slice())
            }) {
                continue;
            }
            if w.windows(seq.len()).any(|x| x == seq.as_slice())
                && !(seq.len() == 1 && own_teams_code(&seq[0], &w, ev, known))
            {
                return says(Claim::AnotherCompetition);
            }
        }
    }
    if let Some(s) = label_sport(&w)
        && s != sport
    {
        return says(Claim::AnotherSport);
    }
    if sport == Sport::Golf {
        let mine = majors_in(&own);
        if majors_in(&words).iter().any(|m| !mine.contains(m)) {
            return says(Claim::AnotherTournament);
        }
    }

    // Card numbers: every one.
    if sport == Sport::Mma {
        let theirs = card_numbers(&w, league.aliases);
        let own_w: Vec<&str> = own.iter().map(String::as_str).collect();
        let stored = card_numbers(&own_w, league.aliases);
        match stored.first() {
            Some(m) if theirs.iter().any(|n| n != m) => return says(Claim::AnotherCardNumber),
            None if theirs.windows(2).any(|p| p[0] != p[1]) => {
                return says(Claim::TwoCardNumbers);
            }
            _ => {}
        }
    }

    // Pairs, side by side. Each side is first cleaned of what is not a name at either end (league
    // words, series words, dates, part words, rounds and technical words), then judged alone.
    let this_words = participant_words(&ev.name);
    // What stands before the names of a card: its place, a channel, a language, a format word.
    let place = names::tokens(&format!(
        "{} {}",
        ev.name.rsplit_once(':').map_or("", |(x, _)| x),
        ev.venue.as_deref().unwrap_or("")
    ));
    let before_names = |x: &str| noise(x) || release::not_a_name(x) || place.iter().any(|p| p == x);
    let pairs = pairs_of(
        &w,
        if league.teams {
            None
        } else {
            Some(&before_names)
        },
    );
    if !pairs.is_empty() {
        let keys = names::team_keys(&known.teams, ev);
        let mine: Vec<&str> = [&ev.home_id, &ev.away_id]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        for (l, r) in &pairs {
            for side in [clean_side(l, true), clean_side(r, false)] {
                if side.is_empty() {
                    continue;
                }
                if league.teams {
                    // A club: by the matcher's own team resolution. One that is another team of
                    // the league is a contradiction; one that resolves to nobody is tolerated.
                    if let names::Resolved::Team(id) = names::resolve_side(&side, &keys, false)
                        && !mine.is_empty()
                        && !mine.contains(&id.as_str())
                    {
                        return says(Claim::AnotherTeam);
                    }
                } else if let Some(surname) = side.last()
                    && distinctive(surname)
                    && !this_words.contains(surname)
                    && known.others.iter().any(|o| o.contains(surname))
                {
                    // A fighter: only a surname identifies one. The last word of the side is
                    // another stored fighter's surname and none of this event's.
                    return says(Claim::OtherFighters);
                } else if same_surname_only(&side, &ev.name, &before_names) {
                    return says(Claim::OtherFighters);
                }
            }
        }
    }
    None
}

/// The names of a payload judged together.
#[derive(Debug, PartialEq, Eq)]
pub enum PayloadCheck {
    /// Nothing in it contradicts the event and part, and it holds at most one video.
    Fine,
    /// Something in it says it is not this event or part; the sentence says what.
    Contradicts(Reason),
    /// More than one video anywhere in it: this cut files exactly one video.
    SeveralVideos,
}

/// Whether a file name has an extension the code knows as video, importable or not.
fn is_video(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, x)| {
        let x = x.to_ascii_lowercase();
        crate::ingest::VIDEO_EXTENSIONS.contains(&x.as_str())
            || crate::ingest::OTHER_VIDEO.contains(&x.as_str())
    })
}

fn stem(n: &str) -> &str {
    n.rsplit_once('.')
        .filter(|(_, x)| is_video(&format!("a.{x}")))
        .map_or(n, |(s, _)| s)
}

/// Whether the words end with a league's own word or a series word ("UFC", "Fight Night").
fn ends_with_lead(words: &[String]) -> bool {
    let mut leads: Vec<Vec<String>> = catalog::LEAGUES
        .iter()
        .flat_map(|l| l.aliases.iter().map(|a| crate::title::tokens(a)))
        .collect();
    leads.push(vec!["fight".into(), "night".into()]);
    leads
        .iter()
        .any(|l| !l.is_empty() && words.len() >= l.len() && words[words.len() - l.len()..] == l[..])
}

/// Judges the names of a payload: the torrent's own name, every folder of every entry (a folder
/// that holds only text files too), and every video's name. Component boundaries are hard: a
/// date, a season or a pair never runs from one component into the next. The one thing read
/// across a boundary is a league or series word at the end of one component and a number that is
/// the whole of the next (`UFC/333/video.mkv` is `UFC 333`). The videos are counted over the
/// whole payload.
pub fn judge_payload(
    ev: &EventRow,
    known: &Known,
    torrent_name: Option<&str>,
    files: &[String],
    expected: Part,
) -> PayloadCheck {
    let mut names: Vec<String> = torrent_name.iter().map(|n| n.to_string()).collect();
    let mut videos = 0;
    for f in files {
        let parts: Vec<&str> = f.split('/').filter(|c| !c.is_empty()).collect();
        let Some((last, dirs)) = parts.split_last() else {
            continue;
        };
        // (folders of every entry; the base name only of a video)
        names.extend(dirs.iter().map(|d| d.to_string()));
        let video = is_video(f);
        if video {
            videos += 1;
            names.push(stem(last).to_string());
        }
        let comps: Vec<String> = dirs
            .iter()
            .map(|d| d.to_string())
            .chain(video.then(|| stem(last).to_string()))
            .collect();
        for pair in comps.windows(2) {
            let (a, b) = (
                crate::title::tokens(&pair[0]),
                crate::title::tokens(&pair[1]),
            );
            if ends_with_lead(&a) && b.len() == 1 && is_num(&b[0], 1, 3) {
                names.push(format!("{} {}", pair[0], pair[1]));
            }
        }
    }
    names.sort();
    names.dedup();
    for n in &names {
        if let Some(why) = payload_claims(ev, known, n, expected) {
            return PayloadCheck::Contradicts(why);
        }
    }
    if videos > 1 {
        return PayloadCheck::SeveralVideos;
    }
    PayloadCheck::Fine
}
