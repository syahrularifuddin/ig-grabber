//! Toolzin-backed extraction engine (https://toolzin.com/tools/instagram-downloader/).
//!
//! Toolzin resolves Instagram media on its own infrastructure — no `sessionid`
//! of ours, no Instagram-facing traffic from this server. The trade-offs are
//! theirs to own: results arrive as HTML fragments, tokens rotate per page
//! load, and requests are rate-limited per IP (the page reports the wait).
//!
//! Flow per request: load the tool page to mint a `token`/`secret` pair
//! (cookie-bound), POST it to their downloader endpoint, then pull the
//! base64-encoded CDN URLs out of the returned download links.

use std::time::{Duration, Instant};

use base64::Engine as _;
use wreq::Client;

use crate::config::build_client;
use crate::error::{ApiError, ApiResult};
use crate::models::{
    HighlightResponse, HighlightSummary, HighlightsResponse, MediaItem, PostResponse,
    ProfileResponse, StoryItem, StoryResponse,
};

const TOOL_PAGE: &str = "https://toolzin.com/tools/instagram-downloader/";
const ENDPOINT: &str = "https://toolzin.com/app/controllers/NewDownloader.php";

/// Floor between engine calls. Toolzin rate-limits per IP; the error message
/// names the real wait and `request` honors that, this just keeps steady-state
/// traffic from walking into the limit.
const PACE: Duration = Duration::from_secs(2);

/// Token/secret values in the page are 32 hex chars.
const TOKEN_LEN: usize = 32;

/// Serializes engine calls and remembers when the last one finished, so a
/// burst of API requests queues instead of tripping the per-IP limit.
#[derive(Default)]
pub struct Engine {
    gate: tokio::sync::Mutex<Option<Instant>>,
}

impl Engine {
    pub fn new() -> Self {
        Self::default()
    }
}

/// A media URL recovered from one of Toolzin's `/download?file=…` links.
struct DlLink {
    class: String,
    url: String,
}

impl DlLink {
    /// "video" | "image" | "audio".
    fn kind(&self) -> &'static str {
        let path = self.url.split(['?', '#']).next().unwrap_or("");
        let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        if self.class.contains("dl-sound") || matches!(ext.as_str(), "mp3" | "m4a") {
            "audio"
        } else if ext == "mp4" {
            "video"
        } else {
            "image"
        }
    }
}

/// Run one Toolzin extraction: mint tokens, POST, and retry once when the
/// site reports a rate limit or rejects the token handshake.
async fn request(engine: &Engine, mode: &str, target: &str) -> ApiResult<String> {
    request_inner(engine, mode, target, false).await
}

/// Same, but a linkless result page is a success (highlight lists, accounts
/// with no active stories) instead of "no media".
async fn request_allow_empty(engine: &Engine, mode: &str, target: &str) -> ApiResult<String> {
    request_inner(engine, mode, target, true).await
}

async fn request_inner(
    engine: &Engine,
    mode: &str,
    target: &str,
    allow_empty: bool,
) -> ApiResult<String> {
    pace(engine).await;

    let mut minted: Option<(Client, String, String)> = None;
    for attempt in 0..3 {
        // Tokens are cookie-bound, so mint a fresh pair on a fresh jar each
        // attempt — a stale pair comes back as "Verification failed".
        let (token, secret) = match &minted {
            Some((_, t, s)) => (t.clone(), s.clone()),
            None => {
                let http = build_client(None, None);
                let pair = mint(&http).await?;
                minted = Some((http, pair.0.clone(), pair.1.clone()));
                pair
            }
        };
        let http = minted.as_ref().expect("minted above").0.clone();

        let html = post_form(&http, &token, &secret, mode, target).await?;
        *engine.gate.lock().await = Some(Instant::now());

        match classify(&html, allow_empty) {
            Outcome::Done => return Ok(html),
            Outcome::RateLimited(secs) if attempt < 2 => {
                tracing::info!(secs, mode, "toolzin rate limit — waiting before retry");
                tokio::time::sleep(Duration::from_secs(secs.min(120))).await;
                minted = None; // fresh page fetch for the retry
            }
            Outcome::Handshake if attempt < 2 => {
                tracing::debug!(mode, "toolzin rejected the token — re-minting");
                minted = None;
            }
            Outcome::RateLimited(_) => {
                return Err(ApiError::Upstream(
                    "toolzin is rate-limiting this IP — try again in a couple of minutes".into(),
                ))
            }
            Outcome::Handshake => {
                return Err(ApiError::Upstream(
                    "toolzin rejected the request token repeatedly — try again shortly".into(),
                ))
            }
            Outcome::Failed(msg) => return Err(ApiError::Upstream(msg)),
        }
    }
    unreachable!("loop returns on every path")
}

/// Serialize engine calls with a small floor between them.
async fn pace(engine: &Engine) {
    let last = engine.gate.lock().await;
    if let Some(t) = *last {
        let elapsed = t.elapsed();
        if elapsed < PACE {
            tokio::time::sleep(PACE - elapsed).await;
        }
    }
}

enum Outcome {
    Done,
    /// Toolzin asks us to wait this many seconds.
    RateLimited(u64),
    /// Token/secret mismatch ("Verification failed" / expired session) — mint again.
    Handshake,
    Failed(String),
}

fn classify(html: &str, allow_empty: bool) -> Outcome {
    if let Some(secs) = wait_seconds(html) {
        return Outcome::RateLimited(secs);
    }
    if html.contains("session is expired") || html.contains("Verification failed") {
        return Outcome::Handshake;
    }
    if let Some(msg) = error_message(html) {
        return Outcome::Failed(msg);
    }
    if links(html).is_empty() && !allow_empty {
        return Outcome::Failed("toolzin returned no media for this link".into());
    }
    Outcome::Done
}

/// `Please wait 95 seconds before trying again.` → 95
fn wait_seconds(html: &str) -> Option<u64> {
    let idx = html.find("request limit")?;
    let rest = &html[idx..(idx + 200).min(html.len())];
    let start = rest.find("wait ")? + "wait ".len();
    let digits: String = rest[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok().or(Some(95))
}

fn error_message(html: &str) -> Option<String> {
    let start = html.find("<div class=\"error\">")? + "<div class=\"error\">".len();
    let end = html[start..].find('<')? + start;
    let msg = html[start..end].trim().to_string();
    (!msg.is_empty()).then_some(msg)
}

/// GET the tool page and pull out the per-load `token`/`secret` pair.
async fn mint(http: &Client) -> ApiResult<(String, String)> {
    let resp = http
        .get(TOOL_PAGE)
        .header("accept", "text/html,application/xhtml+xml,*/*;q=0.8")
        .send()
        .await
        .map_err(|_| ApiError::Upstream("could not reach toolzin".into()))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(ApiError::Upstream(format!(
            "toolzin tool page failed (HTTP {status})"
        )));
    }
    let html = resp
        .text()
        .await
        .map_err(|_| ApiError::Upstream("could not read the toolzin tool page".into()))?;
    let token = hex_value(&html, "name=\"token\" value=\"")
        .ok_or_else(|| ApiError::Upstream("toolzin page carried no request token".into()))?;
    let secret = hex_value(&html, "name=\"secret\" value=\"")
        .ok_or_else(|| ApiError::Upstream("toolzin page carried no request secret".into()))?;
    Ok((token, secret))
}

fn hex_value(html: &str, marker: &str) -> Option<String> {
    let start = html.find(marker)? + marker.len();
    let candidate = &html[start..(start + TOKEN_LEN).min(html.len())];
    (candidate.len() == TOKEN_LEN && candidate.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| candidate.to_string())
}

async fn post_form(
    http: &Client,
    token: &str,
    secret: &str,
    mode: &str,
    target: &str,
) -> ApiResult<String> {
    let form = [
        ("token", token),
        ("secret", secret),
        ("handle", "instagram"),
        ("mode", mode),
        ("g-recaptcha-response", "test"),
        ("url", target),
    ];
    let resp = http
        .post(ENDPOINT)
        .header("x-requested-with", "XMLHttpRequest")
        .header("origin", "https://toolzin.com")
        .header("referer", "https://toolzin.com/tools/instagram-downloader/")
        .form(&form)
        .send()
        .await
        .map_err(|_| ApiError::Upstream("toolzin request failed".into()))?;
    resp.text()
        .await
        .map_err(|_| ApiError::Upstream("could not read the toolzin response".into()))
}

/// Collect `/download?file=<base64>&name=…` links in document order. Scanning
/// `<a ` segments keeps the player's duplicate `<source src=…>` out.
fn links(html: &str) -> Vec<DlLink> {
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for seg in html.split("<a ") {
        let Some(encoded) = attr(seg, "href=\"/download?file=") else {
            continue;
        };
        // The base64 run ends at the `&name=` query part or the quote.
        let encoded = encoded
            .split("&name=")
            .next()
            .unwrap_or(&encoded)
            .split('"')
            .next()
            .unwrap_or(&encoded);
        let Some(url) = decode_file(encoded) else {
            continue;
        };
        if seen.contains(&url) {
            continue;
        }
        seen.push(url.clone());
        out.push(DlLink {
            class: attr(seg, "class=\"").unwrap_or_default(),
            url,
        });
    }
    out
}

/// Value of `marker="<value>"` — the run up to the closing quote.
fn attr(seg: &str, marker: &str) -> Option<String> {
    let start = seg.find(marker)? + marker.len();
    let end = seg[start..].find('"')? + start;
    Some(seg[start..end].to_string())
}

/// Toolzin encodes CDN URLs as base64 with `&`→`^$*` and `=`→`*$^` so the
/// values survive their query string and their JS.
fn decode_file(encoded: &str) -> Option<String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let raw = String::from_utf8(bytes).ok()?;
    Some(raw.replace("^$*", "&").replace("*$^", "="))
}

/// Turn the ordered link list into media items. An image link directly
/// followed by a video link is that video's thumbnail (stories, reels);
/// standalone images are items of their own (photos, carousels, avatars).
/// Audio-only links are dropped — our media shape is image|video.
fn media_items(l: &[DlLink]) -> Vec<MediaItem> {
    let mut out = Vec::new();
    let mut pending: Option<String> = None;
    for link in l {
        match link.kind() {
            "image" => {
                if let Some(prev) = pending.take() {
                    out.push(MediaItem {
                        kind: "image".into(),
                        url: prev,
                        thumbnail_url: None,
                        width: None,
                        height: None,
                    });
                }
                pending = Some(link.url.clone());
            }
            "video" => {
                out.push(MediaItem {
                    kind: "video".into(),
                    url: link.url.clone(),
                    thumbnail_url: pending.take(),
                    width: None,
                    height: None,
                });
            }
            _ => {}
        }
    }
    if let Some(url) = pending.take() {
        out.push(MediaItem {
            kind: "image".into(),
            url,
            thumbnail_url: None,
            width: None,
            height: None,
        });
    }
    out
}

/// Fetch a post/reel/video by shortcode. `modes` are tried in order — Toolzin's
/// modes look like UI hints but a mismatched one can return an empty result.
pub async fn post(engine: &Engine, shortcode: &str, modes: &[&str]) -> ApiResult<PostResponse> {
    let url = |mode: &str| {
        format!(
            "https://www.instagram.com/{}/{}/",
            if mode == "reel" { "reel" } else { "p" },
            shortcode
        )
    };
    let mut last_err = None;
    for mode in modes {
        let target = url(mode);
        match request(engine, mode, &target).await {
            Ok(html) => {
                let items = media_items(&links(&html));
                if items.is_empty() {
                    last_err = Some(ApiError::Upstream(
                        "toolzin returned no media for this post".into(),
                    ));
                    continue;
                }
                let kind = if items.len() > 1 {
                    "carousel".to_string()
                } else {
                    items[0].kind.clone()
                };
                return Ok(PostResponse {
                    shortcode: shortcode.to_string(),
                    kind,
                    caption: None,
                    author_username: None,
                    author_avatar: None,
                    items,
                });
            }
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| ApiError::Upstream("toolzin extraction failed".into())))
}

/// Stories for a username.
pub async fn stories(engine: &Engine, username: &str) -> ApiResult<StoryResponse> {
    let html = request_allow_empty(engine, "story", &format!("@{username}")).await?;
    let items = story_items(&links(&html));
    Ok(StoryResponse {
        username: username.to_string(),
        auth_configured: true,
        note: if items.is_empty() {
            Some("no active stories for this account right now".into())
        } else {
            None
        },
        items,
    })
}

fn story_items(l: &[DlLink]) -> Vec<StoryItem> {
    media_items(l)
        .into_iter()
        .enumerate()
        .map(|(i, m)| StoryItem {
            id: format!("t{i}"),
            kind: m.kind,
            url: m.url,
            thumbnail_url: m.thumbnail_url,
            width: m.width,
            height: m.height,
            taken_at: None,
            expires_at: None,
        })
        .collect()
}

/// One highlight album by its numeric id.
pub async fn highlight(engine: &Engine, highlight_id: &str) -> ApiResult<HighlightResponse> {
    let target = format!("https://www.instagram.com/stories/highlights/{highlight_id}/");
    let html = request(engine, "highlight", &target).await?;
    let items = story_items(&links(&html));
    if items.is_empty() {
        return Err(ApiError::NotFound(
            "highlight is unavailable — it may be empty, deleted, or private".into(),
        ));
    }
    Ok(HighlightResponse {
        id: highlight_id.to_string(),
        title: None,
        username: None,
        items,
    })
}

/// Profile picture (DP) for a username. Instagram serves profile pages to
/// anonymous datacenter IPs only as login redirects, so this is the fallback
/// that keeps the DP working there: `mode=dp` returns the "HD version" as a
/// download link with the 150px preview in a `loadImage(…)` script. Name,
/// bio, and counts are not available from this source — the caller's own
/// extractors fill them in when Instagram allows.
pub async fn profile_dp(engine: &Engine, username: &str) -> ApiResult<ProfileResponse> {
    let html = request(engine, "dp", &format!("@{username}")).await?;
    let hd = links(&html)
        .into_iter()
        .find(|l| l.kind() == "image")
        .map(|l| l.url);
    let Some(hd_url) = hd else {
        return Err(ApiError::NotFound(
            "toolzin returned no profile picture for this username".into(),
        ));
    };
    let preview = html.find("loadImage(\"").and_then(|i| {
        let from = i + "loadImage(\"".len();
        let stop = html[from..].find('"')? + from;
        Some(html[from..stop].to_string())
    });
    Ok(ProfileResponse {
        user_id: String::new(),
        username: username.to_string(),
        full_name: None,
        biography: None,
        profile_pic_url: preview.or_else(|| Some(hd_url.clone())),
        profile_pic_url_hd: Some(hd_url),
        is_private: false,
        is_verified: false,
        followers: None,
        following: None,
        posts: None,
    })
}

/// A user's highlight albums. `mode=highlight` with a bare `@username`/// returns one card per album: `data-id="highlight:<id>"`, a `loadImage("…")`
/// cover, and the title in a `<p>`.
pub async fn highlights(engine: &Engine, username: &str) -> ApiResult<HighlightsResponse> {
    let html = request_allow_empty(engine, "highlight", &format!("@{username}")).await?;
    let highlights = highlight_cards(&html);
    Ok(HighlightsResponse {
        username: username.to_string(),
        auth_configured: true,
        note: if highlights.is_empty() {
            Some("no highlights for this account".into())
        } else {
            None
        },
        highlights,
    })
}

/// One card per album from a highlight-list response.
fn highlight_cards(html: &str) -> Vec<HighlightSummary> {
    let mut out = Vec::new();
    for card in html.split("data-id=\"highlight:").skip(1) {
        // The card chunk starts with `<id>">` and runs to the next card.
        let Some(end) = card.find('"') else { continue };
        let id = &card[..end];
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let cover = card.find("loadImage(\"").and_then(|i| {
            let from = i + "loadImage(\"".len();
            let stop = card[from..].find('"')? + from;
            Some(card[from..stop].to_string())
        });
        let title = card
            .find("<p>")
            .and_then(|i| {
                let from = i + 3;
                let stop = card[from..].find("</p>")? + from;
                Some(card[from..stop].trim().to_string())
            })
            .filter(|t| !t.is_empty());
        out.push(HighlightSummary {
            id: id.to_string(),
            title: title.unwrap_or_default(),
            cover_url: cover,
            item_count: None,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(class: &str, url: &str) -> DlLink {
        DlLink {
            class: class.into(),
            url: url.into(),
        }
    }

    #[test]
    fn decodes_toolzin_url_escapes() {
        // "?"-separated query with `=` and `&` both escaped.
        let encoded = b64("https://cdn.example/v/img.jpg?_nc_cat=1&_nc_sid=58cdad");
        assert_eq!(
            decode_file(&encoded).as_deref(),
            Some("https://cdn.example/v/img.jpg?_nc_cat=1&_nc_sid=58cdad")
        );
    }

    #[test]
    fn extracts_links_in_order_and_skips_dupes() {
        let img = base64::engine::general_purpose::STANDARD.encode("https://cdn.x/story.jpg");
        let vid = b64("https://cdn.x/story.mp4");
        let html = format!(
            r#"<a class="btn-download dl-thumbnail btn" href="/download?file={img}&name=a.jpg">
            <a class="btn-primary btn" href="/download?file={vid}&name=v.mp4">
            <source src="/download?file={vid}" type="video/mp4">"#
        );
        let ls = links(&html);
        assert_eq!(ls.len(), 2, "dupe from <source> dropped");
        assert_eq!(ls[0].kind(), "image");
        assert_eq!(ls[1].kind(), "video");
        assert!(ls[0].class.contains("dl-thumbnail"));
    }

    pub(super) fn b64(s: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    #[test]
    fn pairs_thumbnail_with_following_video() {
        let ls = vec![
            link("", "https://cdn.x/story.jpg"),
            link("", "https://cdn.x/story.mp4"),
        ];
        let items = media_items(&ls);
        assert_eq!(items.len(), 1, "thumbnail is not its own item");
        assert_eq!(items[0].kind, "video");
        assert_eq!(items[0].url, "https://cdn.x/story.mp4");
        assert_eq!(
            items[0].thumbnail_url.as_deref(),
            Some("https://cdn.x/story.jpg")
        );
    }

    #[test]
    fn consecutive_images_stay_separate_items() {
        let ls = vec![
            link("", "https://cdn.x/1.jpg"),
            link("", "https://cdn.x/2.jpg"),
        ];
        let items = media_items(&ls);
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|i| i.kind == "image"));
    }

    #[test]
    fn audio_links_are_dropped() {
        let ls = vec![
            link("", "https://cdn.x/v.mp4"),
            link("dl-sound", "https://cdn.x/v.mp3"),
        ];
        assert_eq!(media_items(&ls).len(), 1);
    }

    #[test]
    fn parses_highlight_cards_from_list_response() {
        // Shape observed from mode=highlight with a username: per-card
        // data-id, a loadImage cover, and the title in a <p>.
        let html = "<div class=\"row\">\
<div data-id=\"highlight:18194686561332120\">\
<script>loadImage(\"https://cdn.x/cover.jpg?oh=00_AQ&oe=6B\", \"#post_container_1\");</script>\
<img class=\"post-image border\" src=\"\"></div><p>🎥🌟🍿</p>\
<button onClick=\"openHighlight('highlight:18194686561332120')\">Open Highlight</button>\
<div data-id=\"highlight:18612622252018257\"><script>loadImage(\"https://cdn.x/c2.jpg\", \"#post_container_2\");</script><img src=\"\"></div><p>close friends</p>";
        let cards = highlight_cards(html);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].id, "18194686561332120");
        assert_eq!(cards[0].title, "🎥🌟🍿");
        assert_eq!(
            cards[0].cover_url.as_deref(),
            Some("https://cdn.x/cover.jpg?oh=00_AQ&oe=6B")
        );
        assert_eq!(cards[1].title, "close friends");
        assert!(cards[1].cover_url.is_some());
    }

    #[test]
    fn reads_rate_limit_wait() {
        let html = "<p>You have reached the request limit.<br>Please wait 95 seconds before trying again.</p>";
        assert_eq!(wait_seconds(html), Some(95));
        assert!(matches!(classify(html, false), Outcome::RateLimited(95)));
    }

    #[test]
    fn reads_error_div() {
        assert_eq!(
            error_message("<div class=\"error\">Verification failed, please try again!</div>"),
            Some("Verification failed, please try again!".into())
        );
    }
}
