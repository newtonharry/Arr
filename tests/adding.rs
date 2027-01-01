//! Adding titles: a Get that its caller gives up on, plans cancelled while they run, what
//! other people can do during a search, and what an add changes (or must not).
#![recursion_limit = "256"]

mod common;

use arr::api;
use common::*;
use serde_json::{Value, json};

/// A server whose indexer and requests may be held for as long as a test needs.
async fn patient() -> Exec {
    start_exec(ExecOptions {
        tmdb: true,
        indexer_timeout_secs: 120,
        server_extra: "request_timeout_secs = 120\n".into(),
        ..Default::default()
    })
    .await
}

async fn get(e: &Exec, path: &str) -> Value {
    let (s, v, text) = e.json(e.get(path)).await;
    assert_eq!(s, 200, "{path}: {text}");
    v
}

async fn post(e: &Exec, path: &str, body: Value) -> (u16, Value) {
    let (s, v, _) = e.json(e.post(path).json(&body)).await;
    (s, v)
}

// ------------------------------------------------------------------ shows without a TVDB id

#[tokio::test]
async fn a_show_without_a_tvdb_id_does_not_stand_for_every_other_one() {
    let e = patient().await;
    e.add("series:tvmaze:9004").await;
    let show = |id: u32, name: &str, tvdb: Value| {
        json!({ "id": id, "_embedded": { "show": {
            "id": id, "name": name, "type": "Scripted", "premiered": "2022-04-01",
            "weight": 50, "externals": { "thetvdb": tvdb, "imdb": null },
        } } })
    };
    e.mock.lock().unwrap().schedule = vec![
        show(9004, "War", Value::Null),
        show(77, "Another Show", Value::Null),
        show(78, "Zero Show", json!(0)),
    ];
    let v = get(&e, "/api/v1/ideas").await;
    let owned: std::collections::BTreeMap<&str, bool> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (i["media_id"].as_str().unwrap(), i["owned"] == true))
        .collect();
    assert_eq!(
        owned,
        [
            ("series:tvmaze:77", false),
            ("series:tvmaze:78", false),
            ("series:tvmaze:9004", true)
        ]
        .into(),
        "{v}"
    );
}

// ------------------------------------------------------------------ dates at the edge

#[tokio::test]
async fn dates_at_the_end_of_time_are_answered() {
    let e = patient().await;
    let range = "start=9999-12-31T00:00:00Z&end=9999-12-31T23:59:59-23:59";
    let (s, v, _) = e.json(e.get(&format!("/api/v1/calendar?{range}"))).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (400, Some("invalid_query")),
        "{v}"
    );
    let (s, v) = post(
        &e,
        "/api/v1/library",
        json!({ "media_id": "movie:tmdb:42", "metadata": {
            "title": "Some Day", "year": 2100, "runtime_minutes": 90,
            "original_language": "english", "in_cinemas": "9999-12-31" } }),
    )
    .await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(
        v["acquisition_blockers"][0]["code"], "not_released_yet",
        "{v}"
    );
    get(&e, "/api/v1/wanted").await;
}
