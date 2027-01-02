//! Payload identity: whether a torrent, folder or file name could belong to a managed item.
//!
//! Names are judged with the same title keys as release decisions (`catalog::*_title_keys`:
//! title and aliases, with and without a trailing year, plus franchise-prefixed alias forms
//! the metadata implies). A name **contradicts** the item when it is clearly another
//! release: its title differs and it carries release structure (a year for movies, season or
//! episode numbering for TV), or its title matches but its year does not (a series has the
//! years it aired in as well as its first).
//! Obfuscated or partial names (`abc123.mkv`, `S01E02.mkv`, `movie.mkv`) are **neutral** and
//! rely on the validated grab context. A contradiction is never overridden by the approved
//! search title.

use crate::catalog::{Movie, Series, movie_title_keys, series_title_keys};
use crate::release::{self, Numbering};
use crate::title;
use std::collections::BTreeSet;

#[derive(Debug, Clone)]
pub struct Identity {
    pub label: String,
    keys: Vec<String>,
    years: Vec<u16>,
    /// The seasons whose every listed episode has an air date: of any other, a later year than
    /// these may be the one it airs in.
    dated_seasons: BTreeSet<u16>,
    movie: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    Consistent,
    Neutral,
    Contradicts(String),
}

pub(crate) const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mk3d", "webm", "mp4", "m4v", "mov", "avi", "ts", "m2ts", "mpg", "mpeg", "wmv", "asf",
    "iso", "img", "vob",
];

impl Identity {
    pub fn movie(m: &Movie) -> Self {
        Identity {
            label: match m.year {
                Some(y) => format!("{} ({y})", m.title),
                None => m.title.clone(),
            },
            keys: movie_title_keys(m),
            years: m.year.into_iter().chain(m.secondary_year).collect(),
            dated_seasons: BTreeSet::new(),
            movie: true,
        }
    }

    pub fn series(s: &Series) -> Self {
        let first = s.year.or(title::split_trailing_year(&s.title).1);
        // Later seasons are sometimes named with the year they aired.
        let (mut aired, mut dated, mut undated) =
            (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        for e in s.episodes.iter().flatten() {
            let date = e.air_date_utc.as_deref().unwrap_or("");
            let Some(year) = date.get(..4).and_then(|y| y.parse::<u16>().ok()) else {
                undated.insert(e.season);
                continue;
            };
            dated.insert(e.season);
            aired.insert(year);
            // The dates are in UTC: where it aired it can be the day before or after.
            match date.get(4..10) {
                Some("-12-31") => aired.insert(year + 1),
                Some("-01-01") => aired.insert(year.saturating_sub(1)),
                _ => false,
            };
        }
        Identity {
            label: s.title.clone(),
            keys: series_title_keys(s, None),
            dated_seasons: &dated - &undated,
            // (without the year it began there is nothing to tell a reboot by)
            years: first.map_or(vec![], |y| std::iter::once(y).chain(aired).collect()),
            movie: false,
        }
    }

    /// Whether a name with this title, `year` and `numbering` is another movie or series.
    fn other_year(&self, year: u16, numbering: &Numbering) -> bool {
        let dated = |s: &u16| self.dated_seasons.contains(s);
        let all_dated = match numbering {
            Numbering::Season { season }
            | Numbering::PartialSeason { season }
            | Numbering::Episodes { season, .. } => dated(season),
            Numbering::Seasons { seasons } => seasons.iter().all(dated),
            Numbering::None
            | Numbering::CompleteSeries
            | Numbering::Daily
            | Numbering::Ambiguous => false,
        };
        !self.years.contains(&year)
            && self
                .years
                .iter()
                .min()
                .is_some_and(|first| self.movie || year < *first || all_dated)
    }

    /// Judges one name (a torrent name, a folder, or a file name with its extension).
    pub fn check(&self, name: &str) -> Check {
        let base = name.rsplit('/').next().unwrap_or(name).trim();
        let stem = match base.rsplit_once('.') {
            Some((stem, ext)) if VIDEO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()) => {
                stem
            }
            _ => base,
        };
        let p = release::parse(stem);
        if p.title_tokens.is_empty() {
            return Check::Neutral;
        }
        let key_a = title::key_from_tokens(&p.title_tokens);
        let key_b = p.year.map(|y| {
            let mut t = p.title_tokens.clone();
            t.push(y.to_string());
            title::key_from_tokens(&t)
        });
        let tv_numbering = matches!(
            p.numbering,
            Numbering::Episodes { .. }
                | Numbering::Season { .. }
                | Numbering::Seasons { .. }
                | Numbering::PartialSeason { .. }
                | Numbering::CompleteSeries
        );
        let titled_with_year = key_b.is_some_and(|k| self.keys.contains(&k));
        if self.keys.contains(&key_a) {
            if let Some(y) = p.year
                && self.other_year(y, &p.numbering)
                && (self.movie || !titled_with_year)
            {
                return Check::Contradicts(if self.movie {
                    format!("'{base}' names the year {y}, not {}", self.label)
                } else {
                    format!(
                        "'{base}' names the year {y}, not the {} series of {}",
                        self.years[0], self.label
                    )
                });
            }
            if self.movie && tv_numbering {
                return Check::Contradicts(format!(
                    "'{base}' is a TV release, not the movie {}",
                    self.label
                ));
            }
            return Check::Consistent;
        }
        if titled_with_year {
            return Check::Consistent;
        }
        let explicit = if self.movie {
            p.year.is_some() || tv_numbering
        } else {
            tv_numbering
        };
        if explicit {
            Check::Contradicts(format!(
                "'{base}' names '{}', not {}",
                p.title_tokens.join(" "),
                self.label
            ))
        } else {
            Check::Neutral
        }
    }

    /// The first contradiction among several names.
    pub fn contradiction<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> Option<String> {
        names.into_iter().find_map(|n| match self.check(n) {
            Check::Contradicts(why) => Some(why),
            _ => None,
        })
    }
}

/// The names to judge for a file inside a torrent: the torrent name, each directory and the
/// file itself.
pub fn names_for<'a>(torrent_name: &'a str, rel: &'a str) -> Vec<&'a str> {
    let mut v = vec![torrent_name];
    v.extend(rel.split('/').filter(|c| !c.is_empty()));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series(title: &str, aliases: &[&str]) -> Identity {
        Identity {
            label: title.into(),
            keys: crate::catalog::title_keys(title, aliases),
            years: vec![],
            dated_seasons: BTreeSet::new(),
            movie: false,
        }
    }

    fn movie(title: &str, year: u16) -> Identity {
        movie_aka(title, &[], year)
    }

    fn movie_aka(title: &str, aliases: &[&str], year: u16) -> Identity {
        Identity {
            label: format!("{title} ({year})"),
            keys: crate::catalog::title_keys(title, aliases),
            years: vec![year],
            dated_seasons: BTreeSet::new(),
            movie: true,
        }
    }

    #[test]
    fn contradictions_neutral_and_consistent_names() {
        let s = series("Parity Partial", &["Parity Partial US"]);
        assert_eq!(
            s.check("Parity.Partial.S01E02.1080p.WEB-DL-UM.mkv"),
            Check::Consistent
        );
        assert_eq!(s.check("Parity Partial US S01E02"), Check::Consistent);
        assert!(matches!(
            s.check("Wrong.Show.S01E02.1080p.WEB-DL-UM.mkv"),
            Check::Contradicts(_)
        ));
        assert!(matches!(s.check("Wrong Show S01"), Check::Contradicts(_)));
        // Obfuscated, partial or structural names are neutral.
        for n in [
            "S01E02.mkv",
            "a1b2c3d4.mkv",
            "Season 1",
            "Sample",
            "episode.mkv",
            "Extras",
        ] {
            assert_eq!(s.check(n), Check::Neutral, "{n}");
        }
        let m = movie("The Matrix", 1999);
        assert_eq!(
            m.check("The.Matrix.1999.1080p.WEB-DL.mkv"),
            Check::Consistent
        );
        assert!(
            matches!(
                m.check("The.Matrix.2021.1080p.WEB-DL.mkv"),
                Check::Contradicts(_)
            ),
            "wrong year"
        );
        assert!(matches!(
            m.check("Other.Movie.2020.1080p.WEB-DL.mkv"),
            Check::Contradicts(_)
        ));
        assert!(matches!(
            m.check("Some.Show.S01E01.1080p.mkv"),
            Check::Contradicts(_)
        ));
        assert_eq!(
            m.check("matrix.mkv"),
            Check::Consistent,
            "same title, no year"
        );
        assert_eq!(m.check("movie-grp.mkv"), Check::Neutral);
        assert!(
            m.contradiction(names_for("The.Matrix.1999.1080p", "Other.Movie.2020.mkv"))
                .is_some()
        );
        assert!(
            m.contradiction(names_for("The.Matrix.1999.1080p", "Sample/sample.mkv"))
                .is_none()
        );
    }

    #[test]
    fn franchise_prefixed_alias_is_the_same_movie_and_nothing_else_is() {
        let m = movie_aka(
            "Nebula Arin: The Last Keeper",
            &[
                "Arin: The Last Keeper",
                "The Legend of Arin: The Last Keeper",
                "Arin – Der letzte Hüter",
            ],
            2026,
        );
        let file =
            "Nebula.The.Legend.of.Arin.The.Last.Keeper.2026.1080p.WEBRip.AAC2.0.x264-GROUP.mp4";
        assert_eq!(m.check(file), Check::Consistent);
        assert_eq!(
            m.check("The.Legend.of.Arin.The.Last.Keeper.2026.1080p.WEBRip.mp4"),
            Check::Consistent
        );
        for wrong in [
            // Another year, a prefix the metadata does not know, a stripped-down subtitle,
            // another movie and a TV episode under the composite title.
            "Nebula.The.Legend.of.Arin.The.Last.Keeper.2025.1080p.WEBRip.mp4",
            "Galaxy.The.Legend.of.Arin.The.Last.Keeper.2026.1080p.WEBRip.mp4",
            "Nebula.The.Legend.of.Arin.2026.1080p.WEBRip.mp4",
            "Nebula.Other.Movie.2026.1080p.WEBRip.mp4",
            "Nebula.The.Legend.of.Arin.The.Last.Keeper.S01E01.1080p.mkv",
        ] {
            assert!(matches!(m.check(wrong), Check::Contradicts(_)), "{wrong}");
        }
        // Obfuscated names stay neutral.
        assert_eq!(m.check("a1b2c3d4.mp4"), Check::Neutral);
        // The same shape for a series: the prefixed long alias is consistent, a foreign
        // prefix still contradicts.
        let s = series("Nebula Arin", &["Arin", "The Legend of Arin"]);
        assert_eq!(
            s.check("Nebula.The.Legend.of.Arin.S01E02.1080p.WEB-DL.mkv"),
            Check::Consistent
        );
        assert!(matches!(
            s.check("Galaxy.The.Legend.of.Arin.S01E02.1080p.WEB-DL.mkv"),
            Check::Contradicts(_)
        ));
    }

    #[test]
    fn a_series_of_the_same_name_from_another_year_is_another_series() {
        let show = |title: &str, year: Option<u16>, aired: &[Option<&str>]| {
            let eps: Vec<_> = aired
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    serde_json::json!({ "season": 1, "number": i + 1, "air_date_utc": d, "has_file": false, "monitored": true })
                })
                .collect();
            let s: Series = serde_json::from_value(serde_json::json!({
                "id": "series:tvdb:1", "tvdb_id": 1, "title": title, "alternate_titles": [], "year": year,
                "series_type": "standard", "scene_numbering": false, "monitored": true, "seasons": [],
                "episodes": eps, "identity_conflict": false,
                "provenance": { "source_app": "arr", "native_id": 1, "import_id": "", "observed_at": "" },
            }))
            .unwrap();
            Identity::series(&s)
        };
        let wrong = |s: &Identity, n: &str| {
            assert!(matches!(s.check(n), Check::Contradicts(_)), "{n}");
        };
        let fine = |s: &Identity, n: &str| assert_eq!(s.check(n), Check::Consistent, "{n}");
        let reboot = show(
            "Parity",
            Some(2005),
            &[Some("2005-03-01T00:00:00Z"), Some("2006-01-01T00:00:00Z")],
        );
        wrong(&reboot, "Parity.1963.S01E02.1080p.WEB-DL.mkv");
        wrong(&reboot, "Parity (1963)");
        wrong(&reboot, "Parity.2019.S01E02.1080p.mkv");
        fine(&reboot, "Parity.2005.S01E02.1080p.mkv");
        fine(&reboot, "Parity.S01E02.1080p.mkv");
        // A later season named with the year it aired is still this series.
        fine(&reboot, "Parity.2006.S02E01.1080p.mkv");
        // The year in the title itself says which series it is.
        let titled = show("Parity (2005)", None, &[Some("2005-03-01T00:00:00Z")]);
        wrong(&titled, "Parity.1963.S01E02.mkv");
        fine(&titled, "Parity.2005.S01E02.mkv");
        // Without air dates a later year may be a later season's; an earlier one cannot be.
        let undated = show("Parity", Some(2005), &[None]);
        fine(&undated, "Parity.2019.S05E02.mkv");
        wrong(&undated, "Parity.1963.S01E02.mkv");
        // Nothing known: nothing to compare. A year that is part of the title is the title.
        fine(&show("Parity", None, &[]), "Parity.1963.S01E02.mkv");
        fine(
            &show("Space 1999", Some(1975), &[None]),
            "Space.1999.S01E02.mkv",
        );
    }

    fn dated(seasons: &[(u16, &[Option<&str>])]) -> Identity {
        let eps: Vec<_> = seasons
            .iter()
            .flat_map(|(season, dates)| {
                dates.iter().enumerate().map(move |(i, d)| {
                    serde_json::json!({ "season": season, "number": i + 1, "air_date_utc": d, "has_file": false, "monitored": true })
                })
            })
            .collect();
        let s: Series = serde_json::from_value(serde_json::json!({
            "id": "series:tvdb:1", "tvdb_id": 1, "title": "Parity", "alternate_titles": [], "year": 2005,
            "series_type": "standard", "scene_numbering": false, "monitored": true, "seasons": [],
            "episodes": eps, "identity_conflict": false,
            "provenance": { "source_app": "arr", "native_id": 1, "import_id": "", "observed_at": "" },
        }))
        .unwrap();
        Identity::series(&s)
    }

    #[test]
    fn around_new_year_an_episode_has_both_years() {
        let wrong = |s: &Identity, n: &str| matches!(s.check(n), Check::Contradicts(_));
        // January 1 where it aired, still December 31 in UTC; and the other way round.
        let east = dated(&[(
            1,
            &[Some("2005-03-01T00:00:00Z"), Some("2007-12-31T15:00:00Z")],
        )]);
        assert!(!wrong(&east, "Parity.2008.S01E02.mkv"));
        assert!(!wrong(&east, "Parity.2007.S01E02.mkv"));
        assert!(wrong(&east, "Parity.2006.S01E02.mkv"));
        assert!(wrong(&east, "Parity.2009.S01E02.mkv"));
        let west = dated(&[(
            1,
            &[Some("2005-03-01T00:00:00Z"), Some("2008-01-01T01:00:00Z")],
        )]);
        assert!(!wrong(&west, "Parity.2007.S01E02.mkv"));
        assert!(!wrong(&west, "Parity.2008.S01E02.mkv"));
        let inside = dated(&[(
            1,
            &[Some("2005-03-01T00:00:00Z"), Some("2007-12-30T15:00:00Z")],
        )]);
        assert!(wrong(&inside, "Parity.2008.S01E02.mkv"));
    }

    #[test]
    fn a_later_year_contradicts_only_for_a_season_with_its_dates() {
        let s = dated(&[
            (1, &[Some("2005-03-01T00:00:00Z")]),
            (2, &[Some("2006-03-01T00:00:00Z"), None]),
            (3, &[None]),
        ]);
        let wrong = |n: &str| matches!(s.check(n), Check::Contradicts(_));
        assert!(wrong("Parity.2019.S01E01.mkv"));
        assert!(wrong("Parity.2019.S01.1080p"));
        // Not all dated yet, not dated at all, not listed at all, or no season named.
        for n in [
            "Parity.2007.S02E02.mkv",
            "Parity.2019.S03E01.mkv",
            "Parity.2019.S04E01.mkv",
            "Parity.2019.S01-S04.1080p",
            "Parity (2019)",
        ] {
            assert!(!wrong(n), "{n}");
        }
        // A year before the first is another series whatever the season.
        for n in [
            "Parity.1963.S04E01.mkv",
            "Parity.1963.S02E01.mkv",
            "Parity (1963)",
        ] {
            assert!(wrong(n), "{n}");
        }
    }
}
