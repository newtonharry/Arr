//! Several native indexers together: paging, back-off, grab limits, and one torrent listed by
//! two indexers. The second endpoint is this file's own small Torznab server.
#![recursion_limit = "256"]

mod common;

use arr::config::{IndexerConfig, IndexerKind};
use arr::prowlarr::SearchRequest;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use common::*;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct Endpoint {
    /// `<item>`s, in order, for searches and for the feed.
    items: Vec<String>,
    /// The `total` of `torznab:response`, when it says one.
    total: Option<usize>,
    /// At most this many items a page, whatever was asked for.
    page: Option<usize>,
    ignores_offset: bool,
    /// Statuses to answer the next searches with (and `Retry-After`), before normal answers.
    failures: VecDeque<(u16, Option<u32>)>,
    searches: usize,
    torrents: HashMap<String, Vec<u8>>,
    /// Downloads wait until this many have arrived.
    hold: Option<Arc<tokio::sync::Barrier>>,
}

type Shared = Arc<Mutex<Endpoint>>;

async fn api(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let xml = |x: String| ([("content-type", "application/rss+xml")], x).into_response();
    if q.get("t").map(String::as_str) == Some("caps") {
        return xml("<caps><limits max=\"100\" default=\"50\"/><searching><search available=\"yes\" supportedParams=\"q\"/></searching><categories><category id=\"2000\" name=\"Movies\"/><category id=\"5000\" name=\"TV\"/></categories></caps>".into());
    }
    let mut s = s.lock().unwrap();
    s.searches += 1;
    if let Some((code, after)) = s.failures.pop_front() {
        let code = StatusCode::from_u16(code).unwrap();
        return match after {
            Some(n) => (code, [("retry-after", n.to_string())]).into_response(),
            None => code.into_response(),
        };
    }
    let n = |k: &str| q.get(k).and_then(|v| v.parse::<usize>().ok());
    let offset = if s.ignores_offset {
        0
    } else {
        n("offset").unwrap_or(0)
    };
    let limit = n("limit").unwrap_or(100).min(s.page.unwrap_or(100));
    let items: String = s.items.iter().skip(offset).take(limit).cloned().collect();
    let total = s
        .total
        .map(|t| format!("<torznab:response offset=\"{offset}\" total=\"{t}\" />"))
        .unwrap_or_default();
    xml(format!(
        "<rss version=\"2.0\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\"><channel><title>Second</title>{total}{items}</channel></rss>"
    ))
}

async fn download(
    State(s): State<Shared>,
    axum::extract::Path(hash): axum::extract::Path<String>,
) -> Response {
    let hold = s.lock().unwrap().hold.clone();
    if let Some(b) = hold {
        b.wait().await;
    }
    match s.lock().unwrap().torrents.get(&hash) {
        Some(t) => ([("content-type", "application/x-bittorrent")], t.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn endpoint() -> (SocketAddr, Shared) {
    let s: Shared = Default::default();
    let app = axum::Router::new()
        .route("/api", axum::routing::get(api))
        .route("/dl/{hash}", axum::routing::get(download))
        .with_state(s.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, s)
}

struct Item<'a> {
    title: &'a str,
    hash: &'a str,
    seeders: i64,
    link: Option<String>,
    gib: f64,
    categories: &'a [u32],
    date: Option<&'a str>,
    attrs: &'a [(&'a str, &'a str)],
}

impl Default for Item<'_> {
    fn default() -> Self {
        Item {
            title: "",
            hash: "",
            seeders: 20,
            link: None,
            gib: 1.5,
            categories: &[5040],
            date: Some("Mon, 26 Oct 2026 08:00:00 +0000"),
            attrs: &[],
        }
    }
}

fn xml(i: &Item) -> String {
    let attr = |n: &str, v: &str| format!("<torznab:attr name=\"{n}\" value=\"{v}\" />");
    format!(
        "<item><title>{}</title><guid>{}-{}</guid><size>{}</size>{}{}{}{}{}{}{}</item>",
        i.title,
        i.title,
        i.hash,
        (i.gib * 1024.0 * 1024.0 * 1024.0) as i64,
        i.date
            .map(|d| format!("<pubDate>{d}</pubDate>"))
            .unwrap_or_default(),
        i.link
            .as_ref()
            .map(|l| format!("<link>{l}</link>"))
            .unwrap_or_default(),
        attr("seeders", &i.seeders.to_string()),
        attr("peers", &(i.seeders + 2).to_string()),
        attr("infohash", i.hash),
        i.categories
            .iter()
            .map(|c| attr("category", &c.to_string()))
            .collect::<String>(),
        i.attrs.iter().map(|(n, v)| attr(n, v)).collect::<String>(),
    )
}

fn hash(n: u8) -> String {
    format!("{n:02x}").repeat(20)
}

// ---- one indexer on its own

fn registry(addr: SocketAddr, page_size: u32, max_pages: u32) -> arr::indexer::Registry {
    let tmp = tempfile::tempdir().unwrap();
    let store = arr::store::Store::open(&tmp.path().join("s.sqlite")).unwrap();
    arr::indexer::Registry::new(
        &[IndexerConfig {
            id: 2,
            name: "Second".into(),
            kind: IndexerKind::Torznab,
            base_url: reqwest::Url::parse(&format!("http://{addr}/")).unwrap(),
            api_key: None,
            api_path: "api".into(),
            download_origins: vec![],
            key_origins: vec![],
            prowlarr_definition: None,
            magnet_trackers: vec![],
            uploaders: vec![],
            recent_feed: true,
            timeout: Duration::from_secs(5),
            max_concurrent: 1,
            min_interval: Duration::ZERO,
            cache_ttl: Duration::ZERO,
            max_response_bytes: 1 << 20,
            max_pages,
            page_size,
            query_limit: None,
            grab_limit: None,
            limits_window: Duration::from_secs(86_400),
        }],
        store,
    )
}

fn request() -> SearchRequest {
    SearchRequest {
        query: "x".into(),
        categories: vec![5000],
        indexer_ids: vec![2],
    }
}

/// What a search of `hashes` finds: (releases, requests, stopped short).
async fn paged(
    set: impl FnOnce(&mut Endpoint),
    hashes: &[u8],
    page_size: u32,
    max_pages: u32,
) -> (usize, usize, bool) {
    let (addr, s) = endpoint().await;
    {
        let mut s = s.lock().unwrap();
        s.items = hashes
            .iter()
            .map(|n| {
                xml(&Item {
                    title: "Show S01E01",
                    hash: &hash(*n),
                    ..Item::default()
                })
            })
            .collect();
        set(&mut s);
    }
    let reg = registry(addr, page_size, max_pages);
    let out = reg.get(2).unwrap().search(&request(), true).await.unwrap();
    assert!(out.partial_error.is_none());
    let n = s.lock().unwrap().searches;
    (out.releases.len(), n, out.truncated_by_page_limit)
}

#[tokio::test]
async fn paging_reads_on_until_the_indexer_has_no_more_or_says_it_stopped_short() {
    // The endpoint's pages are smaller than asked for, but it counts them all.
    let small = |total| {
        move |e: &mut Endpoint| {
            e.page = Some(2);
            e.total = Some(total);
        }
    };
    assert_eq!(
        paged(small(5), &[1, 2, 3, 4, 5], 100, 5).await,
        (5, 3, false)
    );
    assert_eq!(
        paged(small(5), &[1, 2, 3, 4, 5], 100, 2).await,
        (4, 2, true)
    );
    // A page of torrents already seen is not the end.
    assert_eq!(paged(|_| {}, &[1, 2, 2, 1, 3], 2, 5).await, (3, 3, false));
    // The same page again: the endpoint has no paging, and there may be more.
    let same = |e: &mut Endpoint| e.ignores_offset = true;
    assert_eq!(paged(same, &[1, 2, 3], 2, 5).await, (2, 2, true));
    // Also when the repeats add up to the count.
    let counted = |e: &mut Endpoint| {
        e.ignores_offset = true;
        e.total = Some(4);
    };
    assert_eq!(paged(counted, &[1, 2, 3, 4], 2, 5).await, (2, 2, true));
    // It counts more than it gives.
    assert_eq!(paged(small(9), &[1, 2, 3], 100, 5).await, (3, 3, true));
    // As before: a short page without a count is the last, and so is a page that completes it.
    assert_eq!(paged(|_| {}, &[1, 2, 3], 2, 5).await, (3, 2, false));
    assert_eq!(paged(small(2), &[1, 2], 2, 5).await, (2, 1, false));
    assert_eq!(paged(|_| {}, &[1, 2, 3, 4], 2, 2).await, (4, 2, true));
}

#[tokio::test]
async fn an_answer_after_a_rate_limit_resets_its_back_off() {
    let (addr, s) = endpoint().await;
    let reg = registry(addr, 100, 1);
    let ix = reg.get(2).unwrap();
    let wait = || {
        let until = ix.health().backoff_until.expect("backing off");
        let until =
            time::OffsetDateTime::parse(&until, &time::format_description::well_known::Rfc3339)
                .unwrap();
        (until - time::OffsetDateTime::now_utc()).whole_seconds()
    };
    let again = || async { tokio::time::sleep(Duration::from_millis(1100)).await };
    s.lock()
        .unwrap()
        .failures
        .extend([(429, Some(1)), (429, None)]);
    assert!(ix.search(&request(), true).await.is_err());
    again().await;
    // Still limited right after the wait: the next wait is longer.
    assert!(ix.search(&request(), true).await.is_err());
    assert!((100..=120).contains(&wait()), "{}", wait());

    let (addr, s) = endpoint().await;
    let reg = registry(addr, 100, 1);
    let ix = reg.get(2).unwrap();
    s.lock().unwrap().failures.push_back((429, Some(1)));
    assert!(ix.search(&request(), true).await.is_err());
    again().await;
    assert!(ix.search(&request(), true).await.is_ok());
    s.lock().unwrap().failures.push_back((429, None));
    assert!(ix.search(&request(), true).await.is_err());
    let until = ix.health().backoff_until.unwrap();
    let until = time::OffsetDateTime::parse(&until, &time::format_description::well_known::Rfc3339)
        .unwrap();
    let secs = (until - time::OffsetDateTime::now_utc()).whole_seconds();
    assert!((40..=60).contains(&secs), "{secs}");
}

// ---- next to the harness's indexer 1

/// The managed stack with the second endpoint as indexer 2. `keys` go in its `[[indexer]]`,
/// `movies` in the setup's `[movies]`.
async fn two_indexers(keys: &str, movies: &str) -> (Exec, SocketAddr, Shared) {
    let (addr, s) = endpoint().await;
    let e = start_exec(ExecOptions {
        extra: format!(
            "[[indexer]]\nid = 2\nname = \"Second\"\nkind = \"torznab\"\nbase_url = \"http://{addr}/\"\nmin_interval_ms = 0\ncache_ttl_secs = 0\ntimeout_secs = 5\n{keys}"
        ),
        movies_extra: format!("{movies}[[indexers]]\nid = 2\n"),
        ..ExecOptions::default()
    })
    .await;
    (e, addr, s)
}

/// Publishes a one-file episode both indexers can hand out. Returns its hash and indexer 1's
/// search result.
fn publish(e: &Exec, second: &Shared, title: &str) -> (String, Value) {
    let (h, r) = e.publish(
        title,
        title,
        vec![(format!("{title}.mkv"), mkv(2))],
        1.5,
        false,
    );
    let torrent = e.mock.lock().unwrap().torrents[&h].clone();
    second.lock().unwrap().torrents.insert(h.clone(), torrent);
    (h, r)
}

const E02: &str = "Slow.Horses.S01E02.1080p.WEB-DL.x264-TWO";

#[tokio::test]
async fn a_torrent_two_indexers_list_is_judged_by_each_ones_copy() {
    let (e, addr, second) = two_indexers("", "").await;
    let (h, first) = publish(&e, &second, E02);
    let link = format!("http://{addr}/dl/{h}");
    second.lock().unwrap().items = vec![xml(&Item {
        title: E02,
        hash: &h,
        seeders: 30,
        link: Some(link.clone()),
        ..Item::default()
    })];
    let releases = || async {
        let (s, v, text) = e
            .json(e.get("/api/v1/media/episode:tvdb:372264:1:2/releases?refresh=true"))
            .await;
        assert_eq!(s, 200, "{text}");
        let list = v["releases"].as_array().unwrap().clone();
        assert_eq!(list.len(), 1, "one release, however many list it: {text}");
        assert!(
            v["queries"]
                .as_array()
                .unwrap()
                .iter()
                .all(|q| q["unique_results"] == 1)
        );
        list[0].clone()
    };
    // More seeders at indexer 1, but nothing to download there.
    let mut no_link = first.clone();
    no_link["seeders"] = json!(500);
    no_link["downloadUrl"] = Value::Null;
    e.search_results("Slow Horses S01E02", vec![no_link]);
    let r = releases().await;
    assert_eq!(
        (&r["indexer"]["id"], &r["decision"]["approved"]),
        (&json!(2), &json!(true)),
        "{r}"
    );
    // Both can be downloaded: more seeders win.
    let mut thick = first.clone();
    thick["seeders"] = json!(500);
    e.search_results("Slow Horses S01E02", vec![thick.clone()]);
    let r = releases().await;
    assert_eq!(r["indexer"]["id"], 1, "{r}");
    // Indexer 2 has more seeders, but asks for more seeding than Arr would do for it.
    second.lock().unwrap().items = vec![xml(&Item {
        title: E02,
        hash: &h,
        seeders: 900,
        link: Some(link),
        attrs: &[("minimumratio", "50")],
        ..Item::default()
    })];
    let r = releases().await;
    assert_eq!(
        (&r["indexer"]["id"], &r["decision"]["approved"]),
        (&json!(1), &json!(true)),
        "{r}"
    );
}

async fn sync(e: &Exec) -> arr::rss::SyncReport {
    arr::rss::sync(&e.state, time::OffsetDateTime::now_utc(), true)
        .await
        .unwrap()
}

fn recent(e: &Exec) -> Vec<(String, String, String)> {
    e.state
        .store
        .blocking(|c| {
            let mut q = c.prepare("SELECT title, status, COALESCE(detail, '') FROM rss_seen")?;
            let rows = q
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .unwrap()
}

#[tokio::test]
async fn rss_grabs_the_copy_that_can_be_grabbed() {
    let (e, addr, second) = two_indexers("", "").await;
    let (h, _) = publish(&e, &second, E02);
    // Indexer 1 lists the torrent first, with nobody seeding it.
    e.mock.lock().unwrap().feeds.insert(
        "1".into(),
        feed_xml(&[FeedItem {
            title: E02.into(),
            guid: "one".into(),
            url: format!("http://{}/tz/dl/{h}", e.mock_addr),
            size: 1_600_000_000,
            seeders: 0,
            info_hash: Some(h.clone()),
            categories: vec![5040],
            pub_date: "Mon, 26 Oct 2026 08:00:00 +0000".into(),
        }]),
    );
    second.lock().unwrap().items = vec![xml(&Item {
        title: E02,
        hash: &h,
        link: Some(format!("http://{addr}/dl/{h}")),
        ..Item::default()
    })];
    let r = sync(&e).await;
    assert_eq!(
        (r.items, r.matched, r.grabbed, r.rejected, r.deferred),
        (1, 1, 1, 0, 0),
        "{:?}",
        recent(&e)
    );
    assert_eq!(recent(&e).len(), 1);
    assert_eq!(recent(&e)[0].1, "grabbed");
    let again = sync(&e).await;
    assert_eq!((again.already_grabbed, again.grabbed), (1, 0));
}

#[tokio::test]
async fn the_rss_history_names_the_copy_that_was_grabbed() {
    let (e, addr, second) = two_indexers("", "").await;
    let (h, _) = publish(&e, &second, E02);
    let item = |title: &str, seeders, date, link| {
        xml(&Item {
            title,
            hash: &h,
            seeders,
            date: Some(date),
            link,
            ..Item::default()
        })
    };
    let first = item(
        &format!("{E02}-old"),
        0,
        "Mon, 26 Oct 2026 08:00:00 +0000",
        Some(format!("http://{}/tz/dl/{h}", e.mock_addr)),
    );
    e.mock.lock().unwrap().feeds.insert(
        "1".into(),
        format!("<rss version=\"2.0\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\"><channel><title>One</title>{first}</channel></rss>"),
    );
    assert_eq!(sync(&e).await.rejected, 1);
    second.lock().unwrap().items = vec![item(
        E02,
        20,
        "Tue, 27 Oct 2026 08:00:00 +0000",
        Some(format!("http://{addr}/dl/{h}")),
    )];
    assert_eq!(sync(&e).await.grabbed, 1, "{:?}", recent(&e));
    let named = || async {
        let (_, v, text) = e.json(e.get("/api/v1/rss")).await;
        let row = v["recent"][0].clone();
        assert_eq!(row["status"], "grabbed", "{text}");
        assert_eq!(
            (&row["indexer_id"], &row["title"]),
            (&json!(2), &json!(E02)),
            "{text}"
        );
        assert!(
            row["published_at"]
                .as_str()
                .unwrap()
                .starts_with("2026-10-27"),
            "{text}"
        );
    };
    named().await;
    // A later sync that lists both again changes nothing.
    sync(&e).await;
    named().await;
}

#[tokio::test]
async fn rss_turned_off_for_movies_leaves_movies_in_a_shared_feed_alone() {
    let (e, _, second) = two_indexers("", "rss_sync_interval_minutes = 0\n").await;
    let film = "The.Matrix.1999.1080p.WEB-DL.x264-TWO";
    let (h, _) = e.publish(
        film,
        film,
        vec![(format!("{film}.mkv"), mkv(2))],
        8.0,
        false,
    );
    let (h2, _) = publish(&e, &second, E02);
    // No category says what the item is: its name does.
    let item = |title: &str, h: &str, gib: f64| FeedItem {
        title: title.into(),
        guid: h.into(),
        url: format!("http://{}/tz/dl/{h}", e.mock_addr),
        size: (gib * 1024.0 * 1024.0 * 1024.0) as i64,
        seeders: 20,
        info_hash: Some(h.into()),
        categories: vec![],
        pub_date: "Mon, 26 Oct 2026 08:00:00 +0000".into(),
    };
    e.mock.lock().unwrap().feeds.insert(
        "1".into(),
        feed_xml(&[item(film, &h, 8.0), item(E02, &h2, 1.5)]),
    );
    let r = sync(&e).await;
    assert_eq!((r.grabbed, r.ignored), (1, 1), "{:?}", recent(&e));
    let seen = recent(&e);
    assert!(
        seen.iter().any(|(t, s, _)| t == film && s == "ignored"),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(|(t, s, _)| t == E02 && s == "grabbed"),
        "{seen:?}"
    );
}

#[tokio::test]
async fn a_feed_without_dates_leaves_no_false_gap() {
    let (e, _, second) = two_indexers("", "").await;
    let feed = |date: Option<&'static str>| {
        second.lock().unwrap().items = vec![xml(&Item {
            title: "Unknown.Show.S01E01.1080p.WEB-DL",
            hash: &hash(7),
            date,
            ..Item::default()
        })];
    };
    let gap = |r: &arr::rss::SyncReport| {
        r.indexers
            .iter()
            .find(|i| i.indexer_id == 2)
            .unwrap()
            .gap_possible
    };
    feed(None);
    assert!(!gap(&sync(&e).await));
    assert!(!gap(&sync(&e).await), "nothing was dated before");
    let (_, v, _) = e.json(e.get("/api/v1/rss")).await;
    let ix = v["indexers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["indexer_id"] == 2)
        .unwrap();
    assert!(ix["newest_published_at"].is_null(), "{ix}");
    feed(Some("Mon, 26 Oct 2026 08:00:00 +0000"));
    assert!(!gap(&sync(&e).await));
    // What an earlier version stored reads as nothing too.
    e.state
        .store
        .blocking(|c| Ok(c.execute("UPDATE rss_state SET newest_pub = ''", [])?))
        .unwrap();
    assert!(!gap(&sync(&e).await));
    // A real gap still shows.
    feed(Some("Tue, 27 Oct 2026 08:00:00 +0000"));
    assert!(gap(&sync(&e).await));
}

#[tokio::test]
async fn grabs_at_the_same_time_stay_within_the_indexers_limit() {
    let (e, addr, second) = two_indexers("grab_limit = 1\nmax_concurrent = 2\n", "").await;
    let mut posts = vec![];
    for ep in [2, 4] {
        let title = format!("Slow.Horses.S01E{ep:02}.1080p.WEB-DL.x264-TWO");
        let (h, _) = publish(&e, &second, &title);
        second.lock().unwrap().items = vec![xml(&Item {
            title: &title,
            hash: &h,
            link: Some(format!("http://{addr}/dl/{h}")),
            ..Item::default()
        })];
        let id = format!("episode:tvdb:372264:1:{ep}");
        let (s, v, text) = e.json(e.get(&format!("/api/v1/media/{id}/releases"))).await;
        assert_eq!(s, 200, "{text}");
        assert_eq!(v["releases"][0]["decision"]["approved"], true, "{text}");
        posts.push(
            e.post("/api/v1/grabs")
                .json(&json!({ "media_id": id, "release_ref": v["releases"][0]["release_ref"] })),
        );
    }
    // Both fetch their torrent before either is recorded.
    second.lock().unwrap().hold = Some(Arc::new(tokio::sync::Barrier::new(2)));
    let b = posts.pop().unwrap();
    let a = posts.pop().unwrap();
    let (a, b) = tokio::join!(e.json(a), e.json(b));
    let mut codes = [a.0, b.0];
    codes.sort_unstable();
    assert_eq!(codes, [201, 409], "{} / {}", a.2, b.2);
    let refused = if a.0 == 409 { &a.1 } else { &b.1 };
    assert_eq!(
        refused["error"]["code"], "indexer_limit_reached",
        "{refused}"
    );
}

// ---- an episode's own title

/// A show with an English-only profile whose episodes have titles that look like markers.
async fn titled_episodes() -> Exec {
    let tiers = "tiers = [[\"webdl_1080p\", \"webrip_1080p\"]]\n";
    let e = start_exec(ExecOptions {
        profiles: format!(
            "[[profiles]]\nid = \"movies-hd\"\nmedia = \"movie\"\n{tiers}[[profiles]]\nid = \"tv-hd\"\nmedia = \"series\"\n{tiers}language = [\"english\"]\nunmarked = \"assume_original\"\n"
        ),
        ..ExecOptions::default()
    })
    .await;
    let eps: Vec<Value> = ["Pilot", "The French Connection", "The Interview", "French", "The Sample", "The Hidden Cam"]
        .iter()
        .enumerate()
        .map(|(i, name)| json!({ "season": 1, "number": i + 1, "name": name, "type": "regular", "airstamp": "2026-02-01T02:00:00+00:00", "runtime": 60 }))
        .collect();
    e.mock
        .lock()
        .unwrap()
        .tvmaze_extra
        .insert("9467".into(), eps);
    e.add("series:tvdb:467092").await;
    e
}

#[tokio::test]
async fn words_of_the_episodes_own_title_are_not_markers() {
    let e = titled_episodes().await;
    let codes = |ep: u16, title: &'static str| {
        let e = &e;
        async move {
            e.search_results(
                &format!("WAR 2026 S01E{ep:02}"),
                vec![release(title, 1.5, 20)],
            );
            let (s, v, text) = e
                .json(e.get(&format!(
                    "/api/v1/media/episode:tvdb:467092:1:{ep}/releases?refresh=true"
                )))
                .await;
            assert_eq!(s, 200, "{text}");
            v["releases"][0]["decision"]["rejections"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["code"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    let none: [&str; 0] = [];
    assert_eq!(
        codes(2, "WAR.S01E02.The.French.Connection.1080p.WEB-DL.x264").await,
        none
    );
    assert_eq!(
        codes(3, "WAR.S01E03.The.Interview.1080p.WEB-DL.x264").await,
        none
    );
    // The same words anywhere else are markers.
    assert_eq!(
        codes(
            2,
            "WAR.S01E02.The.French.Connection.FRENCH.1080p.WEB-DL.x264"
        )
        .await,
        ["language_mismatch"]
    );
    assert_eq!(
        codes(2, "WAR.S01E02.FRENCH.1080p.WEB-DL.x264").await,
        ["language_mismatch"]
    );
    assert_eq!(
        codes(3, "WAR.S01E03.The.French.Connection.1080p.WEB-DL.x264").await,
        ["language_mismatch"]
    );
    assert_eq!(
        codes(3, "WAR.S01E03.The.Interview.Sample.1080p.WEB-DL.x264").await,
        ["sample_or_extra"]
    );
    assert_eq!(
        codes(2, "WAR.S01E02.Interview.1080p.WEB-DL.x264").await,
        ["sample_or_extra"]
    );
    // A title that is nothing but a marker: the release may mean the marker.
    assert_eq!(
        codes(4, "WAR.S01E04.French.1080p.WEB-DL.x264").await,
        ["language_mismatch"]
    );
}

/// Plans and grabs `media`, whose search finds only this release, and imports it.
async fn grab_and_import(
    e: &Exec,
    media: &str,
    query: &str,
    name: &str,
    files: &[&str],
) -> arr::downloads::Grab {
    let files: Vec<_> = files.iter().map(|f| (f.to_string(), mkv(3))).collect();
    let (h, r) = e.publish(name, name, files, 3.0, false);
    e.search_results(query, vec![r]);
    let (s, v, text) = e
        .json(
            e.post("/api/v1/plans")
                .json(&json!({ "media_id": media, "execute": true })),
        )
        .await;
    assert_eq!(s, 201, "{text}");
    let id = v["plan"]["execution"]["grabs"][0]
        .as_str()
        .expect(&text)
        .to_string();
    e.tick().await;
    e.complete(&h);
    e.tick().await;
    e.grab_row(&id)
}

#[tokio::test]
async fn a_torrent_name_is_read_with_the_titles_of_all_its_episodes() {
    let e = titled_episodes().await;
    let g = grab_and_import(
        &e,
        "season:tvdb:467092:1",
        "WAR 2026 S01",
        "WAR.S01E01-E02.The.French.Connection.1080p.WEB-DL.x264-A",
        &[
            "WAR.S01E01.1080p.WEB-DL.x264-A.mkv",
            "WAR.S01E02.1080p.WEB-DL.x264-A.mkv",
        ],
    )
    .await;
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    // A file is still read with its own episode's title only.
    let g = grab_and_import(
        &e,
        "season:tvdb:467092:1",
        "WAR 2026 S01",
        "WAR.S01E03-E04.1080p.WEB-DL.x264-A",
        &[
            "WAR.S01E03.The.French.Connection.1080p.WEB-DL.x264-A.mkv",
            "WAR.S01E04.1080p.WEB-DL.x264-A.mkv",
        ],
    )
    .await;
    assert_eq!(g.failure.as_deref(), Some("wrong_language"), "{}", g.state);
}

#[tokio::test]
async fn an_episode_called_the_sample_is_imported_and_scanned() {
    let e = titled_episodes().await;
    let name = "WAR.S01E05.The.Sample.1080p.WEB-DL.x264-A";
    let file = format!("{name}.mkv");
    let g = grab_and_import(
        &e,
        "episode:tvdb:467092:1:5",
        "WAR 2026 S01E05",
        name,
        &[
            &file,
            "WAR.S01E05.The.Sample.1080p.WEB-DL.x264-A.sample.mkv",
            "Sample/WAR.S01E05.The.Sample.1080p.mkv",
        ],
    )
    .await;
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    let present = || {
        e.state
            .store
            .blocking(|c| {
                let mut q = c.prepare("SELECT path FROM files WHERE present = 1 AND media_id = 'series:tvdb:467092' ORDER BY path")?;
                let rows = q
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .unwrap()
    };
    let paths = present();
    assert_eq!(paths.len(), 1, "{paths:?}");
    assert!(paths[0].ends_with(&file), "{paths:?}");
    // The library scan finds the same file, and no real sample beside it.
    let dir = e.tv.join(&paths[0]).parent().unwrap().to_path_buf();
    for other in ["WAR.S01E01.Sample.mkv", "WAR.S01E03.The.Sample.mkv"] {
        std::fs::write(dir.join(other), mkv(3)).unwrap();
    }
    e.state
        .store
        .blocking(|c| Ok(c.execute("UPDATE files SET present = 0", [])?))
        .unwrap();
    arr::scan::scan(&e.state, time::OffsetDateTime::now_utc(), true)
        .await
        .unwrap();
    assert_eq!(present(), paths);
}

#[tokio::test]
async fn a_source_in_the_episodes_own_title_is_not_the_files() {
    let e = titled_episodes().await;
    let name = "WAR.S01E06.The.Hidden.Cam.1080p.WEB-DL.x264-A";
    let g = grab_and_import(
        &e,
        "episode:tvdb:467092:1:6",
        "WAR 2026 S01E06",
        name,
        &[&format!("{name}.mkv")],
    )
    .await;
    assert_eq!(g.state, "imported", "{:?}", g.last_error);
    // Found again by a library scan, it has the same quality.
    e.state
        .store
        .blocking(|c| Ok(c.execute_batch("DELETE FROM file_targets; DELETE FROM files")?))
        .unwrap();
    arr::scan::scan(&e.state, time::OffsetDateTime::now_utc(), true)
        .await
        .unwrap();
    let quality: Option<String> = e
        .state
        .store
        .blocking(|c| {
            let sql =
                "SELECT quality FROM files WHERE present = 1 AND media_id = 'series:tvdb:467092'";
            Ok(c.query_row(sql, [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(quality.as_deref(), Some("webdl_1080p"));
}

#[tokio::test]
async fn an_import_does_not_read_the_episodes_title_as_a_language() {
    let e = titled_episodes().await;
    for (ep, name, file, state) in [
        (
            2,
            "WAR.S01E02.1080p.WEB-DL.x264-A",
            "WAR.S01E02.The.French.Connection.1080p.WEB-DL.x264-A.mkv",
            "imported",
        ),
        (
            3,
            "WAR.S01E03.1080p.WEB-DL.x264-A",
            "WAR.S01E03.The.Interview.FRENCH.1080p.WEB-DL.x264-A.mkv",
            "failed",
        ),
    ] {
        let (h, r) = e.publish(name, name, vec![(file.into(), mkv(3))], 1.5, false);
        e.search_results(&format!("WAR 2026 S01E{ep:02}"), vec![r]);
        let (s, v, text) = e
            .json(e.post("/api/v1/plans").json(
                &json!({ "media_id": format!("episode:tvdb:467092:1:{ep}"), "execute": true }),
            ))
            .await;
        assert_eq!(s, 201, "{text}");
        let id = v["plan"]["execution"]["grabs"][0]
            .as_str()
            .expect(&text)
            .to_string();
        e.tick().await;
        e.complete(&h);
        e.tick().await;
        let g = e.grab_row(&id);
        assert_eq!(g.state, state, "{name}: {:?}", g.last_error);
        if state == "failed" {
            assert_eq!(g.failure.as_deref(), Some("wrong_language"));
        }
    }
}
