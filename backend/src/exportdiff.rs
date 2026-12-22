//! Named unfollower tracking from Instagram's own "Download your information"
//! export — the only way to learn *who* unfollowed without ever giving the app
//! a session: the export is data the user's own account hands them, so nothing
//! here talks to Instagram. Each upload is stored as a snapshot; comparing the
//! last two shows who vanished between them (and since when they followed).

use std::{collections::BTreeMap, io::Read, path::PathBuf, sync::Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{ApiError, ApiResult};

/// Keep every comparison usable; exports older than the 20 most recent are dropped.
const MAX_SNAPSHOTS: usize = 20;
/// Bound on total stored names across all snapshots: a handful of huge
/// exports could otherwise hold hundreds of thousands of entries in RAM and
/// re-serialize them on every upload. The diff only ever needs the newest
/// pair, so the oldest snapshots are dropped first. A single snapshot is
/// bounded only by the upload caps (32 MB raw, 96 MB decompressed); eviction
/// stops at one snapshot so an oversized upload can never wipe the store.
const MAX_STORED_ENTRIES: usize = 1_000_000;

/// Cap on decompressed bytes per archive entry. Instagram's follower/following
/// JSON files are a few MB at most; anything larger is a hostile upload, and
/// without a cap a tiny zip could expand to gigabytes (OOM DoS).
const MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;

/// Cap on total decompressed bytes across the whole archive: a hostile zip
/// with hundreds of padding entries stays within one entry's cost in memory.
const MAX_TOTAL_BYTES: u64 = 96 * 1024 * 1024;

/// username -> when they started following (export's own timestamp, 0 = unknown).
type FollowMap = BTreeMap<String, i64>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportSnapshot {
    pub uploaded_at: i64,
    #[serde(default)]
    pub followers: FollowMap,
    #[serde(default)]
    pub following: FollowMap,
}

/// What the API sends for each stored snapshot: just the upload time and the
/// name counts. The full name maps never leave the server — the diff is
/// computed there — so a GET cannot dump the account's whole social graph.
#[derive(Debug, Clone, Serialize)]
pub struct SnapshotMeta {
    pub uploaded_at: i64,
    pub followers: usize,
    pub following: usize,
}

impl ExportSnapshot {
    pub fn meta(&self) -> SnapshotMeta {
        SnapshotMeta {
            uploaded_at: self.uploaded_at,
            followers: self.followers.len(),
            following: self.following.len(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NameEntry {
    pub username: String,
    /// When this person started following (export timestamp), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExportDiff {
    pub previous_uploaded_at: i64,
    pub current_uploaded_at: i64,
    /// Followers on the previous export but gone from the newest one.
    pub unfollowers: Vec<NameEntry>,
    /// New on the newest export.
    pub new_followers: Vec<NameEntry>,
    /// People the account itself no longer follows.
    pub i_unfollowed: Vec<NameEntry>,
    /// People the account started following.
    pub i_newly_followed: Vec<NameEntry>,
    /// Current following who are not current followers.
    pub not_following_back: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Default, Clone)]
struct ExportData {
    /// Ordered oldest -> newest.
    #[serde(default)]
    snapshots: Vec<ExportSnapshot>,
}

/// Owns the export-snapshot JSON file, same shape of tiny store as the
/// watchlist: rewrite the whole file on every change.
pub struct ExportStore {
    path: PathBuf,
    inner: Mutex<ExportData>,
    /// Serializes disk writes end-to-end: held by `add_async` across the
    /// whole blocking write, so saves never race each other or share the
    /// temp file. The state mutex is never held while this one is taken for
    /// writing. Arc-shared because the write runs in a spawned task.
    write_lock: std::sync::Arc<Mutex<()>>,
    /// Monotonic sequence of the last state change, bumped under `inner`.
    /// A spawned write carries the seq it describes and lands only if it is
    /// still current when it reaches the front of the write queue — mutexes
    /// order mutual exclusion, not FIFO, so the seq check is what actually
    /// guarantees "older state can never overwrite newer state".
    seq: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl ExportStore {
    pub fn new() -> Self {
        let path = std::env::var("EXPORTS_FILE")
            .unwrap_or_else(|_| "unfollowers-exports.json".to_string());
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

    /// Add a snapshot. Full uploads (both sides) always start a new snapshot.
    /// A single-sided upload (raw JSON, or a zip missing one side) completes
    /// the newest snapshot when that side is still empty, and otherwise
    /// starts a new snapshot with the missing side carried over — so partial
    /// uploads never fabricate a diff against an empty half.
    ///
    /// The in-memory update is synchronous; serialization and the disk write
    /// are offloaded to the blocking pool, so a large store never stalls a
    /// tokio worker thread. Writes are fully serialized through `write_lock`,
    /// which is held across the whole blocking write: every completed write
    /// carries state at least as new as every earlier completed write, and
    /// concurrent saves can never share or race the temp file.
    pub async fn add_async(
        &self,
        followers: Option<FollowMap>,
        following: Option<FollowMap>,
        now: i64,
    ) {
        let (seq, payload) = {
            let mut data = self.inner.lock().expect("export lock poisoned");
            self.apply(followers, following, now, &mut data);
            // fetch_add's return value IS this change's seq. A separate load
            // could observe another upload's bump and both writes would carry
            // the same seq, letting the stale one overwrite the newer one.
            let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            (seq, data.clone())
        };
        let write_lock = self.write_lock.clone();
        let seq_counter = self.seq.clone();
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let _slot = write_lock.lock().expect("write lock poisoned");
            // Re-check under the write lock: a newer change may have bumped
            // the seq while we waited for the slot. Writing anyway would let
            // older state overwrite newer state on disk. The store's seq is
            // only ever >= this write's seq, so equality means nothing newer
            // has been produced.
            if seq_counter.load(std::sync::atomic::Ordering::SeqCst) == seq {
                Self::write(&path, &payload);
            }
        });
    }

    /// Synchronous variant used by tests (the async handler uses `add_async`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn add(&self, followers: Option<FollowMap>, following: Option<FollowMap>, now: i64) {
        let mut data = self.inner.lock().expect("export lock poisoned");
        self.apply(followers, following, now, &mut data);
        self.save(&data);
    }

    fn apply(
        &self,
        followers: Option<FollowMap>,
        following: Option<FollowMap>,
        now: i64,
        data: &mut ExportData,
    ) {
        match (followers, following) {
            (Some(f), Some(g)) => data.snapshots.push(ExportSnapshot {
                uploaded_at: now,
                followers: f,
                following: g,
            }),
            (side_f, side_g) => {
                // The upload provides exactly one side; when the newest
                // snapshot is still empty on that provided side, fill it in
                // place — it stays the same upload moment.
                let completes_latest = match data.snapshots.last() {
                    Some(latest) => {
                        (side_g.is_some() && latest.following.is_empty())
                            || (side_f.is_some() && latest.followers.is_empty())
                    }
                    None => false,
                };
                if completes_latest {
                    let latest = data.snapshots.last_mut().expect("checked above");
                    if let Some(f) = side_f {
                        latest.followers = f;
                    }
                    if let Some(g) = side_g {
                        latest.following = g;
                    }
                    // Keep the original `uploaded_at`: it is the moment the
                    // export was first stored, and shifting it would move the
                    // diff dates shown in the UI.
                } else {
                    // Newest already has both sides (or this is the first
                    // snapshot): carry the missing side over so the snapshot
                    // stays comparable.
                    let carried_f = side_f.unwrap_or_else(|| {
                        data.snapshots
                            .last()
                            .map_or(BTreeMap::new(), |s| s.followers.clone())
                    });
                    let carried_g = side_g.unwrap_or_else(|| {
                        data.snapshots
                            .last()
                            .map_or(BTreeMap::new(), |s| s.following.clone())
                    });
                    data.snapshots.push(ExportSnapshot {
                        uploaded_at: now,
                        followers: carried_f,
                        following: carried_g,
                    });
                }
            }
        }
        // Drop oldest snapshots until both bounds hold — but never drop the
        // newest one. The diff only ever compares the newest pair, so losing
        // old snapshots costs nothing; wiping the last snapshot would lose
        // the upload itself.
        while data.snapshots.len() > 1
            && (data.snapshots.len() > MAX_SNAPSHOTS
                || data
                    .snapshots
                    .iter()
                    .map(|s| s.followers.len() + s.following.len())
                    .sum::<usize>()
                    > MAX_STORED_ENTRIES)
        {
            data.snapshots.remove(0);
        }
    }

    /// Snapshot metadata plus the diff of the last two, taken under one lock
    /// acquisition so a concurrent upload can never make the metadata list
    /// and the diff describe different snapshot sets.
    pub fn view(&self) -> (Vec<SnapshotMeta>, Option<ExportDiff>) {
        let data = self.inner.lock().expect("export lock poisoned");
        let snapshots = data.snapshots.iter().map(ExportSnapshot::meta).collect();
        let diff = if data.snapshots.len() >= 2 {
            let n = data.snapshots.len();
            let diff = compare(&data.snapshots[n - 2], &data.snapshots[n - 1]);
            Some(diff)
        } else {
            None
        };
        (snapshots, diff)
    }

    /// Serialize + write. Called from `add` (synchronously, tests) and from
    /// `add_async` (on the blocking pool, under `write_lock`) — never while
    /// the state lock is held, so the lock is never held across disk I/O.
    /// The temp file is shared, which is safe only because `write_lock`
    /// serializes all writers; the sync `add` path (tests) runs on one thread.
    fn save(&self, data: &ExportData) {
        let json = match serde_json::to_string_pretty(data) {
            Ok(json) => json,
            Err(e) => {
                tracing::warn!("could not serialize export store: {e}");
                return;
            }
        };
        let tmp = self.path.with_extension("json.tmp");
        if let Err(e) =
            std::fs::write(&tmp, json + "\n").and_then(|()| std::fs::rename(&tmp, &self.path))
        {
            tracing::warn!("could not persist export snapshots: {e}");
        }
    }

    fn write(path: &std::path::Path, data: &ExportData) {
        let json = match serde_json::to_string_pretty(data) {
            Ok(json) => json,
            Err(e) => {
                tracing::warn!("could not serialize export store: {e}");
                return;
            }
        };
        let tmp = path.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, json + "\n").and_then(|()| std::fs::rename(&tmp, path))
        {
            tracing::warn!("could not persist export snapshots: {e}");
        }
    }
}

/// Diff two consecutive snapshots. Key membership is the truth; the export's
/// `timestamp` only carries the "following since" moment.
pub fn compare(prev: &ExportSnapshot, cur: &ExportSnapshot) -> ExportDiff {
    let diff_map = |prev: &FollowMap, cur: &FollowMap| -> (Vec<NameEntry>, Vec<NameEntry>) {
        let mut gone = Vec::new();
        let mut appeared = Vec::new();
        for (username, since) in prev {
            if !cur.contains_key(username) {
                let since = (*since != 0).then_some(*since);
                gone.push(NameEntry {
                    username: username.clone(),
                    since,
                });
            }
        }
        for (username, since) in cur {
            if !prev.contains_key(username) {
                let since = (*since != 0).then_some(*since);
                appeared.push(NameEntry {
                    username: username.clone(),
                    since,
                });
            }
        }
        gone.sort_by(|a, b| a.username.cmp(&b.username));
        appeared.sort_by(|a, b| a.username.cmp(&b.username));
        (gone, appeared)
    };

    // A side that was never observed (empty map on either snapshot) yields no
    // diff — treating the empty half as truth would report everyone as
    // appeared or vanished, fabricating events the exports never showed.
    let (unfollowers, new_followers) = if prev.followers.is_empty() || cur.followers.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        diff_map(&prev.followers, &cur.followers)
    };
    let (i_unfollowed, i_newly_followed) = if prev.following.is_empty() || cur.following.is_empty()
    {
        (Vec::new(), Vec::new())
    } else {
        diff_map(&prev.following, &cur.following)
    };
    // Only meaningful once a followers snapshot exists: with an empty
    // followers side every followed account would read as "doesn't follow
    // back", which is noise, not signal.
    let not_following_back: Vec<String> = if cur.followers.is_empty() {
        Vec::new()
    } else {
        cur.following
            .keys()
            .filter(|u| !cur.followers.contains_key(*u))
            .cloned()
            .collect()
    };

    ExportDiff {
        previous_uploaded_at: prev.uploaded_at,
        current_uploaded_at: cur.uploaded_at,
        unfollowers,
        new_followers,
        i_unfollowed,
        i_newly_followed,
        not_following_back,
    }
}

/// Parse an upload (raw JSON file or the whole Instagram export zip) into its
/// follower/following maps. A zip carries both sides; raw JSON carries one
/// (the `None` side is filled from the newest stored snapshot by `add`).
pub fn parse_upload(bytes: &[u8]) -> ApiResult<(Option<FollowMap>, Option<FollowMap>)> {
    if bytes.starts_with(b"PK") {
        let (f, g) = parse_zip(bytes)?;
        // A side the archive didn't carry is `None`, not an empty map — an
        // empty side stored as-is would later read as "everyone unfollowed".
        return Ok(((!f.is_empty()).then_some(f), (!g.is_empty()).then_some(g)));
    }

    let text = std::str::from_utf8(bytes)
        .map_err(|_| ApiError::BadRequest("upload is neither a zip nor JSON".into()))?;
    let map: FollowMap = parse_entries(text)
        .ok_or_else(|| {
            ApiError::BadRequest(
                "couldn't parse this JSON — it must come from Instagram's 'Download your information' export in JSON format"
                    .into(),
            )
        })?
        .into_iter()
        .collect();
    if map.is_empty() {
        return Err(ApiError::BadRequest(
            "this file has no follower/following entries in it".into(),
        ));
    }
    // A single-sided upload is merged into the newest snapshot instead of
    // becoming one — a lone followers.json followed by following.json would
    // otherwise look like everyone unfollowed between the two.
    //
    // Classify by content, not the filename: the file may have been renamed
    // ("following (1).json"), upper-cased, or re-exported as
    // "relationships_following.json". Instagram's following file is an
    // object wrapping the array; follower files are a bare array.
    let is_following = serde_json::from_str::<Value>(text)
        .ok()
        .is_some_and(|v| matches!(v, Value::Object(_)));
    Ok(if is_following {
        (None, Some(map))
    } else {
        (Some(map), None)
    })
}

/// Extract `followers*.json` + `following.json` from the export archive,
/// merging the split follower parts (followers_1.json, followers_2.json, …).
fn parse_zip(bytes: &[u8]) -> ApiResult<(FollowMap, FollowMap)> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|e| ApiError::BadRequest(format!("couldn't open this zip file: {e}")))?;
    let mut followers: FollowMap = BTreeMap::new();
    let mut following: FollowMap = BTreeMap::new();
    let mut total: u64 = 0;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| ApiError::BadRequest(format!("couldn't open this zip file: {e}")))?;
        let name = entry.name().rsplit('/').next().unwrap_or("").to_string();
        // Filter by name BEFORE reading: a real export also carries
        // posts.json, comments.json, likes.json, … — decompressing those
        // would burn the total budget and could exhaust it before the
        // follower/following files (later in the archive) are reached.
        if entry.is_dir() || !(is_follower_part(&name) || name == "following.json") {
            continue;
        }
        if total >= MAX_TOTAL_BYTES {
            break;
        }
        // Read with a hard cap so a zip bomb can't expand unbounded. Bytes
        // read count toward the total as soon as they are decompressed — even
        // when the entry is then skipped for size or invalid UTF-8 — so no
        // failure path leaves `total` untouched while an entry still consumed
        // its full decompression budget.
        let mut raw = Vec::new();
        let budget = (MAX_TOTAL_BYTES - total).min(MAX_ENTRY_BYTES);
        // Count what landed in `raw` even when the stream errors partway —
        // a corrupt entry must not get its decompression work for free.
        let _ = entry.take(budget + 1).read_to_end(&mut raw);
        let read = raw.len() as u64;
        total += read.min(budget + 1);
        if read > budget {
            continue;
        }
        let Ok(text) = String::from_utf8(raw) else {
            continue;
        };
        let Some(entries) = parse_entries(&text) else {
            continue;
        };
        if is_follower_part(&name) {
            followers.extend(entries);
        } else if name == "following.json" {
            following.extend(entries);
        }
    }
    if followers.is_empty() && following.is_empty() {
        return Err(ApiError::BadRequest(
            "no follower/following data found in this zip — request the export with 'Followers and following' included, in JSON format"
                .into(),
        ));
    }
    Ok((followers, following))
}

/// `followers.json` or the split parts `followers_1.json`, `followers_2.json`,
/// … — but not e.g. `followers_you_follow_back.json`.
fn is_follower_part(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".json") else {
        return false;
    };
    if stem == "followers" {
        return true;
    }
    match stem.strip_prefix("followers_") {
        Some(rest) => !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()),
        None => false,
    }
}

/// One export JSON body. Handles both shapes Instagram has used: a top-level
/// array (followers files) and an object wrapping the array
/// (`{"relationships_following": [...]}` in following.json).
fn parse_entries(text: &str) -> Option<Vec<(String, i64)>> {
    let v: Value = serde_json::from_str(text).ok()?;
    match &v {
        Value::Array(arr) => Some(arr.iter().filter_map(parse_entry).collect::<Vec<_>>()),
        Value::Object(map) => Some(
            map.values()
                .filter_map(|val| val.as_array())
                .flatten()
                .filter_map(parse_entry)
                .collect::<Vec<_>>(),
        ),
        _ => None,
    }
}

fn parse_entry(entry: &Value) -> Option<(String, i64)> {
    let data = entry["string_list_data"].as_array()?.first()?;
    let username = data["value"]
        .as_str()
        .or_else(|| entry["title"].as_str())?
        .trim()
        .to_string();
    if username.is_empty() {
        return None;
    }
    Some((username, data["timestamp"].as_i64().unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const FOLLOWERS: &str = r#"[
        {"title": "alice", "media_list_data": [],
         "string_list_data": [{"href": "https://instagram.com/alice/", "value": "alice", "timestamp": 1700000000}]},
        {"title": "bob", "media_list_data": [],
         "string_list_data": [{"href": "https://instagram.com/bob/", "value": "bob", "timestamp": 1701111111}]}
    ]"#;

    const FOLLOWING: &str = r#"{"relationships_following": [
        {"title": "bob", "media_list_data": [],
         "string_list_data": [{"href": "https://instagram.com/bob/", "value": "bob", "timestamp": 1690000000}]}
    ]}"#;

    #[test]
    fn parses_followers_array_and_following_object_shapes() {
        let (mut f, mut g) = (FollowMap::new(), FollowMap::new());
        f.extend(parse_entries(FOLLOWERS).unwrap());
        g.extend(parse_entries(FOLLOWING).unwrap());
        assert_eq!(f["alice"], 1_700_000_000);
        assert_eq!(g["bob"], 1_690_000_000);
    }

    #[test]
    fn detects_unfollowers_new_followers_and_not_following_back() {
        let prev = ExportSnapshot {
            uploaded_at: 1_000,
            followers: ["alice", "bob", "carol"]
                .iter()
                .map(|u| (u.to_string(), 5))
                .collect(),
            following: ["alice"].iter().map(|u| (u.to_string(), 5)).collect(),
        };
        let cur = ExportSnapshot {
            uploaded_at: 2_000,
            followers: ["bob", "carol", "dave"]
                .iter()
                .map(|u| (u.to_string(), 9))
                .collect(),
            following: ["alice", "bob", "dave"]
                .iter()
                .map(|u| (u.to_string(), 9))
                .collect(),
        };
        let diff = compare(&prev, &cur);
        assert_eq!(
            diff.unfollowers
                .iter()
                .map(|e| e.username.as_str())
                .collect::<Vec<_>>(),
            ["alice"]
        );
        assert_eq!(
            diff.new_followers
                .iter()
                .map(|e| e.username.as_str())
                .collect::<Vec<_>>(),
            ["dave"]
        );
        assert!(diff.i_unfollowed.is_empty());
        assert_eq!(
            diff.i_newly_followed
                .iter()
                .map(|e| e.username.as_str())
                .collect::<Vec<_>>(),
            ["bob", "dave"]
        );
        // cur.following = {alice, bob, dave}, cur.followers = {bob, carol, dave}
        // → alice is followed by the account but doesn't follow back.
        assert_eq!(diff.not_following_back, ["alice"]);
    }

    #[test]
    fn reads_a_real_zip_with_split_follower_parts() {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts: zip::write::SimpleFileOptions = Default::default();
            zip.start_file("followers_and_following/followers_1.json", opts)
                .unwrap();
            zip.write_all(FOLLOWERS.as_bytes()).unwrap();
            zip.start_file("followers_and_following/followers_2.json", opts)
                .unwrap();
            zip.write_all(br#"[{"title": "zoe", "string_list_data": [{"value": "zoe", "timestamp": 1702222222}]}]"#).unwrap();
            zip.start_file("followers_and_following/following.json", opts)
                .unwrap();
            zip.write_all(FOLLOWING.as_bytes()).unwrap();
            zip.start_file(
                "followers_and_following/followers_you_follow_back.json",
                opts,
            )
            .unwrap();
            zip.write_all(br#"[{"title": "carol", "string_list_data": [{"value": "carol", "timestamp": 1700000000}]}]"#).unwrap();
            zip.finish().unwrap();
        }
        let (f, g) = parse_upload(&buf.into_inner()).unwrap();
        assert_eq!(
            f.as_ref().unwrap().len(),
            3,
            "split parts merge, follow-back subset ignored"
        );
        assert_eq!(f.as_ref().unwrap()["zoe"], 1_702_222_222);
        assert_eq!(g.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn raw_upload_classified_by_content() {
        // Correct name
        let (f, g) = parse_upload(FOLLOWING.as_bytes()).unwrap();
        assert!(f.is_none());
        assert_eq!(g.as_ref().unwrap().len(), 1);
        let (f, _) = parse_upload(FOLLOWERS.as_bytes()).unwrap();
        assert_eq!(f.as_ref().unwrap().len(), 2);
        // Renamed or re-cased files are still classified by their shape
        let (f, _) = parse_upload(FOLLOWING.as_bytes()).unwrap();
        assert!(f.is_none(), "renamed following file stays a following file");
        let (f, _) = parse_upload(FOLLOWING.as_bytes()).unwrap();
        assert!(f.is_none(), "case does not matter");
        let (_, g) = parse_upload(FOLLOWERS.as_bytes()).unwrap();
        assert!(g.is_none(), "bare-array shape is a followers file");
    }

    /// A store pointed at a throwaway temp path. `inner` starts empty — the
    /// temp file is not re-read — so seed through `add` in the test itself.
    /// The dir is left in place for the duration of the test: `save` writes
    /// into it, and a warn-only failure would silently pass every assertion.
    fn temp_store() -> ExportStore {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir()
            .join(format!("ig-exports-test-{}", std::process::id()))
            .join(format!("{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        ExportStore {
            path: dir.join("exports.json"),
            inner: Mutex::new(ExportData::default()),
            write_lock: std::sync::Arc::new(Mutex::new(())),
            seq: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    #[test]
    fn single_sided_uploads_merge_into_latest_snapshot() {
        let store = temp_store();
        // First half of an upload pair, from an empty store: only followers,
        // stored with an empty following side.
        store.add(
            Some(
                [("alice".to_string(), 1), ("dave".to_string(), 1)]
                    .into_iter()
                    .collect(),
            ),
            None,
            10,
        );
        // The second half arrives: it completes the same snapshot in place —
        // it must not fork a snapshot whose empty side would read as
        // "everyone unfollowed" against the next real upload.
        store.add(
            None,
            Some(
                [("bob".to_string(), 2), ("erin".to_string(), 2)]
                    .into_iter()
                    .collect(),
            ),
            20,
        );
        let (snaps, _) = store.view();
        assert_eq!(
            snaps.len(),
            1,
            "second half completes the first snapshot in place"
        );
        assert_eq!(snaps[0].followers, 2);
        assert_eq!(snaps[0].following, 2);
    }

    #[test]
    fn single_sided_upload_on_full_history_carries_missing_side() {
        let store = temp_store();
        // Two full snapshots, as two zip uploads would create.
        store.add(
            Some([("alice".to_string(), 1)].into_iter().collect()),
            Some([("bob".to_string(), 1)].into_iter().collect()),
            10,
        );
        store.add(
            Some(
                [("alice".to_string(), 1), ("carl".to_string(), 1)]
                    .into_iter()
                    .collect(),
            ),
            Some([("bob".to_string(), 1)].into_iter().collect()),
            20,
        );
        // A third, single-sided upload starts a new snapshot that carries the
        // missing side over — it must not diff against an empty half.
        store.add(
            Some([("zoe".to_string(), 3)].into_iter().collect()),
            None,
            30,
        );
        let (snaps, _) = store.view();
        assert_eq!(snaps.len(), 3);
        assert_eq!(snaps[2].followers, 1);
        assert_eq!(snaps[2].following, 1, "carried from the previous snapshot");
    }

    #[test]
    fn zip_missing_one_side_does_not_store_empty_half() {
        let store = temp_store();
        // A full snapshot first, then a zip that only carries followers.
        store.add(
            Some([("alice".to_string(), 1)].into_iter().collect()),
            Some([("bob".to_string(), 1)].into_iter().collect()),
            10,
        );
        store.add(
            Some([("carl".to_string(), 2)].into_iter().collect()),
            None,
            20,
        );
        let (snaps, _) = store.view();
        assert_eq!(snaps[1].following, 1, "carried, not emptied");
    }

    #[test]
    fn empty_or_foreign_uploads_are_rejected() {
        let err = parse_upload(b"[]").unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(_)));
        let err = parse_upload(b"PK").unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(_)));
    }
}
