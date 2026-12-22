use serde_json::Value;
use wreq_util::Emulation;

use crate::config::{build_client_with_emulation, AppState, APP_UA};
use crate::error::{ApiError, ApiResult};
use crate::models::{MediaItem, PostResponse, ResolvedShare};

use super::util::{
    best_candidate, extract_json_object, find_json_string, meta_content, shortcode_to_pk,
    valid_shortcode,
};

/// doc_id values for Instagram's PostPage GraphQL query (they rotate; try several).
const DOC_IDS: &[&str] = &["8845758582119845", "9510064595728286"];
const LSD: &str = "AVqbxe3J_YA";

/// Extract a post/reel by shortcode. Strategy order:
/// embed page with session cookie (works for feed posts) -> session media-info
/// API -> anonymous GraphQL -> anonymous embed -> og: meta tags.
pub async fn fetch_post(state: &AppState, shortcode: &str) -> ApiResult<PostResponse> {
    if !valid_shortcode(shortcode) {
        return Err(ApiError::BadRequest("invalid post shortcode".into()));
    }

    let s = state.session.read().expect("session lock poisoned").clone();
    if s.session_id.is_some() {
        state.pace_authed().await;
    }
    // Embed pages serve full media data to logged-in sessions (feed posts
    // included) — the most reliable post path when a session exists.
    if s.session_id.is_some() {
        if let Some(post) = try_embed(&s.authed_http, shortcode).await {
            return Ok(post);
        }
    }
    // The media-info endpoint soft-blocks (302 redirect loop) the Android-app
    // profile but accepts the browser profile with the same cookie, so prefer
    // authed_http; fall back to app_http if Instagram changes its mind.
    let clients: [Option<&wreq::Client>; 2] = [
        s.session_id.as_ref().map(|_| &s.authed_http),
        s.session_id.as_ref().map(|_| &s.app_http),
    ];
    for client in clients.into_iter().flatten() {
        match try_media_info(state, client, shortcode).await {
            Ok(post) => return Ok(post),
            Err(err) => tracing::debug!("media-info strategy failed: {err:?}"),
        }
    }
    if let Some(media) = try_graphql(&state.http, shortcode).await {
        if let Ok(post) = media_to_post(shortcode, &media) {
            return Ok(post);
        }
    }
    if let Some(post) = try_embed(&state.http, shortcode).await {
        return Ok(post);
    }
    if let Some(post) = try_og(&state.http, shortcode).await {
        return Ok(post);
    }

    Err(ApiError::Upstream(
        "could not extract this post — Instagram requires a logged-in session (set IG_SESSIONID) or the post is private/deleted"
            .into(),
    ))
}

/// The app's own media-info API — needs a valid sessionid cookie but returns
/// everything: video versions, thumbnails, carousels, captions.
async fn try_media_info(
    state: &AppState,
    http: &wreq::Client,
    shortcode: &str,
) -> ApiResult<PostResponse> {
    let pk = shortcode_to_pk(shortcode)
        .ok_or_else(|| ApiError::BadRequest("invalid post shortcode".into()))?;
    // i.instagram.com only: the www host redirect-loops on this endpoint.
    let url = format!("https://i.instagram.com/api/v1/media/{pk}/info/");

    let resp = http.get(&url).send().await?;
    let status = resp.status().as_u16();
    // Instagram may have rolled the sessionid — adopt it before consuming.
    state.capture_session_roll(resp.headers());
    let text = resp.text().await?;

    if status == 302 || (401..=403).contains(&status) {
        return Err(ApiError::Unauthorized(
            "Instagram rejected the session cookie — it may be expired or invalid".into(),
        ));
    }
    if !(200..300).contains(&status) {
        return Err(ApiError::Upstream(format!(
            "media info failed (HTTP {status})"
        )));
    }
    let v: Value = serde_json::from_str(&text)
        .map_err(|_| ApiError::Upstream("non-JSON media info response".into()))?;

    let item = &v["items"][0];
    if item.is_null() {
        return Err(ApiError::Upstream(
            "media info response had no items".into(),
        ));
    }

    let mut items = Vec::new();
    if let Some(children) = item["carousel_media"].as_array() {
        for child in children {
            if let Some(mi) = media_item_from_api(child) {
                items.push(mi);
            }
        }
    }
    if items.is_empty() {
        if let Some(mi) = media_item_from_api(item) {
            items.push(mi);
        }
    }
    if items.is_empty() {
        return Err(ApiError::Upstream(
            "media info contained no downloadable media".into(),
        ));
    }

    Ok(PostResponse {
        shortcode: shortcode.to_string(),
        kind: kind_of(&items),
        caption: item["caption"]["text"].as_str().map(str::to_string),
        author_username: item["user"]["username"].as_str().map(str::to_string),
        author_avatar: item["user"]["profile_pic_url"].as_str().map(str::to_string),
        items,
    })
}

/// Map an app-API media node (image_versions2 / video_versions) into our MediaItem.
fn media_item_from_api(node: &Value) -> Option<MediaItem> {
    let media_type = node["media_type"].as_i64().unwrap_or(1);
    let image = best_candidate(&node["image_versions2"]["candidates"]);
    let video = best_candidate(&node["video_versions"]);

    let (kind, url, thumbnail_url, width, height) = if media_type == 2 {
        let (u, w, h) = video.or(image.clone())?;
        ("video", u, image.map(|(tu, _, _)| tu), w, h)
    } else {
        let (u, w, h) = image?;
        ("image", u, None, w, h)
    };

    Some(MediaItem {
        kind: kind.into(),
        url,
        thumbnail_url,
        width,
        height,
    })
}

async fn try_graphql(http: &wreq::Client, shortcode: &str) -> Option<Value> {
    let variables = format!(r#"{{"shortcode":"{shortcode}"}}"#);
    for &doc_id in DOC_IDS {
        let params = [
            ("variables", variables.as_str()),
            ("doc_id", doc_id),
            ("lsd", LSD),
        ];
        let resp = http
            .post("https://www.instagram.com/api/graphql")
            .header("x-fb-lsd", LSD)
            .header(
                "referer",
                format!("https://www.instagram.com/p/{shortcode}/"),
            )
            .form(&params)
            .send()
            .await
            .ok()?;
        let text = resp.text().await.ok()?;
        let v: Value = serde_json::from_str(&text).ok()?;
        let media = &v["data"]["xdt_shortcode_media"];
        if !media.is_null() {
            return Some(media.clone());
        }
    }
    None
}

fn media_to_post(shortcode: &str, media: &Value) -> ApiResult<PostResponse> {
    let mut items = Vec::new();
    if let Some(edges) = media["edge_sidecar_to_children"]["edges"].as_array() {
        for edge in edges {
            if let Some(item) = media_item_from_raw(&edge["node"]) {
                items.push(item);
            }
        }
    }
    if items.is_empty() {
        if let Some(item) = media_item_from_raw(media) {
            items.push(item);
        }
    }
    if items.is_empty() {
        return Err(ApiError::Upstream("post has no downloadable media".into()));
    }

    Ok(PostResponse {
        shortcode: shortcode.to_string(),
        kind: kind_of(&items),
        caption: media["edge_media_to_caption"]["edges"][0]["node"]["text"]
            .as_str()
            .map(str::to_string),
        author_username: media["owner"]["username"].as_str().map(str::to_string),
        author_avatar: media["owner"]["profile_pic_url"]
            .as_str()
            .map(str::to_string),
        items,
    })
}

/// Map a raw media node (GraphQL child or embed JSON) into our MediaItem.
fn media_item_from_raw(node: &Value) -> Option<MediaItem> {
    let video_url = node["video_url"].as_str().map(str::to_string);
    let image_url = node["display_url"]
        .as_str()
        .map(str::to_string)
        .or_else(|| best_candidate(&node["image_versions2"]["candidates"]).map(|(u, _, _)| u));
    let is_video = node["is_video"].as_bool().unwrap_or(false) || video_url.is_some();

    let (kind, url, thumbnail_url) = if is_video {
        (
            "video",
            video_url?,
            image_url.or_else(|| node["thumbnail_src"].as_str().map(str::to_string)),
        )
    } else {
        ("image", image_url?, None)
    };

    Some(MediaItem {
        kind: kind.into(),
        url,
        thumbnail_url,
        width: node["dimensions"]["width"].as_u64().map(|v| v as u32),
        height: node["dimensions"]["height"].as_u64().map(|v| v as u32),
    })
}

fn kind_of(items: &[MediaItem]) -> String {
    if items.len() > 1 {
        "carousel".into()
    } else {
        items[0].kind.clone()
    }
}

async fn try_embed(http: &wreq::Client, shortcode: &str) -> Option<PostResponse> {
    let urls = [
        format!("https://www.instagram.com/p/{shortcode}/embed/captioned/"),
        format!("https://www.instagram.com/reel/{shortcode}/embed/captioned/"),
    ];
    for url in urls {
        let Ok(resp) = http
            .get(&url)
            .header("referer", "https://www.instagram.com/")
            .send()
            .await
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(html) = resp.text().await else {
            continue;
        };
        if let Some(post) = parse_embed(&html, shortcode) {
            return Some(post);
        }
    }
    None
}

fn parse_embed(html: &str, shortcode: &str) -> Option<PostResponse> {
    // Current embed shape: the GraphQL media node (carousel children included)
    // serialized as a JSON string under `contextJSON`.
    if let Some(ctx) = find_json_string(html, "contextJSON") {
        if let Ok(v) = serde_json::from_str::<Value>(&ctx) {
            if let Ok(post) = media_to_post(shortcode, &v["gql_data"]["shortcode_media"]) {
                return Some(post);
            }
        }
    }

    // Older shape: the full JSON payload embedded in the page.
    if let Some(raw) = extract_json_object(html, "window.__additionalDataLoaded('extra',") {
        if let Ok(v) = serde_json::from_str::<Value>(raw) {
            let item = &v["items"][0];
            if !item.is_null() {
                let mut items = Vec::new();
                if let Some(children) = item["carousel_media"].as_array() {
                    for child in children {
                        if let Some(mi) = media_item_from_raw(child) {
                            items.push(mi);
                        }
                    }
                } else if let Some(mi) = media_item_from_raw(item) {
                    items.push(mi);
                }
                if !items.is_empty() {
                    return Some(PostResponse {
                        shortcode: shortcode.to_string(),
                        kind: kind_of(&items),
                        caption: item["caption"].as_str().map(str::to_string).or_else(|| {
                            item["edge_media_to_caption"]["edges"][0]["node"]["text"]
                                .as_str()
                                .map(str::to_string)
                        }),
                        author_username: item["user"]["username"].as_str().map(str::to_string),
                        author_avatar: item["user"]["profile_pic_url"].as_str().map(str::to_string),
                        items,
                    });
                }
            }
        }
    }

    // Fallback: scrape the escaped keys directly out of the HTML.
    let video_url = find_json_string(html, "video_url");
    let display_url = find_json_string(html, "display_url");
    let (kind, url, thumbnail_url) = match (video_url, display_url) {
        (Some(v), d) => ("video", v, d),
        (None, Some(i)) => ("image", i, None),
        (None, None) => return None,
    };
    Some(PostResponse {
        shortcode: shortcode.to_string(),
        kind: kind.into(),
        caption: None,
        author_username: find_json_string(html, "username"),
        author_avatar: None,
        items: vec![MediaItem {
            kind: kind.into(),
            url,
            thumbnail_url,
            width: None,
            height: None,
        }],
    })
}

/// Last resort: og: meta tags on the canonical post page.
async fn try_og(http: &wreq::Client, shortcode: &str) -> Option<PostResponse> {
    let resp =
        super::util::as_navigation(http.get(format!("https://www.instagram.com/p/{shortcode}/")))
            .send()
            .await
            .ok()?;
    let html = resp.text().await.ok()?;

    let video = meta_content(&html, "og:video");
    let image = meta_content(&html, "og:image");
    let (kind, url, thumbnail_url) = match (video, image.clone()) {
        (Some(v), _) => ("video", v, image),
        (None, Some(i)) => ("image", i, None),
        (None, None) => return None,
    };
    Some(PostResponse {
        shortcode: shortcode.to_string(),
        kind: kind.into(),
        caption: None,
        author_username: None,
        author_avatar: None,
        items: vec![MediaItem {
            kind: kind.into(),
            url,
            thumbnail_url,
            width: None,
            height: None,
        }],
    })
}

/// Resolve an `instagram.com/share/<code>` link to its canonical post URL.
/// Share-sheet short URLs are login-walled for browser profiles, but the
/// Android-app profile gets a 302 straight to the real post.
pub async fn resolve_share(raw_url: &str) -> ApiResult<ResolvedShare> {
    let parsed =
        url::Url::parse(raw_url).map_err(|_| ApiError::BadRequest("invalid URL".into()))?;
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    // Only accept Instagram share links — this never becomes a general
    // redirect fetcher.
    if !(host == "instagram.com" || host == "www.instagram.com")
        || !parsed.path().starts_with("/share/")
    {
        return Err(ApiError::BadRequest(
            "only instagram.com/share/… links can be resolved".into(),
        ));
    }

    let client = build_client_with_emulation(Emulation::OkHttp3_13, Some(APP_UA), None);
    let resp = client
        .get(parsed.as_str())
        .redirect(wreq::redirect::Policy::none())
        .send()
        .await?;
    let status = resp.status().as_u16();
    let Some(location) = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
    else {
        return Err(ApiError::Upstream(format!(
            "share link did not redirect (HTTP {status}) — Instagram served the login shell"
        )));
    };

    let target = parse_share_redirect(&location).ok_or_else(|| {
        ApiError::Upstream(format!(
            "share link resolved to an unsupported page ({location})"
        ))
    })?;
    Ok(ResolvedShare {
        url: format!("https://www.instagram.com/{}/{}", target.0, target.1),
    })
}

/// Extract `(segment, shortcode)` from a share redirect target. Returns the
/// canonical Instagram path segment (`p`, `tv`, or `reel`) — callers rebuild
/// the URL instead of trusting the raw Location header.
fn parse_share_redirect(location: &str) -> Option<(&'static str, String)> {
    let path = url::Url::parse(location)
        .map(|u| u.path().to_string())
        .or_else(|_| {
            // Relative Location values happen; treat them as a path.
            url::Url::parse(&format!("https://www.instagram.com{location}"))
                .map(|u| u.path().to_string())
        })
        .ok()?;
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let (segment, shortcode) = match parts.as_slice() {
        ["p", code, ..] | ["tv", code, ..] => ("p", *code),
        ["reel", code, ..] | ["reels", code, ..] => ("reel", *code),
        _ => return None,
    };
    valid_shortcode(shortcode).then(|| (segment, shortcode.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_carousel_from_embed_context_json() {
        // Embed pages now carry the media node as a JSON *string* inside a
        // JSON payload — so the keys appear as \"video_url\" in the HTML.
        let node = |video: bool, n: u32| {
            let mut v = serde_json::json!({
                "is_video": video,
                "display_url": format!("https://cdn.x/{n}.jpg"),
                "dimensions": {"width": 720, "height": 900}
            });
            if video {
                v["video_url"] = format!("https://cdn.x/{n}.mp4").into();
            }
            serde_json::json!({ "node": v })
        };
        let ctx = serde_json::json!({
            "context": {"type": "GraphSidecar"},
            "gql_data": {"shortcode_media": {
                "__typename": "GraphSidecar",
                "display_url": "https://cdn.x/cover.jpg",
                "owner": {"username": "someone"},
                "edge_sidecar_to_children": {"edges": [node(true, 1), node(false, 2), node(false, 3)]}
            }}
        })
        .to_string();
        let html = format!(
            "<script>{}</script>",
            serde_json::json!({ "isSidecar": true, "contextJSON": ctx })
        );

        let post = parse_embed(&html, "Dg7pdLgkm2r").expect("embed parsed");
        assert_eq!(post.kind, "carousel");
        let kinds: Vec<&str> = post.items.iter().map(|i| i.kind.as_str()).collect();
        assert_eq!(kinds, ["video", "image", "image"]);
        assert_eq!(post.items[0].url, "https://cdn.x/1.mp4");
        assert_eq!(
            post.items[0].thumbnail_url.as_deref(),
            Some("https://cdn.x/1.jpg")
        );
        assert_eq!(post.author_username.as_deref(), Some("someone"));
    }

    #[test]
    fn parses_share_redirect_targets() {
        // Observed Location for a carousel share link (img_index dropped).
        let (seg, code) = parse_share_redirect(
            "https://www.instagram.com/p/DgKMQzJE9db/?img_index=12&jplx=MWFlMW0yaDBiOG1mOQ%3D%3D",
        )
        .expect("absolute target");
        assert_eq!(seg, "p");
        assert_eq!(code, "DgKMQzJE9db");

        assert_eq!(
            parse_share_redirect("/p/AbCdEfG_1/").map(|(s, c)| (s.to_string(), c)),
            Some(("p".to_string(), "AbCdEfG_1".to_string())),
            "relative target"
        );
        assert_eq!(
            parse_share_redirect("https://www.instagram.com/reel/ReEl123/").map(|(s, _)| s),
            Some("reel")
        );
        assert_eq!(
            parse_share_redirect("https://www.instagram.com/accounts/login/"),
            None,
            "a login redirect is not a post"
        );
        // A foreign-host Location can't leak: the caller rebuilds the URL
        // canonically on instagram.com from the parsed segment + shortcode.
    }
}
