//! Who gets a notification, and what happens to one that could not be sent: `Push` over a
//! state folder and a push service on loopback. Each pass is run by hand, and a wait for the
//! next try is skipped by editing the database, so nothing here depends on timing.

use arr::push::{Push, Sub};
use arr::webapp::Sessions;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const OWNER: &str = "owner@example.com";
const PARTNER: &str = "partner@example.com";

/// What the push service got, and the answer it gives each device (201 unless set).
#[derive(Default)]
struct Service {
    got: Vec<String>,
    answers: HashMap<String, u16>,
}

struct Rig {
    dir: tempfile::TempDir,
    push: Push,
    sessions: Arc<Sessions>,
    service: Arc<Mutex<Service>>,
    base: String,
}

fn open(dir: &tempfile::TempDir, allowed: &[&str]) -> Push {
    Push::open(
        dir.path(),
        allowed.iter().map(ToString::to_string).collect(),
    )
    .unwrap()
}

impl Rig {
    /// A push service and a state folder whose first pass is done.
    async fn new() -> Rig {
        arr::push::allow_loopback_for_tests();
        let service = Arc::new(Mutex::new(Service::default()));
        let app = axum::Router::new()
            .route(
                "/{device}",
                post(
                    |State(s): State<Arc<Mutex<Service>>>, Path(device): Path<String>| async move {
                        let mut s = s.lock().unwrap();
                        let code = s.answers.get(&device).copied().unwrap_or(201);
                        s.got.push(device);
                        StatusCode::from_u16(code).unwrap()
                    },
                ),
            )
            .with_state(service.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let push = open(&dir, &[OWNER, PARTNER]);
        push.pass(&feed(&[])).await.unwrap();
        Rig {
            sessions: Sessions::open(dir.path()).unwrap(),
            dir,
            push,
            service,
            base,
        }
    }

    /// Signs a person in on a new device that wants notifications; returns the session's hash.
    async fn device(&self, name: &str, kind: &str, email: Option<&str>) -> String {
        let session = self.sessions.create_session(kind, email).unwrap();
        let hash = hex::encode(Sha256::digest(session.as_bytes()));
        self.subscribe(name, &hash).await;
        hash
    }

    async fn subscribe(&self, name: &str, session: &str) {
        let sub = Sub {
            endpoint: format!("{}/{name}", self.base),
            p256dh: browser_key(),
            auth: B64.encode([9u8; 16]),
        };
        assert!(
            self.push
                .subscribe(sub, Some(session.to_string()))
                .await
                .unwrap()
        );
    }

    fn answer(&self, device: &str, code: u16) {
        let mut s = self.service.lock().unwrap();
        s.answers.insert(device.into(), code);
    }

    /// The devices the service heard from since the last call, in order of name.
    fn got(&self) -> Vec<String> {
        let mut got = std::mem::take(&mut self.service.lock().unwrap().got);
        got.sort();
        got
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("web.sqlite")).unwrap()
    }

    /// The devices Arr still knows.
    fn devices(&self) -> Vec<String> {
        let db = self.db();
        let mut q = db
            .prepare("SELECT endpoint FROM push_subs ORDER BY endpoint")
            .unwrap();
        q.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|e| e.unwrap().rsplit('/').next().unwrap().to_string())
            .collect()
    }

    /// Ends the wait before the next try.
    fn wait_over(&self) {
        let _ = self.db().execute("UPDATE push_queue SET next_at = 0", []);
    }

    fn waiting(&self) -> i64 {
        self.db()
            .query_row("SELECT COUNT(*) FROM push_queue", [], |r| r.get(0))
            .unwrap()
    }
}

fn browser_key() -> String {
    use ring::{agreement, rand};
    let k =
        agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rand::SystemRandom::new())
            .unwrap();
    B64.encode(k.compute_public_key().unwrap().as_ref())
}

/// A feed in which these movies arrived.
fn feed(movies: &[u32]) -> Value {
    let arrived: Vec<Value> = movies
        .iter()
        .map(|n| json!({ "media_id": format!("movie:tmdb:{n}"), "title": format!("Movie {n}"), "at": "2026-01-01T00:00:00Z" }))
        .collect();
    json!({ "arrived": arrived })
}

#[tokio::test]
async fn a_device_stops_getting_notifications_when_its_sign_in_ends() {
    let r = Rig::new().await;
    let phone = r.device("phone", "google", Some(OWNER)).await;
    let tablet = r.device("tablet", "google", Some(OWNER)).await;
    r.device("link", "link", None).await;
    r.push.pass(&feed(&[1])).await.unwrap();
    assert_eq!(r.got(), ["link", "phone", "tablet"]);

    // Signed out on the phone: the same person's tablet, and everybody else, go on as before.
    r.db()
        .execute("DELETE FROM sessions WHERE hash = ?1", [&phone])
        .unwrap();
    r.push.pass(&feed(&[1, 2])).await.unwrap();
    assert_eq!(r.got(), ["link", "tablet"]);
    assert_eq!(r.devices(), ["link", "tablet"]);

    // The tablet's sign-in runs out, though nothing has removed it yet.
    r.db()
        .execute(
            "UPDATE sessions SET expires_at = 1 WHERE hash = ?1",
            [&tablet],
        )
        .unwrap();
    r.push.pass(&feed(&[1, 2, 3])).await.unwrap();
    assert_eq!(r.got(), ["link"]);
    assert_eq!(r.devices(), ["link"]);

    // Signed in again, the browser sends the subscription it still has: notifications resume,
    // with what is new from then on.
    let again = r.sessions.create_session("google", Some(OWNER)).unwrap();
    r.subscribe("phone", &hex::encode(Sha256::digest(again.as_bytes())))
        .await;
    r.push.pass(&feed(&[1, 2, 3])).await.unwrap();
    assert!(r.got().is_empty());
    r.push.pass(&feed(&[1, 2, 3, 4])).await.unwrap();
    assert_eq!(r.got(), ["link", "phone"]);
}

#[tokio::test]
async fn an_address_taken_off_the_list_gets_no_more_notifications() {
    let mut r = Rig::new().await;
    r.device("owner", "google", Some(OWNER)).await;
    r.device("partner", "google", Some(PARTNER)).await;
    r.device("link", "link", None).await;
    // The list is read when Arr starts.
    r.push = open(&r.dir, &[OWNER]);
    r.push.pass(&feed(&[1])).await.unwrap();
    assert_eq!(r.got(), ["link", "owner"]);
    assert_eq!(r.devices(), ["link", "owner"]);
    // Google sign-in turned off altogether: only the sign-in link is left.
    r.push = open(&r.dir, &[]);
    r.push.pass(&feed(&[1, 2])).await.unwrap();
    assert_eq!(r.got(), ["link"]);
}

#[tokio::test]
async fn a_notification_that_could_not_be_sent_is_tried_again_and_arrives_once() {
    let mut r = Rig::new().await;
    r.device("good", "link", None).await;
    r.device("shaky", "link", None).await;
    r.answer("shaky", 503);
    r.push.pass(&feed(&[1])).await.unwrap();
    assert_eq!(r.got(), ["good", "shaky"]);
    // Not before its time (made a day longer, however slow this test is), and only the device
    // that missed it.
    r.db()
        .execute("UPDATE push_queue SET next_at = next_at + 86400", [])
        .unwrap();
    r.push.pass(&feed(&[1])).await.unwrap();
    assert!(r.got().is_empty());
    r.wait_over();
    r.push.pass(&feed(&[1])).await.unwrap();
    assert_eq!(r.got(), ["shaky"]);
    // It survives a restart, and ends with the first success.
    r.push = open(&r.dir, &[]);
    r.answer("shaky", 201);
    r.wait_over();
    r.push.pass(&feed(&[1])).await.unwrap();
    assert_eq!(r.got(), ["shaky"]);
    r.wait_over();
    r.push.pass(&feed(&[1])).await.unwrap();
    assert!(r.got().is_empty());
    assert_eq!(r.waiting(), 0);
}

#[tokio::test]
async fn a_notification_is_not_tried_for_ever() {
    let r = Rig::new().await;
    let session = r.device("down", "link", None).await;
    r.device("refused", "link", None).await;
    r.answer("down", 503);
    r.answer("refused", 400);
    let mut tries = HashMap::new();
    for _ in 0..30 {
        r.push.pass(&feed(&[1])).await.unwrap();
        for d in r.got() {
            *tries.entry(d).or_insert(0) += 1;
        }
        r.wait_over();
    }
    // A message the service will never take is sent once; an outage is waited out, for a while.
    assert_eq!(tries["refused"], 1);
    assert_eq!(tries["down"], 7);
    assert_eq!(r.waiting(), 0);
    assert_eq!(r.devices(), ["down", "refused"], "the devices stay");

    // What the feed no longer shows is not worth a late message...
    r.push.pass(&feed(&[2])).await.unwrap();
    assert_eq!(r.got(), ["down", "refused"]);
    r.wait_over();
    r.push.pass(&feed(&[])).await.unwrap();
    assert!(r.got().is_empty());
    assert_eq!(r.waiting(), 0);
    // ...and neither does one wait for a device that is signed out.
    r.push.pass(&feed(&[3])).await.unwrap();
    assert_eq!(r.got(), ["down", "refused"]);
    r.db()
        .execute("DELETE FROM sessions WHERE hash = ?1", [&session])
        .unwrap();
    r.wait_over();
    r.push.pass(&feed(&[3])).await.unwrap();
    assert!(r.got().is_empty());
    assert_eq!(r.waiting(), 0);
}

#[tokio::test]
async fn what_stays_in_the_feed_for_months_is_announced_once() {
    let r = Rig::new().await;
    r.device("phone", "link", None).await;
    r.push.pass(&feed(&[1])).await.unwrap();
    assert_eq!(r.got(), ["phone"]);
    for _ in 0..2 {
        r.db()
            .execute(
                "UPDATE push_sent SET at = at - 31 * 86400 WHERE item != '__init'",
                [],
            )
            .unwrap();
        r.push.pass(&feed(&[1])).await.unwrap();
        r.push.pass(&feed(&[1])).await.unwrap();
        assert!(r.got().is_empty());
    }
}
