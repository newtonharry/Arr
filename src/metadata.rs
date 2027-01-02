//! External metadata: TVmaze (free, no key) for TV; Plex's own metadata service (with the
//! Plex sign-in) and, optionally, TMDB (operator credential) for movies.
//! Both are read-only GETs to the configured base URL; data is cached briefly.

use crate::config::{MetadataConfig, PlexConfig, Secret};
use crate::upstream::{self, TtlCache, UpstreamError};
use reqwest::Url;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_METADATA_BYTES: usize = 8 * 1024 * 1024;
const METADATA_TTL: Duration = Duration::from_secs(3600);
/// Alternative titles read from one TVmaze AKA list at most.
const MAX_AKAS: usize = 50;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TvmazeExternals {
    #[serde(default)]
    pub thetvdb: Option<u32>,
    #[serde(default)]
    pub imdb: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TvmazeShow {
    pub id: u32,
    pub name: String,
    #[serde(default)]
    pub premiered: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub runtime: Option<u32>,
    #[serde(default)]
    pub average_runtime: Option<u32>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub externals: TvmazeExternals,
    #[serde(default)]
    pub image: Option<TvmazeImage>,
    /// HTML; read it with `plain_summary`.
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub network: Option<TvmazeNetwork>,
    #[serde(default, rename = "webChannel")]
    pub web_channel: Option<TvmazeNetwork>,
    #[serde(default)]
    pub genres: Vec<String>,
    /// Only present when the request asked for `embed=cast`.
    #[serde(default, rename = "_embedded")]
    pub embedded: Option<TvmazeEmbedded>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TvmazeEmbedded {
    #[serde(default)]
    pub cast: Vec<TvmazeCast>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TvmazeCast {
    #[serde(default)]
    pub person: Option<TvmazeNetwork>,
    #[serde(default)]
    pub character: Option<TvmazeNetwork>,
}

/// One billed actor: the person and the character they play, either of which may be unknown.
#[derive(Debug, Clone, PartialEq)]
pub struct CastName {
    pub name: String,
    pub character: Option<String>,
}

/// At most this many cast names go on a title page.
pub const CAST_MAX: usize = 6;

fn clean_name(n: Option<&str>) -> Option<String> {
    let n: String = n?.chars().filter(|c| !c.is_control()).collect();
    let n = n.trim();
    (!n.is_empty() && n.chars().count() <= 120).then(|| n.to_string())
}

/// Cuts a cast list down to the entries a `cast()` reads before it has `CAST_MAX` names (all of
/// them when it never gets that many), so a cached title does not hold the rest.
fn trim_cast<T>(list: &mut Vec<T>, name: impl Fn(&T) -> Option<&str>) {
    let mut seen: Vec<String> = vec![];
    for (i, c) in list.iter().enumerate() {
        if let Some(n) = clean_name(name(c))
            && !seen.contains(&n)
        {
            seen.push(n);
            if seen.len() == CAST_MAX {
                list.truncate(i + 1);
                list.shrink_to_fit();
                return;
            }
        }
    }
}

/// Genre names as a title page lists them: trimmed, no empties or repeats, at most `max`.
pub fn clean_genres<'a>(names: impl IntoIterator<Item = &'a str>, max: usize) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for n in names {
        if let Some(n) = clean_name(Some(n))
            && !out.iter().any(|o| o.eq_ignore_ascii_case(&n))
        {
            out.push(n);
        }
    }
    out.truncate(max);
    out
}

#[derive(Debug, Clone, Deserialize)]
pub struct TvmazeNetwork {
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TvmazeImage {
    #[serde(default)]
    pub medium: Option<String>,
}

fn premiered_year(premiered: Option<&str>) -> Option<u16> {
    premiered
        .and_then(|d| d.get(..4))
        .and_then(|y| y.parse().ok())
}

impl TvmazeShow {
    pub fn year(&self) -> Option<u16> {
        premiered_year(self.premiered.as_deref())
    }

    /// The network or streaming service that shows it.
    pub fn network_name(&self) -> Option<String> {
        [&self.network, &self.web_channel]
            .into_iter()
            .flatten()
            .find_map(|n| n.name.clone().filter(|n| !n.trim().is_empty()))
    }

    fn trim_cast(&mut self) {
        if let Some(e) = &mut self.embedded {
            trim_cast(&mut e.cast, |c| c.person.as_ref()?.name.as_deref());
        }
    }

    /// The top billed cast (TVmaze lists them in billing order).
    pub fn cast(&self) -> Vec<CastName> {
        let list = self.embedded.iter().flat_map(|e| e.cast.iter());
        let mut out: Vec<CastName> = vec![];
        for c in list {
            let Some(name) = clean_name(c.person.as_ref().and_then(|p| p.name.as_deref())) else {
                continue;
            };
            if out.iter().any(|o| o.name == name) {
                continue;
            }
            out.push(CastName {
                name,
                character: clean_name(c.character.as_ref().and_then(|p| p.name.as_deref())),
            });
            if out.len() == CAST_MAX {
                break;
            }
        }
        out
    }
}

/// One entry of a show's official alternative titles (`/shows/{id}/akas`).
#[derive(Debug, Clone, Deserialize)]
struct TvmazeAka {
    name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TvmazeEpisode {
    #[serde(default)]
    pub season: Option<u32>,
    #[serde(default)]
    pub number: Option<u32>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub airstamp: Option<String>,
    #[serde(default)]
    pub runtime: Option<u32>,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
}

#[derive(Deserialize)]
struct SearchHit {
    show: TvmazeShow,
}

/// A person on TVmaze.
#[derive(Debug, Clone, Deserialize)]
pub struct TvmazePerson {
    pub id: u32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub image: Option<TvmazeImage>,
}

#[derive(Deserialize)]
struct PersonSearchHit {
    #[serde(default)]
    score: f64,
    person: TvmazePerson,
}

#[derive(Deserialize)]
struct CreditHit {
    /// The job, for crew credits.
    #[serde(rename = "type", default)]
    job: Option<String>,
    #[serde(rename = "_embedded")]
    embedded: Option<CreditEmbedded>,
}

#[derive(Deserialize)]
struct CreditEmbedded {
    show: Option<TvmazeShow>,
}

/// A TVmaze person with the shows they worked on, as `(job, show)` (acting first).
pub type TvmazeCredits = (TvmazePerson, Vec<(String, TvmazeShow)>);

/// A popular show with a new episode this week (TVmaze web schedule).
#[derive(Debug, Clone)]
pub struct WebShow {
    pub id: u32,
    pub tvdb: Option<u32>,
    pub imdb: Option<String>,
    pub name: String,
    pub year: Option<u16>,
    pub network: Option<String>,
    pub summary: Option<String>,
    /// TVmaze viewers' average rating out of 10, when it has one.
    pub rating: Option<f64>,
    pub genres: Vec<String>,
}

#[derive(Deserialize)]
struct ScheduleEntry {
    #[serde(default, rename = "_embedded")]
    embedded: Option<ScheduleEmbedded>,
}

#[derive(Deserialize)]
struct ScheduleEmbedded {
    show: Option<ScheduleShow>,
}

#[derive(Deserialize)]
struct ScheduleShow {
    /// The `TvmazeShow` fields a schedule entry uses, read without `flatten` so that serde
    /// does not buffer every field of every show.
    id: u32,
    name: String,
    #[serde(default)]
    premiered: Option<String>,
    #[serde(default)]
    externals: TvmazeExternals,
    #[serde(default)]
    genres: Vec<String>,
    #[serde(default)]
    weight: Option<f64>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    network: Option<ScheduleNetwork>,
    #[serde(default, rename = "webChannel")]
    web_channel: Option<ScheduleNetwork>,
    /// Read loosely (`{"average": 8.1}` expected): a rating in any other shape is no rating,
    /// never a reason to drop the day's schedule.
    #[serde(default)]
    rating: serde_json::Value,
}

#[derive(Deserialize)]
struct ScheduleNetwork {
    #[serde(default)]
    name: Option<String>,
}

/// Plain text of a TVmaze summary (HTML), at most `max` characters.
pub fn plain_summary(html: &str, max: usize) -> Option<String> {
    let mut text = String::new();
    let mut tag = String::new();
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => {
                in_tag = true;
                tag.clear();
            }
            '>' if in_tag => {
                in_tag = false;
                let name = tag.trim_start_matches('/').to_ascii_lowercase();
                if ["p", "br", "li", "div"].iter().any(|b| {
                    name.strip_prefix(b)
                        .is_some_and(|r| !r.starts_with(char::is_alphanumeric))
                }) {
                    text.push(' ');
                }
            }
            c if in_tag => tag.push(c),
            c => text.push(c),
        }
    }
    let text = text
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        None
    } else if text.chars().count() <= max {
        Some(text)
    } else {
        let cut: String = text.chars().take(max - 1).collect();
        Some(format!("{}\u{2026}", cut.trim_end()))
    }
}

const IDEAS_TTL: Duration = Duration::from_secs(6 * 3600);
const IDEAS_MAX: usize = 24;

pub struct Tvmaze {
    base: Url,
    http: upstream::Http,
    shows: TtlCache<String, Option<TvmazeShow>>,
    episodes: TtlCache<u32, Vec<TvmazeEpisode>>,
    people: TtlCache<u32, TvmazeCredits>,
    ideas: Mutex<Option<(Instant, Vec<WebShow>)>>,
    /// How long a page waits for decoration (see `decoration`).
    budget: Duration,
    /// Show lookups running in the background, by cache key. A receiver reports `Err` from
    /// `changed()` once its lookup has finished (and so has filled the cache, if it worked).
    inflight: Mutex<HashMap<String, tokio::sync::watch::Receiver<()>>>,
}

/// How long a page waits for TVmaze details it can do without (summary, network, cast).
const DECORATION_BUDGET: Duration = Duration::from_millis(2500);

impl Tvmaze {
    pub fn new(cfg: &MetadataConfig) -> Self {
        Tvmaze {
            base: cfg.base_url.clone(),
            http: upstream::http_client(cfg.timeout),
            shows: TtlCache::new(METADATA_TTL, 128),
            episodes: TtlCache::new(METADATA_TTL, 32),
            people: TtlCache::new(METADATA_TTL, 16),
            ideas: Mutex::new(None),
            budget: DECORATION_BUDGET.min(cfg.timeout / 2),
            inflight: Mutex::new(HashMap::new()),
        }
    }

    /// Drops expired cache entries (see `TtlCache::prune`).
    pub fn prune(&self) {
        self.shows.prune();
        self.episodes.prune();
        self.people.prune();
    }

    fn url(&self, path: &str, query: &[(&str, &str)]) -> Result<Url, UpstreamError> {
        let mut url = self
            .base
            .join(path)
            .map_err(|_| UpstreamError::BadResponse {
                reason: "invalid path".into(),
            })?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(url)
    }

    /// GET with one polite retry on 429 and same-origin redirects only (lookup endpoint).
    async fn get<T: DeserializeOwned>(&self, url: Url) -> Result<T, UpstreamError> {
        let mut url = url;
        let mut retried = false;
        for _ in 0..3 {
            let resp = upstream::send(
                self.http
                    .get(url.clone())
                    .header("Accept", "application/json"),
            )
            .await?;
            let status = resp.status();
            if status.is_redirection() {
                let next = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|loc| url.join(loc).ok())
                    .filter(|u| u.origin() == self.base.origin());
                match next {
                    Some(n) => {
                        url = n;
                        continue;
                    }
                    None => {
                        return Err(UpstreamError::BadResponse {
                            reason: "redirect to an unexpected location".into(),
                        });
                    }
                }
            }
            if status.as_u16() == 429 && !retried {
                retried = true;
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            return upstream::read_json(resp, MAX_METADATA_BYTES).await;
        }
        Err(UpstreamError::BadResponse {
            reason: "too many redirects".into(),
        })
    }

    /// Popular shows with an episode on the web schedule in the last seven days, most popular
    /// first (cached for six hours; a failed refresh serves the cached answer).
    pub async fn ideas(&self) -> Result<Vec<WebShow>, UpstreamError> {
        let cached = self.ideas.lock().unwrap().clone();
        if let Some((at, shows)) = &cached
            && at.elapsed() < IDEAS_TTL
        {
            return Ok(shows.clone());
        }
        let today = time::OffsetDateTime::now_utc().date();
        let fmt = time::macros::format_description!("[year]-[month]-[day]");
        let mut ranked: Vec<(f64, WebShow)> = vec![];
        let mut last_err = None;
        let mut answered = false;
        for back in 0..7 {
            let day = today - time::Duration::days(back);
            let date = day.format(&fmt).unwrap_or_default();
            let entries: Vec<ScheduleEntry> = match self
                .get(self.url("schedule/web", &[("date", &date)])?)
                .await
            {
                Ok(e) => e,
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            };
            answered = true;
            for show in entries
                .into_iter()
                .filter_map(|e| e.embedded?.show)
                .filter(|s| !s.name.trim().is_empty())
            {
                if ranked.iter().any(|(_, r)| r.id == show.id) {
                    continue;
                }
                let network = show
                    .network
                    .or(show.web_channel)
                    .and_then(|n| n.name)
                    .filter(|n| !n.is_empty());
                ranked.push((
                    show.weight.unwrap_or(0.0),
                    WebShow {
                        id: show.id,
                        tvdb: show.externals.thetvdb.filter(|t| *t > 0),
                        imdb: show.externals.imdb.clone(),
                        name: show.name.trim().to_string(),
                        year: premiered_year(show.premiered.as_deref()),
                        network,
                        summary: show.summary.as_deref().and_then(|s| plain_summary(s, 200)),
                        genres: clean_genres(show.genres.iter().map(String::as_str), 4),
                        rating: show
                            .rating
                            .get("average")
                            .and_then(serde_json::Value::as_f64)
                            .filter(|r| r.is_finite() && *r > 0.0 && *r <= 10.0)
                            .map(|r| (r * 10.0).round() / 10.0),
                    },
                ));
            }
        }
        if !answered {
            return match cached {
                Some((_, shows)) => Ok(shows),
                None => Err(last_err.unwrap_or(UpstreamError::BadResponse {
                    reason: "no schedule".into(),
                })),
            };
        }
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        let shows: Vec<WebShow> = ranked.into_iter().map(|(_, s)| s).take(IDEAS_MAX).collect();
        *self.ideas.lock().unwrap() = Some((Instant::now(), shows.clone()));
        Ok(shows)
    }

    pub async fn search(&self, query: &str) -> Result<Vec<TvmazeShow>, UpstreamError> {
        let hits: Vec<SearchHit> = self.get(self.url("search/shows", &[("q", query)])?).await?;
        Ok(hits.into_iter().map(|h| h.show).collect())
    }

    /// People matching a name, with TVmaze's score, best first.
    pub async fn search_people(
        &self,
        query: &str,
    ) -> Result<Vec<(f64, TvmazePerson)>, UpstreamError> {
        let hits: Vec<PersonSearchHit> = self
            .get(self.url("search/people", &[("q", query)])?)
            .await?;
        Ok(hits.into_iter().map(|h| (h.score, h.person)).collect())
    }

    /// A person and their shows (cast credits as "Actor", then each crew job). `None` when
    /// TVmaze has no such person.
    pub async fn person(&self, id: u32) -> Result<Option<TvmazeCredits>, UpstreamError> {
        if let Some(hit) = self.people.get(&id) {
            return Ok(Some(hit));
        }
        let (who, cast, crew) = tokio::join!(
            self.get::<TvmazePerson>(self.url(&format!("people/{id}"), &[])?),
            self.get::<Vec<CreditHit>>(
                self.url(&format!("people/{id}/castcredits"), &[("embed", "show")])?
            ),
            self.get::<Vec<CreditHit>>(
                self.url(&format!("people/{id}/crewcredits"), &[("embed", "show")])?
            ),
        );
        let who = match who {
            Ok(w) => w,
            Err(UpstreamError::NotFound) => return Ok(None),
            Err(e) => return Err(e),
        };
        let or_none = |r: Result<Vec<CreditHit>, UpstreamError>| match r {
            Err(UpstreamError::NotFound) => Ok(vec![]),
            other => other,
        };
        let credits: Vec<(String, TvmazeShow)> = or_none(cast)?
            .into_iter()
            .map(|c| ("Actor".to_string(), c))
            .chain(
                or_none(crew)?
                    .into_iter()
                    .map(|c| (c.job.clone().unwrap_or_default(), c)),
            )
            .filter(|(job, _)| !job.is_empty())
            .filter_map(|(job, c)| Some((job, c.embedded?.show?)))
            .collect();
        let found = (who, credits);
        self.people.insert(id, found.clone());
        Ok(Some(found))
    }

    async fn cached_show(
        &self,
        key: String,
        url: Url,
        fresh: bool,
    ) -> Result<Option<TvmazeShow>, UpstreamError> {
        if !fresh && let Some(hit) = self.shows.get(&key) {
            return Ok(hit);
        }
        let show = match self.get::<TvmazeShow>(url).await {
            Ok(mut s) => {
                s.trim_cast();
                Some(s)
            }
            Err(UpstreamError::NotFound) => None,
            Err(e) => return Err(e),
        };
        self.shows.insert(key, show.clone());
        Ok(show)
    }

    pub async fn by_tvdb(&self, tvdb: u32) -> Result<Option<TvmazeShow>, UpstreamError> {
        self.by_tvdb_with(tvdb, false).await
    }

    /// `fresh` bypasses the cache (an operator-requested refresh must not see stale data).
    pub async fn by_tvdb_with(
        &self,
        tvdb: u32,
        fresh: bool,
    ) -> Result<Option<TvmazeShow>, UpstreamError> {
        let id = tvdb.to_string();
        let url = self.url("lookup/shows", &[("thetvdb", &id)])?;
        self.cached_show(format!("tvdb:{tvdb}"), url, fresh).await
    }

    pub async fn by_id(&self, id: u32) -> Result<Option<TvmazeShow>, UpstreamError> {
        self.by_id_with(id, false).await
    }

    pub async fn by_id_with(
        &self,
        id: u32,
        fresh: bool,
    ) -> Result<Option<TvmazeShow>, UpstreamError> {
        let url = self.url(&format!("shows/{id}"), &[("embed", "cast")])?;
        self.cached_show(format!("id:{id}"), url, fresh).await
    }

    /// Like `by_tvdb`, for decoration: waits at most the budget, then gives up with `None`
    /// while the lookup finishes in the background and fills the cache for the next call.
    pub async fn by_tvdb_decoration(self: &Arc<Self>, tvdb: u32) -> Option<TvmazeShow> {
        let url = self
            .url("lookup/shows", &[("thetvdb", &tvdb.to_string())])
            .ok()?;
        self.decoration(format!("tvdb:{tvdb}"), url).await
    }

    /// `by_id` for decoration (see `by_tvdb_decoration`).
    pub async fn by_id_decoration(self: &Arc<Self>, id: u32) -> Option<TvmazeShow> {
        let url = self
            .url(&format!("shows/{id}"), &[("embed", "cast")])
            .ok()?;
        self.decoration(format!("id:{id}"), url).await
    }

    async fn decoration(self: &Arc<Self>, key: String, url: Url) -> Option<TvmazeShow> {
        if let Some(hit) = self.shows.get(&key) {
            return hit;
        }
        let mut done = {
            let mut running = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            match running.get(&key) {
                Some(rx) => rx.clone(),
                None => {
                    let (tx, rx) = tokio::sync::watch::channel(());
                    running.insert(key.clone(), rx.clone());
                    let (this, key) = (self.clone(), key.clone());
                    tokio::spawn(async move {
                        let _ = this.cached_show(key.clone(), url, false).await;
                        this.inflight
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&key);
                        drop(tx);
                    });
                    rx
                }
            }
        };
        let finished =
            tokio::time::timeout(self.budget, async { while done.changed().await.is_ok() {} })
                .await;
        match finished {
            Ok(()) => self.shows.get(&key).flatten(),
            Err(_) => None,
        }
    }

    /// The show's official alternative titles (TVmaze AKAs), exactly as listed: at most
    /// `MAX_AKAS`, without empty, overlong or control-character names. A show TVmaze does not
    /// know has none.
    pub async fn akas(&self, show_id: u32) -> Result<Vec<String>, UpstreamError> {
        let akas: Vec<TvmazeAka> = match self
            .get(self.url(&format!("shows/{show_id}/akas"), &[])?)
            .await
        {
            Ok(a) => a,
            Err(UpstreamError::NotFound) => vec![],
            Err(e) => return Err(e),
        };
        let mut out: Vec<String> = vec![];
        for name in akas.into_iter().map(|a| a.name.trim().to_string()) {
            if !name.is_empty()
                && name.chars().count() <= 200
                && !name.chars().any(char::is_control)
                && !out.contains(&name)
            {
                out.push(name);
            }
            if out.len() >= MAX_AKAS {
                break;
            }
        }
        Ok(out)
    }

    /// Regular (non-special) episodes in airing order.
    pub async fn episodes(&self, show_id: u32) -> Result<Vec<TvmazeEpisode>, UpstreamError> {
        self.episodes_with(show_id, false).await
    }

    pub async fn episodes_with(
        &self,
        show_id: u32,
        fresh: bool,
    ) -> Result<Vec<TvmazeEpisode>, UpstreamError> {
        if !fresh && let Some(hit) = self.episodes.get(&show_id) {
            return Ok(hit);
        }
        let eps: Vec<TvmazeEpisode> = self
            .get(self.url(&format!("shows/{show_id}/episodes"), &[])?)
            .await?;
        let eps: Vec<TvmazeEpisode> = eps
            .into_iter()
            .filter(|e| e.number.is_some() && e.kind.as_deref().is_none_or(|k| k == "regular"))
            .collect();
        self.episodes.insert(show_id, eps.clone());
        Ok(eps)
    }
}

/// Public review scores read from Plex's metadata service: IMDb's out of 10, and Rotten
/// Tomatoes' critic and audience scores as percents.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Scores {
    pub imdb: Option<f64>,
    pub critics: Option<u8>,
    pub audience: Option<u8>,
}

/// A quick read of the two Rotten Tomatoes scores together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    LikelyGood,
    ProbablySkip,
    CriticsPick,
    CrowdPleaser,
    Mixed,
}

impl Verdict {
    pub fn code(self) -> &'static str {
        match self {
            Verdict::LikelyGood => "likely_good",
            Verdict::ProbablySkip => "probably_skip",
            Verdict::CriticsPick => "critics_pick",
            Verdict::CrowdPleaser => "crowd_pleaser",
            Verdict::Mixed => "mixed",
        }
    }
}

/// A score Plex gives out of 10, or none when it is missing, not a finite number or out of range.
fn tenths(v: &Value) -> Option<f64> {
    v.as_f64()
        .filter(|n| n.is_finite() && (0.0..=10.0).contains(n))
}

impl Scores {
    pub fn is_empty(&self) -> bool {
        *self == Scores::default()
    }

    /// Reads Plex's `Rating` array loosely: an odd shape, a missing value or an out-of-range one
    /// is no score, never an error. IMDb is kept to one decimal; Rotten Tomatoes (out of 10 in
    /// Plex) becomes a percent. Other sources are ignored.
    pub fn from_ratings(ratings: &Value) -> Scores {
        let mut out = Scores::default();
        for r in ratings.as_array().into_iter().flatten() {
            let (Some(image), Some(kind)) = (r["image"].as_str(), r["type"].as_str()) else {
                continue;
            };
            let Some(n) = tenths(&r["value"]) else {
                continue;
            };
            if image.starts_with("imdb://") {
                out.imdb = out.imdb.or(Some((n * 10.0).round() / 10.0));
            } else if image.starts_with("rottentomatoes://") {
                let pct = Some((n * 10.0).round() as u8);
                match kind {
                    "critic" => out.critics = out.critics.or(pct),
                    "audience" => out.audience = out.audience.or(pct),
                    _ => {}
                }
            }
        }
        out
    }

    /// The verdict, from the two Rotten Tomatoes scores; none when either is missing.
    pub fn verdict(&self) -> Option<Verdict> {
        let (c, a) = (i16::from(self.critics?), i16::from(self.audience?));
        Some(if c >= 70 && a >= 70 {
            Verdict::LikelyGood
        } else if c < 50 && a < 50 {
            Verdict::ProbablySkip
        } else if c - a >= 15 {
            Verdict::CriticsPick
        } else if a - c >= 15 {
            Verdict::CrowdPleaser
        } else {
            Verdict::Mixed
        })
    }

    /// `{"imdb": 7.8, "critics": 96, "audience": 87, "verdict": "likely_good"}`, with unknown
    /// scores left out and a null verdict when it cannot be told.
    pub fn json(&self) -> Value {
        let mut v = serde_json::Map::new();
        if let Some(n) = self.imdb {
            v.insert("imdb".into(), n.into());
        }
        if let Some(n) = self.critics {
            v.insert("critics".into(), n.into());
        }
        if let Some(n) = self.audience {
            v.insert("audience".into(), n.into());
        }
        v.insert(
            "verdict".into(),
            self.verdict().map_or(Value::Null, |d| d.code().into()),
        );
        Value::Object(v)
    }
}

/// The `scores` key of an API answer: null when there are none.
pub fn scores_json(s: Option<Scores>) -> Value {
    s.filter(|s| !s.is_empty())
        .map_or(Value::Null, |s| s.json())
}

/// Plex's `Rating` array, read loosely (see `Scores::from_ratings`).
fn loose_scores<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Scores>, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(Some(Scores::from_ratings(&v)).filter(|s| !s.is_empty()))
}

#[derive(Debug, Clone, Deserialize)]
pub struct TmdbSearchResult {
    pub id: u32,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub original_title: Option<String>,
    #[serde(default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub original_language: Option<String>,
    /// Plex answers only; never read from TMDB.
    #[serde(default, skip_deserializing)]
    pub scores: Option<Scores>,
}

#[derive(Deserialize)]
struct TmdbSearchPage {
    #[serde(default)]
    results: Vec<TmdbSearchResult>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TmdbAltTitles {
    #[serde(default)]
    pub titles: Vec<TmdbAltTitle>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TmdbAltTitle {
    pub title: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TmdbMovie {
    pub id: u32,
    pub title: String,
    #[serde(default)]
    pub original_title: Option<String>,
    #[serde(default)]
    pub original_language: Option<String>,
    #[serde(default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub runtime: Option<u32>,
    #[serde(default)]
    pub imdb_id: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub alternative_titles: TmdbAltTitles,
    #[serde(default)]
    pub release_dates: TmdbReleaseDates,
    #[serde(default)]
    pub poster_path: Option<String>,
    /// A plain-text summary (TMDB's overview, or Plex's summary).
    #[serde(default)]
    pub overview: Option<String>,
    #[serde(default)]
    pub genres: Vec<TmdbGenre>,
    /// TMDB's credits (asked for with the details); Plex's cast is converted into the same shape.
    #[serde(default)]
    pub credits: TmdbCredits,
    /// Plex's poster address (Plex answers only; never read from TMDB).
    #[serde(default, skip_deserializing)]
    pub plex_thumb: Option<String>,
    /// IMDb and Rotten Tomatoes scores (Plex answers only).
    #[serde(default, skip_deserializing)]
    pub scores: Option<Scores>,
    /// The only digital date is "Plex shows it for sale or streaming today", not a published
    /// date: a refresh keeps an earlier recorded date instead of moving it forward.
    #[serde(default, skip_deserializing)]
    pub observed_digital: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TmdbGenre {
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TmdbCredits {
    #[serde(default)]
    pub cast: Vec<TmdbCastMember>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TmdbCastMember {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub character: Option<String>,
}

impl TmdbMovie {
    pub fn genre_names(&self) -> Vec<String> {
        clean_genres(self.genres.iter().map(|g| g.name.as_str()), 6)
    }

    fn trim_cast(&mut self) {
        trim_cast(&mut self.credits.cast, |c| Some(&c.name));
    }

    /// The top billed cast.
    pub fn cast(&self) -> Vec<CastName> {
        let mut out: Vec<CastName> = vec![];
        for c in &self.credits.cast {
            let Some(name) = clean_name(Some(&c.name)) else {
                continue;
            };
            if out.iter().any(|o| o.name == name) {
                continue;
            }
            out.push(CastName {
                name,
                character: clean_name(c.character.as_deref()),
            });
            if out.len() == CAST_MAX {
                break;
            }
        }
        out
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TmdbReleaseDates {
    #[serde(default)]
    pub results: Vec<TmdbCountryReleases>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TmdbCountryReleases {
    #[serde(default)]
    pub release_dates: Vec<TmdbReleaseDate>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TmdbReleaseDate {
    /// 1 premiere, 2 limited theatrical, 3 theatrical, 4 digital, 5 physical, 6 TV.
    #[serde(default, rename = "type")]
    pub kind: i64,
    #[serde(default)]
    pub release_date: Option<String>,
}

impl TmdbMovie {
    /// Release evidence: TMDB's primary release date as in-cinemas, and the earliest
    /// digital (type 4) and physical (type 5) releases across countries. Nothing is invented.
    pub fn release(&self) -> crate::catalog::ReleaseDates {
        let earliest = |kind: i64| {
            self.release_dates
                .results
                .iter()
                .flat_map(|c| &c.release_dates)
                .filter(|d| d.kind == kind)
                .filter_map(|d| provider_date(d.release_date.as_deref()))
                .min()
        };
        crate::catalog::ReleaseDates {
            in_cinemas: provider_date(self.release_date.as_deref()),
            physical_release: earliest(5),
            digital_release: earliest(4),
        }
    }
}

/// The `YYYY-MM-DD` date at the start of a provider value, if it is a real date. Malformed
/// values (wrong shape, impossible dates, non-ASCII) are unknown evidence, never a panic.
fn provider_date(v: Option<&str>) -> Option<String> {
    let d = v?.trim().get(..10)?;
    time::Date::parse(d, time::macros::format_description!("[year]-[month]-[day]")).ok()?;
    Some(d.to_string())
}

pub fn year_of(date: Option<&str>) -> Option<u16> {
    date.and_then(|d| d.get(..4)).and_then(|y| y.parse().ok())
}

/// ISO 639-1 -> the English language names used by the release parser.
pub fn language_name(code: &str) -> Option<&'static str> {
    Some(match code {
        "en" => "english",
        "fr" => "french",
        "de" => "german",
        "es" => "spanish",
        "it" => "italian",
        "ru" => "russian",
        "uk" => "ukrainian",
        "pl" => "polish",
        "pt" => "portuguese",
        "nl" => "dutch",
        "sv" => "swedish",
        "no" | "nb" | "nn" => "norwegian",
        "da" => "danish",
        "fi" => "finnish",
        "is" => "icelandic",
        "cs" => "czech",
        "hu" => "hungarian",
        "el" => "greek",
        "tr" => "turkish",
        "ar" => "arabic",
        "he" => "hebrew",
        "fa" => "persian",
        "hi" => "hindi",
        "ta" => "tamil",
        "te" => "telugu",
        "ml" => "malayalam",
        "kn" => "kannada",
        "bn" => "bengali",
        "ja" => "japanese",
        "ko" => "korean",
        "zh" | "cn" => "chinese",
        "th" => "thai",
        "vi" => "vietnamese",
        "ro" => "romanian",
        "bg" => "bulgarian",
        _ => return None,
    })
}

pub struct Tmdb {
    base: Url,
    http: upstream::Http,
    credential: crate::config::Secret,
    movies: TtlCache<u32, Option<TmdbMovie>>,
}

impl Tmdb {
    pub fn new(cfg: &MetadataConfig) -> Option<Self> {
        Some(Tmdb {
            base: cfg.base_url.clone(),
            http: upstream::http_client(cfg.timeout),
            credential: cfg.credential.clone()?,
            movies: TtlCache::new(METADATA_TTL, 128),
        })
    }

    pub fn prune(&self) {
        self.movies.prune();
    }

    /// v4 read-access tokens (JWT, `eyJ...`) go in a Bearer header; v3 keys use `api_key`
    /// (the URL is never logged: upstream errors are built `without_url`).
    async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, UpstreamError> {
        let mut url = self
            .base
            .join(path)
            .map_err(|_| UpstreamError::BadResponse {
                reason: "invalid path".into(),
            })?;
        let bearer = self.credential.expose().starts_with("eyJ");
        {
            let mut q = url.query_pairs_mut();
            q.extend_pairs(query);
            if !bearer {
                q.append_pair("api_key", self.credential.expose());
            }
        }
        let mut req = self.http.get(url).header("Accept", "application/json");
        if bearer {
            req = req.bearer_auth(self.credential.expose());
        }
        upstream::read_json(upstream::send(req).await?, MAX_METADATA_BYTES).await
    }

    pub async fn search(
        &self,
        query: &str,
        year: Option<u16>,
    ) -> Result<Vec<TmdbSearchResult>, UpstreamError> {
        let year = year.map(|y| y.to_string());
        let mut q = vec![("query", query), ("include_adult", "false")];
        if let Some(y) = &year {
            q.push(("year", y));
        }
        let page: TmdbSearchPage = self.get("3/search/movie", &q).await?;
        Ok(page.results)
    }

    /// The TMDB movie id for an IMDB id (`GET 3/find/{imdb}?external_source=imdb_id`).
    pub async fn find_imdb(&self, imdb: &str) -> Result<Option<u32>, UpstreamError> {
        if !(imdb.starts_with("tt")
            && imdb.len() <= 12
            && imdb[2..].bytes().all(|b| b.is_ascii_digit()))
        {
            return Ok(None);
        }
        #[derive(Deserialize)]
        struct Found {
            #[serde(default)]
            movie_results: Vec<FoundMovie>,
        }
        #[derive(Deserialize)]
        struct FoundMovie {
            id: u32,
        }
        let found: Found = self
            .get(&format!("3/find/{imdb}"), &[("external_source", "imdb_id")])
            .await?;
        Ok(match found.movie_results.as_slice() {
            [only] => Some(only.id),
            _ => None,
        })
    }

    pub async fn movie(&self, id: u32) -> Result<Option<TmdbMovie>, UpstreamError> {
        self.movie_with(id, false).await
    }

    /// `fresh` bypasses the cache (metadata refresh).
    pub async fn movie_with(
        &self,
        id: u32,
        fresh: bool,
    ) -> Result<Option<TmdbMovie>, UpstreamError> {
        if !fresh && let Some(hit) = self.movies.get(&id) {
            return Ok(hit);
        }
        let movie = match self
            .get::<TmdbMovie>(
                &format!("3/movie/{id}"),
                &[(
                    "append_to_response",
                    "alternative_titles,release_dates,credits",
                )],
            )
            .await
        {
            Ok(mut m) => {
                m.trim_cast();
                Some(m)
            }
            Err(UpstreamError::NotFound) => None,
            Err(e) => return Err(e),
        };
        self.movies.insert(id, movie.clone());
        Ok(movie)
    }
}

/// Most Plex search hits looked up in full (each needs a details call for its TMDB id).
const PLEX_SEARCH_MAX: usize = 10;
/// Details calls in flight at once for one search.
const PLEX_LOOKUPS: usize = 4;

#[derive(Deserialize)]
struct PlexEnvelope<T> {
    #[serde(rename = "MediaContainer")]
    container: T,
}

#[derive(Deserialize, Default)]
struct PlexSearchContainer {
    #[serde(rename = "SearchResults", default)]
    groups: Vec<PlexSearchGroup>,
}

#[derive(Deserialize)]
struct PlexSearchGroup {
    #[serde(rename = "SearchResult", default)]
    hits: Vec<PlexSearchHit>,
}

#[derive(Deserialize)]
struct PlexSearchHit {
    #[serde(rename = "Metadata", alias = "Directory")]
    metadata: Option<PlexMeta>,
    #[serde(default)]
    score: Option<f64>,
}

#[derive(Deserialize, Default)]
struct PlexCreditsContainer {
    #[serde(rename = "CreditGroup", default)]
    groups: Vec<PlexCreditGroup>,
}

#[derive(Deserialize)]
struct PlexCreditGroup {
    #[serde(default)]
    title: String,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(rename = "Credit", default)]
    credits: Vec<PlexCredit>,
}

#[derive(Deserialize)]
struct PlexCredit {
    #[serde(default)]
    role: Option<String>,
    #[serde(rename = "Metadata")]
    metadata: Option<PlexMeta>,
}

#[derive(Deserialize, Default)]
struct PlexMetaContainer {
    #[serde(rename = "Metadata", default)]
    items: Vec<PlexMeta>,
}

#[derive(Deserialize, Default)]
struct PlexOffers {
    #[serde(rename = "Availability", default)]
    offers: Vec<serde::de::IgnoredAny>,
}

#[derive(Debug, Clone, Deserialize)]
struct PlexGuid {
    id: String,
}

#[derive(Debug, Clone, Deserialize)]
struct PlexCountry {
    tag: String,
}

#[derive(Debug, Clone, Deserialize)]
struct PlexMeta {
    #[serde(default)]
    title: String,
    #[serde(rename = "originalTitle", default)]
    original_title: Option<String>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    year: Option<u16>,
    #[serde(rename = "ratingKey", default)]
    rating_key: String,
    /// `plex://movie/<key>`.
    #[serde(default)]
    guid: Option<String>,
    #[serde(rename = "originallyAvailableAt", default)]
    originally_available_at: Option<String>,
    /// Milliseconds.
    #[serde(default)]
    duration: Option<u64>,
    #[serde(rename = "Guid", default)]
    guids: Vec<PlexGuid>,
    #[serde(rename = "Country", default)]
    countries: Vec<PlexCountry>,
    #[serde(default)]
    thumb: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(rename = "Rating", default, deserialize_with = "loose_scores")]
    scores: Option<Scores>,
    #[serde(rename = "Genre", default)]
    genres: Vec<PlexTag>,
    #[serde(rename = "Role", default)]
    roles: Vec<PlexTag>,
    /// `/library/people/<id>` or `/library/metadata/<ratingKey>`.
    #[serde(rename = "key", default)]
    path: Option<String>,
    /// A person's main job ("Acting", "Directing").
    #[serde(rename = "knownFor", default)]
    known_for: Option<String>,
}

/// A Plex tag: a genre, or an actor (`tag`) with the character they play (`role`).
#[derive(Debug, Clone, Deserialize)]
struct PlexTag {
    #[serde(default)]
    tag: String,
    #[serde(default)]
    role: Option<String>,
}

impl PlexMeta {
    fn guid(&self, scheme: &str) -> Option<&str> {
        self.guids
            .iter()
            .find_map(|g| g.id.strip_prefix(scheme)?.strip_prefix("://"))
    }

    /// The key Plex's other endpoints use for this movie.
    fn key(&self) -> &str {
        if self.rating_key.is_empty() {
            self.guid
                .as_deref()
                .and_then(|g| g.strip_prefix("plex://movie/"))
                .unwrap_or("")
        } else {
            &self.rating_key
        }
    }

    fn tmdb_id(&self) -> Option<u32> {
        self.guid("tmdb")?.parse().ok().filter(|id| *id > 0)
    }

    /// Roles become a movie's cast (see `plex_movie`).
    fn trim_cast(&mut self) {
        trim_cast(&mut self.roles, |r| Some(&r.tag));
    }
}

/// The original-language code for the first production country Plex lists. Only common
/// countries with one dominant language are mapped; the rest are unknown, never guessed.
fn language_of_country(country: &str) -> Option<&'static str> {
    Some(match country {
        "United States of America"
        | "United Kingdom"
        | "Canada"
        | "Australia"
        | "Ireland"
        | "New Zealand" => "en",
        "France" => "fr",
        "Germany" | "Austria" => "de",
        "Spain" | "Mexico" | "Argentina" => "es",
        "Italy" => "it",
        "Japan" => "ja",
        "South Korea" => "ko",
        "China" | "Taiwan" => "zh",
        // India (Hindi, Tamil, Telugu, …) and Hong Kong (mostly Cantonese) have no single language.
        "Denmark" => "da",
        "Sweden" => "sv",
        "Norway" => "no",
        "Finland" => "fi",
        "Netherlands" => "nl",
        "Brazil" | "Portugal" => "pt",
        "Russia" => "ru",
        "Poland" => "pl",
        "Turkey" => "tr",
        "Iran" => "fa",
        "Thailand" => "th",
        "Indonesia" => "id",
        "Israel" => "he",
        _ => return None,
    })
}

/// Plex's movie metadata service (the search and details Plex itself shows), read with the
/// Plex sign-in. Movies are keyed by the TMDB id in Plex's guid list; a Plex movie without
/// one is invisible to Arr.
#[derive(Clone)]
pub struct PlexMovies {
    inner: Arc<PlexInner>,
}

struct PlexInner {
    discover: Url,
    metadata: Url,
    http: upstream::Http,
    token: Secret,
    client_id: String,
    /// Plex details by Plex key.
    metas: TtlCache<String, Option<PlexMeta>>,
    /// Finished movies by TMDB id.
    movies: TtlCache<u32, Option<TmdbMovie>>,
    /// Show scores by Plex guid (`tvdb://<id>` or `imdb://tt...`).
    shows: TtlCache<String, Option<Scores>>,
    /// Bounds the show lookups in flight.
    lookups: tokio::sync::Semaphore,
    /// Resolved people pages by Plex person id.
    people: TtlCache<String, PersonPage>,
}

/// Most credits resolved for one person page, and the longest the page waits for them.
const PERSON_CREDITS_MAX: usize = 40;
const PERSON_BUDGET: Duration = Duration::from_secs(4);

/// A person a search found. `score` is the provider's, 0 to 1.
#[derive(Debug, Clone)]
pub struct PersonHit {
    pub id: String,
    pub name: String,
    pub known_for: Option<String>,
    pub thumb: Option<String>,
    pub score: f64,
}

/// One movie or show a person worked on, with the id Arr knows it by.
#[derive(Debug, Clone)]
pub struct Credit {
    pub series: bool,
    pub tmdb: Option<u32>,
    pub tvdb: Option<u32>,
    pub title: String,
    pub year: Option<u16>,
    pub role: Option<String>,
    pub upcoming: bool,
}

#[derive(Debug, Clone)]
pub struct CreditGroup {
    pub job: String,
    pub credits: Vec<Credit>,
}

#[derive(Debug, Clone)]
pub struct PersonPage {
    pub name: String,
    pub known_for: Option<String>,
    pub thumb: Option<String>,
    pub groups: Vec<CreditGroup>,
}

/// Whether something has not come out yet: a release date after today, else a later year.
pub fn not_out_yet(date: Option<&str>, year: Option<u16>) -> bool {
    let today = time::OffsetDateTime::now_utc().date();
    match date.and_then(|d| d.get(..10)) {
        Some(d) => d > today.to_string().as_str(),
        None => year.is_some_and(|y| i32::from(y) > today.year()),
    }
}

/// A Plex key is letters and digits only; anything else is never put in a path.
fn plex_key(key: &str) -> Option<&str> {
    (!key.is_empty() && key.len() <= 64 && key.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then_some(key)
}

impl PlexMovies {
    pub fn new(cfg: &PlexConfig, client_id: String) -> Self {
        PlexMovies {
            inner: Arc::new(PlexInner {
                discover: cfg.discover_url.clone(),
                metadata: cfg.metadata_url.clone(),
                http: upstream::http_client(cfg.timeout),
                token: cfg.token.clone(),
                client_id,
                metas: TtlCache::new(METADATA_TTL, 512),
                movies: TtlCache::new(METADATA_TTL, 512),
                shows: TtlCache::new(METADATA_TTL, 512),
                lookups: tokio::sync::Semaphore::new(PLEX_LOOKUPS),
                people: TtlCache::new(METADATA_TTL, 16),
            }),
        }
    }

    pub fn prune(&self) {
        self.inner.metas.prune();
        self.inner.movies.prune();
        self.inner.shows.prune();
        self.inner.people.prune();
    }

    async fn get<T: DeserializeOwned>(
        &self,
        base: &Url,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, UpstreamError> {
        let mut url = base.join(path).map_err(|_| UpstreamError::BadResponse {
            reason: "invalid path".into(),
        })?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let req = self
            .inner
            .http
            .get(url)
            .header("Accept", "application/json")
            .header("X-Plex-Token", self.inner.token.expose())
            .header("X-Plex-Product", "Arr")
            .header("X-Plex-Version", env!("CARGO_PKG_VERSION"))
            .header("X-Plex-Client-Identifier", &self.inner.client_id);
        let env: PlexEnvelope<T> =
            upstream::read_json(upstream::send(req).await?, MAX_METADATA_BYTES).await?;
        Ok(env.container)
    }

    /// The first item of a metadata answer; a 404 is "no such movie".
    async fn first_meta(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Option<PlexMeta>, UpstreamError> {
        self.first_meta_on(&self.inner.metadata, path, query).await
    }

    async fn first_meta_on(
        &self,
        base: &Url,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Option<PlexMeta>, UpstreamError> {
        match self.get::<PlexMetaContainer>(base, path, query).await {
            Ok(c) => Ok(c.items.into_iter().next()),
            Err(UpstreamError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn meta_by_key(&self, key: &str) -> Result<Option<PlexMeta>, UpstreamError> {
        let Some(key) = plex_key(key) else {
            return Ok(None);
        };
        if let Some(hit) = self.inner.metas.get(&key.to_string()) {
            return Ok(hit);
        }
        let mut meta = self
            .first_meta(&format!("library/metadata/{key}"), &[])
            .await?;
        if let Some(m) = &mut meta {
            m.trim_cast();
        }
        self.inner.metas.insert(key.to_string(), meta.clone());
        Ok(meta)
    }

    /// `guid` is `tmdb://<id>` or `imdb://tt...`.
    async fn meta_by_guid(&self, guid: &str) -> Result<Option<PlexMeta>, UpstreamError> {
        self.first_meta("library/metadata/matches", &[("type", "1"), ("guid", guid)])
            .await
    }

    /// Whether Plex lists at least one place to buy, rent or stream the movie.
    async fn offered(&self, key: &str) -> Result<bool, UpstreamError> {
        let Some(key) = plex_key(key) else {
            return Ok(false);
        };
        match self
            .get::<PlexOffers>(
                &self.inner.discover,
                &format!("library/metadata/{key}/availabilities"),
                &[],
            )
            .await
        {
            Ok(o) => Ok(!o.offers.is_empty()),
            Err(UpstreamError::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub async fn search(&self, query: &str) -> Result<Vec<TmdbSearchResult>, UpstreamError> {
        let limit = PLEX_SEARCH_MAX.to_string();
        let found: PlexSearchContainer = self
            .get(
                &self.inner.discover,
                "library/search",
                &[
                    ("query", query),
                    ("searchTypes", "movies"),
                    ("searchProviders", "discover"),
                    ("includeMetadata", "1"),
                    ("limit", &limit),
                ],
            )
            .await?;
        let keys: Vec<String> = found
            .groups
            .into_iter()
            .flat_map(|g| g.hits)
            .filter_map(|h| h.metadata)
            .filter(|m| m.kind.as_deref().is_none_or(|k| k == "movie"))
            .map(|m| m.key().to_string())
            .filter(|k| plex_key(k).is_some())
            .take(PLEX_SEARCH_MAX)
            .collect();
        let mut out: Vec<Option<TmdbSearchResult>> = vec![None; keys.len()];
        let mut failure = None;
        // All lookups at once, at most PLEX_LOOKUPS running: one slow key holds up only itself.
        let slots = Arc::new(tokio::sync::Semaphore::new(PLEX_LOOKUPS));
        let mut set = tokio::task::JoinSet::new();
        for (at, key) in keys.into_iter().enumerate() {
            let (this, slots) = (self.clone(), slots.clone());
            set.spawn(async move {
                let _slot = slots.acquire().await;
                (at, this.meta_by_key(&key).await)
            });
        }
        while let Some(done) = set.join_next().await {
            let Ok((at, meta)) = done else { continue };
            match meta {
                Ok(Some(m)) => {
                    out[at] = m.tmdb_id().map(|id| TmdbSearchResult {
                        id,
                        title: Some(m.title.clone()),
                        original_title: m.original_title.clone(),
                        release_date: m
                            .originally_available_at
                            .clone()
                            .or(m.year.map(|y| y.to_string())),
                        original_language: None,
                        scores: m.scores,
                    })
                }
                Ok(None) => {}
                Err(e) => failure = Some(e),
            }
        }
        let results: Vec<TmdbSearchResult> = out.into_iter().flatten().collect();
        match failure {
            Some(e) if results.is_empty() => Err(e),
            _ => Ok(results),
        }
    }

    /// The Plex guid a show is looked up by: its TVDB id, else its IMDb id.
    fn show_guid(tvdb: Option<u32>, imdb: Option<&str>) -> Option<String> {
        match (tvdb.filter(|n| *n > 0), imdb.filter(|i| imdb_shape(i))) {
            (Some(n), _) => Some(format!("tvdb://{n}")),
            (None, Some(i)) => Some(format!("imdb://{i}")),
            _ => None,
        }
    }

    async fn fetch_show_scores(&self, guid: &str) -> Result<(), UpstreamError> {
        let Ok(_slot) = self.inner.lookups.acquire().await else {
            return Ok(());
        };
        let meta = self
            .first_meta("library/metadata/matches", &[("type", "2"), ("guid", guid)])
            .await?;
        self.inner
            .shows
            .insert(guid.to_string(), meta.and_then(|m| m.scores));
        Ok(())
    }

    /// Scores for several shows, one entry per input. Lookups run (a few at a time) in the
    /// background and are waited for at most `budget`; a lookup that fails or is not ready
    /// leaves that show without scores, and a slow one still finishes into the cache.
    pub async fn show_scores(
        &self,
        shows: &[(Option<u32>, Option<String>)],
        budget: Duration,
    ) -> Vec<Option<Scores>> {
        let guids: Vec<Option<String>> = shows
            .iter()
            .map(|(t, i)| Self::show_guid(*t, i.as_deref()))
            .collect();
        let mut seen = std::collections::HashSet::new();
        let tasks: Vec<_> = guids
            .iter()
            .flatten()
            .filter(|g| self.inner.shows.get(g).is_none() && seen.insert(g.as_str()))
            .map(|g| {
                let (this, guid) = (self.clone(), g.clone());
                tokio::spawn(async move { this.fetch_show_scores(&guid).await })
            })
            .collect();
        let _ = tokio::time::timeout(budget, async {
            for t in tasks {
                let _ = t.await;
            }
        })
        .await;
        guids
            .iter()
            .map(|g| g.as_ref().and_then(|g| self.inner.shows.get(g)).flatten())
            .collect()
    }

    /// People matching a name, best first (at most five).
    pub async fn people(&self, query: &str) -> Result<Vec<PersonHit>, UpstreamError> {
        let found: PlexSearchContainer = self
            .get(
                &self.inner.discover,
                "library/search",
                &[
                    ("query", query),
                    ("searchTypes", "people"),
                    ("searchProviders", "discover"),
                    ("includeMetadata", "1"),
                    ("limit", "10"),
                ],
            )
            .await?;
        let mut hits: Vec<PersonHit> = found
            .groups
            .into_iter()
            .flat_map(|g| g.hits)
            .filter_map(|h| {
                let m = h.metadata.filter(|m| m.kind.as_deref() == Some("person"))?;
                let id = m.path.as_deref()?.rsplit('/').next().and_then(plex_key)?;
                Some(PersonHit {
                    id: id.to_string(),
                    name: m.title.trim().to_string(),
                    known_for: m.known_for.clone().filter(|k| !k.is_empty()),
                    thumb: m.thumb.clone().filter(|t| !t.is_empty()),
                    score: h.score.unwrap_or(0.0),
                })
            })
            .filter(|p| !p.name.is_empty())
            .collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        hits.truncate(5);
        Ok(hits)
    }

    /// A person and what they made: the group they are known for first, "appearances" and
    /// "additional credits" left out, a title listed once, and at most `PERSON_CREDITS_MAX`
    /// credits looked up (a few at a time, for at most `PERSON_BUDGET`). A credit Arr cannot
    /// name by TMDB or TVDB id is dropped. `None` when Plex has no such person.
    pub async fn person(&self, id: &str) -> Result<Option<PersonPage>, UpstreamError> {
        let Some(id) = plex_key(id) else {
            return Ok(None);
        };
        if let Some(hit) = self.inner.people.get(&id.to_string()) {
            return Ok(Some(hit));
        }
        let (who_path, credits_path) = (
            format!("library/people/{id}"),
            format!("library/people/{id}/credits"),
        );
        let (who, credits) = tokio::join!(
            self.first_meta_on(&self.inner.discover, &who_path, &[]),
            self.get::<PlexCreditsContainer>(&self.inner.discover, &credits_path, &[]),
        );
        let Some(who) = who? else {
            return Ok(None);
        };
        let groups = match credits {
            Ok(c) => c.groups,
            Err(UpstreamError::NotFound) => vec![],
            Err(e) => return Err(e),
        };
        let first = match who.known_for.as_deref().map(str::to_lowercase) {
            Some(k) if k.starts_with("direct") => "director",
            Some(k) if k.starts_with("writ") => "writer",
            Some(k) if k.starts_with("act") => "actor",
            _ => "",
        };
        let mut groups: Vec<PlexCreditGroup> = groups
            .into_iter()
            .filter(|g| matches!(g.kind.as_str(), "actor" | "director" | "writer"))
            .collect();
        groups.sort_by_key(|g| g.kind != first);
        let mut seen = std::collections::HashSet::new();
        let mut picked: Vec<(usize, PlexMeta, Option<String>, String)> = vec![];
        'groups: for (gi, g) in groups.iter().enumerate() {
            for c in &g.credits {
                if picked.len() >= PERSON_CREDITS_MAX {
                    break 'groups;
                }
                let Some(m) = c.metadata.clone() else {
                    continue;
                };
                if !matches!(m.kind.as_deref(), Some("movie" | "show")) {
                    continue;
                }
                let key = if m.rating_key.is_empty() {
                    m.path
                        .as_deref()
                        .and_then(|p| p.rsplit('/').next())
                        .unwrap_or("")
                        .to_string()
                } else {
                    m.rating_key.clone()
                };
                if plex_key(&key).is_some() && seen.insert(key.clone()) {
                    picked.push((gi, m, c.role.clone().filter(|r| !r.trim().is_empty()), key));
                }
            }
        }
        let tasks: Vec<_> = picked
            .iter()
            .map(|(_, _, _, key)| {
                let (this, key) = (self.clone(), key.clone());
                tokio::spawn(async move {
                    let Ok(_slot) = this.inner.lookups.acquire().await else {
                        return false;
                    };
                    this.meta_by_key(&key).await.is_ok()
                })
            })
            .collect();
        let complete = tokio::time::timeout(PERSON_BUDGET, async {
            let mut all = true;
            for t in tasks {
                all &= t.await.unwrap_or(false);
            }
            all
        })
        .await
        .unwrap_or(false);
        let mut out: Vec<CreditGroup> = groups
            .iter()
            .map(|g| CreditGroup {
                job: g.title.clone(),
                credits: vec![],
            })
            .collect();
        let mut named = std::collections::HashSet::new();
        for (gi, m, role, key) in picked {
            let Some(Some(meta)) = self.inner.metas.get(&key) else {
                continue;
            };
            let series = m.kind.as_deref() == Some("show");
            let (tmdb, tvdb) = if series {
                let tvdb: Option<u32> = meta.guid("tvdb").and_then(|t| t.parse().ok());
                (None, tvdb.filter(|t| *t > 0))
            } else {
                (meta.tmdb_id(), None)
            };
            if (tmdb.is_none() && tvdb.is_none()) || !named.insert((series, tmdb, tvdb)) {
                continue;
            }
            let date = m.originally_available_at.as_deref();
            let year = m.year.or_else(|| year_of(date));
            out[gi].credits.push(Credit {
                series,
                tmdb,
                tvdb,
                title: m.title.clone(),
                year,
                role,
                upcoming: not_out_yet(date, year),
            });
        }
        out.retain(|g| !g.credits.is_empty());
        let page = PersonPage {
            name: who.title.trim().to_string(),
            known_for: who.known_for.clone().filter(|k| !k.is_empty()),
            thumb: who.thumb.clone().filter(|t| !t.is_empty()),
            groups: out,
        };
        if complete {
            self.inner.people.insert(id.to_string(), page.clone());
        }
        Ok(Some(page))
    }

    pub async fn find_imdb(&self, imdb: &str) -> Result<Option<u32>, UpstreamError> {
        if !imdb_shape(imdb) {
            return Ok(None);
        }
        Ok(self
            .meta_by_guid(&format!("imdb://{imdb}"))
            .await?
            .and_then(|m| m.tmdb_id()))
    }

    /// A movie by TMDB id. `fresh` bypasses the cache (metadata refresh).
    pub async fn movie_with(
        &self,
        id: u32,
        fresh: bool,
    ) -> Result<Option<TmdbMovie>, UpstreamError> {
        if !fresh && let Some(hit) = self.inner.movies.get(&id) {
            return Ok(hit);
        }
        let Some(mut meta) = self.meta_by_guid(&format!("tmdb://{id}")).await? else {
            self.inner.movies.insert(id, None);
            return Ok(None);
        };
        meta.trim_cast();
        let key = meta.key().to_string();
        let on_sale = self.offered(&key).await?;
        let movie = Some(plex_movie(id, &meta, on_sale));
        self.inner.metas.insert(key, Some(meta));
        self.inner.movies.insert(id, movie.clone());
        Ok(movie)
    }
}

fn imdb_shape(imdb: &str) -> bool {
    imdb.starts_with("tt") && imdb.len() <= 12 && imdb[2..].bytes().all(|b| b.is_ascii_digit())
}

/// Plex's answer in the movie shape the rest of Arr reads. Nothing is invented: the cinema
/// date is Plex's own, and "released digitally" is only claimed (as today) while Plex lists
/// at least one offer.
fn plex_movie(id: u32, m: &PlexMeta, on_sale: bool) -> TmdbMovie {
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let original = m
        .original_title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty() && *t != m.title);
    TmdbMovie {
        id,
        title: m.title.clone(),
        original_title: original.map(str::to_owned),
        original_language: m
            .countries
            .first()
            .and_then(|c| language_of_country(&c.tag))
            .map(str::to_owned),
        release_date: m
            .originally_available_at
            .clone()
            .or(m.year.map(|y| y.to_string())),
        runtime: m.duration.map(|d| (d / 60_000) as u32).filter(|r| *r > 0),
        imdb_id: m.guid("imdb").map(str::to_owned),
        status: None,
        alternative_titles: TmdbAltTitles {
            titles: original
                .map(|t| TmdbAltTitle {
                    title: t.to_string(),
                })
                .into_iter()
                .collect(),
        },
        release_dates: TmdbReleaseDates {
            results: if on_sale {
                vec![TmdbCountryReleases {
                    release_dates: vec![TmdbReleaseDate {
                        kind: 4,
                        release_date: Some(today),
                    }],
                }]
            } else {
                vec![]
            },
        },
        poster_path: None,
        overview: m.summary.clone().filter(|t| !t.trim().is_empty()),
        genres: m
            .genres
            .iter()
            .map(|g| TmdbGenre {
                name: g.tag.clone(),
            })
            .collect(),
        credits: TmdbCredits {
            cast: m
                .roles
                .iter()
                .map(|r| TmdbCastMember {
                    name: r.tag.clone(),
                    character: r.role.clone(),
                })
                .collect(),
        },
        plex_thumb: m.thumb.clone(),
        scores: m.scores,
        observed_digital: on_sale,
    }
}

/// Where movies come from: Plex's metadata service first, TMDB (with its own key) as the
/// backup, and as the richer source for language, alternative titles and release dates when
/// both answer.
pub struct Movies {
    plex: Option<PlexMovies>,
    tmdb: Option<Tmdb>,
}

/// What each provider said to one search.
pub type Answers = Vec<(&'static str, Result<usize, UpstreamError>)>;

impl Movies {
    /// None when neither Plex nor TMDB can answer.
    pub fn new(plex: Option<PlexMovies>, tmdb: Option<Tmdb>) -> Option<Self> {
        (plex.is_some() || tmdb.is_some()).then_some(Movies { plex, tmdb })
    }

    pub fn has_tmdb(&self) -> bool {
        self.tmdb.is_some()
    }

    /// Drops expired cache entries of both providers.
    pub fn prune(&self) {
        if let Some(p) = &self.plex {
            p.prune();
        }
        if let Some(t) = &self.tmdb {
            t.prune();
        }
    }

    /// TMDB alone, for callers that must not need the network for every Plex movie.
    pub fn tmdb(&self) -> Option<&Tmdb> {
        self.tmdb.as_ref()
    }

    pub fn has_plex(&self) -> bool {
        self.plex.is_some()
    }

    pub fn plex(&self) -> Option<&PlexMovies> {
        self.plex.as_ref()
    }

    /// Show scores (see `PlexMovies::show_scores`); all unknown without a Plex sign-in.
    pub async fn show_scores(
        &self,
        shows: &[(Option<u32>, Option<String>)],
        budget: Duration,
    ) -> Vec<Option<Scores>> {
        match &self.plex {
            Some(p) => p.show_scores(shows, budget).await,
            None => vec![None; shows.len()],
        }
    }

    /// Results from Plex, or from TMDB when Plex fails or finds nothing, with what each
    /// provider asked said.
    pub async fn search(&self, query: &str, year: Option<u16>) -> (Vec<TmdbSearchResult>, Answers) {
        let mut answers: Answers = vec![];
        if let Some(p) = &self.plex {
            // Plex searches without a year: hits from other years must not stop the TMDB fallback.
            let in_year = |r: &TmdbSearchResult| {
                year.is_none_or(|y| year_of(r.release_date.as_deref()) == Some(y))
            };
            match p
                .search(query)
                .await
                .map(|r| r.into_iter().filter(in_year).collect::<Vec<_>>())
            {
                Ok(r) if !r.is_empty() || self.tmdb.is_none() => {
                    answers.push(("plex", Ok(r.len())));
                    return (r, answers);
                }
                Ok(_) => answers.push(("plex", Ok(0))),
                Err(e) => answers.push(("plex", Err(e))),
            }
        }
        let mut results = vec![];
        if let Some(t) = &self.tmdb {
            match t.search(query, year).await {
                Ok(r) => {
                    answers.push(("tmdb", Ok(r.len())));
                    results = r;
                }
                Err(e) => answers.push(("tmdb", Err(e))),
            }
        }
        (results, answers)
    }

    pub async fn find_imdb(&self, imdb: &str) -> Result<Option<u32>, UpstreamError> {
        let mut failed = None;
        if let Some(p) = &self.plex {
            match p.find_imdb(imdb).await {
                Ok(Some(id)) => return Ok(Some(id)),
                Ok(None) => {}
                Err(e) => failed = Some(e),
            }
        }
        match &self.tmdb {
            Some(t) => t.find_imdb(imdb).await,
            None => failed.map_or(Ok(None), Err),
        }
    }

    pub async fn movie(&self, id: u32) -> Result<Option<TmdbMovie>, UpstreamError> {
        self.movie_with(id, false).await
    }

    pub async fn movie_with(
        &self,
        id: u32,
        fresh: bool,
    ) -> Result<Option<TmdbMovie>, UpstreamError> {
        let plex = match &self.plex {
            Some(p) => p.movie_with(id, fresh).await,
            None => Ok(None),
        };
        let tmdb = match &self.tmdb {
            Some(t) => t.movie_with(id, fresh).await,
            None => Ok(None),
        };
        match (plex, tmdb) {
            (Ok(Some(p)), Ok(Some(t))) => Ok(Some(merge(p, t))),
            (Ok(Some(m)), _) | (_, Ok(Some(m))) => Ok(Some(m)),
            (_, Err(e)) | (Err(e), _) => Err(e),
            (Ok(None), Ok(None)) => Ok(None),
        }
    }
}

/// TMDB's richer language, alternative titles and release dates, with Plex filling what TMDB
/// leaves out (a poster first, and "on sale today" when TMDB has no digital date).
fn merge(plex: TmdbMovie, mut tmdb: TmdbMovie) -> TmdbMovie {
    tmdb.plex_thumb = plex.plex_thumb;
    tmdb.scores = plex.scores;
    tmdb.overview = plex
        .overview
        .or(tmdb.overview.filter(|t| !t.trim().is_empty()));
    if tmdb.genres.iter().all(|g| g.name.trim().is_empty()) {
        tmdb.genres = plex.genres;
    }
    if tmdb.credits.cast.is_empty() {
        tmdb.credits = plex.credits;
    }
    tmdb.original_title = tmdb.original_title.or(plex.original_title);
    tmdb.original_language = tmdb
        .original_language
        .filter(|l| !l.trim().is_empty())
        .or(plex.original_language);
    // TMDB sends "" for an unknown date: that must not hide Plex's real one.
    tmdb.release_date = tmdb
        .release_date
        .filter(|d| provider_date(Some(d)).is_some())
        .or(plex.release_date);
    tmdb.runtime = tmdb.runtime.filter(|r| *r > 0).or(plex.runtime);
    tmdb.imdb_id = tmdb.imdb_id.or(plex.imdb_id);
    if tmdb.alternative_titles.titles.is_empty() {
        tmdb.alternative_titles = plex.alternative_titles;
    }
    if plex.observed_digital && tmdb.release().digital_release.is_none() {
        tmdb.release_dates
            .results
            .extend(plex.release_dates.results);
        tmdb.observed_digital = true;
    }
    tmdb
}

#[cfg(test)]
mod release_date_tests {
    use super::*;

    fn movie(release_date: &str, dates: &[(i64, &str)]) -> TmdbMovie {
        serde_json::from_value(serde_json::json!({
            "id": 1, "title": "x", "release_date": release_date,
            "release_dates": { "results": [{ "release_dates": dates.iter().map(|(k, d)| serde_json::json!({ "type": k, "release_date": d })).collect::<Vec<_>>() }] },
        }))
        .unwrap()
    }

    #[test]
    fn a_blank_tmdb_date_does_not_hide_plexs() {
        let merged = merge(movie("2024-02-27", &[]), movie("", &[]));
        assert_eq!(merged.release_date.as_deref(), Some("2024-02-27"));
        assert_eq!(merged.release().in_cinemas.as_deref(), Some("2024-02-27"));
    }

    #[test]
    fn malformed_provider_dates_are_unknown_not_panics() {
        // Valid values (with a time part) are kept as dates.
        let r = movie(
            "2025-06-01",
            &[
                (4, "2025-08-15T00:00:00.000Z"),
                (4, "2025-07-01T00:00:00.000Z"),
                (5, "2025-09-01"),
            ],
        )
        .release();
        assert_eq!(r.in_cinemas.as_deref(), Some("2025-06-01"));
        assert_eq!(r.digital_release.as_deref(), Some("2025-07-01"));
        assert_eq!(r.physical_release.as_deref(), Some("2025-09-01"));
        // A multi-byte character at the 10th byte, impossible dates and junk are ignored.
        let r = movie(
            "2025-06-0é",
            &[
                (4, "2025-0€-15T00:00:00Z"),
                (4, "2025-13-40"),
                (5, "soon soon soon"),
                (5, "2025"),
            ],
        )
        .release();
        assert_eq!(r, crate::catalog::ReleaseDates::default());
        // One bad entry does not hide a good one.
        let r = movie("", &[(4, "not a date at all"), (4, "2026-02-03")]).release();
        assert_eq!(r.digital_release.as_deref(), Some("2026-02-03"));
        assert_eq!(r.in_cinemas, None);
    }
}

#[cfg(test)]
mod score_tests {
    use super::*;
    use serde_json::json;

    fn rt(c: Option<u8>, a: Option<u8>) -> Scores {
        Scores {
            imdb: None,
            critics: c,
            audience: a,
        }
    }

    #[test]
    fn reads_every_rotten_tomatoes_image() {
        let ripe = Scores::from_ratings(&json!([
            { "image": "imdb://image.rating", "type": "audience", "value": 7.8 },
            { "image": "rottentomatoes://image.rating.ripe", "type": "critic", "value": 9.6 },
            { "image": "rottentomatoes://image.rating.upright", "type": "audience", "value": 8.7 },
            { "image": "themoviedb://image.rating", "type": "audience", "value": 7.379 }
        ]));
        assert_eq!(
            ripe,
            Scores {
                imdb: Some(7.8),
                critics: Some(96),
                audience: Some(87)
            }
        );
        let bad = Scores::from_ratings(&json!([
            { "image": "rottentomatoes://image.rating.rotten", "type": "critic", "value": 3.1 },
            { "image": "rottentomatoes://image.rating.spilled", "type": "audience", "value": 4.0 },
            { "image": "imdb://image.rating", "type": "audience", "value": 6.04 }
        ]));
        assert_eq!(
            bad,
            Scores {
                imdb: Some(6.0),
                critics: Some(31),
                audience: Some(40)
            }
        );
    }

    #[test]
    fn missing_and_junk_ratings_are_no_scores() {
        for v in [
            json!(null),
            json!("7.8"),
            json!({}),
            json!([]),
            json!([1, "x", null, []]),
            json!([{ "image": "imdb://image.rating" }]),
            json!([{ "image": "imdb://image.rating", "type": "audience", "value": "7.8" }]),
            json!([{ "image": "imdb://image.rating", "type": "audience", "value": 11 }]),
            json!([{ "image": "imdb://image.rating", "type": "audience", "value": -0.5 }]),
            json!([{ "image": "rottentomatoes://x", "type": "critic", "value": null }]),
            json!([{ "image": "rottentomatoes://x", "type": "other", "value": 5 }]),
            json!([{ "image": 5, "type": "critic", "value": 5 }]),
        ] {
            assert!(Scores::from_ratings(&v).is_empty(), "{v}");
        }
        // One good entry survives the bad ones, and the edges of the range count.
        let s = Scores::from_ratings(&json!([
            { "image": "rottentomatoes://x", "type": "critic", "value": 12 },
            { "image": "rottentomatoes://x", "type": "critic", "value": 10 },
            { "image": "rottentomatoes://x", "type": "audience", "value": 0 }
        ]));
        assert_eq!((s.critics, s.audience), (Some(100), Some(0)));
    }

    #[test]
    fn a_rating_of_the_wrong_shape_does_not_fail_the_answer() {
        for rating in [json!("junk"), json!(7), json!({ "a": 1 }), json!([[1]])] {
            let m: PlexMeta = serde_json::from_value(json!({ "title": "x", "Rating": rating }))
                .expect("loose parse");
            assert!(m.scores.is_none());
        }
        let m: PlexMeta = serde_json::from_value(json!({
            "title": "x", "Rating": [{ "image": "imdb://image.rating", "type": "audience", "value": 7.8 }]
        }))
        .unwrap();
        assert_eq!(m.scores.and_then(|s| s.imdb), Some(7.8));
    }

    #[test]
    fn the_verdict_table() {
        use Verdict::*;
        let v = |c, a| rt(Some(c), Some(a)).verdict();
        assert_eq!(v(70, 70), Some(LikelyGood));
        assert_eq!(v(100, 71), Some(LikelyGood));
        // Just under 70 on one side is not "likely good".
        assert_eq!(v(69, 90), Some(CrowdPleaser));
        assert_eq!(v(90, 69), Some(CriticsPick));
        assert_eq!(v(69, 70), Some(Mixed));
        assert_eq!(v(49, 49), Some(ProbablySkip));
        assert_eq!(v(0, 0), Some(ProbablySkip));
        assert_eq!(v(50, 49), Some(Mixed));
        assert_eq!(v(49, 50), Some(Mixed));
        // A gap of 15 counts, 14 does not.
        assert_eq!(v(65, 50), Some(CriticsPick));
        assert_eq!(v(64, 50), Some(Mixed));
        assert_eq!(v(50, 65), Some(CrowdPleaser));
        assert_eq!(v(50, 64), Some(Mixed));
        // Both under 50 wins over a big gap; likely good wins over a gap.
        assert_eq!(v(49, 10), Some(ProbablySkip));
        assert_eq!(v(100, 70), Some(LikelyGood));
        assert_eq!(rt(Some(90), None).verdict(), None);
        assert_eq!(rt(None, Some(90)).verdict(), None);
        assert_eq!(Scores::default().verdict(), None);
    }

    #[test]
    fn scores_serialise_with_unknown_keys_left_out() {
        let full = Scores {
            imdb: Some(7.8),
            critics: Some(96),
            audience: Some(87),
        };
        assert_eq!(
            full.json(),
            json!({ "imdb": 7.8, "critics": 96, "audience": 87, "verdict": "likely_good" })
        );
        let part = Scores {
            imdb: Some(5.0),
            critics: None,
            audience: Some(80),
        };
        assert_eq!(
            part.json(),
            json!({ "imdb": 5.0, "audience": 80, "verdict": null })
        );
        assert_eq!(scores_json(None), json!(null));
        assert_eq!(scores_json(Some(Scores::default())), json!(null));
    }
}

#[cfg(test)]
mod title_extras_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tvmaze_cast_is_the_top_six_named_people() {
        let mut cast: Vec<serde_json::Value> = (1..=9)
            .map(|i| json!({ "person": { "name": format!("Actor {i}") }, "character": { "name": format!("Role {i}") } }))
            .collect();
        cast.insert(1, json!({ "person": { "name": "  " }, "character": null }));
        cast.insert(
            2,
            json!({ "person": { "name": "Actor 1" }, "character": { "name": "Again" } }),
        );
        let show: TvmazeShow = serde_json::from_value(json!({
            "id": 1, "name": "x", "genres": ["Drama", "drama", " Thriller "],
            "_embedded": { "cast": cast },
        }))
        .unwrap();
        let got = show.cast();
        let mut trimmed = show.clone();
        trimmed.trim_cast();
        // The blank and repeated entries ahead of the sixth name stay; the rest go.
        assert_eq!(trimmed.embedded.as_ref().unwrap().cast.len(), 8);
        assert_eq!(trimmed.cast(), got);
        assert_eq!(got.len(), 6);
        assert_eq!(got[0].name, "Actor 1");
        assert_eq!(
            got[0].character.as_deref(),
            Some("Role 1"),
            "the first billing wins"
        );
        assert_eq!(got[5].name, "Actor 6");
        assert_eq!(
            clean_genres(show.genres.iter().map(String::as_str), 6),
            ["Drama", "Thriller"]
        );
        // No embed: none, never a failure.
        let bare: TvmazeShow = serde_json::from_value(json!({ "id": 2, "name": "y" })).unwrap();
        assert!(bare.cast().is_empty() && bare.genres.is_empty());
    }

    #[test]
    fn tmdb_credits_and_genres_fill_the_page_and_plex_fills_what_tmdb_lacks() {
        let tmdb: TmdbMovie = serde_json::from_value(json!({
            "id": 1, "title": "x", "genres": [{ "id": 18, "name": "Drama" }],
            "credits": { "cast": [{ "name": "A", "character": "B" }, { "name": "", "character": "C" }] },
        }))
        .unwrap();
        assert_eq!(tmdb.genre_names(), ["Drama"]);
        assert_eq!(
            tmdb.cast(),
            [CastName {
                name: "A".into(),
                character: Some("B".into())
            }]
        );
        let bare: TmdbMovie = serde_json::from_value(json!({ "id": 1, "title": "x" })).unwrap();
        let plex: TmdbMovie = serde_json::from_value(json!({
            "id": 1, "title": "x", "genres": [{ "name": "Comedy" }],
            "credits": { "cast": [{ "name": "P", "character": null }] },
        }))
        .unwrap();
        let merged = merge(plex, bare);
        assert_eq!(merged.genre_names(), ["Comedy"]);
        assert_eq!(merged.cast()[0].name, "P");
    }

    #[test]
    fn a_trimmed_cast_shows_the_same_first_six() {
        let mut cast: Vec<serde_json::Value> = (1..=20)
            .map(|i| json!({ "name": format!("Actor {i}"), "character": format!("Role {i}") }))
            .collect();
        cast.insert(0, json!({ "name": "", "character": "Nobody" }));
        cast.insert(3, json!({ "name": "Actor 1", "character": "Again" }));
        let mut tmdb: TmdbMovie = serde_json::from_value(json!({
            "id": 1, "title": "x", "credits": { "cast": cast },
        }))
        .unwrap();
        let before = tmdb.cast();
        tmdb.trim_cast();
        assert_eq!(tmdb.cast(), before);
        assert_eq!(tmdb.credits.cast.len(), 8);
        // A list that never reaches six names is left whole, blanks included, so a provider
        // with only unusable names still counts as having a cast (see `merge`).
        let mut few: TmdbMovie = serde_json::from_value(json!({
            "id": 1, "title": "x", "credits": { "cast": [{ "name": "" }, { "name": "A" }] },
        }))
        .unwrap();
        few.trim_cast();
        assert_eq!(few.credits.cast.len(), 2);
        // Plex roles become the same cast after trimming as before.
        let roles: Vec<serde_json::Value> = (1..=12)
            .map(|i| json!({ "tag": format!("P {i}"), "role": format!("R {i}") }))
            .collect();
        let mut meta: PlexMeta =
            serde_json::from_value(json!({ "title": "x", "Role": roles })).unwrap();
        let before = plex_movie(1, &meta, false).cast();
        meta.trim_cast();
        assert_eq!(meta.roles.len(), 6);
        assert_eq!(plex_movie(1, &meta, false).cast(), before);
    }

    #[test]
    fn a_date_cut_inside_a_character_falls_back_to_the_year() {
        // Byte 10 falls inside "é": no panic, the year decides.
        assert!(!not_out_yet(Some("123456789é"), Some(2000)));
        assert!(not_out_yet(Some("123456789é"), Some(9999)));
        assert!(not_out_yet(Some("9999-01-01"), None));
        assert!(!not_out_yet(Some("2000-01-01"), Some(9999)));
    }
}
