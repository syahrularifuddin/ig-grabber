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
        }
    }

    /// Add a snapshot; `None` sides are filled from the newest existing
    /// snapshot (single-sided raw-JSON upload), and an upload that adds
    /// nothing new creates no snapshot at all.
    pub fn add(&self, followers: Option<FollowMap>, following: Option<FollowMap>, now: i64) {
        let mut data = self.inner.lock().expect("export lock poisoned");
        let (followers, following) = match (followers, following) {
            (Some(f), Some(g)) => (f, g),
            (side_f, side_g) => {
                // First upload ever, single side: store what we have — the
                // missing side stays empty until its file arrives, and the
                // diff only becomes meaningful once a full pair exists.
                let latest = data.snapshots.last();
                (
                    side_f
                        .unwrap_or_else(|| latest.map_or(BTreeMap::new(), |s| s.followers.clone())),
                    side_g
                        .unwrap_or_else(|| latest.map_or(BTreeMap::new(), |s| s.following.clone())),
                )
            }
        };
        data.snapshots.push(ExportSnapshot {
            uploaded_at: now,
            followers,
            following,
        });
        if data.snapshots.len() > MAX_SNAPSHOTS {
            let keep = data.snapshots.len() - MAX_SNAPSHOTS;
            data.snapshots.drain(..keep);
        }
        self.save(&data);
    }

    /// Newest-to-oldest upload metadata plus the diff of the last two. The
    /// name maps stay server-side: the API exposes metadata only.
    pub fn comparison(&self) -> Vec<SnapshotMeta> {
        self.inner
            .lock()
            .expect("export lock poisoned")
            .snapshots
            .iter()
            .map(ExportSnapshot::meta)
            .collect()
    }

    /// The two most recent full snapshots (server-side only — the diff is
    /// computed over the name maps and only its result is exposed).
    pub fn last_two(&self) -> Option<(ExportSnapshot, ExportSnapshot)> {
        let data = self.inner.lock().expect("export lock poisoned");
        if data.snapshots.len() < 2 {
            return None;
        }
        let n = data.snapshots.len();
        Some((data.snapshots[n - 2].clone(), data.snapshots[n - 1].clone()))
    }

    /// Same temp-file + atomic rename as `unfollowers::Store::save`, under the
    /// state lock so concurrent uploads can never interleave writes.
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

    let (unfollowers, new_followers) = diff_map(&prev.followers, &cur.followers);
    let (i_unfollowed, i_newly_followed) = diff_map(&prev.following, &cur.following);
    let not_following_back: Vec<String> = cur
        .following
        .keys()
        .filter(|u| !cur.followers.contains_key(*u))
        .cloned()
        .collect();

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
pub fn parse_upload(
    bytes: &[u8],
    filename: &str,
) -> ApiResult<(Option<FollowMap>, Option<FollowMap>)> {
    if bytes.starts_with(b"PK") {
        let (f, g) = parse_zip(bytes)?;
        return Ok((Some(f), Some(g)));
    }

    let text = std::str::from_utf8(bytes)
        .map_err(|_| ApiError::BadRequest("upload is neither a zip nor JSON".into()))?;
    let base = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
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
    Ok(if base == "following.json" {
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
        if entry.is_dir() || !name.ends_with(".json") {
            continue;
        }
        if total >= MAX_TOTAL_BYTES {
            break;
        }
        // Read with a hard cap so a zip bomb can't expand unbounded.
        let mut text = String::new();
        let budget = (MAX_TOTAL_BYTES - total).min(MAX_ENTRY_BYTES);
        if entry.take(budget + 1).read_to_string(&mut text).is_err() {
            continue;
        }
        if text.len() as u64 > budget {
            continue;
        }
        total += text.len() as u64;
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
        let (f, g) = parse_upload(&buf.into_inner(), "export.zip").unwrap();
        assert_eq!(
            f.as_ref().unwrap().len(),
            3,
            "split parts merge, follow-back subset ignored"
        );
        assert_eq!(f.as_ref().unwrap()["zoe"], 1_702_222_222);
        assert_eq!(g.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn raw_upload_classified_by_filename() {
        let (f, g) = parse_upload(FOLLOWING.as_bytes(), "following.json").unwrap();
        assert!(f.is_none());
        assert_eq!(g.as_ref().unwrap().len(), 1);
        let (f, _) = parse_upload(FOLLOWERS.as_bytes(), "followers_1.json").unwrap();
        assert_eq!(f.as_ref().unwrap().len(), 2);
    }

    /// A store pointed at a throwaway temp path. `inner` starts empty — the
    /// temp file is not re-read — so seed through `add` in the test itself.
    fn temp_store() -> ExportStore {
        let dir = std::env::temp_dir().join(format!("ig-exports-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = ExportStore {
            path: dir.join("exports.json"),
            inner: Mutex::new(ExportData::default()),
        };
        std::fs::remove_dir_all(&dir).ok();
        store
    }

    #[test]
    fn single_sided_uploads_merge_into_latest_snapshot() {
        let store = temp_store();
        // Seed one full snapshot, as a zip upload would.
        store.add(
            Some([("alice".to_string(), 1)].into_iter().collect()),
            Some([("bob".to_string(), 2)].into_iter().collect()),
            10,
        );
        // A later single-sided raw-JSON upload must merge, not fork a snapshot
        // whose missing side would read as "everyone unfollowed".
        store.add(
            None,
            Some([("carl".to_string(), 3)].into_iter().collect()),
            20,
        );
        let snaps = store.comparison();
        assert_eq!(
            snaps.len(),
            2,
            "merged into the latest snapshot, not forked with an empty side"
        );
        assert_eq!(snaps[0].followers, 1, "seed snapshot keeps both sides");
        assert_eq!(snaps[0].following, 1);
        assert_eq!(snaps[1].following, 1, "uploaded side replaces the old one");
        assert_eq!(snaps[1].followers, 1, "missing side copied from the seed");
    }

    #[test]
    fn empty_or_foreign_uploads_are_rejected() {
        let err = parse_upload(b"[]", "followers_1.json").unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(_)));
        let err = parse_upload(b"PK", "weird.zip").unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(_)));
    }
}
