use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::{build_client, AppState, SessionState};
use crate::error::{ApiError, ApiResult};
use crate::models::{FollowUser, NonFollowersResponse};

use super::profile;
use super::util::{as_navigation, form_urlencode, meta_content, value_to_string};

/// Page cap per walk. Followers come 25 a page, following 200 a page. Every
/// page is one paced request.
// ponytail: hard cap, stream progress to the client if bigger accounts matter.
const MAX_PAGES: usize = 50;

/// Walks per list to union before giving up on reaching the profile count.
/// Each walk misses ~1 in 5 users at random, so the last few take many walks.
// ponytail: fixed retry budget; for big accounts each walk is many requests.
const MAX_WALKS: usize = 8;

/// Stop early after this many walks in a row add nobody: the rest are
/// accounts Instagram never lists (hidden or deactivated).
const STALL_WALKS: usize = 2;

/// Wall-clock budget per list (two lists: 5 min per lookup, under the
/// frontend proxy's 10 min timeout). Re-walks stop when it runs out and the
/// result is marked truncated. One walk is at most `MAX_PAGES` paced requests
/// (~60s), so a list's first walk always finishes inside its budget.
const LIST_BUDGET: Duration = Duration::from_secs(150);

/// One lookup at a time: each runs ~100+ paced session requests, and
/// overlapping lookups would multiply the load on the burner account.
static LOOKUP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Pause enforced after a lookup's walks end, so no caller can keep the
/// burner session walking lists back to back.
// ponytail: global, not per client; per-IP limits if this ever has many users.
const COOLDOWN: Duration = Duration::from_secs(3 * 60);
static LAST_WALK_END: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

/// Lift the cooldown, e.g. after a session renewal: a lookup that failed on
/// an expired cookie should not lock out the retry with the fresh one.
pub fn reset_cooldown() {
    *LAST_WALK_END.lock().expect("cooldown lock poisoned") = None;
}

/// Stamps `LAST_WALK_END` when dropped: on success, error, or a client that
/// disconnects mid-lookup.
struct WalkStamp;
impl Drop for WalkStamp {
    fn drop(&mut self) {
        *LAST_WALK_END.lock().expect("cooldown lock poisoned") = Some(Instant::now());
    }
}

/// Accounts `username` follows that do not follow `username` back. Needs a
/// session, and the target must be public or followed by the session account.
///
/// Instagram pages these lists by offset but reshuffles the order on every
/// request, so one walk returns duplicates and silently skips users (about 1 in
/// 5 followers). Each list is re-walked and unioned until it reaches the
/// profile count. The search box (`?query=`) would be exact, but it answers
/// empty for other people's lists.
pub async fn fetch_non_followers(
    state: &AppState,
    username: &str,
    session_override: Option<&str>,
) -> ApiResult<NonFollowersResponse> {
    let _guard = LOOKUP.try_lock().map_err(|_| {
        ApiError::Busy("another follower lookup is running — try again in a few minutes".into())
    })?;
    let last = *LAST_WALK_END.lock().expect("cooldown lock poisoned");
    if let Some(wait) = last.and_then(|t| COOLDOWN.checked_sub(t.elapsed())) {
        return Err(ApiError::Busy(format!(
            "follower lookups are rate-limited to protect the session account — try again in {}s",
            wait.as_secs() + 1
        )));
    }
    let s = state.session.read().expect("session lock poisoned").clone();
    let app = match session_override {
        Some(sid) => SessionState::app_client(sid),
        None if s.session_id.is_some() => s.app_http.clone(),
        None => {
            return Err(ApiError::Unauthorized(
                "follower lists need a logged-in session — set IG_SESSIONID in backend/.env".into(),
            ))
        }
    };

    let web = match session_override {
        Some(sid) => build_client(None, Some(sid)),
        None => s.authed_http.clone(),
    };
    // From the first Instagram request on, every exit (errors included)
    // starts the cooldown. Requests rejected before this never touch Instagram.
    let _stamp = WalkStamp;

    state.pace_authed().await;
    let prof = match profile::fetch_profile_search(&app, username).await {
        Ok(p) => p,
        Err(_) => profile::fetch_profile(&web, username).await?,
    };
    if prof.user_id.is_empty() {
        return Err(ApiError::Upstream(
            "could not resolve the user id — try again shortly".into(),
        ));
    }
    let counts = fetch_counts(&state.http, &prof.username).await;
    let id = prof.user_id.as_str();

    let roll = session_override.is_none();

    let (following, cut1) =
        fetch_full(state, &web, id, "following", counts.map(|c| c.1), roll).await?;
    let (followers, cut2) =
        fetch_full(state, &web, id, "followers", counts.map(|c| c.0), roll).await?;

    if let Some((n_followers, n_following)) = counts {
        for (kind, got, want, cut) in [
            ("following", following.len(), n_following, cut1),
            ("followers", followers.len(), n_followers, cut2),
        ] {
            if let Some(msg) = empty_list_error(&prof.username, kind, got, want, cut) {
                return Err(ApiError::Upstream(msg));
            }
        }
    }

    // Walks that never reached the profile count leave gaps: a follower
    // Instagram skipped every time shows up here as a false "not following back".
    // Without the counts, completeness cannot be confirmed at all.
    let short = |got: usize, want: Option<u64>| want.is_some_and(|n| (got as u64) < n);
    let truncated = cut1
        || cut2
        || counts.is_none()
        || short(following.len(), counts.map(|c| c.1))
        || short(followers.len(), counts.map(|c| c.0));

    Ok(NonFollowersResponse {
        username: prof.username,
        following_count: following.len(),
        followers_count: followers.len(),
        following_expected: counts.map(|c| c.1),
        followers_expected: counts.map(|c| c.0),
        truncated,
        not_following_back: not_following_back(following, &followers),
    })
}

/// Why a list came back empty although the profile shows `want` users, if it
/// did. A walk cut short by the deadline is out of time, not hidden: calling it
/// hidden would blame privacy for a public account, and returning it partial
/// would report every followed account as not following back.
fn empty_list_error(
    username: &str,
    kind: &str,
    got: usize,
    want: u64,
    cut: bool,
) -> Option<String> {
    if got > 0 || want == 0 {
        return None;
    }
    Some(if cut {
        format!(
            "the lookup ran out of time before reading @{username}'s {kind} list — try again later"
        )
    } else {
        // Instagram answers `status: ok` with an empty list when it hides it
        // from the viewer.
        format!(
            "Instagram hid @{username}'s {kind} list (profile shows {want}, list returned none) — the account is likely private and not followed by the session account"
        )
    })
}

/// Union up to `MAX_WALKS` walks of a list until it reaches `want` users or
/// stops growing.
/// Returns the users and whether the page cap or the deadline cut it short.
async fn fetch_full(
    state: &AppState,
    http: &wreq::Client,
    user_id: &str,
    kind: &str,
    want: Option<u64>,
    roll: bool,
) -> ApiResult<(Vec<FollowUser>, bool)> {
    let deadline = Instant::now() + LIST_BUDGET;
    let mut all = Vec::new();
    let mut capped = false;
    let mut stalled = 0;
    for walk in 0..MAX_WALKS {
        let (page, cut) = fetch_list(state, http, user_id, kind, deadline, roll).await?;
        capped |= cut;
        // Empty walk = list hidden; another walk will not change that.
        if page.is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            union_into(&mut all, page);
            capped = true;
            break;
        }
        let before = all.len();
        union_into(&mut all, page);
        tracing::info!(kind, walk, unique = all.len(), want, "friendship walk");
        stalled = if all.len() == before { stalled + 1 } else { 0 };
        if want.is_none_or(|n| all.len() as u64 >= n) || stalled >= STALL_WALKS {
            break;
        }
    }
    Ok((all, capped))
}

/// Add users not already present (by username).
fn union_into(into: &mut Vec<FollowUser>, more: Vec<FollowUser>) {
    let mut seen: HashSet<String> = into
        .iter()
        .map(|u| u.username.to_ascii_lowercase())
        .collect();
    into.extend(
        more.into_iter()
            .filter(|u| seen.insert(u.username.to_ascii_lowercase())),
    );
}

/// `roll`: adopt a rolled sessionid from the response. Only for the server's
/// own session; a caller's `x-session-id` must never overwrite it.
async fn get_page(
    state: &AppState,
    http: &wreq::Client,
    url: &str,
    kind: &str,
    roll: bool,
) -> ApiResult<Value> {
    state.pace_authed().await;
    let resp = http.get(url).send().await?;
    if roll {
        state.capture_session_roll(resp.headers());
    }
    let status = resp.status().as_u16();
    let body: Value =
        serde_json::from_str(&resp.text().await.unwrap_or_default()).unwrap_or(Value::Null);
    if status == 401 || status == 403 {
        return Err(ApiError::Unauthorized(
            "Instagram rejected the session cookie — it may be expired or invalid".into(),
        ));
    }
    if !(200..300).contains(&status) || body["users"].is_null() {
        let msg = body["message"].as_str().unwrap_or("unexpected response");
        return Err(ApiError::Upstream(format!(
            "could not read {kind} list (HTTP {status}): {msg}"
        )));
    }
    Ok(body)
}

/// One walk of a paginated friendship list, deduplicated. Returns the users and
/// whether the page cap or the deadline cut it short. Uses the web API: the app API answers
/// these with empty lists.
async fn fetch_list(
    state: &AppState,
    http: &wreq::Client,
    user_id: &str,
    kind: &str,
    deadline: Instant,
    roll: bool,
) -> ApiResult<(Vec<FollowUser>, bool)> {
    let mut users = Vec::new();
    let mut max_id: Option<String> = None;
    for _ in 0..MAX_PAGES {
        if Instant::now() >= deadline {
            return Ok((users, true));
        }
        let mut url = format!(
            "https://www.instagram.com/api/v1/friendships/{user_id}/{kind}/?count=200&search_surface=follow_list_page"
        );
        if let Some(m) = &max_id {
            url.push_str(&format!("&max_id={}", form_urlencode(m)));
        }
        let body = get_page(state, http, &url, kind, roll).await?;
        union_into(&mut users, parse_users(&body));
        max_id = value_to_string(&body["next_max_id"]).filter(|s| !s.is_empty());
        if max_id.is_none() {
            return Ok((users, false));
        }
    }
    Ok((users, true))
}

/// `(follower_count, following_count)` from the profile page's og:description
/// ("2 Followers, 1,234 Following, 5 Posts - ..."). The user-info endpoints
/// 403 for this; the public page is anonymous and spends no session request.
async fn fetch_counts(http: &wreq::Client, username: &str) -> Option<(u64, u64)> {
    let url = format!("https://www.instagram.com/{username}/");
    let html = as_navigation(http.get(&url))
        .send()
        .await
        .ok()?
        .text()
        .await
        .ok()?;
    parse_counts(&meta_content(&html, "og:description")?)
}

/// Abbreviated counts ("1.2K") parse to the largest value they can stand for
/// (1,299), never less: walks stop and `truncated` clears only once that many
/// users are read, so an abbreviation can only cause a false "incomplete"
/// warning, never a silently early stop.
fn parse_counts(desc: &str) -> Option<(u64, u64)> {
    let count_before = |label: &str| -> Option<u64> {
        let head = desc[..desc.find(label)?].trim_end();
        let num = head.rsplit(' ').next()?.replace(',', "");
        let (digits, mult) = match num.chars().last()? {
            'K' | 'k' => (&num[..num.len() - 1], 1e3),
            'M' | 'm' => (&num[..num.len() - 1], 1e6),
            _ => return num.parse().ok(),
        };
        let decimals = digits.split_once('.').map_or(0, |(_, f)| f.len());
        let step = mult / 10f64.powi(decimals as i32);
        Some((digits.parse::<f64>().ok()? * mult + step - 1.0).round() as u64)
    };
    // " Follower" also matches the plural; "1 Follower" is singular.
    Some((count_before(" Follower")?, count_before(" Following")?))
}

fn parse_users(body: &Value) -> Vec<FollowUser> {
    body["users"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|u| {
                    Some(FollowUser {
                        username: u["username"].as_str()?.to_string(),
                        full_name: u["full_name"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                        profile_pic_url: u["profile_pic_url"].as_str().map(str::to_string),
                        is_verified: u["is_verified"].as_bool().unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn not_following_back(following: Vec<FollowUser>, followers: &[FollowUser]) -> Vec<FollowUser> {
    // Usernames are case-insensitive.
    let back: HashSet<String> = followers
        .iter()
        .map(|u| u.username.to_ascii_lowercase())
        .collect();
    following
        .into_iter()
        .filter(|u| !back.contains(&u.username.to_ascii_lowercase()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn diffs_following_against_followers() {
        let following = parse_users(&json!({"users": [
            {"username": "alice", "full_name": "Alice"},
            {"username": "bob", "full_name": "", "is_verified": true},
            {"username": "carol"},
            {"full_name": "no username, skipped"}
        ]}));
        let followers = parse_users(&json!({"users": [
            {"username": "Alice"}, {"username": "dave"}
        ]}));
        let out = not_following_back(following, &followers);
        let names: Vec<_> = out.iter().map(|u| u.username.as_str()).collect();
        assert_eq!(names, ["bob", "carol"]);
        assert!(out[0].is_verified);
        assert_eq!(out[0].full_name, None);
    }

    #[test]
    fn empty_list_blames_deadline_before_privacy() {
        assert_eq!(empty_list_error("u", "followers", 5, 432, true), None);
        assert_eq!(empty_list_error("u", "followers", 0, 0, false), None);
        assert!(empty_list_error("u", "followers", 0, 432, true)
            .unwrap()
            .contains("ran out of time"));
        assert!(empty_list_error("u", "followers", 0, 432, false)
            .unwrap()
            .contains("hid @u's followers list"));
    }

    #[test]
    fn walk_stamp_starts_cooldown_on_drop() {
        drop(WalkStamp);
        let t = LAST_WALK_END.lock().unwrap().expect("stamped");
        assert!(
            COOLDOWN.checked_sub(t.elapsed()).is_some(),
            "cooldown active"
        );
    }

    #[test]
    fn union_skips_duplicates() {
        let mut all = parse_users(&json!({"users": [{"username": "a"}, {"username": "b"}]}));
        union_into(
            &mut all,
            parse_users(
                &json!({"users": [{"username": "b"}, {"username": "c"}, {"username": "c"}]}),
            ),
        );
        let names: Vec<_> = all.iter().map(|u| u.username.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);
    }

    #[test]
    fn parses_og_description_counts() {
        assert_eq!(
            parse_counts("2 Followers, 1,234 Following, 5 Posts - See Instagram photos"),
            Some((2, 1234))
        );
        assert_eq!(
            parse_counts("98.5M Followers, 91 Following, 4,321 Posts - NASA"),
            Some((98_599_999, 91))
        );
        assert_eq!(
            parse_counts("1.2K Followers, 12K Following, 3 Posts"),
            Some((1_299, 12_999))
        );
        assert_eq!(
            parse_counts("1 Follower, 0 Following, 0 Posts"),
            Some((1, 0))
        );
        assert_eq!(parse_counts("no counts here"), None);
    }
}
