use axum::body::Body;
use axum::extract::{FromRequest, Request};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::config::AppState;
use crate::error::{ApiError, ApiResult};
use crate::exportdiff;
use crate::ig::saveclip;
use crate::ig::util::{sanitize_username, valid_shortcode};
use crate::ig::{friendship, highlight, post, profile, story};
use crate::models::{
    ExportComparison, HighlightResponse, HighlightsResponse, NonFollowersResponse, PostResponse,
    ProfileResponse, ResolvedShare, SessionStatus, StoryResponse, UnfollowersResponse,
};
use crate::unfollowers;

/// Reject requests without a valid `LOOKUP_TOKEN` before any body is read.
/// Mounted only on the export-upload route: an unauthenticated 32 MB POST
/// must never get as far as buffering its body in memory.
async fn require_lookup_token(
    headers: HeaderMap,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, ApiError> {
    check_lookup_token(
        std::env::var("LOOKUP_TOKEN").ok().as_deref(),
        headers.get("x-lookup-token").and_then(|v| v.to_str().ok()),
    )?;
    Ok(next.run(req).await)
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(index))
        .route("/api/profile/{username}", get(get_profile))
        .route("/api/post/{shortcode}", get(get_post))
        .route("/api/resolve", get(resolve_share_route))
        .route("/api/stories/{username}", get(get_stories))
        .route("/api/highlights/{username}", get(get_highlights))
        .route("/api/highlights/id/{highlight_id}", get(get_highlight))
        .route("/api/non-followers/{username}", get(get_non_followers))
        .route(
            "/api/unfollowers",
            get(get_unfollowers).post(add_unfollower),
        )
        .route(
            "/api/unfollowers/{username}",
            axum::routing::delete(remove_unfollower),
        )
        .route(
            "/api/unfollowers/export",
            get(get_export_comparison)
                .post(upload_export)
                // Uploads are buffered in memory; 32 MB covers any real
                // Instagram followers/following export (a few MB) with headroom
                // while bounding what one request can allocate.
                .layer(axum::extract::DefaultBodyLimit::max(32_000_000))
                // Auth runs before the body is extracted: an unauthenticated
                // request never gets to buffer its upload.
                .layer(axum::middleware::from_fn(require_lookup_token)),
        )
        .route("/api/session", get(get_session).post(update_session))
        .route("/download", get(download))
}

async fn index() -> impl IntoResponse {
    Json(json!({
        "service": "ig-backend",
        "endpoints": [
            "GET /api/profile/{username}",
            "GET /api/post/{shortcode}",
            "GET /api/stories/{username}",
            "GET /api/highlights/{username}",
            "GET /api/highlights/id/{highlight_id}",
            "GET /api/non-followers/{username}",
            "GET/POST /api/unfollowers",
            "DELETE /api/unfollowers/{username}",
            "GET/POST /api/unfollowers/export",
            "GET /download?url=<cdn-url>&filename=<name>",
            "GET /health"
        ]
    }))
}

async fn get_profile(
    State(state): State<AppState>,
    Path(username): Path<String>,
) -> ApiResult<Json<ProfileResponse>> {
    let username = sanitize_username(&username)
        .ok_or_else(|| ApiError::BadRequest("invalid username".into()))?;
    tracing::info!(username, "profile request");
    // Prefer the session-backed search when configured — the profile page
    // no longer embeds the user object and web_profile_info is retired.
    // Anonymous fetches work from residential IPs but Instagram answers
    // datacenter IPs with login redirects, so both paths fall back to the
    // SaveClip DP (picture only) before giving up.
    let s = state.session.read().expect("session lock poisoned").clone();
    let prof = match s.session_id.as_deref() {
        Some(_) => {
            state.pace_authed().await;
            let mut prof = match profile::fetch_profile_search(&s.app_http, &username).await {
                Ok(p) => Ok(p),
                Err(_) => profile::fetch_profile(&s.authed_http, &username).await,
            };
            // Search results never carry the HD avatar — ask the app API for it.
            if let Ok(p) = prof.as_mut() {
                if p.profile_pic_url_hd.is_none() && !p.user_id.is_empty() {
                    state.pace_authed().await;
                    if let Some(hd) = profile::fetch_profile_hd(&s.app_http, &p.user_id).await {
                        p.profile_pic_url_hd = Some(hd);
                    }
                }
            }
            prof
        }
        None => profile::fetch_profile(&state.http, &username).await,
    };
    let prof = match prof {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(username, error = ?err, "direct profile fetch failed — trying saveclip dp");
            saveclip::profile_dp(&state.saveclip, &username).await?
        }
    };
    Ok(Json(prof))
}

async fn get_post(
    State(state): State<AppState>,
    Path(shortcode): Path<String>,
) -> ApiResult<Json<PostResponse>> {
    if !valid_shortcode(&shortcode) {
        return Err(ApiError::BadRequest("invalid post shortcode".into()));
    }
    tracing::info!(shortcode, "post request");
    // SaveClip engine first — it needs no Instagram session on our side. Our
    // own extractor (session/graphql/embed/og) is the fallback.
    match saveclip::post(&state.saveclip, &shortcode, &["reel", "photo"]).await {
        Ok(p) => return Ok(Json(p)),
        Err(err) => tracing::warn!(shortcode, error = ?err, "saveclip post extraction failed"),
    }
    Ok(Json(post::fetch_post(&state, &shortcode).await?))
}

#[derive(Deserialize)]
struct ResolveQuery {
    url: String,
}

/// Turn an instagram.com/share/… link into its canonical post URL.
async fn resolve_share_route(Query(q): Query<ResolveQuery>) -> ApiResult<Json<ResolvedShare>> {
    tracing::info!(url = %q.url, "resolve request");
    Ok(Json(post::resolve_share(&q.url).await?))
}

async fn get_session(State(state): State<AppState>) -> ApiResult<Json<SessionStatus>> {
    let configured = state
        .session
        .read()
        .expect("session lock poisoned")
        .session_id
        .is_some();
    if configured {
        state.pace_authed().await;
    }
    Ok(Json(story::check_session(&state).await))
}

#[derive(Deserialize)]
struct SessionBody {
    sessionid: String,
}

/// Renew the session cookie without restarting: validate, hot-swap the
/// clients, persist to `.env`.
async fn update_session(
    State(state): State<AppState>,
    Json(body): Json<SessionBody>,
) -> ApiResult<Json<SessionStatus>> {
    let sid = body.sessionid.trim();
    if sid.is_empty() || sid.len() > 200 || sid.chars().any(|c| c.is_control()) {
        return Err(ApiError::BadRequest("invalid sessionid".into()));
    }
    let test = crate::config::build_client(None, Some(sid));
    if !story::probe_tray(&test).await {
        return Err(ApiError::Unauthorized(
            "Instagram rejected this sessionid — copy a fresh one from a logged-in browser".into(),
        ));
    }
    let changed = state
        .session
        .read()
        .expect("session lock poisoned")
        .session_id
        .as_deref()
        != Some(sid);
    state.set_session(sid);
    // Re-scrape the graphql token under the new session.
    *state.fb_dtsg.lock().await = None;
    // Only a genuinely new cookie lifts the follower-lookup cooldown;
    // re-posting the same one must not become a way around it.
    if changed {
        friendship::reset_cooldown();
    }
    tracing::info!("session renewed via API");
    Ok(Json(SessionStatus {
        configured: true,
        valid: true,
    }))
}

async fn get_stories(
    State(state): State<AppState>,
    Path(username): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<StoryResponse>> {
    let username = sanitize_username(&username)
        .ok_or_else(|| ApiError::BadRequest("invalid username".into()))?;
    let session = headers.get("x-session-id").and_then(|v| v.to_str().ok());
    let store_has_session = state
        .session
        .read()
        .expect("session lock poisoned")
        .session_id
        .is_some();
    if session.is_some() || store_has_session {
        state.pace_authed().await;
    }
    tracing::info!(username, "stories request");
    // SaveClip resolves stories on its own infrastructure — try it before the
    // session-backed graphql path.
    match saveclip::stories(&state.saveclip, &username).await {
        Ok(s) => return Ok(Json(s)),
        Err(err) => tracing::warn!(username, error = ?err, "saveclip stories failed"),
    }
    Ok(Json(
        story::fetch_stories(&state, &username, session).await?,
    ))
}

async fn get_highlights(
    State(state): State<AppState>,
    Path(username): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<HighlightsResponse>> {
    let username = sanitize_username(&username)
        .ok_or_else(|| ApiError::BadRequest("invalid username".into()))?;
    let session = headers.get("x-session-id").and_then(|v| v.to_str().ok());
    let store_has_session = state
        .session
        .read()
        .expect("session lock poisoned")
        .session_id
        .is_some();
    if session.is_some() || store_has_session {
        state.pace_authed().await;
    }
    tracing::info!(username, "highlights request");
    // The tray is read from the anonymous profile page; the session-backed
    // graphql path is only a fallback for private accounts and large trays.
    Ok(Json(
        highlight::fetch_highlights(&state, &username, session).await?,
    ))
}

async fn get_highlight(
    State(state): State<AppState>,
    Path(highlight_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<HighlightResponse>> {
    if !(1..=40).contains(&highlight_id.len()) || !highlight_id.chars().all(|c| c.is_ascii_digit())
    {
        return Err(ApiError::BadRequest("invalid highlight id".into()));
    }
    let session = headers.get("x-session-id").and_then(|v| v.to_str().ok());
    let store_has_session = state
        .session
        .read()
        .expect("session lock poisoned")
        .session_id
        .is_some();
    if session.is_some() || store_has_session {
        state.pace_authed().await;
    }
    tracing::info!(highlight_id, "highlight request");
    // The logged-out highlight page embeds the reel; the session API is only a
    // fallback. SaveClip is the last resort when both miss.
    match highlight::fetch_highlight(&state, &highlight_id, session).await {
        Ok(h) => return Ok(Json(h)),
        Err(err) => tracing::warn!(highlight_id, error = ?err, "highlight page extraction failed"),
    }
    match saveclip::highlight(&state.saveclip, &highlight_id).await {
        Ok(h) => return Ok(Json(h)),
        Err(err) => tracing::warn!(highlight_id, error = ?err, "saveclip highlight failed"),
    }
    match saveclip::highlight(&state.saveinsta, &highlight_id).await {
        Ok(h) => Ok(Json(h)),
        Err(err) => {
            tracing::warn!(highlight_id, error = ?err, "saveinsta highlight failed");
            Err(err)
        }
    }
}

async fn get_non_followers(
    State(state): State<AppState>,
    Path(username): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<NonFollowersResponse>> {
    check_lookup_token(
        std::env::var("LOOKUP_TOKEN").ok().as_deref(),
        headers.get("x-lookup-token").and_then(|v| v.to_str().ok()),
    )?;
    let username = sanitize_username(&username)
        .ok_or_else(|| ApiError::BadRequest("invalid username".into()))?;
    let session = headers.get("x-session-id").and_then(|v| v.to_str().ok());
    tracing::info!(username, "non-followers request");
    Ok(Json(
        friendship::fetch_non_followers(&state, &username, session).await?,
    ))
}

/// Reads are gated too: the watchlist history and the export comparison carry
/// the account's follower/following names, which a public deploy must not
/// hand out without the `LOOKUP_TOKEN`.
async fn get_unfollowers(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<UnfollowersResponse>> {
    check_lookup_token(
        std::env::var("LOOKUP_TOKEN").ok().as_deref(),
        headers.get("x-lookup-token").and_then(|v| v.to_str().ok()),
    )?;
    Ok(Json(UnfollowersResponse {
        watched: state.unfollowers.snapshot(),
    }))
}

#[derive(Deserialize)]
struct UnfollowBody {
    username: String,
}

/// Start watching a username's public follower count. Mutations go through the
/// same lookup-token gate as the session-backed follower lookups — a public
/// deploy must not let anyone turn the server into their watcher. The watch
/// starts with `last_count: None`, so the first check only records the
/// baseline; the first possible drop event comes on the following check.
/// An immediate first check is queued through the paced gate, then the
/// response is returned with the fresh snapshot (count may still be absent).
async fn add_unfollower(
    State(state): State<AppState>,
    headers: HeaderMap,
    req: Request,
) -> ApiResult<Json<UnfollowersResponse>> {
    check_lookup_token(
        std::env::var("LOOKUP_TOKEN").ok().as_deref(),
        headers.get("x-lookup-token").and_then(|v| v.to_str().ok()),
    )?;
    // Auth ran before the body was buffered — same invariant as the export
    // upload route.
    let Json(body): Json<UnfollowBody> = axum::Json::from_request(req, &state)
        .await
        .map_err(|e| ApiError::BadRequest(format!("invalid request body: {e}")))?;
    let username = sanitize_username(&body.username)
        .ok_or_else(|| ApiError::BadRequest("invalid username".into()))?;
    // Reserved: the path segment is taken by the export-upload route, so a
    // watch on it could never be removed again.
    if username.eq_ignore_ascii_case("export") {
        return Err(ApiError::BadRequest(
            "'export' is a reserved name and cannot be watched".into(),
        ));
    }
    if state.unfollowers.add(&username, unfollowers::now_unix()) {
        let watcher_state = state.clone();
        let watcher_user = username.clone();
        tokio::spawn(async move {
            unfollowers::check_one_paced(watcher_state, watcher_user).await;
        });
        tracing::info!(username, "unfollower watch added");
    }
    Ok(Json(UnfollowersResponse {
        watched: state.unfollowers.snapshot(),
    }))
}

/// Stop watching a username. Its history goes with it.
async fn remove_unfollower(
    State(state): State<AppState>,
    Path(username): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<UnfollowersResponse>> {
    check_lookup_token(
        std::env::var("LOOKUP_TOKEN").ok().as_deref(),
        headers.get("x-lookup-token").and_then(|v| v.to_str().ok()),
    )?;
    let username = sanitize_username(&username)
        .ok_or_else(|| ApiError::BadRequest("invalid username".into()))?;
    if !state.unfollowers.remove(&username) {
        return Err(ApiError::NotFound(format!(
            "'{username}' is not being watched"
        )));
    }
    tracing::info!(username, "unfollower watch removed");
    Ok(Json(UnfollowersResponse {
        watched: state.unfollowers.snapshot(),
    }))
}

/// Compare the two most recent Instagram export uploads. `diff` is None until
/// two snapshots exist.
fn export_response(state: &AppState) -> ExportComparison {
    // One lock acquisition covers both: a concurrent upload cannot make the
    // metadata list and the diff describe different snapshot sets.
    let (snapshots, diff) = state.exports.view();
    ExportComparison { snapshots, diff }
}

async fn get_export_comparison(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<ExportComparison>> {
    check_lookup_token(
        std::env::var("LOOKUP_TOKEN").ok().as_deref(),
        headers.get("x-lookup-token").and_then(|v| v.to_str().ok()),
    )?;
    Ok(Json(export_response(&state)))
}

/// Upload one Instagram "Download your information" export (the zip, or a
/// single followers/following JSON out of it). Stored as a named snapshot;
/// the comparison against the previous upload names every unfollower.
async fn upload_export(
    State(state): State<AppState>,
    Query(q): Query<ExportQuery>,
    bytes: axum::body::Bytes,
) -> ApiResult<Json<ExportComparison>> {
    // Auth already ran in `require_lookup_token`, before body extraction.
    let (followers, following) = exportdiff::parse_upload(&bytes)?;
    tracing::info!(
        filename = %q.filename,
        followers = followers.as_ref().map_or(0, |m| m.len()),
        following = following.as_ref().map_or(0, |m| m.len()),
        "export snapshot uploaded"
    );
    state
        .exports
        .add_async(followers, following, unfollowers::now_unix())
        .await;
    Ok(Json(export_response(&state)))
}

#[derive(Deserialize)]
struct ExportQuery {
    filename: String,
}

/// Follower lookups spend minutes of paced requests on the shared session
/// account, so they need the `LOOKUP_TOKEN` shared secret. Unset means the
/// feature is off: a public deploy is never open by accident.
fn check_lookup_token(configured: Option<&str>, given: Option<&str>) -> ApiResult<()> {
    let Some(token) = configured.map(str::trim).filter(|t| !t.is_empty()) else {
        return Err(ApiError::Unauthorized(
            "follower lookups are disabled on this server — set LOOKUP_TOKEN in backend/.env"
                .into(),
        ));
    };
    // Constant-time compare: don't leak the token through response timing.
    let given = given.unwrap_or("").trim().as_bytes();
    let same = given.len() == token.len()
        && given
            .iter()
            .zip(token.as_bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0;
    if same {
        Ok(())
    } else {
        Err(ApiError::Unauthorized(
            "missing or wrong lookup token — enter the LOOKUP_TOKEN from the server's .env".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_token_gate() {
        assert!(
            check_lookup_token(None, Some("x")).is_err(),
            "unset = disabled"
        );
        assert!(
            check_lookup_token(Some("  "), Some("")).is_err(),
            "blank = disabled"
        );
        assert!(check_lookup_token(Some("s3cret"), None).is_err());
        assert!(check_lookup_token(Some("s3cret"), Some("s3cre")).is_err());
        assert!(check_lookup_token(Some("s3cret"), Some("s3crex")).is_err());
        assert!(check_lookup_token(Some("s3cret"), Some(" s3cret ")).is_ok());
    }
}

#[derive(Deserialize)]
struct DownloadQuery {
    url: String,
    filename: Option<String>,
}

/// Stream an Instagram CDN URL back to the browser as a file attachment.
/// Doubles as a CORS-safe download proxy for the frontend.
async fn download(
    State(state): State<AppState>,
    Query(q): Query<DownloadQuery>,
) -> ApiResult<Response> {
    let url = url::Url::parse(&q.url).map_err(|_| ApiError::BadRequest("invalid URL".into()))?;
    let host = url
        .host_str()
        .ok_or_else(|| ApiError::BadRequest("URL has no host".into()))?
        .to_ascii_lowercase();

    // SSRF guard: only proxy Instagram CDN hosts.
    let allowed = host == "cdninstagram.com"
        || host.ends_with(".cdninstagram.com")
        || host == "fbcdn.net"
        || host.ends_with(".fbcdn.net");
    if !allowed {
        return Err(ApiError::BadRequest(
            "only Instagram CDN URLs may be downloaded".into(),
        ));
    }

    let resp = state.dl_http.get(url.as_str()).send().await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(ApiError::Upstream(format!(
            "CDN download failed (HTTP {})",
            status.as_u16()
        )));
    }

    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();

    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&content_type) {
        headers.insert("content-type", v);
    }
    let ext = ext_for(&content_type);
    let filename = sanitize_filename(q.filename.as_deref().unwrap_or(""), ext);
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert("content-disposition", v);
    }

    let body = Body::from_stream(resp.bytes_stream());
    Ok((headers, body).into_response())
}

fn ext_for(ct: &str) -> &'static str {
    if ct.contains("mp4") {
        ".mp4"
    } else if ct.contains("jpg") || ct.contains("jpeg") {
        ".jpg"
    } else if ct.contains("png") {
        ".png"
    } else if ct.contains("webp") {
        ".webp"
    } else {
        ".bin"
    }
}

fn sanitize_filename(name: &str, fallback_ext: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    let trimmed = cleaned.trim_matches('.').to_string();
    let mut s: String = trimmed.chars().take(80).collect();
    if s.is_empty() {
        s = format!("download{fallback_ext}");
    } else if !s.contains('.') {
        s.push_str(fallback_ext);
    }
    s
}
