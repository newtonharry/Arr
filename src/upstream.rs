//! Shared upstream HTTP handling: bounded bodies, classified failures, and error messages
//! that never contain URLs, credentials or response bodies.

use crate::error::{ApiError, ErrorCode};
use axum::http::StatusCode;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UpstreamError {
    Timeout,
    Auth {
        status: u16,
    },
    RateLimited,
    Unavailable {
        reason: String,
    },
    BadResponse {
        reason: String,
    },
    NotFound,
    /// Refused locally before any request: a backoff the provider asked for (HTTP 429 with
    /// `Retry-After`), or a configured query limit for the current window.
    Throttled {
        reason: String,
    },
}

/// The one phrase that says a magnet's metadata never arrived (no peer shared it within the
/// wait). The embedded engine builds its error from it and `describes_missing_metadata`
/// recognises it in a stored `last_error`; nothing else matches message text for this.
const NO_METADATA: &str = "magnet metadata was not received";

/// The error for a magnet whose metadata did not arrive within `secs`. It stays an
/// `Unavailable` error so everything that already handles that keeps working.
pub fn no_metadata(secs: u64) -> UpstreamError {
    UpstreamError::Unavailable {
        reason: format!("embedded engine: {NO_METADATA} within {secs} s"),
    }
}

/// Whether a stored add error says the magnet's metadata never arrived: the swarm is dead,
/// not the client.
pub fn describes_missing_metadata(last_error: &str) -> bool {
    last_error.contains(NO_METADATA)
}

/// The one phrase that says files the engine did not make are where a download would go, as
/// `NO_METADATA` does for a magnet's metadata.
const FILES_IN_THE_WAY: &str = "existing files are never overwritten";

/// The error for an add that `what` (which file, or what the engine said) stands in the way of.
pub fn files_in_the_way(what: impl std::fmt::Display) -> UpstreamError {
    UpstreamError::Unavailable {
        reason: format!("embedded engine: {what}; {FILES_IN_THE_WAY}"),
    }
}

/// Whether a stored add error says so: neither the client nor the release is at fault, and
/// another search would find the same release again.
pub fn describes_files_in_the_way(last_error: &str) -> bool {
    last_error.contains(FILES_IN_THE_WAY)
}

impl UpstreamError {
    pub fn describe(&self) -> String {
        match self {
            UpstreamError::Timeout => "timed out".into(),
            UpstreamError::Auth { status } => {
                format!("rejected the configured credential (HTTP {status})")
            }
            UpstreamError::RateLimited => "rate limited the request (HTTP 429)".into(),
            UpstreamError::Unavailable { reason } => format!("unavailable: {reason}"),
            UpstreamError::BadResponse { reason } => {
                format!("returned an unusable response: {reason}")
            }
            UpstreamError::NotFound => "returned not found".into(),
            UpstreamError::Throttled { reason } => format!("is throttled: {reason}"),
        }
    }

    pub fn code(&self) -> ErrorCode {
        match self {
            UpstreamError::Timeout => ErrorCode::UpstreamTimeout,
            UpstreamError::Auth { .. } => ErrorCode::UpstreamAuth,
            UpstreamError::RateLimited | UpstreamError::Throttled { .. } => {
                ErrorCode::UpstreamRateLimited
            }
            UpstreamError::Unavailable { .. } => ErrorCode::UpstreamUnavailable,
            UpstreamError::BadResponse { .. } | UpstreamError::NotFound => {
                ErrorCode::UpstreamBadResponse
            }
        }
    }

    /// Whether a later attempt may succeed without any change (callers defer, not reject).
    pub fn transient(&self) -> bool {
        matches!(
            self,
            UpstreamError::Timeout
                | UpstreamError::RateLimited
                | UpstreamError::Throttled { .. }
                | UpstreamError::Unavailable { .. }
        )
    }

    pub fn into_api(self, provider: &str) -> ApiError {
        let status = match self {
            UpstreamError::Timeout => StatusCode::GATEWAY_TIMEOUT,
            UpstreamError::RateLimited | UpstreamError::Throttled { .. } => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            _ => StatusCode::BAD_GATEWAY,
        };
        ApiError::new(
            status,
            self.code(),
            format!("{provider} {}", self.describe()),
        )
        .with_details(serde_json::json!({ "provider": provider, "failure": self }))
    }
}

fn classify_send(e: &reqwest::Error) -> UpstreamError {
    if e.is_timeout() {
        UpstreamError::Timeout
    } else if e.is_connect() {
        UpstreamError::Unavailable {
            reason: "connection failed".into(),
        }
    } else if e.is_redirect() {
        UpstreamError::BadResponse {
            reason: "redirect not permitted".into(),
        }
    } else {
        UpstreamError::Unavailable {
            reason: "request failed".into(),
        }
    }
}

pub fn classify_status(status: reqwest::StatusCode) -> Option<UpstreamError> {
    let code = status.as_u16();
    match code {
        200..=299 => None,
        401 | 403 => Some(UpstreamError::Auth { status: code }),
        404 => Some(UpstreamError::NotFound),
        429 => Some(UpstreamError::RateLimited),
        300..=399 => Some(UpstreamError::BadResponse {
            reason: format!("unexpected redirect (HTTP {code})"),
        }),
        500..=599 => Some(UpstreamError::Unavailable {
            reason: format!("HTTP {code}"),
        }),
        _ => Some(UpstreamError::BadResponse {
            reason: format!("HTTP {code}"),
        }),
    }
}

/// `Retry-After` as a delay: delta-seconds or an HTTP-date (RFC 9110 section 10.2.3).
pub fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let v = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if let Ok(secs) = v.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let at = time::OffsetDateTime::parse(v, &time::format_description::well_known::Rfc2822).ok()?;
    let now = time::OffsetDateTime::now_utc();
    Some(Duration::try_from(at - now).unwrap_or(Duration::ZERO))
}

/// Sends a request and returns the raw response (status not yet checked).
pub async fn send(req: reqwest::RequestBuilder) -> Result<reqwest::Response, UpstreamError> {
    req.send()
        .await
        .map_err(|e| classify_send(&e.without_url()))
}

/// Reads a successful response body up to `max` bytes and decodes JSON.
pub async fn read_json<T: DeserializeOwned>(
    mut resp: reqwest::Response,
    max: usize,
) -> Result<T, UpstreamError> {
    if let Some(err) = classify_status(resp.status()) {
        return Err(err);
    }
    let too_large = || UpstreamError::BadResponse {
        reason: format!("response larger than {max} bytes"),
    };
    if resp.content_length().is_some_and(|l| l > max as u64) {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| classify_send(&e.without_url()))?
    {
        if body.len() + chunk.len() > max {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    // serde messages can quote response fragments; report the position only.
    serde_json::from_slice(&body).map_err(|e| UpstreamError::BadResponse {
        reason: format!(
            "invalid JSON ({:?} error at line {} column {})",
            e.classify(),
            e.line(),
            e.column()
        ),
    })
}

/// Reads a successful response body up to `max` bytes.
pub async fn read_bytes(mut resp: reqwest::Response, max: usize) -> Result<Vec<u8>, UpstreamError> {
    if let Some(err) = classify_status(resp.status()) {
        return Err(err);
    }
    let too_large = || UpstreamError::BadResponse {
        reason: format!("response larger than {max} bytes"),
    };
    if resp.content_length().is_some_and(|l| l > max as u64) {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| classify_send(&e.without_url()))?
    {
        if body.len() + chunk.len() > max {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A caller's handle on the one shared HTTP client (one certificate store and connection pool
/// for the process). Every request carries the caller's own total timeout, which also bounds
/// the connect, so a connect still gives up after at most `min(timeout, 10 s)`.
#[derive(Clone)]
pub struct Http {
    client: reqwest::Client,
    timeout: Duration,
}

impl Http {
    pub fn get<U: reqwest::IntoUrl>(&self, url: U) -> reqwest::RequestBuilder {
        self.client.get(url).timeout(self.timeout)
    }

    pub fn post<U: reqwest::IntoUrl>(&self, url: U) -> reqwest::RequestBuilder {
        self.client.post(url).timeout(self.timeout)
    }
}

/// A client that never follows redirects (callers that allow one follow it themselves).
pub fn http_client(timeout: Duration) -> Http {
    static SHARED: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    let client = SHARED
        .get_or_init(|| {
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(concat!("arr/", env!("CARGO_PKG_VERSION")))
                .build()
                .expect("static reqwest configuration is valid")
        })
        .clone();
    Http { client, timeout }
}

/// Small TTL cache with a size bound (oldest entry evicted first).
pub struct TtlCache<K, V> {
    ttl: Duration,
    max: usize,
    entries: Mutex<HashMap<K, (Instant, V)>>,
}

impl<K: Eq + Hash + Clone, V: Clone> TtlCache<K, V> {
    pub fn new(ttl: Duration, max: usize) -> Self {
        TtlCache {
            ttl,
            max,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn get(&self, k: &K) -> Option<V> {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(k) {
            Some((at, v)) if at.elapsed() < self.ttl => Some(v.clone()),
            Some(_) => {
                map.remove(k);
                None
            }
            None => None,
        }
    }

    pub fn insert(&self, k: K, v: V) {
        if self.ttl.is_zero() || self.max == 0 {
            return;
        }
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, (at, _)| at.elapsed() < self.ttl);
        if map.len() >= self.max
            && !map.contains_key(&k)
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(k, (Instant::now(), v));
    }

    /// Drops expired entries and gives back the space they held.
    pub fn prune(&self) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let before = map.len();
        map.retain(|_, (at, _)| at.elapsed() < self.ttl);
        if map.len() < before {
            map.shrink_to_fit();
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_drops_expired_entries_and_keeps_live_ones() {
        let c = TtlCache::new(Duration::from_millis(1), 8);
        // An entry that expires while nothing is inserted (`insert` would have dropped it).
        c.entries
            .lock()
            .unwrap()
            .insert(2, (Instant::now(), "expired"));
        std::thread::sleep(Duration::from_millis(5));
        // Stamped in the future, so it is live however long this thread is held up.
        c.entries
            .lock()
            .unwrap()
            .insert(1, (Instant::now() + Duration::from_secs(3600), "live"));
        assert_eq!(c.len(), 2);
        c.prune();
        assert_eq!(c.len(), 1);
        assert_eq!(c.get(&1), Some("live"));
    }

    #[tokio::test]
    async fn each_handle_on_the_shared_client_keeps_its_own_timeout() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/slow", l.local_addr().unwrap());
        // Answers every request after 400 ms.
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = s.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nlate")
                        .await;
                });
            }
        });
        let short = http_client(Duration::from_millis(100));
        let long = http_client(Duration::from_secs(5));
        assert_eq!(
            send(short.get(&url)).await.err(),
            Some(UpstreamError::Timeout)
        );
        let body = read_bytes(send(long.get(&url)).await.unwrap(), 64)
            .await
            .unwrap();
        assert_eq!(body, b"late");
    }
}

#[cfg(test)]
mod no_metadata_tests {
    use super::*;

    #[test]
    fn only_a_metadata_timeout_reads_as_a_dead_magnet() {
        // The text the engine produces, as it lands in a grab's last_error.
        let stored = format!(
            "add outcome unknown: embedded engine {}; reconciling by hash",
            no_metadata(180).describe()
        );
        assert!(describes_missing_metadata(&stored), "{stored}");
        for other in [
            UpstreamError::Unavailable {
                reason: "HTTP 503".into(),
            },
            UpstreamError::Unavailable {
                reason: "embedded engine: not running".into(),
            },
            UpstreamError::Auth { status: 403 },
            UpstreamError::Timeout,
        ] {
            let stored = format!("add outcome unknown: embedded engine {}", other.describe());
            assert!(!describes_missing_metadata(&stored), "{stored}");
        }
        assert!(!describes_missing_metadata("qBittorrent answered Fails."));
    }
}
