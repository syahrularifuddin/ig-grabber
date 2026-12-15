//! SaveClip-backed extraction engine (https://saveclip.app).
//!
//! SaveClip resolves Instagram media on its own infrastructure — no
//! `sessionid` of ours, no Instagram-facing traffic from this server. The
//! trade-offs are theirs to own: results arrive as HTML fragments, the
//! `k_token`/`k_exp` pair rotates on every tool-page load, and the download
//! buttons are JWT-wrapped proxies of the real CDN URLs.
//!
//! Flow per request: load the tool page to mint a `k_token`/`k_exp` pair,
//! POST the target to `/api/userverify` for a short-lived `cftoken`, then
//! POST everything to their `ajaxSearch` endpoint. The returned HTML holds
//! one `download-items` block per media file, each linking through
//! `dl.snapcdn.app?token=<JWT>`; the JWT payload carries the real
//! `cdninstagram.com`/`fbcdn.net` URL plus a filename.

use std::time::{Duration, Instant};

use base64::Engine as _;
use wreq::Client;

use crate::config::build_client;
use crate::error::{ApiError, ApiResult};
use crate::models::{
    HighlightResponse, MediaItem, PostResponse, ProfileResponse, StoryItem, StoryResponse,
};

/// One SaveClip-family site: the tool page that mints the per-load tokens,
/// the verification endpoint, and the origin used for the CORS headers.
#[derive(Clone, Copy)]
struct Site {
    name: &'static str,
    tool_page: &'static str,
    userverify: &'static str,
    origin: &'static str,
}

/// Primary engine — posts, stories, DPs, and most highlight albums.
const SAVECLIP: Site = Site {
    name: "saveclip",
    tool_page: "https://saveclip.app/en8/",
    userverify: "https://saveclip.app/api/userverify",
    origin: "https://saveclip.app",
};

/// Secondary engine from the same family. Its album resolver succeeds on
/// albums SaveClip returns empty for.
const SAVEINSTA: Site = Site {
    name: "saveinsta",
    tool_page: "https://saveinsta.to/en1/highlights",
    userverify: "https://saveinsta.to/api/userverify",
    origin: "https://saveinsta.to",
};

/// Floor between engine calls. SaveClip rate-limits per IP; pacing keeps
/// steady-state traffic from walking into the limit.
const PACE: Duration = Duration::from_secs(2);

/// Serializes engine calls and remembers when the last one finished, so a
/// burst of API requests queues instead of tripping the per-IP limit.
pub struct Engine {
    gate: tokio::sync::Mutex<Option<Instant>>,
    site: Site,
}

impl Engine {
    pub fn new() -> Self {
        Self::for_site(SAVECLIP)
    }

    /// SaveInsta's album resolver — same flow, different host.
    pub fn saveinsta() -> Self {
        Self::for_site(SAVEINSTA)
    }

    fn for_site(site: Site) -> Self {
        Self {
            gate: tokio::sync::Mutex::new(None),
            site,
        }
    }
}

/// One media file recovered from a `download-items` block.
struct SaveItem {
    kind: &'static str,
    url: String,
    thumbnail: Option<String>,
}

/// Run one SaveClip extraction: mint tokens, verify, POST, and retry once
/// when the site answers with its anti-bot script instead of media.
async fn request(engine: &Engine, target: &str) -> ApiResult<String> {
    request_inner(engine, target, false).await
}

/// Same, but a media-less success is fine (accounts with no active stories).
async fn request_allow_empty(engine: &Engine, target: &str) -> ApiResult<String> {
    request_inner(engine, target, true).await
}

async fn request_inner(engine: &Engine, target: &str, allow_empty: bool) -> ApiResult<String> {
    pace(engine).await;

    for attempt in 0..3 {
        // One client for the whole attempt: the cookie jar carries the
        // tool-page session across mint → userverify → search, and a stale
        // pair comes back as the anti-bot script.
        let http = build_client(None, None);
        let minted = mint(&http, engine.site).await?;
        let cftoken = userverify(&http, engine.site, target).await?;
        let html = search(&http, engine.site, &minted, &cftoken, target).await?;
        *engine.gate.lock().await = Some(Instant::now());

        match resolve(&html, allow_empty) {
            Outcome::Done(resolved) => return Ok(resolved),
            Outcome::Handshake if attempt < 2 => {
                tracing::debug!(
                    target,
                    site = engine.site.name,
                    "saveclip served its anti-bot script — re-minting"
                );
            }
            Outcome::Handshake => {
                return Err(ApiError::Upstream(format!(
                    "{} keeps serving its anti-bot challenge — try again shortly",
                    engine.site.name
                )))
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

#[derive(Debug)]
enum Outcome {
    /// Resolved HTML, ready for parsing.
    Done(String),
    /// The anti-bot challenge arrived instead of media — mint again.
    Handshake,
    Failed(String),
}

fn resolve(html: &str, allow_empty: bool) -> Outcome {
    if html.starts_with("var _0x") {
        // The media answer sometimes arrives packed inside a short JS
        // unpacker instead of as plain HTML: the script decodes to a small
        // `…innerHTML = "<ul class=…>"` snippet which the browser injects.
        // Unpack it here and resolve the extracted markup.
        let unpacked = match unpack_challenge(html) {
            Some(js) => js,
            None => return Outcome::Handshake,
        };
        return match inner_html(&unpacked) {
            Some(inner) => resolve(&inner, allow_empty),
            None => Outcome::Handshake,
        };
    }
    if !html.contains("download-items") {
        return if allow_empty {
            Outcome::Done(html.to_string())
        } else {
            Outcome::Failed("the media engine returned no media for this link".into())
        };
    }
    Outcome::Done(html.to_string())
}

/// Pull the `…innerHTML = "<markup>"` string out of the unpacked snippet,
/// with JS escapes resolved.
fn inner_html(js: &str) -> Option<String> {
    const MARKER: &str = "innerHTML = \"";
    let start = js.find(MARKER)? + MARKER.len();
    let mut out = String::new();
    let mut chars = js[start..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                escaped => out.push(escaped),
            },
            c => out.push(c),
        }
    }
    None
}

/// Unpack `eval(function(h,u,n,t,e,r){…}("payload",…,"alphabet",t,e,…))`.
///
/// The payload is one base-`e` number per character, written in the
/// alphabet `n` and separated by its `n[e]`-th character; each number minus
/// `t` is a char code, and the whole thing is percent-encoded afterwards.
/// Values of `u` and `r` are padding — the algorithm ignores them.
fn unpack_challenge(js: &str) -> Option<String> {
    let args = call_args(js)?;
    let payload = args.first()?.as_string()?;
    let n = args.get(2)?.as_string()?;
    let t = args.get(3)?.as_number()?;
    let base = args.get(4)?.as_number()? as usize;
    let sep = n.chars().nth(base)?; // n[e] — the separator character

    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ+/";
    // _0xe0c: alphabet.slice(0, base) are the digits of this base.
    let digit_value = |c: u8| -> Option<u32> {
        ALPHABET
            .iter()
            .take(base)
            .position(|d| *d == c)
            .map(|p| p as u32)
    };

    let mut out = String::new();
    for token in payload.split(sep) {
        if token.is_empty() {
            continue;
        }
        // Map each alphabet char to its index (n[j] → j), like the script's
        // sequential replace loop.
        let mut digits = String::new();
        'chars: for c in token.chars() {
            for (j, a) in n.chars().enumerate() {
                if a == c {
                    digits.push_str(&j.to_string());
                    continue 'chars;
                }
            }
            return None; // unknown alphabet char — not a SaveClip packer
        }
        let mut value = 0u32;
        for (pos, c) in digits.bytes().rev().enumerate() {
            value = value.checked_add(
                digit_value(c)?.checked_mul((base as u32).checked_pow(pos as u32)?)?,
            )?;
        }
        let code = value.checked_sub(t)?;
        if code == 0 {
            return None; // NUL inside a URI-encoded string never happens
        }
        out.push(char::from_u32(code)?);
    }
    Some(percent_decode(&out))
}

/// One argument of the packed call: a quoted string or a bare number.
enum Arg {
    Str(String),
    Num(u32),
}

impl Arg {
    fn as_string(&self) -> Option<&str> {
        match self {
            Arg::Str(s) => Some(s),
            _ => None,
        }
    }

    fn as_number(&self) -> Option<u32> {
        match self {
            Arg::Num(n) => Some(*n),
            _ => None,
        }
    }
}

/// Parse the argument list of the packer call: everything between the
/// `("` that follows the function body and the closing `))`.
fn call_args(js: &str) -> Option<Vec<Arg>> {
    let start = js.find("}(\"")? + 2;
    let mut args = Vec::new();
    let mut rest = &js[start..];
    loop {
        rest = rest.trim_start();
        if rest.starts_with('"') {
            let end = rest[1..].find('"')? + 1;
            args.push(Arg::Str(rest[1..end].to_string()));
            rest = &rest[end + 1..];
        } else {
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            if end == 0 {
                return None;
            }
            args.push(Arg::Num(rest[..end].parse().ok()?));
            rest = &rest[end..];
        }
        rest = rest.trim_start();
        if rest.starts_with(',') {
            rest = &rest[1..];
        } else if rest.starts_with(')') {
            return Some(args);
        } else {
            return None;
        }
    }
}

/// Values in the tool page are inlined as JS string constants.
fn quoted_value(html: &str, name: &str) -> Option<String> {
    let marker = format!("{name}=\"");
    let start = html.find(&marker)? + marker.len();
    let end = html[start..].find('"')? + start;
    Some(html[start..end].to_string())
}

/// GET the tool page and pull out the per-load token pair plus the search
/// endpoint (the host part rotates between deploys, e.g. `v3.`).
async fn mint(http: &Client, site: Site) -> ApiResult<Minted> {
    let resp = http
        .get(site.tool_page)
        .header("accept", "text/html,application/xhtml+xml,*/*;q=0.8")
        .send()
        .await
        .map_err(|_| ApiError::Upstream(format!("could not reach {}", site.name)))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(ApiError::Upstream(format!(
            "{} tool page failed (HTTP {status})",
            site.name
        )));
    }
    let html = resp
        .text()
        .await
        .map_err(|_| ApiError::Upstream(format!("could not read the {} tool page", site.name)))?;
    let endpoint = quoted_value(&html, "k_url_search").ok_or_else(|| {
        ApiError::Upstream(format!("{} page carried no search endpoint", site.name))
    })?;
    let k_exp = quoted_value(&html, "k_exp")
        .ok_or_else(|| ApiError::Upstream(format!("{} page carried no token expiry", site.name)))?;
    let k_token = quoted_value(&html, "k_token").ok_or_else(|| {
        ApiError::Upstream(format!("{} page carried no request token", site.name))
    })?;
    Ok(Minted {
        endpoint,
        k_exp,
        k_token,
    })
}

struct Minted {
    endpoint: String,
    k_exp: String,
    k_token: String,
}

/// Ask for a short-lived clearance token bound to the target URL.
async fn userverify(http: &Client, site: Site, target: &str) -> ApiResult<String> {
    let resp = http
        .post(site.userverify)
        .header("x-requested-with", "XMLHttpRequest")
        .header("origin", site.origin)
        .header("referer", site.tool_page)
        .form(&[("url", target)])
        .send()
        .await
        .map_err(|_| ApiError::Upstream(format!("{} verification failed", site.name)))?;
    let body: serde_json::Value = resp
        .text()
        .await
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .ok_or_else(|| {
            ApiError::Upstream(format!("could not read the {} verification", site.name))
        })?;
    body["token"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| ApiError::Upstream(format!("{} verification carried no token", site.name)))
}

/// POST the search: the response JSON carries the result HTML in `data`.
async fn search(
    http: &Client,
    site: Site,
    minted: &Minted,
    cftoken: &str,
    target: &str,
) -> ApiResult<String> {
    let form = [
        ("k_exp", minted.k_exp.as_str()),
        ("k_token", minted.k_token.as_str()),
        ("q", target),
        ("t", "media"),
        ("lang", "en"),
        ("v", "v2"),
        ("cftoken", cftoken),
        ("html", ""),
    ];
    let resp = http
        .post(minted.endpoint.as_str())
        .header("x-requested-with", "XMLHttpRequest")
        .header("origin", site.origin)
        .header("referer", site.tool_page)
        .form(&form)
        .send()
        .await
        .map_err(|_| ApiError::Upstream(format!("{} request failed", site.name)))?;
    let body: serde_json::Value = resp
        .text()
        .await
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .ok_or_else(|| ApiError::Upstream(format!("could not read the {} response", site.name)))?;
    if body["status"].as_str() != Some("ok") {
        let msg = body["mess"]
            .as_str()
            .map(strip_tags)
            .unwrap_or_else(|| format!("{} rejected the request", site.name));
        return Err(ApiError::Upstream(msg));
    }
    Ok(body["data"].as_str().unwrap_or_default().to_string())
}

/// Crude tag stripper for upstream messages — they arrive as small HTML
/// fragments (e.g. an error sentence with a link inside).
fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut depth = 0usize;
    for c in html.chars() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            c if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.trim().to_string()
}

/// Collect one entry per `download-items` block in document order.
fn items(html: &str) -> Vec<SaveItem> {
    let mut out = Vec::new();
    for chunk in html.split("class=\"download-items\"").skip(1) {
        let kind = if chunk.contains("icon-dlaudio") || chunk.contains("dl-sound") {
            "audio"
        } else if chunk.contains("icon-dlvideo") {
            "video"
        } else if chunk.contains("icon-dlimage") {
            "image"
        } else {
            continue;
        };
        let hrefs = abutton_hrefs(chunk);
        let (url, thumbnail) = match hrefs.len() {
            // Video items list the thumbnail button first, the media last.
            0 => continue,
            1 => match decode_proxy(&hrefs[0]) {
                Some(url) => (url, None),
                None => continue,
            },
            _ => match (
                decode_proxy(&hrefs[0]),
                decode_proxy(&hrefs[hrefs.len() - 1]),
            ) {
                (Some(thumb), Some(url)) => (url, Some(thumb)),
                _ => continue,
            },
        };
        out.push(SaveItem {
            kind,
            url,
            thumbnail,
        });
    }
    out
}

/// Hrefs of the download buttons (`a.abutton`) in one item chunk, in order.
/// The resolution `<option>`s carry their own snapcdn links and are skipped
/// because they lack the `abutton` class.
fn abutton_hrefs(chunk: &str) -> Vec<String> {
    let mut out = Vec::new();
    for seg in chunk.split("<a ") {
        let tag_end = seg.find('>').unwrap_or(seg.len());
        let tag = &seg[..tag_end];
        if !tag.contains("abutton") {
            continue;
        }
        let Some(h) = tag.find("href=\"") else {
            continue;
        };
        let from = h + "href=\"".len();
        let Some(end) = tag[from..].find('"') else {
            continue;
        };
        out.push(tag[from..from + end].to_string());
    }
    out
}

/// The download buttons point at `dl.snapcdn.app/…?token=<JWT>` — a signed
/// proxy. The JWT payload carries the real CDN URL; decode it without
/// verifying the signature (we only read the claim).
fn decode_proxy(href: &str) -> Option<String> {
    let i = href.find("token=")? + "token=".len();
    let raw = &href[i..href[i..]
        .find(['&', '"'])
        .map(|e| i + e)
        .unwrap_or(href.len())];
    let token = percent_decode(raw);
    let mut parts = token.split('.');
    parts.next()?; // header
    let payload = parts.next()?;
    let bytes = b64_decode(payload)?;
    let json: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    json["url"].as_str().map(str::to_string)
}

/// JWT segments are unpadded base64url, but some deploys hand out the
/// standard alphabet — accept both, with or without padding.
fn b64_decode(segment: &str) -> Option<Vec<u8>> {
    let trimmed = segment.trim_end_matches('=');
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(trimmed)
        .ok()
        .or_else(|| {
            base64::engine::general_purpose::STANDARD_NO_PAD
                .decode(trimmed)
                .ok()
        })
        .or_else(|| {
            let mut padded = trimmed.to_string();
            while !padded.len().is_multiple_of(4) {
                padded.push('=');
            }
            base64::engine::general_purpose::URL_SAFE
                .decode(padded.as_bytes())
                .ok()
                .or_else(|| {
                    base64::engine::general_purpose::STANDARD
                        .decode(padded.as_bytes())
                        .ok()
                })
        })
}

/// JWTs arrive percent-encoded inside the href (`%2B` for `+` and so on).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Turn the ordered item list into media items. Audio-only links are
/// dropped — our media shape is image|video.
fn media_items(list: &[SaveItem]) -> Vec<MediaItem> {
    list.iter()
        .filter(|i| i.kind != "audio")
        .map(|i| MediaItem {
            kind: i.kind.into(),
            url: i.url.clone(),
            thumbnail_url: i.thumbnail.clone(),
            width: None,
            height: None,
        })
        .collect()
}

/// Fetch a post/reel/video by shortcode. URLs are tried in order — a reel
/// shortcode only resolves under `/reel/`, everything else under `/p/`.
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
        match request(engine, &target).await {
            Ok(html) => {
                let found = items(&html);
                let list = media_items(&found);
                if list.is_empty() {
                    last_err = Some(ApiError::Upstream(
                        "saveclip returned no media for this post".into(),
                    ));
                    continue;
                }
                let kind = if list.len() > 1 {
                    "carousel".to_string()
                } else {
                    list[0].kind.clone()
                };
                return Ok(PostResponse {
                    shortcode: shortcode.to_string(),
                    kind,
                    caption: None,
                    author_username: None,
                    author_avatar: None,
                    items: list,
                });
            }
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| ApiError::Upstream("saveclip extraction failed".into())))
}

/// Stories for a username. SaveClip wants a story URL, not a bare handle —
/// the username form (`/stories/<user>/`) returns every active story.
pub async fn stories(engine: &Engine, username: &str) -> ApiResult<StoryResponse> {
    let html = request_allow_empty(
        engine,
        &format!("https://www.instagram.com/stories/{username}/"),
    )
    .await?;
    let list = items(&html);
    let items = story_items(&list);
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

fn story_items(list: &[SaveItem]) -> Vec<StoryItem> {
    list.iter()
        .filter(|i| i.kind != "audio")
        .enumerate()
        .map(|(i, m)| StoryItem {
            id: format!("s{i}"),
            kind: m.kind.into(),
            url: m.url.clone(),
            thumbnail_url: m.thumbnail.clone(),
            width: None,
            height: None,
            taken_at: None,
            expires_at: None,
        })
        .collect()
}

/// One highlight album by its numeric id.
pub async fn highlight(engine: &Engine, highlight_id: &str) -> ApiResult<HighlightResponse> {
    let target = format!("https://www.instagram.com/stories/highlights/{highlight_id}/");
    let html = request(engine, &target).await?;
    let list = items(&html);
    let items = story_items(&list);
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
/// that keeps the DP working there: the profile answer lists the avatar as
/// its first image item. Name, bio, and counts are not available from this
/// source — the caller's own extractors fill them in when Instagram allows.
pub async fn profile_dp(engine: &Engine, username: &str) -> ApiResult<ProfileResponse> {
    let html = request(engine, &format!("https://www.instagram.com/{username}/")).await?;
    let avatar = items(&html)
        .into_iter()
        .find(|i| i.kind == "image")
        .map(|i| i.url);
    let Some(avatar_url) = avatar else {
        return Err(ApiError::NotFound(
            "saveclip returned no profile picture for this username".into(),
        ));
    };
    Ok(ProfileResponse {
        user_id: String::new(),
        username: username.to_string(),
        full_name: None,
        biography: None,
        // SaveClip serves the HD avatar only; there is no small preview to
        // point at, so both fields carry the same URL.
        profile_pic_url: Some(avatar_url.clone()),
        profile_pic_url_hd: Some(avatar_url),
        is_private: false,
        is_verified: false,
        followers: None,
        following: None,
        posts: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(url: &str) -> String {
        // header.payload.signature, url-safe, no padding — as browsers see it.
        let enc = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
        format!(
            "{}.{}.sig",
            enc(r#"{"alg":"HS256"}"#),
            enc(&format!(r#"{{"url":"{url}","filename":"f.jpg"}}"#))
        )
    }

    fn proxy(url: &str) -> String {
        format!("https://dl.snapcdn.app/saveinsta?token={}", jwt(url))
    }

    fn item_html(kind: &str, main: &str, thumb: Option<&str>) -> String {
        let mut s = format!(
            r#"<div class="download-items"><div class="download-items__thumb"><img src="https://i.snapcdn.app/photo/xx" alt="SaveClip"><span class="format-icon"><i class="icon {kind}"></i></span></div>"#
        );
        if let Some(t) = thumb {
            s.push_str(&format!(
                r#"<div class="download-items__btn dl-thumb"><a class="abutton is-success is-fullwidth" href="{}"><span>Thumbnail</span></a></div>"#,
                proxy(t)
            ));
        }
        s.push_str(&format!(
            r#"<div class="download-items__btn"><a class="abutton is-success is-fullwidth" href="{}"><span>Download</span></a></div></div>"#,
            proxy(main)
        ));
        s
    }

    #[test]
    fn decodes_proxy_jwt_to_cdn_url() {
        let href = format!(
            "https://dl.snapcdn.app/saveinsta?token={}&expires=1",
            jwt("https://instagram.fhan5-2.fna.fbcdn.net/v/t51.82787-19/img.jpg?_nc_cat=1&ccb=7-5")
        );
        assert_eq!(
            decode_proxy(&href).as_deref(),
            Some(
                "https://instagram.fhan5-2.fna.fbcdn.net/v/t51.82787-19/img.jpg?_nc_cat=1&ccb=7-5"
            )
        );
    }

    #[test]
    fn percent_decode_resolves_escapes() {
        assert_eq!(percent_decode("ab%2Dcd"), "ab-cd");
        assert_eq!(percent_decode("plain123"), "plain123");
    }

    #[test]
    fn parses_video_item_with_thumbnail_button() {
        let html = format!(
            "<ul class=\"download-box\"><li><div class=\"download-items\">{}</div></li></ul>",
            item_html(
                "icon icon-dlvideo",
                "https://cdn.x/s.mp4",
                Some("https://cdn.x/s.jpg")
            )
        );
        let list = items(&html);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].kind, "video");
        assert_eq!(list[0].url, "https://cdn.x/s.mp4");
        assert_eq!(list[0].thumbnail.as_deref(), Some("https://cdn.x/s.jpg"));
    }

    #[test]
    fn parses_image_item_and_skips_resolution_options() {
        // Photo items carry a resolution <select> whose options also link
        // through snapcdn — only the abutton counts.
        let select = r#"<div class="photo-option"><select class="minimal" onchange="getPhotoLink('1', this)">"#.to_string()
            + &format!("<option value=\"{}\">584x584</option>", proxy("https://cdn.x/small.jpg"))
            + "</select></div>";
        let html = format!(
            "<ul class=\"download-box\"><li><div class=\"download-items\">{}{}</div></li></ul>",
            select,
            item_html("icon icon-dlimage", "https://cdn.x/full.jpg", None)
        );
        let list = items(&html);
        assert_eq!(list.len(), 1, "select options are not items");
        assert_eq!(list[0].kind, "image");
        assert_eq!(list[0].url, "https://cdn.x/full.jpg");
        assert!(list[0].thumbnail.is_none());
    }

    #[test]
    fn audio_items_are_dropped() {
        let audio = item_html("icon icon-dlaudio", "https://cdn.x/a.mp3", None);
        let video = item_html(
            "icon icon-dlvideo",
            "https://cdn.x/v.mp4",
            Some("https://cdn.x/v.jpg"),
        );
        let html = format!(
            "<ul class=\"download-box\"><li><div class=\"download-items\">{audio}</div></li><li><div class=\"download-items\">{video}</div></li></ul>"
        );
        let list = media_items(&items(&html));
        assert_eq!(list.len(), 1, "audio dropped");
        assert_eq!(list[0].kind, "video");
    }

    #[test]
    fn unpacks_the_challenge_script() {
        // A hand-packed one-character payload: "A" is char 65, +t(1) = 66 =
        // binary 1000010 → "baaaaba" in the "abcdefghi" alphabet (a=0, b=1).
        let js = r#"var _0xc0e=["","split","0123456789abcdef"];
eval(function(h,u,n,t,e,r){r="";for(;;){}}("baaaaba",1,"abcdefghi",1,2,1))"#;
        assert_eq!(unpack_challenge(js).as_deref(), Some("A"));

        // Two characters packed together: "A " → 65,32 → +1 → 66,33 →
        // binary 1000010, 100001 → "baaaaba", "baaaab", joined by the
        // separator 'c' (n[2]).
        let js2 = r#"eval(function(h,u,n,t,e,r){}("baaaabacbaaaab",1,"abcdefghi",1,2,1))"#;
        assert_eq!(unpack_challenge(js2).as_deref(), Some("A "));
    }

    #[test]
    fn extracts_escaped_inner_html() {
        let js = concat!(
            "if (x){\n",
            "if (window.location.hostname === 'saveclip.app'){\n",
            r#"document.getElementById("search-result").innerHTML = "<ul class=\"download-box\"><li></li></ul>"}"#,
        );
        assert_eq!(
            inner_html(js).as_deref(),
            Some(r#"<ul class="download-box"><li></li></ul>"#)
        );
    }

    /// Inverse of `unpack_challenge` (with the alphabet and t/base the site
    /// uses), to exercise the classify path end-to-end.
    fn pack(html: &str) -> String {
        let mut payload = String::new();
        for c in html.chars() {
            let mut v = c as u32 + 1;
            let mut digits = String::new();
            while v > 0 {
                digits.insert(0, if v % 2 == 1 { 'b' } else { 'a' });
                v /= 2;
            }
            payload.push_str(&digits);
            payload.push('c');
        }
        let payload = payload.trim_end_matches('c');
        format!(
            r#"var _0xc0e=["","split"];eval(function(h,u,n,t,e,r){{}}("{}",1,"abcdefghi",1,2,1))"#,
            payload
        )
    }

    #[test]
    fn packed_challenge_round_trips_to_items() {
        let html = r#"<ul class="download-box"><li><div class="download-items"></div></li></ul>"#;
        // The site packs the assignment snippet, not the bare markup.
        let snippet = format!(
            "if(window.location.hostname==='saveclip.app'){{document.getElementById(\"search-result\").innerHTML = \"{}\"}}",
            html.replace('"', "\\\"")
        );
        match resolve(&pack(&snippet), false) {
            Outcome::Done(resolved) => assert_eq!(resolved, html),
            other => panic!("expected Done, got {other:?}"),
        }
    }

    #[test]
    fn classify_paths() {
        assert!(matches!(
            resolve("var _0xc0e=[garbage-not-a-packer", false),
            Outcome::Handshake
        ));
        assert!(matches!(
            resolve(
                "<ul class=\"download-box\"><div class=\"download-items\">x</div>",
                false
            ),
            Outcome::Done(_)
        ));
        assert!(matches!(
            resolve("<p>nothing here</p>", false),
            Outcome::Failed(_)
        ));
        assert!(matches!(
            resolve("<p>nothing here</p>", true),
            Outcome::Done(_)
        ));
    }

    #[test]
    fn strips_tags_from_messages() {
        assert_eq!(
            strip_tags(
                r#"Error: Video is private. Please use the tool <a href="x"><b>Private</b></a>."#
            ),
            "Error: Video is private. Please use the tool Private."
        );
    }

    #[test]
    fn reads_inlined_constants() {
        let html = r#"var k_url_search="https://v3.saveclip.app/api/ajaxSearch",k_prefix_name="SaveClip.app",k_exp="1796877046",k_token="abc123""#;
        assert_eq!(
            quoted_value(html, "k_url_search").as_deref(),
            Some("https://v3.saveclip.app/api/ajaxSearch")
        );
        assert_eq!(quoted_value(html, "k_exp").as_deref(), Some("1796877046"));
        assert_eq!(quoted_value(html, "k_token").as_deref(), Some("abc123"));
        assert_eq!(quoted_value(html, "k_missing"), None);
    }

    #[test]
    fn decodes_unpadded_jwt_with_url_safe_chars() {
        // Payload length not a multiple of 4 and carrying URL-safe `_`.
        let payload = r#"{"url":"https://cdn.example/a?b=1&c=2","filename":"f.mp4"}"#;
        let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
        assert_ne!(enc.len() % 4, 0);
        assert!(enc.contains('_'));
        let token = format!("hdr.{enc}.sig");
        let href = format!("https://dl.snapcdn.app/saveinsta?token={token}&x=1");
        assert_eq!(
            decode_proxy(&href).as_deref(),
            Some("https://cdn.example/a?b=1&c=2")
        );
    }
}
