//! Unfollower tracking — with no Instagram session, ever. Instagram never
//! serves follower *lists* to logged-out clients, so the only signal is the
//! public follower *count* on the profile page: each watched username is
//! checked periodically and every drop of the count between two checks is
//! recorded. Who exactly unfollowed is not knowable anonymously; that would
//! need a session (see `friendship.rs` for the session-backed lookup).

use std::{path::PathBuf, sync::Mutex, time::Duration};

use serde::{Deserialize, Serialize};

use crate::config::AppState;
use crate::ig::profile;

/// One round per `CHECK_INTERVAL`, with a small pause between usernames — one
/// anonymous profile fetch per check is as polite as the logged-out page allows.
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const STEP_PAUSE: Duration = Duration::from_secs(3);
/// First round: shortly after startup, late enough that the server is up.
const STARTUP_DELAY: Duration = Duration::from_secs(30);
/// Minimum spacing between two checks of the same username: an immediate
/// first check after `add` must not race the watcher round into recording a
/// bogus drop from two slightly different reads.
const MIN_RECHECK_SECS: i64 = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnfollowEvent {
    /// Unix seconds when the drop was detected (it happened between checks).
    pub detected_at: i64,
    pub from: u64,
    pub to: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchedUser {
    pub username: String,
    pub first_checked: i64,
    pub last_checked: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub events: Vec<UnfollowEvent>,
}

#[derive(Debug, Serialize, Deserialize, Default, Clone)]
struct StoreData {
    #[serde(default)]
    users: Vec<WatchedUser>,
}

/// Owns the watchlist JSON file. Mutations persist immediately; the file is a
/// handful of watched usernames, so it is rewritten in full each time.
pub struct Store {
    path: PathBuf,
    inner: Mutex<StoreData>,
    /// Serializes disk writes end-to-end so saves never race each other or
    /// share the temp file. Arc-shared because a write runs in a spawned task.
    write_lock: std::sync::Arc<Mutex<()>>,
    /// Monotonic sequence of the last state change, bumped under `inner`.
    /// A spawned write carries the seq it describes and lands only if it is
    /// still current when it reaches the front of the write queue — mutexes
    /// order mutual exclusion, not FIFO, so the seq check is what prevents
    /// an older snapshot from overwriting a newer one on disk.
    seq: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Store {
    pub fn new() -> Self {
        let path =
            std::env::var("UNFOLLOWERS_FILE").unwrap_or_else(|_| "unfollowers.json".to_string());
        let data = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            path: PathBuf::from(path),
            inner: Mutex::new(data),
            write_lock: std::sync::Arc::new(Mutex::new(())),
            seq: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// Add a username to the watchlist. False when already watched.
    pub fn add(&self, username: &str, now: i64) -> bool {
        let mut data = self.inner.lock().expect("unfollowers lock poisoned");
        if data.users.iter().any(|u| u.username == username) {
            return false;
        }
        data.users.push(WatchedUser {
            username: username.to_string(),
            first_checked: now,
            last_checked: None,
            last_count: None,
            last_error: None,
            events: Vec::new(),
        });
        self.spawn_save(data.clone());
        true
    }

    pub fn remove(&self, username: &str) -> bool {
        let mut data = self.inner.lock().expect("unfollowers lock poisoned");
        let before = data.users.len();
        data.users.retain(|u| u.username != username);
        let removed = data.users.len() != before;
        if removed {
            self.spawn_save(data.clone());
        }
        removed
    }

    pub fn usernames(&self) -> Vec<String> {
        let data = self.inner.lock().expect("unfollowers lock poisoned");
        data.users.iter().map(|u| u.username.clone()).collect()
    }

    pub fn snapshot(&self) -> Vec<WatchedUser> {
        let data = self.inner.lock().expect("unfollowers lock poisoned");
        data.users.clone()
    }

    /// When this username was last checked, if it is being watched.
    pub fn last_checked(&self, username: &str) -> Option<i64> {
        self.inner
            .lock()
            .expect("unfollowers lock poisoned")
            .users
            .iter()
            .find(|u| u.username == username)
            .and_then(|u| u.last_checked)
    }

    /// Record a count reading. Returns the drop event when the count went
    /// down since the previous reading. The freshness check happens under the
    /// same lock as the update, so two overlapping checks of the same user
    /// (immediate check on `add` racing the watcher round) can never both
    /// apply — the stale one is dropped instead of compared against the
    /// other's fresh reading.
    ///
    /// Fire-and-forget persistence: serialize + write a clone on the blocking
    /// pool so disk I/O never stalls a tokio worker. Saves are serialized
    /// through a shared write lock held across the whole write — concurrent
    /// saves can never race each other or share the temp file — and each
    /// carries the seq of the state it describes: the write re-checks the seq
    /// under the write lock and skips itself if a newer change was produced,
    /// so an older snapshot can never overwrite a newer one on disk.
    fn spawn_save(&self, payload: StoreData) {
        let path = self.path.clone();
        let write_lock = self.write_lock.clone();
        let seq_counter = self.seq.clone();
        let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        tokio::task::spawn_blocking(move || {
            let _slot = write_lock.lock().expect("write lock poisoned");
            // Re-check under the write lock: a newer change may have bumped
            // the seq while we waited for the slot; writing would overwrite
            // newer state with older state.
            if seq_counter.load(std::sync::atomic::Ordering::SeqCst) != seq {
                return;
            }
            let json = match serde_json::to_string_pretty(&payload) {
                Ok(json) => json,
                Err(_) => return,
            };
            let tmp = path.with_extension("json.tmp");
            if let Err(e) =
                std::fs::write(&tmp, json + "\n").and_then(|()| std::fs::rename(&tmp, &path))
            {
                tracing::warn!("could not persist unfollowers file: {e}");
            }
        });
    }

    pub fn record(&self, username: &str, count: u64, now: i64) -> Option<UnfollowEvent> {
        let mut guard = self.inner.lock().expect("unfollowers lock poisoned");
        let user = guard.users.iter_mut().find(|u| u.username == username)?;
        if user
            .last_checked
            .is_some_and(|at| now - at < MIN_RECHECK_SECS)
        {
            return None;
        }
        let event = apply_check(user, count, now);
        self.spawn_save(guard.clone());
        event
    }

    pub fn record_error(&self, username: &str, msg: &str, now: i64) {
        let mut guard = self.inner.lock().expect("unfollowers lock poisoned");
        let Some(user) = guard.users.iter_mut().find(|u| u.username == username) else {
            return;
        };
        user.last_error = Some(msg.to_string());
        user.last_checked = Some(now);
        self.spawn_save(guard.clone());
    }
}

/// Apply one count reading to a watched user. Returns the drop event when the
/// count went down since the previous reading.
fn apply_check(user: &mut WatchedUser, count: u64, now: i64) -> Option<UnfollowEvent> {
    let event = user
        .last_count
        .filter(|&prev| prev > count)
        .map(|prev| UnfollowEvent {
            detected_at: now,
            from: prev,
            to: count,
        });
    user.last_count = Some(count);
    user.last_checked = Some(now);
    user.last_error = None;
    if let Some(ev) = &event {
        user.events.push(ev.clone());
    }
    event
}

/// One anonymous check: read the public profile, note the follower count,
/// record a drop when the count went down since the last check. Skips users
/// already checked seconds ago, so an immediate first check on `add` can't
/// race the watcher round into recording a spurious drop.
pub async fn check_one(state: &AppState, username: &str) {
    if let Some(checked) = state
        .unfollowers
        .last_checked(username)
        .filter(|&at| now_unix() - at < MIN_RECHECK_SECS)
    {
        tracing::debug!(username, checked, "skipping fresh check");
        return;
    }
    let now = now_unix();
    match profile::fetch_profile(&state.http, username).await {
        Ok(p) => match p.followers {
            Some(count) => {
                if let Some(ev) = state.unfollowers.record(username, count, now) {
                    tracing::info!(
                        username,
                        from = ev.from,
                        to = ev.to,
                        "follower count dropped"
                    );
                }
            }
            None => state.unfollowers.record_error(
                username,
                "checked, but Instagram did not expose the follower count this time",
                now,
            ),
        },
        Err(err) => state
            .unfollowers
            .record_error(username, &format!("{err:?}"), now),
    }
}

/// Limits concurrent outbound profile checks to one at a time. The watcher
/// round and the immediate checks spawned by `add` share it, so a burst of
/// adds can't fire parallel fetches at Instagram and get the IP throttled.
static CHECK_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// Run `check_one` through the shared gate with the same inter-check pause
/// the watcher round uses.
pub async fn check_one_paced(state: AppState, username: String) {
    let _permit = CHECK_GATE.acquire().await.expect("check gate closed");
    check_one(&state, &username).await;
    tokio::time::sleep(STEP_PAUSE).await;
}

pub async fn run_watcher(state: AppState) {
    tokio::time::sleep(STARTUP_DELAY).await;
    loop {
        let names = state.unfollowers.usernames();
        if !names.is_empty() {
            tracing::info!(count = names.len(), "unfollower watch round");
            for name in names {
                check_one_paced(state.clone(), name).await;
            }
        }
        tokio::time::sleep(CHECK_INTERVAL).await;
    }
}

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watched(count: Option<u64>) -> WatchedUser {
        WatchedUser {
            username: "nasa".into(),
            first_checked: 0,
            last_checked: None,
            last_count: count,
            last_error: None,
            events: Vec::new(),
        }
    }

    #[test]
    fn first_check_records_baseline_without_event() {
        let mut u = watched(None);
        assert!(apply_check(&mut u, 1_000, 60).is_none());
        assert_eq!(u.last_count, Some(1_000));
        assert_eq!(u.last_checked, Some(60));
    }

    #[test]
    fn drop_creates_event_and_increase_does_not() {
        let mut u = watched(Some(1_001));
        let ev = apply_check(&mut u, 999, 120).expect("drop must be recorded");
        assert_eq!((ev.from, ev.to), (1_001, 999));
        assert_eq!(u.events.len(), 1);
        assert!(apply_check(&mut u, 1_002, 180).is_none());
        assert_eq!(u.events.len(), 1);
    }

    #[test]
    fn unchanged_count_creates_no_event() {
        let mut u = watched(Some(999));
        assert!(apply_check(&mut u, 999, 60).is_none());
    }

    #[test]
    fn successful_check_clears_last_error() {
        let mut u = watched(Some(999));
        u.last_error = Some("checked, but Instagram did not expose the follower count".into());
        apply_check(&mut u, 999, 60);
        assert_eq!(u.last_error, None);
    }
}
