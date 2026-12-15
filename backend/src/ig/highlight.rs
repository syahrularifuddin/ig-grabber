use serde_json::Value;

use crate::config::{build_client, AppState, SessionState};
use crate::error::{ApiError, ApiResult};
use crate::models::{HighlightResponse, HighlightSummary, HighlightsResponse, StoryItem};

use super::util::{
    as_navigation, best_candidate, extract_json_object, form_urlencode, value_to_string,
};
use super::{profile, story};

/// Fetch a user's story highlight albums.
///
/// The public profile page embeds the tray for logged-out visitors in its SSR
/// user object (`lox_highlights_connection`) — no `sessionid` needed. The
/// session-backed graphql path remains as a fallback (and for private
/// accounts); Instagram caps the embedded tray at the ten albums it shows
/// logged-out, so larger trays need that fallback to page further.
pub async fn fetch_highlights(
    state: &AppState,
    username: &str,
    session_override: Option<&str>,
) -> ApiResult<HighlightsResponse> {
    let s = state.session.read().expect("session lock poisoned").clone();
    let has_session = session_override.is_some() || s.session_id.is_some();

    match fetch_tray_public(&state.http, username).await {
        Ok(Some(mut tray)) => {
            // Keep the field's meaning (a session is configured) so the client
            // can tell whether the tray is complete.
            tray.auth_configured = has_session;
            return Ok(tray);
        }
        Ok(None) => {}
        Err(ApiError::NotFound(msg)) => return Err(ApiError::NotFound(msg)),
        Err(err) => tracing::warn!(username, error = ?err, "anonymous highlight tray failed"),
    }

    // Instagram gates its HTML pages for datacenter IPs (rate limit / login
    // shell), so fall back to the public resolver when SSR yielded nothing.
    match fetch_tray_resolver(&state.http, username).await {
        Ok(mut tray) => {
            tray.auth_configured = has_session;
            return Ok(tray);
        }
        Err(err) => tracing::warn!(username, error = ?err, "resolver highlight tray failed"),
    }

    if !has_session {
        return Err(ApiError::Upstream(format!(
            "could not load highlights for @{username} — Instagram served no profile data (unknown user, login gate, or rate limit); try again shortly"
        )));
    }

    // Resolve the user id over the session.
    let app = match session_override {
        Some(sid) => SessionState::app_client(sid),
        None => s.app_http.clone(),
    };
    let prof = match profile::fetch_profile_search(&app, username).await {
        Ok(p) => p,
        Err(_) => profile::fetch_profile(&s.authed_http, username).await?,
    };

    let http = match session_override {
        Some(sid) => build_client(None, Some(sid)),
        None => s.authed_http.clone(),
    };

    if prof.user_id.is_empty() {
        story::ensure_session_live(&http).await?;
        return Err(ApiError::Upstream(
            "could not resolve the user id for highlights — Instagram did not serve profile data, try again shortly".into(),
        ));
    }

    // The REST highlights_tray endpoint now 403s for every client; the web
    // profile loads the tray through this persisted graphql query instead.
    let tray = |body: &Value| body["data"]["highlights"]["edges"].as_array().cloned();
    let variables = format!(r#"{{"user_id":"{}"}}"#, prof.user_id);
    let run = || {
        story::graphql(
            state,
            &http,
            "PolarisProfileStoryHighlightsTrayContentQuery",
            "26970053832668570",
            &variables,
        )
    };
    let mut edges = tray(&run().await?);
    // A missing connection usually means the cached fb_dtsg expired —
    // refresh it once and retry.
    if edges.is_none() {
        *state.fb_dtsg.lock().await = None;
        edges = tray(&run().await?);
    }

    // ponytail: first page only (Instagram serves 100); follow page_info.end_cursor if someone has more.
    let highlights = edges
        .unwrap_or_default()
        .iter()
        .filter_map(|e| summary_from_tray(&e["node"]))
        .collect();

    Ok(HighlightsResponse {
        username: prof.username,
        auth_configured: true,
        note: None,
        highlights,
    })
}

/// Read the tray out of the logged-out profile page. Returns `Ok(None)` when
/// the page served no user object at all (login wall / challenge), so the
/// caller can decide whether a session fallback is worth trying.
async fn fetch_tray_public(
    http: &wreq::Client,
    username: &str,
) -> ApiResult<Option<HighlightsResponse>> {
    let url = format!("https://www.instagram.com/{username}/");
    let resp = as_navigation(http.get(&url)).send().await?;
    let status = resp.status().as_u16();
    if status == 404 {
        return Err(ApiError::NotFound(format!("user '{username}' not found")));
    }
    if !(200..300).contains(&status) {
        return Ok(None);
    }
    let html = resp.text().await?;
    let Some(raw) = extract_json_object(&html, "\"xig_user_by_username\":") else {
        return Ok(None);
    };
    let Ok(user) = serde_json::from_str::<Value>(raw) else {
        return Ok(None);
    };
    Ok(tray_from_user(&user, username))
}

/// Read the tray through the public `instastoryspy.io` resolver. It fetches
/// from its own IPs, so it keeps working when Instagram rate-limits this host.
async fn fetch_tray_resolver(http: &wreq::Client, username: &str) -> ApiResult<HighlightsResponse> {
    let payload = serde_json::json!({ "input": username, "type": "profile" }).to_string();
    let resp = http
        .post("https://instastoryspy.io/api/resolve")
        .header("content-type", "application/json")
        .header("accept", "application/x-ndjson")
        .header("origin", "https://instastoryspy.io")
        .header("referer", "https://instastoryspy.io/highlights-viewer")
        .body(payload)
        .send()
        .await
        .map_err(|_| ApiError::Upstream("highlight resolver request failed".into()))?;
    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let bytes = resp
        .bytes()
        .await
        .map_err(|_| ApiError::Upstream("could not read the highlight resolver response".into()))?;
    let snippet = String::from_utf8_lossy(&bytes[..bytes.len().min(120)]).replace('\n', " ");
    let Ok(text) = std::str::from_utf8(&bytes).map(str::to_string) else {
        return Err(ApiError::Upstream(format!(
            "highlight resolver returned non-UTF-8 (HTTP {status}, {content_type}): {snippet}"
        )));
    };
    let body: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            return Err(ApiError::Upstream(format!(
                "highlight resolver returned non-JSON (HTTP {status}, {content_type}): {snippet}"
            )))
        }
    };
    if status == 200 && body["kind"].as_str() == Some("profile") {
        return Ok(tray_from_resolver(&body, username));
    }
    let msg = body["message"]
        .as_str()
        .or_else(|| body["code"].as_str())
        .unwrap_or("request rejected");
    Err(ApiError::Upstream(format!(
        "highlight resolver failed (HTTP {status}): {msg}"
    )))
}

/// Map the resolver's profile payload to a highlights response.
fn tray_from_resolver(body: &Value, fallback_username: &str) -> HighlightsResponse {
    let name = body["user"]["username"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_username)
        .to_string();
    let highlights = body["highlights"]
        .as_array()
        .map(|arr| arr.iter().filter_map(summary_from_resolver).collect())
        .unwrap_or_default();
    HighlightsResponse {
        username: name,
        auth_configured: false,
        note: None,
        highlights,
    }
}

fn summary_from_resolver(v: &Value) -> Option<HighlightSummary> {
    let id = value_to_string(&v["id"])?;
    Some(HighlightSummary {
        id,
        title: v["caption"].as_str().unwrap_or_default().to_string(),
        cover_url: v["previewUrl"].as_str().map(str::to_string),
        item_count: None,
    })
}

/// Map the SSR user object (`xig_user_by_username`) to a highlights response.
fn tray_from_user(user: &Value, fallback_username: &str) -> Option<HighlightsResponse> {
    if user["pk"].is_null() {
        return None;
    }
    let name = user["username"]
        .as_str()
        .unwrap_or(fallback_username)
        .to_string();
    let conn = &user["lox_highlights_connection"];
    let highlights = conn["edges"]
        .as_array()
        .map(|edges| {
            edges
                .iter()
                .filter_map(|e| summary_from_tray(&e["node"]))
                .collect()
        })
        .unwrap_or_default();

    let note = if user["is_private"].as_bool().unwrap_or(false) {
        Some(format!(
            "@{name} is private — Instagram only exposes its highlights to followers."
        ))
    } else if conn["page_info"]["has_next_page"].as_bool() == Some(true) {
        // The logged-out page embeds one page; the rest needs a session.
        Some(
            "Showing the first ten highlights Instagram serves logged-out — paste an album link to open one not listed here."
                .into(),
        )
    } else {
        None
    };

    Some(HighlightsResponse {
        username: name,
        auth_configured: false,
        note,
        highlights,
    })
}

/// Read an album from its logged-out page. Instagram SSR-embeds the whole
/// reel (`PolarisStoriesV3HighlightsLoggedOutPageQuery`) — no session, no
/// SaveClip round-trip. Returns `Ok(None)` when the page has no reel payload.
async fn fetch_highlight_public(
    http: &wreq::Client,
    highlight_id: &str,
) -> ApiResult<Option<HighlightResponse>> {
    let url = format!("https://www.instagram.com/stories/highlights/{highlight_id}/");
    let resp = as_navigation(http.get(&url)).send().await?;
    let status = resp.status().as_u16();
    if status == 404 {
        return Err(ApiError::NotFound("highlight not found".into()));
    }
    if !(200..300).contains(&status) {
        return Ok(None);
    }
    let html = resp.text().await?;
    let Some(raw) = extract_json_object(&html, "\"xdt_api__v1__feed__reels_media__connection\":")
    else {
        return Ok(None);
    };
    let Ok(conn) = serde_json::from_str::<Value>(raw) else {
        return Ok(None);
    };
    Ok(reel_from_connection(&conn, highlight_id))
}

/// Map the reel connection to the album response.
fn reel_from_connection(conn: &Value, highlight_id: &str) -> Option<HighlightResponse> {
    let want = format!("highlight:{highlight_id}");
    let edges = conn["edges"].as_array()?;
    let node = edges
        .iter()
        .map(|e| &e["node"])
        .find(|n| n["id"].as_str() == Some(want.as_str()))
        .or_else(|| edges.first().map(|e| &e["node"]))?;
    let items = node["items"]
        .as_array()
        .map(|arr| arr.iter().filter_map(media_item).take(200).collect())
        .unwrap_or_default();
    Some(HighlightResponse {
        id: highlight_id.to_string(),
        title: node["title"]
            .as_str()
            .map(str::to_string)
            .filter(|s| !s.is_empty()),
        username: node["user"]["username"].as_str().map(str::to_string),
        items,
    })
}

/// Fetch the media items of one highlight album by its numeric id.
pub async fn fetch_highlight(
    state: &AppState,
    highlight_id: &str,
    session_override: Option<&str>,
) -> ApiResult<HighlightResponse> {
    match fetch_highlight_public(&state.http, highlight_id).await {
        Ok(Some(reel)) => return Ok(reel),
        Ok(None) => {}
        Err(ApiError::NotFound(msg)) => return Err(ApiError::NotFound(msg)),
        Err(err) => tracing::warn!(highlight_id, error = ?err, "anonymous highlight page failed"),
    }

    let s = state.session.read().expect("session lock poisoned").clone();
    let http = match session_override {
        Some(sid) => build_client(None, Some(sid)),
        None if s.session_id.is_some() => s.authed_http.clone(),
        None => {
            return Err(ApiError::Unauthorized(
                "highlights need a logged-in session — set IG_SESSIONID in backend/.env".into(),
            ))
        }
    };

    let reel_id = format!("highlight:{highlight_id}");
    let url = format!(
        "https://i.instagram.com/api/v1/feed/reels_media/?reel_ids={}",
        form_urlencode(&reel_id)
    );
    let resp = http
        .get(&url)
        .send()
        .await
        .map_err(|_| ApiError::Upstream("highlight request failed".into()))?;
    state.capture_session_roll(resp.headers());
    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return Err(ApiError::Unauthorized(
            "Instagram rejected the session cookie — it may be expired or invalid".into(),
        ));
    }
    if !(200..300).contains(&status) {
        return Err(ApiError::Upstream(format!(
            "highlight request failed (HTTP {status})"
        )));
    }
    let body: Value = serde_json::from_str(
        &resp
            .text()
            .await
            .map_err(|_| ApiError::Upstream("non-JSON highlight response".into()))?,
    )
    .map_err(|_| ApiError::Upstream("non-JSON highlight response".into()))?;

    // The app API answers with `reels` keyed by id, the web API with a
    // `reels_media` array — accept either.
    let reel = body["reels"]
        .get(reel_id.as_str())
        .or_else(|| {
            body["reels_media"].as_array().and_then(|arr| {
                arr.iter()
                    .find(|r| r["id"].as_str() == Some(reel_id.as_str()))
            })
        })
        .ok_or_else(|| {
            if let Some(msg) = body["message"].as_str() {
                ApiError::Upstream(format!("Instagram error: {msg}"))
            } else {
                ApiError::NotFound(
                    "highlight is unavailable — it may be empty, deleted, or belong to a private account"
                        .into(),
                )
            }
        })?;

    let items = reel["items"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(media_item)
                .take(200)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Ok(HighlightResponse {
        id: highlight_id.to_string(),
        title: reel["title"]
            .as_str()
            .map(str::to_string)
            .filter(|s| !s.is_empty()),
        username: reel["user"]["username"].as_str().map(str::to_string),
        items,
    })
}

fn summary_from_tray(v: &Value) -> Option<HighlightSummary> {
    let id = value_to_string(&v["id"]).map(|s| {
        s.strip_prefix("highlight:")
            .map(str::to_string)
            .unwrap_or(s)
    })?;
    let cover = &v["cover_media"];
    // The logged-out SSR tray links the cover directly; the graphql tray
    // nests it under `cover_media`.
    let cover_url = v["cover_media_cropped_thumbnail_url"]
        .as_str()
        .map(str::to_string)
        .or_else(|| image_url(cover))
        .or_else(|| image_url(&cover["media"]));
    Some(HighlightSummary {
        id,
        title: v["title"].as_str().unwrap_or_default().to_string(),
        cover_url,
        item_count: v["media_count"]
            .as_u64()
            .or_else(|| v["items"].as_array().map(|a| a.len() as u64)),
    })
}

/// Pick a usable still from a media object (cropped cover, candidates, or
/// thumbnail).
fn image_url(media: &Value) -> Option<String> {
    if let Some(url) = media["cropped_image_version"]["url"].as_str() {
        return Some(url.to_string());
    }
    if let Some((url, _, _)) = best_candidate(&media["image_versions2"]["candidates"]) {
        return Some(url);
    }
    media["thumbnail_src"].as_str().map(str::to_string)
}

/// Map one highlight story item to the shared story media shape (see tests).
fn media_item(it: &Value) -> Option<StoryItem> {
    let media_type = it["media_type"].as_i64().unwrap_or(1);
    let image = best_candidate(&it["image_versions2"]["candidates"]);
    let video = best_candidate(&it["video_versions"]);
    let kind = if media_type == 2 { "video" } else { "image" };
    let chosen = if kind == "video" {
        video.or_else(|| image.clone())
    } else {
        image.clone()
    };
    let (url, width, height) = chosen?;

    Some(StoryItem {
        id: value_to_string(&it["pk"])
            .or_else(|| value_to_string(&it["id"]))
            .unwrap_or_default(),
        kind: kind.into(),
        url,
        thumbnail_url: image.map(|(u, _, _)| u),
        width,
        height,
        taken_at: it["taken_at"].as_i64(),
        expires_at: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_tray_entry() {
        let entry = json!({
            "id": "highlight:17895485201104054",
            "title": "Travel",
            "media_count": 3,
            "cover_media": {
                "cropped_image_version": {
                    "url": "https://cdn.example/cover.jpg",
                    "width": 640,
                    "height": 640
                }
            }
        });
        let h = summary_from_tray(&entry).expect("tray entry");
        assert_eq!(h.id, "17895485201104054");
        assert_eq!(h.title, "Travel");
        assert_eq!(h.item_count, Some(3));
        assert_eq!(
            h.cover_url.as_deref(),
            Some("https://cdn.example/cover.jpg")
        );
    }

    #[test]
    fn reads_logged_out_ssr_tray() {
        let user = json!({
            "pk": "528817151",
            "username": "nasa",
            "is_private": false,
            "lox_highlights_connection": {
                "edges": [
                    {"node": {
                        "id": "18145966027591735",
                        "title": "MAX POWER",
                        "cover_media_cropped_thumbnail_url": "https://cdn.example/cover.jpg"
                    }},
                    {"node": {"id": "highlight:123", "title": "Other"}}
                ],
                "page_info": {"has_next_page": false}
            }
        });
        let r = tray_from_user(&user, "fallback").expect("tray");
        assert_eq!(r.username, "nasa");
        assert!(!r.auth_configured);
        assert_eq!(r.highlights.len(), 2);
        assert_eq!(r.highlights[0].id, "18145966027591735");
        assert_eq!(r.highlights[0].title, "MAX POWER");
        assert_eq!(
            r.highlights[0].cover_url.as_deref(),
            Some("https://cdn.example/cover.jpg")
        );
        assert_eq!(r.highlights[1].id, "123");
        assert!(r.note.is_none());
    }

    #[test]
    fn tray_notes_capped_and_private_profiles() {
        let capped = json!({
            "pk": "1",
            "username": "x",
            "lox_highlights_connection": {
                "edges": [],
                "page_info": {"has_next_page": true}
            }
        });
        let r = tray_from_user(&capped, "x").unwrap();
        assert!(r.note.unwrap().contains("first ten"));

        let private = json!({
            "pk": "1",
            "username": "x",
            "is_private": true,
            "lox_highlights_connection": {"edges": []}
        });
        let r = tray_from_user(&private, "x").unwrap();
        assert!(r.note.unwrap().contains("private"));
    }

    #[test]
    fn maps_resolver_tray() {
        let body = json!({
            "kind": "profile",
            "user": {"username": "nasa"},
            "highlights": [
                {
                    "id": "18418674406093901",
                    "caption": "Roman’s POV",
                    "previewUrl": "https://cdn.example/cover.jpg",
                    "type": "video"
                },
                {
                    "id": 18145966027591735u64,
                    "caption": null,
                    "previewUrl": null
                }
            ]
        });
        let r = tray_from_resolver(&body, "fallback");
        assert_eq!(r.username, "nasa");
        assert!(!r.auth_configured);
        assert!(r.note.is_none());
        assert_eq!(r.highlights.len(), 2);
        assert_eq!(r.highlights[0].id, "18418674406093901");
        assert_eq!(r.highlights[0].title, "Roman’s POV");
        assert_eq!(
            r.highlights[0].cover_url.as_deref(),
            Some("https://cdn.example/cover.jpg")
        );
        assert_eq!(r.highlights[1].id, "18145966027591735");
        assert_eq!(r.highlights[1].title, "");
        assert!(r.highlights[1].cover_url.is_none());
    }

    #[test]
    fn tray_rejects_page_without_user() {
        let user = json!({
            "username": "x",
            "lox_highlights_connection": {"edges": []}
        });
        assert!(tray_from_user(&user, "x").is_none());
    }

    #[test]
    fn maps_logged_out_highlight_reel() {
        let conn = json!({
            "edges": [{"node": {
                "id": "highlight:18418674406093901",
                "title": "Roman’s POV",
                "user": {"username": "nasa"},
                "items": [
                    {
                        "pk": 1,
                        "media_type": 2,
                        "taken_at": 1796675828,
                        "image_versions2": {
                            "candidates": [
                                {"url": "poster.jpg", "width": 1080, "height": 1920}
                            ]
                        },
                        "video_versions": [
                            {"url": "video.mp4", "width": 720, "height": 1280}
                        ]
                    },
                    {
                        "pk": 2,
                        "media_type": 1,
                        "image_versions2": {
                            "candidates": [
                                {"url": "photo.jpg", "width": 1080, "height": 1350}
                            ]
                        }
                    }
                ]
            }}]
        });
        let r = reel_from_connection(&conn, "18418674406093901").expect("reel");
        assert_eq!(r.id, "18418674406093901");
        assert_eq!(r.title.as_deref(), Some("Roman’s POV"));
        assert_eq!(r.username.as_deref(), Some("nasa"));
        assert_eq!(r.items.len(), 2);
        assert_eq!(r.items[0].kind, "video");
        assert_eq!(r.items[0].url, "video.mp4");
        assert_eq!(r.items[1].kind, "image");
        assert_eq!(r.items[1].url, "photo.jpg");
    }

    #[test]
    fn tray_cover_falls_back_to_best_candidate() {
        let entry = json!({
            "id": "highlight:1",
            "title": "",
            "cover_media": {
                "image_versions2": {
                    "candidates": [
                        {"url": "small.jpg", "width": 100, "height": 100},
                        {"url": "big.jpg", "width": 640, "height": 640}
                    ]
                }
            }
        });
        let h = summary_from_tray(&entry).expect("tray entry");
        assert_eq!(h.title, "");
        assert_eq!(h.cover_url.as_deref(), Some("big.jpg"));
    }

    #[test]
    fn maps_video_story_item() {
        let item = json!({
            "pk": 123,
            "media_type": 2,
            "taken_at": 1700000000,
            "image_versions2": {
                "candidates": [{"url": "poster.jpg", "width": 1080, "height": 1920}]
            },
            "video_versions": [
                {"url": "video.mp4", "width": 720, "height": 1280},
                {"url": "hd.mp4", "width": 1080, "height": 1920}
            ]
        });
        let m = media_item(&item).expect("story item");
        assert_eq!(m.id, "123");
        assert_eq!(m.kind, "video");
        assert_eq!(m.url, "hd.mp4");
        assert_eq!(m.thumbnail_url.as_deref(), Some("poster.jpg"));
        assert_eq!(m.width, Some(1080));
    }

    #[test]
    fn maps_image_story_item() {
        let item = json!({
            "pk": 456,
            "media_type": 1,
            "image_versions2": {
                "candidates": [{"url": "photo.jpg", "width": 1080, "height": 1350}]
            }
        });
        let m = media_item(&item).expect("story item");
        assert_eq!(m.kind, "image");
        assert_eq!(m.url, "photo.jpg");
        assert_eq!(m.height, Some(1350));
    }
}
