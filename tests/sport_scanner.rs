//! The payload scanner's coverage, as two tables: every form it recognises contradicts when it
//! differs from the event and passes when it agrees, and ordinary payloads are accepted. The list
//! of forms is the one in the module documentation of `arr::sport::payload`.

use arr::sport::Part;
use arr::sport::data::{EventRow, TeamRow};
use arr::sport::get::{Known, PayloadCheck, judge_payload, payload_claims};

fn ev(name: &str, league: &str, start: &str, end: Option<&str>) -> EventRow {
    EventRow {
        id: format!("event:{league}:1"),
        league: league.into(),
        season: None,
        starts_at: start.into(),
        ends_at: end.map(str::to_string),
        name: name.into(),
        short_name: None,
        home_id: None,
        home_name: None,
        away_id: None,
        away_name: None,
        round: None,
        venue: None,
        state: "played".into(),
    }
}

fn ufc() -> EventRow {
    ev(
        "UFC 334: Gane vs. Hokit",
        "ufc",
        "2026-05-09T22:00:00Z",
        None,
    )
}

fn fighters() -> Known {
    Known {
        teams: vec![],
        others: vec![
            vec!["oliveira".into(), "lopes".into()],
            vec!["ankalaev".into(), "rountree".into()],
        ],
    }
}

fn team(id: &str, name: &str) -> TeamRow {
    TeamRow {
        league: "premier-league".into(),
        id: id.into(),
        name: name.into(),
        short_name: None,
        abbreviation: None,
    }
}

fn game() -> (EventRow, Known) {
    let mut e = ev(
        "Chelsea v Everton",
        "premier-league",
        "2026-11-07T15:00:00Z",
        None,
    );
    e.home_id = Some("1".into());
    e.home_name = Some("Chelsea".into());
    e.away_id = Some("2".into());
    e.away_name = Some("Everton".into());
    let teams = vec![
        team("1", "Chelsea"),
        team("2", "Everton"),
        team("3", "Fulham"),
        team("4", "Arsenal"),
    ];
    (
        e,
        Known {
            teams,
            others: vec![],
        },
    )
}

fn check(e: &EventRow, k: &Known, name: &str, part: Part) -> Option<String> {
    payload_claims(e, k, name, part).map(|r| r.render())
}

#[test]
fn every_form_in_the_list_contradicts_when_it_differs_and_passes_when_it_agrees() {
    let (e, k) = (ufc(), fighters());
    // (what, differing name, agreeing name, part)
    let table: &[(&str, &str, &str, Part)] = &[
        // dates: four-digit year in any order, any separator
        (
            "date YMD dots",
            "UFC.2026.01.01",
            "UFC.2026.05.09",
            Part::Whole,
        ),
        ("date YMD dashes", "2026-01-01", "2026-05-09", Part::Whole),
        (
            "date YMD underscores",
            "2026_01_01",
            "2026_05_09",
            Part::Whole,
        ),
        ("date YMD spaces", "2026 01 01", "2026 05 09", Part::Whole),
        ("date DMY", "01.01.2026", "09.05.2026", Part::Whole),
        ("date DMY dashes", "01-01-2026", "09-05-2026", Part::Whole),
        ("date MDY", "01.31.2026", "05.09.2026", Part::Whole),
        ("date compact YMD", "20260101", "20260509", Part::Whole),
        ("date compact DMY", "01012026", "09052026", Part::Whole),
        ("date compact MDY", "12312026", "05092026", Part::Whole),
        // two-digit year
        ("date DMY short year", "01.01.26", "09.05.26", Part::Whole),
        (
            "date short year dashes",
            "01-01-26",
            "09-05-26",
            Part::Whole,
        ),
        // month names
        (
            "date month abbreviation",
            "Jan.01.2026",
            "May.09.2026",
            Part::Whole,
        ),
        (
            "date month name day first",
            "1 January 2026",
            "9 May 2026",
            Part::Whole,
        ),
        (
            "date month name, dotted",
            "01.Jan.2026",
            "09.May.2026",
            Part::Whole,
        ),
        // card numbers: every one, and across the path
        ("card number", "UFC.333", "UFC.334", Part::Whole),
        (
            "card number, second",
            "UFC.334.UFC.333",
            "UFC.334.UFC.334",
            Part::Whole,
        ),
        (
            "series number",
            "UFC.Fight.Night.293",
            "UFC.334",
            Part::Whole,
        ),
        // pairs
        (
            "pair vs, other fighters",
            "Gane.vs.Lopes",
            "Gane.vs.Hokit",
            Part::Whole,
        ),
        ("pair x", "Oliveira.x.Lopes", "Gane.x.Hokit", Part::Whole),
        ("pair v", "Rountree.v.Hokit", "Gane.v.Hokit", Part::Whole),
        (
            "pair versus",
            "Ankalaev.versus.Gane",
            "Gane.versus.Hokit",
            Part::Whole,
        ),
        (
            "pair spaced hyphen",
            "Gane - Lopes",
            "Gane - Hokit",
            Part::Whole,
        ),
        (
            "pair after technical words",
            "1080p.Oliveira.vs.Lopes",
            "1080p.Gane.vs.Hokit",
            Part::Whole,
        ),
        // parts
        ("part prelims", "Prelims", "Main.Card", Part::Main),
        ("part prelim", "Prelim", "Main.Card", Part::Main),
        (
            "part preliminary card",
            "Preliminary.Card",
            "Main.Card",
            Part::Main,
        ),
        (
            "part preliminaries",
            "Preliminaries",
            "Main.Card",
            Part::Main,
        ),
        (
            "part early prelims",
            "Early.Prelims",
            "Main.Card",
            Part::Main,
        ),
        (
            "part early preliminary card",
            "Early.Preliminary.Card",
            "Main.Card",
            Part::Main,
        ),
        (
            "part main card for whole",
            "Main.Card",
            "Full.Event",
            Part::Whole,
        ),
        (
            "part full event for main",
            "Full.Event",
            "Main.Card",
            Part::Main,
        ),
        (
            "part full card for prelims",
            "Full.Card",
            "Prelims",
            Part::Prelims,
        ),
        (
            "part complete for main",
            "Complete",
            "Main.Card",
            Part::Main,
        ),
        (
            "part main event is one fight",
            "Main.Event",
            "Main.Card",
            Part::Main,
        ),
        (
            "part two in one name",
            "Main.Card.1080p.Prelims",
            "Main.Card.1080p",
            Part::Main,
        ),
        (
            "part Spanish preliminares",
            "Preliminares",
            "Cartelera.Principal",
            Part::Main,
        ),
        (
            "part Spanish cartelera preliminar",
            "Cartelera.Preliminar",
            "Cartelera.Principal",
            Part::Main,
        ),
        (
            "part Spanish estelar for prelims",
            "Estelar",
            "Preliminares",
            Part::Prelims,
        ),
        (
            "part Portuguese card preliminar",
            "Card.Preliminar",
            "Card.Principal",
            Part::Main,
        ),
        // markers
        ("shoulder word", "Countdown", "Main.Card", Part::Main),
        (
            "press conference",
            "UFC.334.Press.Conference",
            "UFC.334.Main.Card",
            Part::Main,
        ),
        (
            "weigh in",
            "UFC.334.Weigh.In",
            "UFC.334.Main.Card",
            Part::Main,
        ),
        (
            "post fight",
            "UFC.334.Post.Fight.Show",
            "UFC.334.Main.Card",
            Part::Main,
        ),
        (
            "behind the scenes",
            "Behind.The.Scenes",
            "Main.Card",
            Part::Main,
        ),
        ("episode SxxExx", "UFC.S01E02", "UFC.334", Part::Whole),
        ("episode Sxx.Exx", "UFC.S01.E02", "UFC.334", Part::Whole),
        ("episode Sxx Exx", "UFC S01 E02", "UFC 334", Part::Whole),
        ("episode 1x02", "UFC 1x02", "UFC 334", Part::Whole),
        ("episode word", "UFC.Episode.2", "UFC.334", Part::Whole),
        ("episode ep", "UFC.Ep.2", "UFC.334", Part::Whole),
        // leagues and sports
        ("another league", "NBA.Finals", "UFC.334", Part::Whole),
        ("another sport", "Basketball", "UFC.334", Part::Whole),
    ];
    for (what, bad, good, part) in table {
        assert!(
            check(&e, &k, bad, *part).is_some(),
            "{what}: {bad} should contradict"
        );
        assert!(
            check(&e, &k, good, *part).is_none(),
            "{what}: {good} should pass: {:?}",
            check(&e, &k, good, *part)
        );
    }
    // Card numbers across the path: the components alone say nothing, the whole path says 333.
    let files = vec!["UFC/333/video.mkv".to_string()];
    assert!(matches!(
        judge_payload(&e, &k, None, &files, Part::Main),
        PayloadCheck::Contradicts(_)
    ));
    let files = vec!["UFC/334/video.mkv".to_string()];
    assert_eq!(
        judge_payload(&e, &k, None, &files, Part::Main),
        PayloadCheck::Fine
    );
    // Ambiguous day and month: it contradicts only when no reading is within a day of the event.
    let mut may = ufc();
    may.starts_at = "2026-05-09T22:00:00Z".into();
    assert!(
        check(&may, &k, "05.09.2026", Part::Whole).is_none(),
        "MDY reading"
    );
    assert!(
        check(&may, &k, "09.05.2026", Part::Whole).is_none(),
        "DMY reading"
    );
    let mut sep = ev("UFC 335: A vs. B", "ufc", "2026-09-05T22:00:00Z", None);
    sep.id = "event:ufc:2".into();
    assert!(
        check(&sep, &k, "05.09.2026", Part::Whole).is_none(),
        "ambiguous: one reading fits"
    );
    assert!(check(&sep, &k, "05.09.2027", Part::Whole).is_some());
    // The tournament's days and a golf round.
    let golf = ev(
        "KPMG Women's PGA Championship",
        "lpga-tour",
        "2026-06-25T12:00:00Z",
        Some("2026-06-28T21:00:00Z"),
    );
    for (name, part, contradicts) in [
        ("2026.06.27", Part::Round(3), false),
        ("2026.06.10", Part::Round(3), true),
        ("Round.3", Part::Round(3), false),
        ("Round.2", Part::Round(3), true),
        ("Round.2.Round.3", Part::Round(3), true),
        ("video", Part::Round(3), false),
        ("1080p", Part::Round(3), false),
        ("The.Masters", Part::Round(3), true),
        ("KPMG.Womens.PGA.Championship", Part::Round(3), false),
    ] {
        assert_eq!(
            check(&golf, &Known::default(), name, part).is_some(),
            contradicts,
            "golf {name}"
        );
    }
    // Clubs, side by side: a side that is another club contradicts, even if the other is right.
    let (g, gk) = game();
    for (name, contradicts) in [
        ("Chelsea.vs.Everton", false),
        ("Everton.v.Chelsea", false),
        ("Chelsea.vs.Fulham", true),
        ("Arsenal.v.Everton", true),
        ("Chelsea.x.Arsenal", true),
        ("Chelsea.vs.Somebody.Else", false),
    ] {
        assert_eq!(
            check(&g, &gk, name, Part::Whole).is_some(),
            contradicts,
            "club {name}"
        );
    }
    // A round of a team sport is a round of the competition, not a part.
    let mut nrl = ev("Sharks v Panthers", "nrl", "2026-05-09T09:00:00Z", None);
    nrl.round = Some("Round 12".into());
    for (name, contradicts) in [
        ("NRL.2026.Round.12", false),
        ("NRL.2026.Round.12.Sharks.vs.Panthers", false),
        ("Round.12", false),
        ("Round.13", true),
        ("Matchweek.9", true),
        ("Sharks.v.Panthers", false),
    ] {
        if arr::sport::catalog::find("nrl").is_some() {
            assert_eq!(
                check(&nrl, &Known::default(), name, Part::Whole).is_some(),
                contradicts,
                "nrl {name}"
            );
        }
    }
    nrl.round = None;
    if arr::sport::catalog::find("nrl").is_some() {
        assert!(check(&nrl, &Known::default(), "NRL.2026.Round.12", Part::Whole).is_none());
        assert!(check(&nrl, &Known::default(), "Matchweek.9", Part::Whole).is_none());
    }
}

#[test]
fn ordinary_payloads_are_accepted() {
    let (e, k) = (ufc(), fighters());
    let main = "UFC.334.Gane.vs.Hokit.Main.Card.1080p.WEB-DL.H264-DARKSPORT";
    // Names that claim nothing, and names that claim what is true.
    for (name, part) in [
        ("video", Part::Main),
        ("1080p", Part::Main),
        ("1080p-DARKSPORT", Part::Main),
        ("1080p.WEB-DL.H264-DARKSPORT", Part::Main),
        // a group tag that is a number
        ("UFC.334.Main.Card.1080p.WEB-DL-1234", Part::Main),
        ("UFC.334.Main.Card.1080p.WEB-DL.H264-2026", Part::Main),
        // given names and initials
        ("Ciryl.vs.Josh", Part::Main),
        ("C.Gane.vs.J.Hokit", Part::Main),
        ("Gane.vs.Hokit", Part::Main),
        ("Hokit.v.Gane", Part::Main),
        // a labelled checksum, an id in brackets, a hex run
        ("video.CRC32.20240101", Part::Main),
        ("video.[CRC32.20240101]", Part::Main),
        ("video.[ABCD1234]", Part::Main),
        ("video.0123456789abcdef", Part::Main),
        ("video.MD5.20231231", Part::Main),
        // a lone year; a year in a resolution or codec token
        ("UFC.334.2026", Part::Main),
        ("UFC.334.Main.Card.2160p.HEVC.DDP5.1.Atmos", Part::Main),
        // the dates that agree
        ("UFC.334.2026.05.09.Main.Card", Part::Main),
        ("UFC.334.20260509", Part::Main),
        ("UFC.334.09.05.2026", Part::Main),
        ("UFC.334.9.May.2026", Part::Main),
        // each part by its own name
        ("UFC.334.Prelims.1080p.WEB-DL.H264.Fight-BB", Part::Prelims),
        (
            "UFC.334.Early.Prelims.720p.WEB-DL.H264.Fight-BB",
            Part::EarlyPrelims,
        ),
        ("UFC.334.Preliminary.Card.1080p", Part::Prelims),
        ("UFC.334.Full.Event.1080p", Part::Whole),
        ("UFC.334.Cartelera.Principal", Part::Main),
        (main, Part::Main),
    ] {
        assert!(
            check(&e, &k, name, part).is_none(),
            "{name}: {:?}",
            check(&e, &k, name, part)
        );
    }
    // Whole payloads: a typical scene folder and file, the extras, the torrent name repeated in
    // the file name, a file named with a resolution and a group only.
    let ok = |name: Option<&str>, files: &[&str], part: Part| {
        let files: Vec<String> = files.iter().map(|f| f.to_string()).collect();
        judge_payload(&e, &k, name, &files, part)
    };
    assert_eq!(
        ok(
            Some(main),
            &[
                &format!("{main}/{main}.mkv"),
                &format!("{main}/{main}.nfo"),
                &format!("{main}/{main}.sfv"),
                &format!("{main}/{main}.srt"),
                &format!("{main}/Proof/proof.jpg"),
                &format!("{main}/readme.txt"),
            ],
            Part::Main
        ),
        PayloadCheck::Fine
    );
    assert_eq!(
        ok(Some(main), &[&format!("{main}.mkv")], Part::Main),
        PayloadCheck::Fine
    );
    assert_eq!(
        ok(Some(main), &["1080p-DARKSPORT.mkv"], Part::Main),
        PayloadCheck::Fine
    );
    // A team sport: the competition's round in a folder.
    let (g, gk) = game();
    let files = vec!["Premier.League.2026.Round.12/Chelsea.vs.Everton.1080p.mkv".to_string()];
    assert_eq!(
        judge_payload(&g, &gk, None, &files, Part::Whole),
        PayloadCheck::Fine
    );
    // A second video of any container is a second video.
    for extra in [
        "bonus.flv",
        "Sample/sample.mkv",
        ".hidden/x.mkv",
        "d.iso",
        "a/b/c.avi",
    ] {
        assert_eq!(
            ok(Some(main), &["video.mkv", extra], Part::Main),
            PayloadCheck::SeveralVideos,
            "{extra}"
        );
    }
}

#[test]
fn the_reasons_a_person_sees_are_rendered_from_typed_values() {
    use arr::sport::reason::Reason;
    let golf = ev(
        "KPMG Women's PGA Championship",
        "lpga-tour",
        "2026-06-25T12:00:00Z",
        Some("2026-06-28T21:00:00Z"),
    );
    // A wrong golf round keeps its reason (it used to become the generic sentence).
    let r = payload_claims(&golf, &Known::default(), "Round.2", Part::Round(3)).unwrap();
    assert_eq!(r.render(), "the download says it is round 2, not round 3");
    // The common failures, as a person reads them.
    let (e, k) = (ufc(), fighters());
    assert_eq!(
        payload_claims(&e, &k, "UFC.333", Part::Main)
            .unwrap()
            .render(),
        "the download's own names are not this event (another card number)"
    );
    assert_eq!(
        payload_claims(&e, &k, "Prelims", Part::Main)
            .unwrap()
            .render(),
        "the download says it is the prelims, not the main card"
    );
    assert_eq!(
        Reason::SeveralVideos.render(),
        "more than one video file; this copy needs picking apart by hand"
    );
    assert_eq!(
        Reason::AlreadyHave.render(),
        "Arr already has a file for this part of the event; nothing is overwritten"
    );
    assert!(
        Reason::NoSpace {
            free_mib: 100,
            needed_mib: 4096,
            min_mib: 0
        }
        .render()
        .starts_with("not enough free space in the library")
    );
    assert!(
        Reason::ClientSignIn
            .render()
            .contains("sign in to the download client")
    );
    assert!(
        Reason::ClientUnreachable
            .render()
            .contains("could not reach the download client")
    );
    assert!(
        Reason::ClientRefused
            .render()
            .contains("refused this torrent")
    );
    assert!(Reason::ClientNoSpace.render().contains("no space"));
}

// ------------------------------------------------------------------------------ round 5

#[test]
fn a_year_anywhere_in_a_date_and_a_season_that_is_not_one() {
    let (e, k) = (ufc(), fighters());
    // The 9 May 2026 card: the year first, in the middle and last, with every separator and
    // compact; a different day contradicts, the right day passes.
    for (bad, good) in [
        ("01.2026.01", "09.2026.05"),
        ("01-2026-01", "09-2026-05"),
        ("01_2026_01", "05_2026_09"),
        ("01 2026 01", "09 2026 05"),
        ("01202601", "09202605"),
        ("20260101", "20260509"),
        ("20260901", "20260905"),
        ("01012026", "09052026"),
    ] {
        assert!(check(&e, &k, bad, Part::Whole).is_some(), "{bad}");
        assert!(
            check(&e, &k, good, Part::Whole).is_none(),
            "{good}: {:?}",
            check(&e, &k, good, Part::Whole)
        );
    }
    // A season span is never a date: `2026-27` followed by a day and a month is the season, then
    // a date of its own.
    for name in ["2026-27", "2026-2027", "2026.27", "UFC.2026-27.09.05.2026"] {
        assert!(
            check(&e, &k, name, Part::Whole).is_none(),
            "{name}: {:?}",
            check(&e, &k, name, Part::Whole)
        );
    }
    assert!(check(&e, &k, "2026-27.01.01.2026", Part::Whole).is_some());
}

#[test]
fn only_a_surname_identifies_a_fighter() {
    let e = ufc();
    // Another card of the league: "Josh Emmett vs. Kevin Vallejos".
    let k = Known {
        teams: vec![],
        others: vec![vec!["emmett".into(), "vallejos".into()]],
    };
    // Given names are never a contradiction.
    for name in [
        "Ciryl.vs.Josh",
        "Josh.vs.Kevin",
        "Ciryl.Gane.vs.Josh",
        "C.Gane.vs.Kevin.Vallej",
    ] {
        assert!(
            check(&e, &k, name, Part::Whole).is_none(),
            "{name}: {:?}",
            check(&e, &k, name, Part::Whole)
        );
    }
    // A surname of another stored fighter is, even with the right other side.
    for name in ["Gane.vs.Emmett", "Vallejos.v.Hokit", "Josh.Emmett.vs.Hokit"] {
        assert!(check(&e, &k, name, Part::Whole).is_some(), "{name}");
    }
    // A surname of this event's own is fine.
    let own = Known {
        teams: vec![],
        others: vec![vec!["gane".into(), "other".into()]],
    };
    assert!(check(&e, &own, "Gane.vs.Hokit", Part::Whole).is_none());
    // The surnames the code takes from a name.
    use arr::sport::payload::surnames_of;
    assert_eq!(
        surnames_of("UFC Fight Night: Josh Emmett vs. Kevin Vallejos"),
        ["emmett", "vallejos"]
    );
    assert_eq!(
        surnames_of("UFC 300: Jon Jones Jr vs. Stipe Miocic"),
        ["jones", "miocic"]
    );
    assert_eq!(
        surnames_of("UFC 301: Pantoja vs. Royval"),
        ["pantoja", "royval"]
    );
}

#[test]
fn a_side_is_cleaned_of_what_is_not_a_name_before_it_is_resolved() {
    let (g, gk) = game();
    // Chelsea v Everton: a wrong team behind a league prefix, a date prefix, a round prefix or a
    // technical suffix, on either side, still contradicts; the right ones pass.
    for (name, contradicts) in [
        ("EPL.Arsenal.vs.Everton.1080p", true),
        ("Premier.League.Arsenal.v.Everton", true),
        ("Chelsea.vs.EPL.Fulham", true),
        ("2026.11.07.Arsenal.vs.Everton", true),
        ("Round.12.Arsenal.vs.Everton", true),
        ("Arsenal.vs.Everton.Round.12", true),
        ("Chelsea.vs.Arsenal.1080p.WEB-DL", true),
        ("Chelsea.vs.Arsenal.Group.H", true),
        ("Group.H.Arsenal.vs.Everton", true),
        ("EPL.Chelsea.vs.Everton.1080p", false),
        ("2026.11.07.Chelsea.vs.Everton", false),
        ("Round.12.Chelsea.vs.Everton", false),
        ("Chelsea.vs.Everton.Round.12", false),
        ("Group.H.Chelsea.vs.Everton.1080p.WEB-DL", false),
    ] {
        assert_eq!(
            check(&g, &gk, name, Part::Whole).is_some(),
            contradicts,
            "{name}: {:?}",
            check(&g, &gk, name, Part::Whole)
        );
    }
}

#[test]
fn components_are_hard_boundaries_and_every_folder_is_judged() {
    let g = {
        let mut e = ev(
            "Chelsea v Everton",
            "premier-league",
            "2026-11-07T15:00:00Z",
            None,
        );
        e.home_id = Some("1".into());
        e.home_name = Some("Chelsea".into());
        e.away_id = Some("2".into());
        e.away_name = Some("Everton".into());
        e
    };
    let (_, gk) = game();
    let ok = |f: &str| judge_payload(&g, &gk, None, &[f.to_string()], Part::Whole);
    // A season folder and a dated file: no date is invented across the boundary.
    assert_eq!(
        ok("EPL/2026-27/07.11.2026.Chelsea.vs.Everton.1080p.mkv"),
        PayloadCheck::Fine
    );
    assert_eq!(
        ok("EPL/2026/27/07.11.2026.Chelsea.vs.Everton.mkv"),
        PayloadCheck::Fine
    );
    // A folder that holds only text files is still judged (a card number, a part, a date).
    let e = ufc();
    let k = fighters();
    let files = vec!["video.mkv".to_string(), "UFC.333/readme.nfo".to_string()];
    assert!(matches!(
        judge_payload(&e, &k, Some("UFC.334.Main.Card"), &files, Part::Main),
        PayloadCheck::Contradicts(_)
    ));
    let files = vec!["video.mkv".to_string(), "Prelims/notes.txt".to_string()];
    assert!(matches!(
        judge_payload(&e, &k, None, &files, Part::Main),
        PayloadCheck::Contradicts(_)
    ));
    // A text file's own name is not judged (only a video's).
    let files = vec!["video.mkv".to_string(), "UFC.333.nfo".to_string()];
    assert_eq!(
        judge_payload(&e, &k, None, &files, Part::Main),
        PayloadCheck::Fine
    );
    // The one reading across a boundary: a league word and a number that is the whole of the next.
    assert!(matches!(
        judge_payload(&e, &k, None, &["UFC/333/video.mkv".to_string()], Part::Main),
        PayloadCheck::Contradicts(_)
    ));
    assert_eq!(
        judge_payload(&e, &k, None, &["UFC/334/video.mkv".to_string()], Part::Main),
        PayloadCheck::Fine
    );
}

#[test]
fn every_alias_of_a_major_takes_part_in_the_golf_check() {
    // Round 1 of the Masters picked: another major under any of its names contradicts.
    let masters = ev(
        "Masters Tournament",
        "pga-tour",
        "2026-04-09T12:00:00Z",
        Some("2026-04-12T21:00:00Z"),
    );
    let k = Known::default();
    for other in [
        "The.Open.2026.Round.1",
        "Open.Championship.Round.1",
        "British.Open.Round.1",
        "The.Open.Championship.Round.1",
        "US.Open.Round.1",
        "U.S.Open.Round.1",
        "U.S..Open.Round.1",
        "PGA.Championship.Round.1",
    ] {
        assert!(
            check(&masters, &k, other, Part::Round(1)).is_some(),
            "{other}"
        );
    }
    for same in [
        "The.Masters.Round.1",
        "Masters.Tournament.Round.1",
        "Masters.Round.1",
        "Round.1",
    ] {
        assert!(
            check(&masters, &k, same, Part::Round(1)).is_none(),
            "{same}: {:?}",
            check(&masters, &k, same, Part::Round(1))
        );
    }
    // And the reverse: The Open picked, the Masters contradicts, The Open in any form passes.
    let open = ev(
        "The Open Championship",
        "pga-tour",
        "2026-07-16T12:00:00Z",
        Some("2026-07-19T21:00:00Z"),
    );
    assert!(check(&open, &k, "The.Masters.Round.1", Part::Round(1)).is_some());
    for same in [
        "The.Open.Round.1",
        "British.Open.Round.1",
        "Open.Championship.Round.1",
    ] {
        assert!(check(&open, &k, same, Part::Round(1)).is_none(), "{same}");
    }
}

// ------------------------------------------------------------------------------ round 6

#[test]
fn a_rematch_ordinal_and_a_suffix_are_not_the_surname() {
    use arr::sport::payload::{participant_words, surnames_of};
    // The surname is the last word once a trailing ordinal or suffix is off.
    assert_eq!(
        surnames_of("PFL Austin: Eblen vs. Kasanganay 2"),
        ["eblen", "kasanganay"]
    );
    assert_eq!(
        surnames_of("PFL Austin: Eblen vs. Kasanganay II"),
        ["eblen", "kasanganay"]
    );
    assert_eq!(
        surnames_of("PFL Austin: Eblen vs. Kasanganay 3"),
        ["eblen", "kasanganay"]
    );
    assert_eq!(
        surnames_of("UFC 300: Alexander Volkanovski Jr vs. Ilia Topuria"),
        ["volkanovski", "topuria"]
    );
    // A multi-word surname is read by its last word; the event's own fighters pass by any word.
    assert_eq!(
        surnames_of("UFC 1: Junior dos Santos vs. Rodrigo de la Rosa"),
        ["santos", "rosa"]
    );
    assert_eq!(
        surnames_of("UFC 2: Joao Cortes Acosta vs. Someone Else"),
        ["acosta", "else"]
    );
    assert!(
        participant_words("UFC 1: Junior dos Santos vs. Cain Velasquez")
            .contains(&"dos".to_string())
    );

    let e = ev(
        "PFL Austin: Eblen vs. Kasanganay 2",
        "ufc",
        "2026-05-09T22:00:00Z",
        None,
    );
    let neighbours = Known {
        teams: vec![],
        others: vec![
            surnames_of("PFL Austin: Kasanganay vs. Someone"),
            surnames_of("PFL Houston: Eblen vs. Another 3"),
        ],
    };
    for name in [
        "PFL.Austin.Eblen.vs.Kasanganay.2.Full.Event.720p-NX",
        "PFL.Austin.Eblen.vs.Kasanganay.II.Full.Event.720p-NX",
        "PFL.Austin.Eblen.vs.Kasanganay.3.720p-NX",
        "Eblen.vs.Kasanganay.Jr",
        "Kasanganay.2.vs.Eblen",
    ] {
        assert!(
            check(&e, &neighbours, name, Part::Whole).is_none(),
            "{name}: {:?}",
            check(&e, &neighbours, name, Part::Whole)
        );
    }
    // Another event's fighter is still another fighter.
    assert!(check(&e, &neighbours, "Eblen.vs.Someone.2", Part::Whole).is_some());
    // A Jr fighter and a multi-word surname of the picked event always pass.
    let jr = ev(
        "UFC 300: Alexander Volkanovski Jr vs. Ilia Topuria",
        "ufc",
        "2026-05-09T22:00:00Z",
        None,
    );
    let k = Known {
        teams: vec![],
        others: vec![surnames_of("UFC 299: Volkanovski vs. Other")],
    };
    assert!(check(&jr, &k, "Volkanovski.Jr.vs.Topuria", Part::Whole).is_none());
    assert!(check(&jr, &k, "Volkanovski.vs.Topuria", Part::Whole).is_none());
    let dos = ev(
        "UFC 1: Junior dos Santos vs. Cain Velasquez",
        "ufc",
        "2026-05-09T22:00:00Z",
        None,
    );
    let k = Known {
        teams: vec![],
        others: vec![surnames_of("UFC 2: Santos vs. Other")],
    };
    assert!(check(&dos, &k, "Dos.Santos.vs.Velasquez", Part::Whole).is_none());
    assert!(check(&dos, &k, "Santos.vs.Velasquez", Part::Whole).is_none());
}

// ------------------------------------------------------------------------------ round 7

/// Each name on a game of 9 May 2026: `true` is a contradiction.
fn on_the_ninth_of_may(league: &str, table: &[(&str, bool)]) {
    let e = ev("Home v Away", league, "2026-05-09T19:00:00Z", None);
    for (name, contradicts) in table {
        assert_eq!(
            check(&e, &Known::default(), name, Part::Whole).is_some(),
            *contradicts,
            "{league} {name}: {:?}",
            check(&e, &Known::default(), name, Part::Whole)
        );
    }
}

#[test]
fn a_number_beside_a_date_is_not_part_of_it() {
    on_the_ninth_of_may(
        "ligue-1",
        &[
            ("Ligue.1.2026.05.09.Lyon.vs.Nice.1080p", false),
            ("Ligue 1 2026-05-09 Lyon vs Nice", false),
            ("Ligue.1.09.05.2026.Lyon.vs.Nice", false),
            ("Ligue.1.09.05.26.Lyon.vs.Nice", false),
            ("Ligue.1.Round.33.2026.05.09", false),
            ("Ligue.1.2025-26.Round.33.09.05.2026", false),
            ("Ligue.1.5.2026.05.09", false),
            // the same names with another day
            ("Ligue.1.2026.05.16.Lyon.vs.Nice.1080p", true),
            ("Ligue 1 2026-05-16 Lyon vs Nice", true),
            ("Ligue.1.16.05.2026.Lyon.vs.Nice", true),
            ("Ligue.1.16.05.26.Lyon.vs.Nice", true),
            ("Ligue.1.Round.33.2026.05.16", true),
            ("Ligue.1.2025-26.Round.33.16.05.2026", true),
        ],
    );
    on_the_ninth_of_may(
        "top-14",
        &[
            ("Top.14.2026.05.09.Toulon.vs.Pau", false),
            ("Top.14.09.05.2026.Toulon.vs.Pau", false),
            ("Top.14.09.05.26.Toulon.vs.Pau", false),
            ("Top.14.2026.05.16.Toulon.vs.Pau", true),
            ("Top.14.16.05.2026.Toulon.vs.Pau", true),
            ("Top.14.16.05.26.Toulon.vs.Pau", true),
        ],
    );
    on_the_ninth_of_may(
        "premier-league",
        &[
            ("EPL.Round.5.2026.05.09", false),
            ("EPL.Matchweek.12.09.05.2026", false),
            ("EPL.Matchweek.12.09.05.26", false),
            ("EPL.12.2026.05.09", false),
            // a kick-off time after the date
            ("EPL.2026.05.09.20.45", false),
            ("EPL.09.05.2026.20.45", false),
            ("EPL.9.May.2026.12.30", false),
            // (or the 30th of December: not clear, so not taken)
            ("EPL.09.05.2026.12.30", true),
            ("EPL.Round.5.2026.05.16", true),
            ("EPL.Matchweek.12.16.05.2026", true),
            ("EPL.Matchweek.12.16.05.26", true),
            ("EPL.2026.05.16.20.45", true),
            ("EPL.16.05.2026.20.45", true),
            ("EPL.16.05.2026.12.30", true),
            // two dates, one of them another day
            ("EPL.2026.05.09.2026.05.16", true),
            ("EPL.09.05.2026.16.05.2026", true),
            // forms that stand alone are still dates
            ("EPL.Round.16.05.2026", true),
            ("EPL.16.05.26", true),
            ("EPL.Week.16.05.26.05.2026", true),
            ("EPL.Week.16.05.09.05.2026", false),
            ("EPL.09.05.26.05.2026", true),
            ("EPL.16.2026.05", true),
        ],
    );
    // What was left aside never makes another day's name fit: the time after a date, the start
    // of a longer number run, a short date with a year behind it.
    for (start, name) in [
        ("2026-12-30T19:00:00Z", "EPL.09.05.2026.12.30"),
        ("2026-12-30T19:00:00Z", "EPL.Round.7.11.2026.12.30"),
        ("2026-05-01T19:00:00Z", "Ligue.1.2026.05.09"),
        ("2026-05-01T19:00:00Z", "Ligue.1.5.2026.05.09"),
        ("2026-05-01T19:00:00Z", "EPL.Round.1.5.2026.05.09"),
        ("2026-11-26T19:00:00Z", "EPL.7.11.26.2026"),
    ] {
        let e = ev("Home v Away", "premier-league", start, None);
        let e = EventRow {
            league: if name.starts_with("Ligue") {
                "ligue-1".into()
            } else {
                e.league.clone()
            },
            ..e
        };
        assert!(
            check(&e, &Known::default(), name, Part::Whole).is_some(),
            "{start} {name}"
        );
    }
}

#[test]
fn a_side_ends_at_the_next_separator() {
    let (g, gk) = game();
    for (name, contradicts) in [
        ("EPL - Arsenal vs Everton", true),
        ("EPL - Arsenal vs Everton - 1080p", true),
        ("EPL - Chelsea vs Fulham - 1080p", true),
        ("EPL - Arsenal - Everton - 1080p", true),
        ("Premier League - Matchweek 11 - Fulham vs Everton", true),
        ("Chelsea x Everton v Arsenal", true),
        ("EPL - Chelsea vs Everton", false),
        ("EPL - Chelsea vs Everton - 1080p", false),
        ("EPL - Everton - Chelsea - 1080p", false),
        ("EPL - Chelsea vs Everton - Stamford Bridge", false),
        ("EPL - Chelsea vs Somebody Else - 1080p", false),
    ] {
        assert_eq!(
            check(&g, &gk, name, Part::Whole).is_some(),
            contradicts,
            "{name}: {:?}",
            check(&g, &gk, name, Part::Whole)
        );
    }
    let (e, k) = (ufc(), fighters());
    for (name, contradicts) in [
        ("UFC 334 - Gane vs Lopes - 1080p", true),
        ("UFC 334 - Oliveira vs Hokit - 1080p", true),
        ("UFC 334 - Gane vs Hokit - 1080p", false),
        ("UFC 334 - Ciryl Gane vs Josh Hokit - Main Card", false),
    ] {
        assert_eq!(
            check(&e, &k, name, Part::Main).is_some(),
            contradicts,
            "{name}: {:?}",
            check(&e, &k, name, Part::Main)
        );
    }
    // A `v` that is a letter of a name does not end the side.
    let mut ajax = ev(
        "Stuttgart v Ajax",
        "champions-league",
        "2026-11-07T20:00:00Z",
        None,
    );
    ajax.home_id = Some("1".into());
    ajax.home_name = Some("Stuttgart".into());
    ajax.away_id = Some("2".into());
    ajax.away_name = Some("Ajax".into());
    let k = Known {
        teams: vec![team("1", "Stuttgart"), team("2", "Ajax"), team("3", "PSV")],
        others: vec![],
    };
    assert!(check(&ajax, &k, "P.S.V. vs Ajax", Part::Whole).is_some());
    assert!(check(&ajax, &k, "Stuttgart vs Ajax", Part::Whole).is_none());
}

#[test]
fn liv_is_liverpool_only_beside_the_other_team_of_its_game() {
    let coded = |id: &str, name: &str, code: &str| TeamRow {
        abbreviation: Some(code.into()),
        ..team(id, name)
    };
    let teams = vec![
        coded("1", "Chelsea", "CHE"),
        coded("2", "Everton", "EVE"),
        coded("3", "Liverpool", "LIV"),
        coded("4", "Arsenal", "ARS"),
        coded("5", "Nottingham Forest", "NFO"),
    ];
    let of = |home: (&str, &str), away: (&str, &str)| {
        let (mut e, _) = game();
        e.name = format!("{} v {}", home.1, away.1);
        (e.home_id, e.home_name) = (Some(home.0.into()), Some(home.1.into()));
        (e.away_id, e.away_name) = (Some(away.0.into()), Some(away.1.into()));
        e
    };
    let k = Known {
        teams,
        others: vec![],
    };
    let liv = of(("3", "Liverpool"), ("1", "Chelsea"));
    let other = of(("1", "Chelsea"), ("2", "Everton"));
    for (name, contradicts) in [
        ("EPL.2026.11.07.LIV.vs.CHE.1080p", false),
        ("CHE.v.LIV.1080p", false),
        ("EPL - LIV vs Chelsea - 1080p", false),
        ("EPL - LIV vs Chelsea - Sky Sports", false),
        // a channel, a language or a frame rate beside a team
        ("EPL.2026.11.07.LIV.vs.CHE.50fps.1080p", false),
        ("EPL.2026.11.07.LIV.vs.CHE.EN.1080p", false),
        ("LIV.vs.Chelsea.Sky.Sports.1080p", false),
        ("Sky.Sports.LIV.vs.Chelsea.1080p", false),
        ("EPL.2026.11.07.DAZN.LIV.vs.CHE.1080p", false),
        ("DAZN.LIV.vs.EVE.1080p", true),
        ("Sky.Sports.EPL.Chelsea.vs.LIV.1080p", false),
        ("EPL.LIV.vs.Chelsea.Final.50fps.1080p", false),
        ("LIV.vs.CHE.Sky.Sports.U21", true),
        ("CHE.vs.LIV.Sky.Sports.EN.Adelaide", true),
        ("CHE.vs.LIV.50fps - ARS", true),
        ("EVE - DAZN LIV vs CHE", true),
        // the team's own feed of this game
        (
            "EPL 2026 11 07 Liverpool vs Chelsea 50fps 1080p WEB-DL H264-DARKSPORT [EN, DAZN LIV]",
            false,
        ),
        ("Liverpool.vs.Chelsea.1080p.DAZN.LIV", false),
        ("Liverpool.vs.Chelsea.DAZN.LIV", false),
        ("Liverpool.vs.Everton.1080p.DAZN.LIV", true),
        ("Liverpool.vs.Chelsea.DAZN.LIV.Golf", true),
        ("DAZN.LIV.Adelaide", true),
        // not one side of this game's pair
        ("Liverpool.vs.Chelsea.1080p.LIV", true),
        ("LIV.vs.EVE - CHE.vs.ARS", true),
        ("CHE.vs.ARS - LIV.vs.EVE", true),
        ("LIV.vs.CHE - CHE.vs.ARS", true),
        ("LIV.vs.EVE.CHE", true),
        ("LIV.Adelaide.Chelsea", true),
        ("LIV.vs.CHE.1080p.LIV.Adelaide", true),
        ("LIV.vs.CHE.U21", true),
        ("LIV.v.CHE.v.ARS", true),
        ("CHE.vs.LIV.Adelaide", true),
        // golf, another opponent, or nothing to go by
        ("LIV.Golf.Adelaide.Round.1", true),
        ("LIV.Golf.2026.Chelsea", true),
        ("LIV.Adelaide.Round.1", true),
        ("LIV.vs.EVE.1080p", true),
        ("LIV.vs.Arsenal.1080p", true),
        ("LIV.1080p", true),
    ] {
        assert_eq!(
            check(&liv, &k, name, Part::Whole).is_some(),
            contradicts,
            "{name}: {:?}",
            check(&liv, &k, name, Part::Whole)
        );
    }
    // The other team's code is a file type too.
    let forest = of(("3", "Liverpool"), ("5", "Nottingham Forest"));
    for name in ["EPL.2026.11.07.LIV.vs.NFO.1080p", "NFO.v.LIV.1080p"] {
        assert!(check(&forest, &k, name, Part::Whole).is_none(), "{name}");
    }
    // A game Liverpool is not in.
    for name in ["LIV.vs.CHE.1080p", "Chelsea.vs.Everton.LIV"] {
        assert!(check(&other, &k, name, Part::Whole).is_some(), "{name}");
    }
}

#[test]
fn full_hd_is_a_picture_and_not_the_full_event() {
    let (e, k) = (ufc(), fighters());
    for (name, part, contradicts) in [
        ("UFC.334.Main.Card.Full.HD", Part::Main, false),
        ("UFC.334.Full.HD", Part::Main, false),
        ("UFC.334.Full.HD", Part::Whole, false),
        ("UFC.334.Full.Event.Full.HD", Part::Whole, false),
        ("UFC.334.Prelims.Full.HD", Part::Main, true),
        ("UFC.334.Main.Card.Full.HD", Part::Whole, true),
        ("UFC.334.Full.Event.Full.HD", Part::Main, true),
        ("UFC.334.Full.HD.Full.Card", Part::Main, true),
        ("UFC.334.Full.1080p", Part::Main, true),
    ] {
        assert_eq!(
            check(&e, &k, name, part).is_some(),
            contradicts,
            "{name}: {:?}",
            check(&e, &k, name, part)
        );
    }
}

#[test]
fn a_golf_day_is_a_round_and_a_tournament_without_an_end_lasts_its_days() {
    let masters = |end| {
        ev(
            "Masters Tournament",
            "pga-tour",
            "2026-04-09T12:00:00Z",
            end,
        )
    };
    let k = Known::default();
    for end in [Some("2026-04-12T21:00:00Z"), None] {
        let e = masters(end);
        for (name, part, contradicts) in [
            ("Masters.Day.1", Part::Round(1), false),
            ("Masters.Day.3.2026.04.11", Part::Round(3), false),
            ("Masters.Day.4.Final.Round", Part::Round(4), false),
            ("Masters.2026.04.12", Part::Round(4), false),
            ("Masters.Day.09.04.2026", Part::Round(1), false),
            ("Masters.Day.3", Part::Round(1), true),
            ("Masters.Day.1.Round.2", Part::Round(1), true),
            ("Masters.Day.3", Part::Whole, true),
            ("Masters.2026.04.07", Part::Round(1), true),
            ("Masters.2026.04.16", Part::Round(1), true),
            ("Masters.2026.04.14", Part::Round(4), true),
            // a day or a round, and the date of another
            ("Masters.Day.1.2026.04.12", Part::Round(1), true),
            ("Masters.Round.1.2026.04.12", Part::Round(1), true),
            ("Masters.Day.1.April.12.2026", Part::Round(1), true),
            ("Masters.Day.4.2026.04.09", Part::Round(4), true),
            ("Masters.Day.1.20260412", Part::Round(1), true),
            ("Masters.1st.Round.2026.04.12", Part::Round(1), true),
            ("Masters.Final.Round.2026.04.09", Part::Round(4), true),
            ("Masters.Day.09.04.2026", Part::Round(3), true),
            ("Masters.Round.4.12.2026", Part::Round(1), true),
            ("Masters.Day.1.2026.04.09", Part::Round(1), false),
            ("Masters.Round.4.2026.04.12", Part::Round(4), false),
            // (a day's difference is the time zone)
            ("Masters.Day.1.2026.04.10", Part::Round(1), false),
        ] {
            assert_eq!(
                check(&e, &k, name, part).is_some(),
                contradicts,
                "{end:?} {name}: {:?}",
                check(&e, &k, name, part)
            );
        }
    }
}

// ------------------------------------------------------------------------------ review round 1

#[test]
fn audio_channels_and_times_do_not_hide_the_date() {
    let on = |start: &str, name: &str| {
        check(
            &ev("Lakers v Celtics", "nba", start, None),
            &Known::default(),
            name,
            Part::Whole,
        )
    };
    let (jan, may) = ("2026-01-05T20:00:00Z", "2026-05-09T20:00:00Z");
    for name in [
        "NBA.Lakers.vs.Celtics.AAC.5.1.[2026-05-09]",
        "NBA.Lakers.vs.Celtics.AAC5.1.[2026-05-09]",
        "NBA.Lakers.vs.Celtics.DDP5.1.2026.05.09",
        "NBA.Lakers.vs.Celtics.DTS-HD.MA.5.1.2026.05.09",
        "NBA.Lakers.vs.Celtics.5.1.2026.05.09",
        "NBA.2026.05.09.Lakers.vs.Celtics.AAC.5.1",
        "NBA.AAC.5.1.09.05.2026.Lakers.vs.Celtics",
        "NBA.DDP5.1.09.05.26.Lakers.vs.Celtics",
    ] {
        assert!(on(jan, name).is_some(), "{name}");
        assert!(on(may, name).is_none(), "{name}: {:?}", on(may, name));
    }
    // Where no other date is there to be told from, the numbers are still a date.
    for name in ["NBA.AAC.5.1.2026", "NBA.AAC.5.1.26"] {
        assert!(on(may, name).is_some(), "{name}");
    }
    on_the_ninth_of_may("ligue-1", &[("Ligue.1.5.2026.Lyon.vs.Nice", true)]);
    // A date with its year first is never the rest of something else.
    for name in [
        "NBA.3.4.2026.05.09",
        "NBA.05.01.2026.05.09",
        "NBA.Round.5.1.2026.05.09",
    ] {
        assert!(on(jan, name).is_some(), "{name}");
    }

    // The time after a date, where the day is a number a year can have.
    let day = "2026-05-26T12:30:00Z";
    for (name, contradicts) in [
        ("EPL.2026.05.26.12.30", false),
        ("EPL.2026.05.26.05.30", false),
        ("EPL.2026.05.26.20.45", false),
        ("EPL.2026.05.27.12.30.1080p", false),
        ("EPL.2026.05.29.12.30", true),
        ("EPL.2026.05.20.05.26", true),
        // (no time: another date)
        ("EPL.2026.05.26.12.05.26", true),
        ("EPL.2026.05.26.30.12.26", true),
    ] {
        let e = ev("Home v Away", "premier-league", day, None);
        let got = check(&e, &Known::default(), name, Part::Whole);
        assert_eq!(got.is_some(), contradicts, "{name}: {got:?}");
    }
    // The 30th of December is not the 26th of May.
    let e = ev(
        "Home v Away",
        "premier-league",
        "2026-12-30T12:30:00Z",
        None,
    );
    for name in ["EPL.2026.05.26.12.30", "EPL.9.May.2026.12.30"] {
        assert!(check(&e, &Known::default(), name, Part::Whole).is_some());
    }
}

#[test]
fn a_number_before_a_date_and_the_day_of_its_year_are_not_another_date() {
    // (each date's day is the last two digits of its year)
    let none = Known {
        teams: vec![],
        others: vec![],
    };
    let of = |league: &str, start: &str| ev("A v B", league, start, None);
    let ligue = of("ligue-1", "2026-05-26T19:00:00Z");
    let nba = of("nba", "2026-05-26T19:00:00Z");
    let epl = of("premier-league", "2026-05-26T19:00:00Z");
    let golf = of("pga-tour", "2026-06-25T12:00:00Z");
    let opening = of("pga-tour", "2026-05-02T12:00:00Z");
    for (e, name, part, contradicts) in [
        (&ligue, "Ligue.1.05.26.2026.1080p", Part::Whole, false),
        (&ligue, "Ligue.1.05.27.2026.1080p", Part::Whole, false),
        (&ligue, "Ligue.1.06.26.2026.1080p", Part::Whole, true),
        (&nba, "NBA.Game.3.05.26.2026.1080p", Part::Whole, false),
        (&nba, "NBA.Game.3.06.26.2026.1080p", Part::Whole, true),
        (&epl, "EPL.AAC.5.1.26.05.2026.1080p", Part::Whole, false),
        (&epl, "EPL.AAC.5.1.16.05.2026.1080p", Part::Whole, true),
        (&golf, "PGA.Tour.Round.2.06.26.2026", Part::Round(2), false),
        (&golf, "PGA.Tour.Day.2.06.26.2026", Part::Round(2), false),
        (&golf, "PGA.Tour.Day.2.06.29.2026", Part::Round(2), true),
        (
            &opening,
            "PGA.Tour.Opening.Day.2.May.2026.12.30",
            Part::Round(1),
            false,
        ),
    ] {
        let got = check(e, &none, name, part);
        assert_eq!(got.is_some(), contradicts, "{name}: {got:?}");
    }
}

#[test]
fn a_number_of_a_date_is_not_a_golf_day() {
    let first_of = |start: &str| ev("Truist Championship", "pga-tour", start, None);
    let e = first_of("2026-05-02T12:00:00Z");
    for (name, part, contradicts) in [
        ("PGA.Tour.Opening.Day.02.05.2026", Part::Round(1), false),
        ("PGA.Tour.Final.Round.05.05.2026", Part::Round(4), false),
        ("PGA.Tour.Opening.Day.02.05.2026", Part::Round(4), true),
        ("PGA.Tour.Day.2.03.05.2026", Part::Round(2), false),
        ("PGA.Tour.Day.2.03.05.2026", Part::Round(1), true),
    ] {
        let got = check(&e, &Known::default(), name, part);
        assert_eq!(got.is_some(), contradicts, "{name} {part:?}: {got:?}");
    }
    // The third day of a tournament is not its opening day.
    let e = first_of("2026-04-30T12:00:00Z");
    let got = check(
        &e,
        &Known::default(),
        "PGA.Tour.Opening.Day.02.05.2026",
        Part::Round(1),
    );
    assert!(got.is_some());
}

#[test]
fn a_file_of_another_fighter_of_the_same_surname_is_refused() {
    let card = |name: &str| ev(name, "ufc", "2026-05-09T22:00:00Z", None);
    let alex = card("UFC Fight Night Perth: Alex Pereira vs. Jon Jones");
    let vitor = card("UFC Fight Night Perth: Vitor Pereira vs. Jon Jones");
    let short = card("UFC 334: Pereira vs. Jones");
    let mut vegas = card("UFC Fight Night: Alex Pereira vs. Jon Jones");
    vegas.venue = Some("UFC APEX, Las Vegas, NV".into());
    let k = fighters();
    for (e, name, contradicts) in [
        (&alex, "UFC.Fight.Night.Michel.Pereira.vs.Jones.1080p", true),
        (&alex, "UFC.Fight.Night.Jones.vs.Michel.Pereira.1080p", true),
        (&alex, "UFC.Fight.Night.Jones.vs.Michel.Pereira.DAZN", true),
        (&alex, "UFC.Fight.Night.M.Pereira.vs.Jones", true),
        (&alex, "UFC.Fight.Night.V.Pereira.vs.Jones", true),
        (&alex, "UFC.Fight.Night.Jones.vs.V.Pereira", true),
        (&alex, "UFC.Perth.V.Pereira.vs.Jones", true),
        (&alex, "UFC Fight Night - Michel Pereira vs Jones", true),
        (&alex, "UFC.Pereira.v.Roy.Jones", true),
        (&alex, "UFC.Michel.Pereira.2.vs.Jones", true),
        (&alex, "UFC.Alex.Pereira.2.vs.Jones", false),
        (&alex, "UFC.Fight.Night.Pereira.vs.Jones", false),
        (&alex, "UFC.Fight.Night.Alex.Pereira.vs.Jon.Jones", false),
        (&alex, "UFC.Fight.Night.A.Pereira.vs.J.Jones", false),
        (&alex, "UFC.Fight.Night.Perth.Pereira.vs.Jones", false),
        (&alex, "UFC.Perth.Alex.Pereira.v.Jones - Main Card", false),
        (&alex, "UFC.Pereira.v.Jones.1080p", false),
        (&vitor, "UFC.Fight.Night.V.Pereira.vs.Jones", false),
        (&vitor, "UFC.Fight.Night.Perth.V.Pereira.vs.Jones", false),
        (&vitor, "UFC.Fight.Night.A.Pereira.vs.Jones", true),
        // the stored name is only a surname: nothing to compare with
        (&short, "UFC.334.Michel.Pereira.vs.Jones", false),
        // other fighters, with a `v` and another separator
        (&short, "Oliveira v Jones - 1080p", true),
        (&short, "Pereira v Lopes - 1080p", true),
        // one `v`, and a hyphen that only sets the card's number apart
        (&short, "UFC 334 - Holloway v Lopes 1080p", true),
        (&short, "UFC 334 - Pereira v Jones 1080p", false),
        (&alex, "UFC Fight Night - V Pereira vs Jones", true),
        // a given name cut short, or in full
        (&alex, "UFC.Alexander.Pereira.vs.Jonathan.Jones", false),
        (&alex, "UFC.Alexander.Pereira.vs.Roy.Jones", true),
        // a hyphen as the separator, a picture size, a month, a rematch numeral
        (&alex, "UFC Fight Night Perth V. Pereira - Jon Jones", true),
        (&short, "UFC 334 Holloway v Lopes 1920 x 1080", true),
        (&short, "UFC 334 - May v Lopes 1080p", true),
        (&alex, "UFC - Michel Pereira 2 v Jones 1080p", true),
        (&alex, "UFC - Alex Pereira 2 v Jones - Sky Sports", false),
        // what stands before a surname and is no given name
        (&alex, "UFC.PPV.Pereira.vs.Jones.1080p.WEB-DL", false),
        (&alex, "UFC.on.ESPN.Pereira.vs.Jones.1080p", false),
        (&alex, "UFC.FHD.Pereira.vs.Jones", false),
        (&alex, "UFC.EN.Pereira.vs.Jones", false),
        (&alex, "UFC.Title.Fight.Pereira.vs.Jones", false),
        (
            &alex,
            "UFC.Main.Card.Cartelera.Principal.Pereira.vs.Jones",
            false,
        ),
        (&alex, "UFC.on.ESPN.Michel.Pereira.vs.Jones", true),
        (
            &vegas,
            "UFC.Fight.Night.Vegas.Pereira.vs.Jones.1080p",
            false,
        ),
        (&vegas, "UFC.Fight.Night.Vegas.V.Pereira.vs.Jones", true),
    ] {
        let part = if name.contains("Main") {
            Part::Main
        } else {
            Part::Whole
        };
        let got = check(e, &k, name, part);
        assert_eq!(got.is_some(), contradicts, "{}: {name}: {got:?}", e.name);
    }
    // A club's pair with an initial is still a pair.
    let (g, gk) = game();
    assert!(check(&g, &gk, "Arsenal.vs.V.Everton", Part::Whole).is_some());
}
