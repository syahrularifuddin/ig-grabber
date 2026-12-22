"use client";

import { useEffect, useRef, useState } from "react";
import {
  addUnfollower,
  apiGet,
  downloadUrl,
  fmtCount,
  getExportComparison,
  listUnfollowers,
  parseUrl,
  proxyImg,
  removeUnfollower,
  sanitizeName,
  updateSession,
  uploadExport,
  SHORTCODE_RE,
  USERNAME_RE,
  type ExportComparison,
  type ExportDiff,
  type ExportName,
  type HighlightResponse,
  type HighlightSummary,
  type HighlightsResponse,
  type MediaItem,
  type NonFollowersResponse,
  type PostResponse,
  type ProfileResponse,
  type SessionStatus,
  type StoryItem,
  type StoryResponse,
  type UnfollowersResponse,
} from "@/lib/api";

type Tab =
  | "reels"
  | "photos"
  | "profile"
  | "story"
  | "highlights"
  | "nonfollowers"
  | "unfollowers";

const TABS: { id: Tab; label: string; icon: React.ReactNode }[] = [
  { id: "reels", label: "Reels", icon: <IconClapperboard /> },
  { id: "photos", label: "Photos", icon: <IconImage /> },
  { id: "profile", label: "Profile Picture", icon: <IconUser /> },
  { id: "story", label: "Story", icon: <IconClock /> },
  { id: "highlights", label: "Highlights", icon: <IconBookmark /> },
  { id: "nonfollowers", label: "Not Following Back", icon: <IconUserX /> },
  { id: "unfollowers", label: "Unfollowers", icon: <IconTrendingDown /> },
];

const PLACEHOLDERS: Record<Tab, string> = {
  reels: "Paste a reel URL (instagram.com/reel/…) or shortcode",
  photos: "Paste a photo URL (instagram.com/p/…) or shortcode",
  profile: "Enter a username or profile URL (e.g. nasa)",
  story: "Enter a username to fetch their active stories",
  highlights: "Enter a username or paste a highlight URL (instagram.com/stories/highlights/…)",
  nonfollowers: "Enter a username to see who they follow that doesn't follow back",
  unfollowers: "Enter a username to watch their public follower count",
};

const LOOKUP_TOKEN_KEY = "ig-lookup-token";

const POST_HINT: Record<"reels" | "photos", string> = {
  reels: "Paste a reel URL (instagram.com/reel/…) or a shortcode.",
  photos: "Paste a photo URL (instagram.com/p/…) or a shortcode.",
};

const KIND_LABEL: Record<string, string> = {
  image: "Photo",
  video: "Reel",
  carousel: "Carousel",
};

export default function Home() {
  const [tab, setTab] = useState<Tab>("reels");
  const [input, setInput] = useState("");
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [post, setPost] = useState<PostResponse | null>(null);
  const [profile, setProfile] = useState<ProfileResponse | null>(null);
  const [story, setStory] = useState<StoryResponse | null>(null);
  const [highlights, setHighlights] = useState<HighlightsResponse | null>(null);
  const [highlight, setHighlight] = useState<HighlightResponse | null>(null);
  const [nonFollowers, setNonFollowers] = useState<NonFollowersResponse | null>(null);
  const [watched, setWatched] = useState<UnfollowersResponse | null>(null);
  const [exports, setExports] = useState<ExportComparison | null>(null);
  const [uploading, setUploading] = useState(false);
  const uploadRef = useRef<HTMLInputElement>(null);
  const [lookupToken, setLookupToken] = useState("");
  const [session, setSession] = useState<SessionStatus | null>(null);
  const [sessionPanel, setSessionPanel] = useState(false);
  const [sidInput, setSidInput] = useState("");
  const [sidSaving, setSidSaving] = useState(false);
  const [sidMsg, setSidMsg] = useState<string | null>(null);
  // Mirror of lookupToken for effects that must not re-run on every keystroke.
  const lookupTokenRef = useRef(lookupToken);
  lookupTokenRef.current = lookupToken;

  // Remembered per browser; storage can be unavailable (private mode).
  useEffect(() => {
    try {
      setLookupToken(localStorage.getItem(LOOKUP_TOKEN_KEY) ?? "");
    } catch {
      // ignore
    }
  }, []);

  function saveLookupToken(v: string) {
    setLookupToken(v);
    try {
      localStorage.setItem(LOOKUP_TOKEN_KEY, v);
    } catch {
      // ignore
    }
  }

  useEffect(() => {
    apiGet<SessionStatus>("/api/session")
      .then(setSession)
      .catch(() => setSession(null));
  }, []);

  // Watchlist lives in the backend — load it when the tab is opened, and
  // reload (debounced) once the token settles: typing must not fire a request
  // per keystroke, but a token entered after the tab was opened must refresh
  // the view.
  useEffect(() => {
    if (tab !== "unfollowers") return;
    const timer = setTimeout(() => {
      // Errors are surfaced, not swallowed: a wrong token or a disabled
      // LOOKUP_TOKEN must not look like an empty watchlist.
      listUnfollowers(lookupTokenRef.current.trim())
        .then(setWatched)
        .catch((e) => {
          setWatched({ watched: [] });
          setError(e instanceof Error ? e.message : String(e));
        });
      getExportComparison(lookupTokenRef.current.trim())
        .then(setExports)
        .catch((e) => {
          setExports(null);
          setError(e instanceof Error ? e.message : String(e));
        });
    }, 600);
    return () => clearTimeout(timer);
  }, [tab, lookupToken]);

  async function uploadExportFile(file: File) {
    setError(null);
    setUploading(true);
    try {
      setExports(await uploadExport(file, lookupToken.trim()));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setUploading(false);
      // Clear in both paths: a retained file would silently prevent
      // re-selecting the same file after a failed attempt.
      if (uploadRef.current) uploadRef.current.value = "";
    }
  }

  async function stopWatching(username: string) {
    setError(null);
    try {
      setWatched(await removeUnfollower(username, lookupToken.trim()));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }

  async function saveSession(e: React.FormEvent) {
    e.preventDefault();
    const sid = sidInput.trim();
    if (!sid) return;
    setSidSaving(true);
    setSidMsg(null);
    try {
      const status = await updateSession(sid);
      setSession(status);
      setSidInput("");
      setSidMsg("Session saved ✓");
    } catch (err) {
      setSidMsg(err instanceof Error ? err.message : String(err));
    } finally {
      setSidSaving(false);
    }
  }

  async function go(rawOverride?: string) {
    const raw = (rawOverride ?? input).trim();
    if (!raw) return;

    const parsed = parseUrl(raw);
    // The URL wins over the active tab so pasting any link just works.
    const target: Tab =
      parsed?.type === "highlight"
        ? "highlights"
        : parsed?.type === "profile" && (tab === "nonfollowers" || tab === "unfollowers")
          ? tab
          : (parsed?.type ?? tab);

    setError(null);
    setLoading(true);
    setTab(target);
    try {
      // instagram.com/share/<code> links are login-walled for browsers — the
      // backend resolves them to the canonical post URL with an app profile,
      // then we re-dispatch as if that URL was pasted.
      if (/instagram\.com\/share\//i.test(raw)) {
        const resolved = await apiGet<{ url: string }>(
          `/api/resolve?url=${encodeURIComponent(raw)}`,
        );
        if (!resolved.url || resolved.url === raw) {
          throw new Error("Couldn't resolve this share link to a post.");
        }
        await go(resolved.url);
        return;
      }
      if (target === "reels" || target === "photos") {
        const shortcode =
          (parsed?.type === "reels" || parsed?.type === "photos")
            ? parsed.shortcode
            : bareShortcode(raw);
        if (!shortcode) throw new Error(POST_HINT[target]);
        setPost(await apiGet<PostResponse>(`/api/post/${encodeURIComponent(shortcode)}`));
      } else if (target === "profile") {
        const username =
          parsed?.type === "profile" ? parsed.username : bareUsername(raw);
        if (!username) throw new Error("Enter a profile username or URL.");
        setProfile(await apiGet<ProfileResponse>(`/api/profile/${encodeURIComponent(username)}`));
      } else if (target === "nonfollowers") {
        const username =
          parsed?.type === "profile" ? parsed.username : bareUsername(raw);
        if (!username) throw new Error("Enter a username to check.");
        setNonFollowers(
          await apiGet<NonFollowersResponse>(
            `/api/non-followers/${encodeURIComponent(username)}`,
            { "x-lookup-token": lookupToken.trim() },
          ),
        );
      } else if (target === "unfollowers") {
        const username =
          parsed?.type === "profile" ? parsed.username : bareUsername(raw);
        if (!username) throw new Error("Enter a username to watch.");
        setWatched(await addUnfollower(username, lookupToken.trim()));
      } else if (target === "highlights") {
        if (parsed?.type === "highlight") {
          setHighlights(null);
          setHighlight(
            await apiGet<HighlightResponse>(`/api/highlights/id/${parsed.id}`),
          );
        } else {
          const username =
            parsed?.type === "profile" ? parsed.username : bareUsername(raw);
          if (!username) throw new Error("Enter a username to fetch their highlights.");
          setHighlight(null);
          setHighlights(
            await apiGet<HighlightsResponse>(
              `/api/highlights/${encodeURIComponent(username)}`,
            ),
          );
        }
      } else {
        const username =
          parsed?.type === "story" ? parsed.username : bareUsername(raw);
        if (!username) throw new Error("Enter a username whose story you want to fetch.");
        setStory(await apiGet<StoryResponse>(`/api/stories/${encodeURIComponent(username)}`));
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setLoading(false);
    }
  }

  async function openHighlight(h: HighlightSummary) {
    setError(null);
    setLoading(true);
    try {
      setHighlight(
        await apiGet<HighlightResponse>(`/api/highlights/id/${h.id}`),
      );
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setLoading(false);
    }
  }

  async function pasteInput() {
    try {
      const text = (await navigator.clipboard.readText()).trim();
      if (!text) return;
      setInput(text);
      setError(null);
    } catch {
      setError("Clipboard unavailable — paste manually with ⌘V.");
    }
  }

  function clearInput() {
    setInput("");
    setError(null);
  }

  const isPostTab = tab === "reels" || tab === "photos";

  return (
    <>
    <header className="site-header">
      <div className="container topbar">
        <div className="brand">
          <img src="/favicon.svg" alt="" width="24" height="24" />
          IG Grabber
        </div>
        <div className="session-row">
          {session && (
            <button
              type="button"
              className={`chip ${!session.configured ? "chip-off" : session.valid ? "chip-ok" : "chip-bad"}`}
              title="Optional Instagram session — used only by the fallback extractor"
              onClick={() => setSessionPanel((v) => !v)}
            >
              <span className="chip-dot" />
              {!session.configured
                ? "no session — SaveClip engine active"
                : session.valid
                  ? "session active"
                  : "session expired — renew"}
            </button>
          )}
          <ThemeToggle />
        </div>
      </div>
    </header>

    <main className="container">
      {session && (sessionPanel || (session.configured && !session.valid)) && (
        <SessionPanel
          sidInput={sidInput}
          setSidInput={setSidInput}
          sidSaving={sidSaving}
          sidMsg={sidMsg}
          setSidMsg={setSidMsg}
          saveSession={saveSession}
        />
      )}

      <header className="hero">
        <h1>
          Grab any <em>Instagram</em> media.
        </h1>
        <p className="tagline">
          Reels, photos, covers, profile pictures, stories &amp; highlights — one paste,
          one click.
        </p>
      </header>

      <section className="tool" aria-label="Download tool">
        <nav className="tabs" role="tablist">
          {TABS.map((t) => (
            <button
              key={t.id}
              type="button"
              role="tab"
              aria-selected={tab === t.id}
              className={`tab ${tab === t.id ? "active" : ""}`}
              onClick={() => setTab(t.id)}
            >
              {t.icon}
              {t.label}
            </button>
          ))}
        </nav>

        <form
          className="input-row"
          onSubmit={(e) => {
            e.preventDefault();
            void go();
          }}
        >
          <input
            className="input"
            value={input}
            onChange={(e) => setInput(e.target.value)}
            placeholder={PLACEHOLDERS[tab]}
            spellCheck={false}
            autoFocus
          />
          <div className="input-actions">
            <button
              type="button"
              className="btn ghost"
              onClick={() => void pasteInput()}
              disabled={loading}
            >
              <IconClipboard />
              Paste
            </button>
            <button
              type="button"
              className="btn ghost"
              onClick={clearInput}
              disabled={!input}
            >
              <IconX />
              Clear
            </button>
          </div>
          <button className="btn primary" type="submit" disabled={loading}>
            {loading ? (
              <span className="spinner" aria-label="loading" />
            ) : (
              <>
                <IconDownload />
                Fetch
              </>
            )}
          </button>
        </form>

        {(tab === "nonfollowers" || tab === "unfollowers") && (
          <label className="token-row">
            Lookup token
            <input
              className="input"
              type="password"
              value={lookupToken}
              onChange={(e) => saveLookupToken(e.target.value)}
              placeholder="LOOKUP_TOKEN from the server's .env"
              autoComplete="off"
              spellCheck={false}
            />
          </label>
        )}

        {error && (
          <div className="error" role="alert">
            {error}
          </div>
        )}
      </section>

      {isPostTab && post && (
        <section className="result">
          {post.author_username && (
            <div className="author-row">
              {post.author_avatar && (
                <img
                  className="avatar-sm"
                  src={proxyImg(post.author_avatar)}
                  alt=""
                />
              )}
              <span className="author-name">@{post.author_username}</span>
              <span className={`kind-chip ${post.kind === "video" ? "reel" : post.kind === "image" ? "photo" : ""}`}>
                {KIND_LABEL[post.kind] ?? post.kind}
                {post.kind === "carousel" && ` · ${post.items.length} items`}
              </span>
            </div>
          )}
          <div className="media-grid">
            {post.items.map((item, i) => (
              <MediaCard key={i} item={item} baseName={sanitizeName(post.shortcode)} index={i} />
            ))}
          </div>
        </section>
      )}

      {tab === "profile" && profile && (
        <section className="result">
          <div className="profile-card">
            <div className="avatar-wrap">
              {(profile.profile_pic_url_hd ?? profile.profile_pic_url) && (
                <img
                  src={proxyImg(
                    profile.profile_pic_url_hd ?? profile.profile_pic_url!,
                  )}
                  alt=""
                />
              )}
            </div>
            <div className="profile-info">
              <h2>
                @{profile.username}
                {profile.is_verified && (
                  <span className="verified" title="Verified">
                    <IconBadgeCheck />
                  </span>
                )}
                {profile.is_private && <span className="badge private">PRIVATE</span>}
              </h2>
              {profile.full_name && <p className="full-name">{profile.full_name}</p>}
              {profile.biography && <p className="bio">{profile.biography}</p>}
              <div className="stats">
                <div className="stat">
                  <strong>{profile.posts != null ? fmtCount(profile.posts) : "—"}</strong>
                  <span>posts</span>
                </div>
                <div className="stat">
                  <strong>{profile.followers != null ? fmtCount(profile.followers) : "—"}</strong>
                  <span>followers</span>
                </div>
                <div className="stat">
                  <strong>{profile.following != null ? fmtCount(profile.following) : "—"}</strong>
                  <span>following</span>
                </div>
              </div>
              <div className="media-actions">
                {profile.profile_pic_url_hd ? (
                  <>
                    <a
                      className="btn primary"
                      href={downloadUrl(
                        profile.profile_pic_url_hd,
                        `${sanitizeName(profile.username)}_profile_pic_hd.jpg`,
                      )}
                    >
                      <IconDownload />
                      Download picture (HD)
                    </a>
                    {profile.profile_pic_url && (
                      <a
                        className="btn ghost"
                        href={downloadUrl(
                          profile.profile_pic_url,
                          `${sanitizeName(profile.username)}_profile_pic.jpg`,
                        )}
                      >
                        Standard quality
                      </a>
                    )}
                  </>
                ) : profile.profile_pic_url ? (
                  <a
                    className="btn primary"
                    href={downloadUrl(
                      profile.profile_pic_url,
                      `${sanitizeName(profile.username)}_profile_pic.jpg`,
                    )}
                  >
                    <IconDownload />
                    Download picture
                  </a>
                ) : null}
              </div>
            </div>
          </div>
        </section>
      )}

      {tab === "story" && story && (
        <section className="result">
          {!story.auth_configured ? (
            <div className="notice">
              <strong>Stories need a login session.</strong> Stories are only visible to
              logged-in accounts, so the backend needs a <code>sessionid</code> cookie from
              a <strong>throwaway account</strong> — automated traffic can get an account
              suspended, so never use your personal one:
              <ol>
                <li>Log in to instagram.com with a disposable account (no likes or follows)</li>
                <li>
                  Copy the <code>sessionid</code> cookie value (DevTools → Application → Cookies)
                </li>
                <li>
                  Click the session chip at the top and paste it — or put{" "}
                  <code>IG_SESSIONID</code> in <code>backend/.env</code>
                </li>
              </ol>
            </div>
          ) : story.items.length === 0 ? (
            <div className="empty">
              {story.note ?? `No active stories for @${story.username}.`}
            </div>
          ) : (
            <>
              <h3 className="result-title">{story.items.length} active story item(s)</h3>
              <div className="media-grid">
                {story.items.map((item, i) => (
                  <StoryMediaCard
                    key={item.id || i}
                    item={item}
                    baseName={`${sanitizeName(story.username)}_story`}
                    index={i}
                  />
                ))}
              </div>
            </>
          )}
        </section>
      )}

      {tab === "highlights" && (highlight || highlights) && (
        <section className="result">
          {highlight ? (
            <>
              <div className="highlight-head">
                {highlights && (
                  <button
                    type="button"
                    className="btn ghost"
                    onClick={() => setHighlight(null)}
                  >
                    <IconArrowLeft />
                    All highlights
                  </button>
                )}
                <h3 className="result-title">
                  {highlight.title || "Highlight"}
                  {highlight.username && ` · @${highlight.username}`}
                </h3>
              </div>
              {highlight.items.length === 0 ? (
                <div className="empty">This highlight has no media items.</div>
              ) : (
                <div className="media-grid">
                  {highlight.items.map((item, i) => (
                    <StoryMediaCard
                      key={item.id || i}
                      item={item}
                      baseName={`${sanitizeName(highlight.username ?? "highlight")}_highlight_${sanitizeName(highlight.title || highlight.id)}`}
                      index={i}
                    />
                  ))}
                </div>
              )}
            </>
          ) : highlights && !highlights.auth_configured && highlights.highlights.length === 0 ? (
            <div className="notice">
              <strong>Couldn&apos;t read the highlights anonymously.</strong> Instagram
              sometimes serves a login wall or rate-limits the server — try again in a
              minute. A session is optional; private accounts always need one: log in to
              instagram.com, copy the <code>sessionid</code> cookie (DevTools →
              Application → Cookies), then click the session chip at the top and paste it
              — or put <code>IG_SESSIONID</code> in <code>backend/.env</code>.
            </div>
          ) : highlights && highlights.highlights.length === 0 ? (
            <div className="empty">
              {highlights.note ?? `No highlights for @${highlights.username}.`}
            </div>
          ) : highlights ? (
            <>
              <h3 className="result-title">
                {highlights.highlights.length} highlight(s) · @{highlights.username}
              </h3>
              <div className="highlight-grid">
                {highlights.highlights.map((h) => (
                  <button
                    key={h.id}
                    type="button"
                    className="highlight-card"
                    onClick={() => void openHighlight(h)}
                  >
                    <span className="highlight-cover">
                      {h.cover_url ? (
                        <img src={h.cover_url} alt="" loading="lazy" />
                      ) : (
                        <span className="preview-empty">no cover</span>
                      )}
                    </span>
                    <span className="highlight-title">{h.title || "Untitled"}</span>
                    {h.item_count != null && (
                      <span className="highlight-count">{h.item_count} item(s)</span>
                    )}
                  </button>
                ))}
              </div>
            </>
          ) : null}
        </section>
      )}

      {tab === "nonfollowers" && nonFollowers && (
        <section className="result">
          <h3 className="result-title">
            {nonFollowers.not_following_back.length} of {nonFollowers.following_count} followed
            account(s) don&apos;t follow @{nonFollowers.username} back
          </h3>
          {nonFollowers.truncated && (
            <div className="notice">
              Instagram didn&apos;t return the full lists: read {nonFollowers.followers_count}
              {nonFollowers.followers_expected != null && ` of ${nonFollowers.followers_expected}`}{" "}
              followers and {nonFollowers.following_count}
              {nonFollowers.following_expected != null && ` of ${nonFollowers.following_expected}`}{" "}
              following.
              {nonFollowers.followers_expected != null &&
                nonFollowers.followers_expected > nonFollowers.followers_count &&
                ` Up to ${nonFollowers.followers_expected - nonFollowers.followers_count} account(s) below may actually follow back.`}
              {nonFollowers.following_expected != null &&
                nonFollowers.following_expected > nonFollowers.following_count &&
                ` ${nonFollowers.following_expected - nonFollowers.following_count} followed account(s) were never listed by Instagram and weren't checked.`}
            </div>
          )}
          {nonFollowers.not_following_back.length === 0 ? (
            <div className="empty">
              {nonFollowers.truncated
                ? "No non-followers found among the accounts read, but the lists are incomplete — this isn't a definitive result."
                : `Everyone @${nonFollowers.username} follows follows back.`}
            </div>
          ) : (
            <ul className="follow-list">
              {nonFollowers.not_following_back.map((u) => (
                <li key={u.username} className="author-row">
                  {u.profile_pic_url && (
                    <img className="avatar-sm" src={proxyImg(u.profile_pic_url)} alt="" loading="lazy" />
                  )}
                  <a
                    className="author-name"
                    href={`https://www.instagram.com/${u.username}/`}
                    target="_blank"
                    rel="noreferrer"
                  >
                    @{u.username}
                  </a>
                  {u.is_verified && (
                    <span className="verified" title="Verified">
                      <IconBadgeCheck />
                    </span>
                  )}
                  {u.full_name && <span className="full-name">{u.full_name}</span>}
                </li>
              ))}
            </ul>
          )}
        </section>
      )}

      {tab === "unfollowers" && watched && (
        <section className="result">
          <div className="notice">
            <strong>Anonymous tracking — no Instagram session involved.</strong>{" "}
            Instagram only exposes the public follower <em>count</em> without a login,
            so the backend checks each watched username every 6 hours and records every
            drop. Names of unfollowers are not knowable this way — Instagram serves no
            follower lists without a session. This tab never touches your account.
          </div>
          {watched.watched.length === 0 ? (
            <div className="empty">
              Not tracking anyone yet — enter a username above and hit Fetch.
            </div>
          ) : (
            <ul className="watch-list">
              {watched.watched.map((u) => (
                <li key={u.username} className="watch-card">
                  <div className="author-row">
                    <a
                      className="author-name"
                      href={`https://www.instagram.com/${u.username}/`}
                      target="_blank"
                      rel="noreferrer"
                    >
                      @{u.username}
                    </a>
                    <span className="kind-chip">
                      {u.last_count != null ? `${u.last_count.toLocaleString()} followers` : "—"}
                    </span>
                    <span className="watch-checked">
                      checked {u.last_checked ? timeAgo(u.last_checked) : "never"}
                    </span>
                    <div className="media-actions">
                      <button
                        type="button"
                        className="btn ghost"
                        onClick={() => void stopWatching(u.username)}
                      >
                        <IconX />
                        Stop
                      </button>
                    </div>
                  </div>
                  {u.last_error && <p className="watch-error">{u.last_error}</p>}
                  {u.events.length > 0 && (
                    <ul className="watch-events">
                      {[...u.events]
                        .reverse()
                        .slice(0, 20)
                        .map((ev, i) => (
                          <li key={`${ev.detected_at}-${i}`} className="watch-drop">
                            <span className="watch-date">
                              {new Date(ev.detected_at * 1000).toLocaleString()}
                            </span>
                            <strong>
                              {ev.from - ev.to} unfollower{ev.from - ev.to > 1 ? "s" : ""}
                            </strong>
                            detected ·{" "}
                            {ev.from.toLocaleString()} → {ev.to.toLocaleString()} followers
                          </li>
                        ))}
                    </ul>
                  )}
                </li>
              ))}
            </ul>
          )}
        </section>
      )}

      {tab === "unfollowers" && exports && (
        <section className="result">
          <h3 className="result-title">Named comparison — Instagram&apos;s own export</h3>
          <div className="notice">
            <strong>No session involved — the names come from Instagram&apos;s own
            data.</strong> Request it at instagram.com → <em>Your activity</em> →{" "}
            <em>Download your information</em> (format <strong>JSON</strong>, include{" "}
            <em>Followers and following</em>) and upload the zip here. Every upload is
            stored as a snapshot; comparing the last two names everyone who unfollowed
            between them.
          </div>
          <div className="media-actions export-upload">
            <label className="btn ghost export-file">
              <IconExport />
              {uploading ? (
                <span className="spinner" aria-label="uploading" />
              ) : exports.snapshots.length === 0 ? (
                "Choose export file…"
              ) : (
                "Upload another export…"
              )}
              <input
                ref={uploadRef}
                type="file"
                accept=".zip,.json"
                className="export-input"
                disabled={uploading}
                onChange={(e) => {
                  const f = e.target.files?.[0];
                  if (f) void uploadExportFile(f);
                }}
              />
            </label>
            {exports.snapshots.length === 0 ? (
              <span className="watch-checked">
                No exports uploaded yet.
              </span>
            ) : exports.snapshots.length < 2 ? (
              <span className="watch-checked">
                First snapshot saved ({new Date(exports.snapshots[0].uploaded_at * 1000).toLocaleString()})
                — upload another one later to compare.
              </span>
            ) : (
              <span className="watch-checked">
                {exports.snapshots.length} snapshot
                {exports.snapshots.length > 1 ? "s" : ""} stored — comparing the last two.
              </span>
            )}
          </div>
          {exports.diff && <ExportDiffView diff={exports.diff} />}
        </section>
      )}

      <footer className="footer">
        Downloads publicly available media — for personal use. Respect creators&apos; copyright
        and Instagram&apos;s terms of service.
      </footer>
    </main>
    </>
  );
}

function bareShortcode(s: string): string | null {
  return SHORTCODE_RE.test(s) ? s : null;
}

function bareUsername(s: string): string | null {
  const u = s.replace(/^@/, "");
  return USERNAME_RE.test(u) ? u : null;
}

function timeAgo(unix: number): string {
  const s = Math.floor(Date.now() / 1000) - unix;
  if (s < 60) return "just now";
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ago`;
  const h = Math.floor(m / 60);
  if (h < 24) return `${h}h ago`;
  return `${Math.floor(h / 24)}d ago`;
}

function hoursLeft(ts: number): string {
  const ms = ts * 1000 - Date.now();
  if (ms <= 0) return "soon";
  const h = Math.floor(ms / 3_600_000);
  const m = Math.floor((ms % 3_600_000) / 60_000);
  return h > 0 ? `${h}h ${m}m` : `${m}m`;
}

function SessionPanel({
  sidInput,
  setSidInput,
  sidSaving,
  sidMsg,
  setSidMsg,
  saveSession,
}: {
  sidInput: string;
  setSidInput: (v: string) => void;
  sidSaving: boolean;
  sidMsg: string | null;
  setSidMsg: (v: string | null) => void;
  saveSession: (e: React.FormEvent) => void;
}) {
  async function pasteSid() {
    try {
      const text = (await navigator.clipboard.readText()).trim();
      if (!text) return;
      setSidInput(text);
      setSidMsg(null);
    } catch {
      setSidMsg("Clipboard unavailable — paste manually with ⌘V.");
    }
  }

  function clearSid() {
    setSidInput("");
    setSidMsg(null);
  }

  return (
    <form className="session-panel" onSubmit={saveSession}>
      <label>
        Optional — downloads work without this through the SaveClip engine; a session only
        powers the fallback extractor (and private accounts, and the highlight tray). Paste
        the current{" "}
        <code>sessionid</code> cookie value — DevTools (F12) → Application → Cookies →
        instagram.com → <code>sessionid</code>. It replaces the old one in place; no
        restart needed. Use a <strong>throwaway account</strong>: automated traffic can
        get an account suspended.
      </label>
      <div className="input-row">
        <input
          className="input"
          value={sidInput}
          onChange={(e) => setSidInput(e.target.value)}
          placeholder="paste sessionid value here"
          spellCheck={false}
          autoComplete="off"
        />
        <div className="input-actions">
          <button
            type="button"
            className="btn ghost"
            onClick={() => void pasteSid()}
            disabled={sidSaving}
          >
            <IconClipboard />
            Paste
          </button>
          <button
            type="button"
            className="btn ghost"
            onClick={clearSid}
            disabled={!sidInput}
          >
            <IconX />
            Clear
          </button>
        </div>
        <button className="btn primary" type="submit" disabled={sidSaving || !sidInput.trim()}>
          {sidSaving ? <span className="spinner" aria-label="saving" /> : "Save session"}
        </button>
      </div>
      {sidMsg && <p className="sid-msg">{sidMsg}</p>}
    </form>
  );
}

function CopyLink({ url }: { url: string }) {
  const [copied, setCopied] = useState(false);

  async function copy() {
    try {
      await navigator.clipboard.writeText(url);
      setCopied(true);
      setTimeout(() => setCopied(false), 1600);
    } catch {
      // clipboard unavailable (e.g. non-secure context) — do nothing
    }
  }

  return (
    <button type="button" className="btn ghost" onClick={() => void copy()}>
      {copied ? <IconCheck /> : <IconLink />}
      {copied ? "Copied" : "Copy link"}
    </button>
  );
}

/**
 * Reels and photos render different download options:
 *  - video → full MP4 + cover/thumbnail + copy direct link
 *  - image → full-size photo + copy direct link
 */
function MediaCard({ item, baseName, index }: { item: MediaItem; baseName: string; index: number }) {
  const isVideo = item.kind === "video";
  const mediaName = `${baseName}_${index + 1}${isVideo ? ".mp4" : ".jpg"}`;
  const thumbName = `${baseName}_${index + 1}_thumb.jpg`;
  const preview = isVideo ? item.thumbnail_url ?? null : item.url;

  return (
    <div className="media-card">
      <div className="media-preview">
        {preview ? (
          <img src={preview} alt="" loading="lazy" />
        ) : (
          <div className="preview-empty">no preview</div>
        )}
        <span className={`badge ${isVideo ? "video" : "image"}`}>
          {isVideo ? "REEL" : "PHOTO"}
        </span>
        {item.width && item.height && (
          <span className="dims">
            {item.width}×{item.height}
          </span>
        )}
      </div>
      <div className="media-actions">
        {isVideo ? (
          <>
            <a className="btn primary" href={downloadUrl(item.url, mediaName)}>
              <IconDownload />
              Video (MP4)
            </a>
            {item.thumbnail_url && (
              <a className="btn ghost" href={downloadUrl(item.thumbnail_url, thumbName)}>
                <IconImage />
                Cover
              </a>
            )}
          </>
        ) : (
          <a className="btn primary" href={downloadUrl(item.url, mediaName)}>
            <IconDownload />
            Photo (full size)
          </a>
        )}
        <CopyLink url={item.url} />
      </div>
    </div>
  );
}

/** One story/highlight still: poster preview + download + direct link. */
function StoryMediaCard({
  item,
  baseName,
  index,
}: {
  item: StoryItem;
  baseName: string;
  index: number;
}) {
  const ext = item.kind === "video" ? ".mp4" : ".jpg";

  return (
    <div className="media-card">
      <div className="media-preview">
        <img src={item.thumbnail_url ?? item.url} alt="" loading="lazy" />
        <span className={`badge ${item.kind}`}>{item.kind.toUpperCase()}</span>
        {item.expires_at && (
          <span className="expires">expires in {hoursLeft(item.expires_at)}</span>
        )}
      </div>
      <div className="media-actions">
        <a
          className="btn primary"
          href={downloadUrl(item.url, `${baseName}_${index + 1}${ext}`)}
        >
          <IconDownload />
          Download
        </a>
        <CopyLink url={item.url} />
      </div>
    </div>
  );
}

type Theme = "system" | "light" | "dark";
const NEXT_THEME: Record<Theme, Theme> = { system: "light", light: "dark", dark: "system" };

function ThemeToggle() {
  // null until mounted: the server can't read the saved choice.
  const [theme, setTheme] = useState<Theme | null>(null);

  useEffect(() => {
    let saved: string | null = null;
    try {
      saved = localStorage.getItem("theme");
    } catch {}
    setTheme(saved === "light" || saved === "dark" ? saved : "system");
  }, []);

  // In system mode, track OS changes live (the layout script only runs once).
  useEffect(() => {
    if (theme !== "system") return;
    const mq = matchMedia("(prefers-color-scheme: dark)");
    const apply = () => {
      document.documentElement.dataset.theme = mq.matches ? "dark" : "light";
    };
    apply();
    mq.addEventListener("change", apply);
    return () => mq.removeEventListener("change", apply);
  }, [theme]);

  const current = theme ?? "system";
  const next = NEXT_THEME[current];

  function cycle() {
    try {
      if (next === "system") localStorage.removeItem("theme");
      else localStorage.setItem("theme", next);
    } catch {}
    if (next !== "system") document.documentElement.dataset.theme = next;
    setTheme(next);
  }

  return (
    <button
      type="button"
      className="theme-toggle"
      aria-label={`Theme: ${current}. Switch to ${next}`}
      title={`Theme: ${current}`}
      onClick={cycle}
    >
      {current === "light" ? <IconSun /> : current === "dark" ? <IconMoon /> : <IconMonitor />}
    </button>
  );
}

/* ---------- Icons (Lucide, inline SVG) ---------- */

function Svg({ children }: { children: React.ReactNode }) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      {children}
    </svg>
  );
}

function IconSun() {
  return (
    <Svg>
      <circle cx="12" cy="12" r="4" />
      <path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41" />
    </Svg>
  );
}

function IconMonitor() {
  return (
    <Svg>
      <rect x="2" y="3" width="20" height="14" rx="2" />
      <path d="M8 21h8M12 17v4" />
    </Svg>
  );
}

function IconMoon() {
  return (
    <Svg>
      <path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z" />
    </Svg>
  );
}

function IconDownload() {
  return (
    <Svg>
      <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4" />
      <polyline points="7 10 12 15 17 10" />
      <line x1="12" x2="12" y1="15" y2="3" />
    </Svg>
  );
}

function IconLink() {
  return (
    <Svg>
      <path d="M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71" />
      <path d="M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71" />
    </Svg>
  );
}

function IconCheck() {
  return (
    <Svg>
      <polyline points="20 6 9 17 4 12" />
    </Svg>
  );
}

function IconImage() {
  return (
    <Svg>
      <rect width="18" height="18" x="3" y="3" rx="2" ry="2" />
      <circle cx="9" cy="9" r="2" />
      <path d="m21 15-3.086-3.086a2 2 0 0 0-2.828 0L6 21" />
    </Svg>
  );
}

function IconClapperboard() {
  return (
    <Svg>
      <path d="M20.2 6 3 11l-.9-2.4c-.3-1.1.3-2.2 1.3-2.5l13.5-4c1.1-.3 2.2.3 2.5 1.3Z" />
      <path d="m6.2 5.3 3.1 3.9" />
      <path d="m12.4 3.4 3.1 4" />
      <path d="M3 11h18v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z" />
    </Svg>
  );
}

function IconUser() {
  return (
    <Svg>
      <path d="M19 21v-2a4 4 0 0 0-4-4H9a4 4 0 0 0-4 4v2" />
      <circle cx="12" cy="7" r="4" />
    </Svg>
  );
}

function IconUserX() {
  return (
    <Svg>
      <path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2" />
      <circle cx="9" cy="7" r="4" />
      <line x1="17" x2="22" y1="8" y2="13" />
      <line x1="22" x2="17" y1="8" y2="13" />
    </Svg>
  );
}

function IconTrendingDown() {
  return (
    <Svg>
      <polyline points="22 17 13.5 8.5 8.5 13.5 2 7" />
      <polyline points="16 17 22 17 22 11" />
    </Svg>
  );
}

function IconExport() {
  return (
    <Svg>
      <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4" />
      <polyline points="17 8 12 3 7 8" />
      <line x1="12" x2="12" y1="3" y2="15" />
    </Svg>
  );
}

/** Name-list comparison of the two most recent export snapshots. */
const DIFF_SECTION_CAP = 200;

function ExportDiffView({ diff }: { diff: ExportDiff }) {
  // Per-section expansion: "Show all" in one section must not expand the rest.
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});
  const date = (ts: number) => new Date(ts * 1000).toLocaleString();
  const sections: { title: string; entries: ExportName[] }[] = [
    { title: "Unfollowed you", entries: diff.unfollowers },
    { title: "Newly followed you", entries: diff.new_followers },
    { title: "You unfollowed", entries: diff.i_unfollowed },
    { title: "You newly followed", entries: diff.i_newly_followed },
    {
      title: "Don't follow you back",
      entries: diff.not_following_back.map((username) => ({ username })),
    },
  ];
  const changed = sections.filter((s) => s.entries.length > 0);

  return (
    <div className="export-diff">
      <h3 className="result-title">
        Between {date(diff.previous_uploaded_at)} and {date(diff.current_uploaded_at)}
      </h3>
      {changed.length === 0 ? (
        <div className="empty">No differences between these two exports.</div>
      ) : (
        changed.map((s) => (
          <div key={s.title} className="export-section">
            <h4 className="export-title">
              {s.title} · {s.entries.length}
            </h4>
            <ul className="follow-list">
              {(expanded[s.title]
                ? s.entries
                : s.entries.slice(0, DIFF_SECTION_CAP)
              ).map((n) => (
                <li key={n.username} className="author-row">
                  <a
                    className="author-name"
                    href={`https://www.instagram.com/${n.username}/`}
                    target="_blank"
                    rel="noreferrer"
                  >
                    @{n.username}
                  </a>
                  {n.since && (
                    <span className="watch-checked">
                      since {new Date(n.since * 1000).toLocaleDateString()}
                    </span>
                  )}
                </li>
              ))}
            </ul>
            {s.entries.length > DIFF_SECTION_CAP && !expanded[s.title] && (
              <button
                type="button"
                className="btn ghost"
                onClick={() => setExpanded({ ...expanded, [s.title]: true })}
              >
                Show all {s.entries.length}
              </button>
            )}
          </div>
        ))
      )}
    </div>
  );
}

function IconBookmark() {
  return (
    <Svg>
      <path d="m19 21-7-4-7 4V5a2 2 0 0 1 2-2h10a2 2 0 0 1 2 2v16z" />
    </Svg>
  );
}

function IconArrowLeft() {
  return (
    <Svg>
      <path d="m12 19-7-7 7-7" />
      <path d="M19 12H5" />
    </Svg>
  );
}

function IconClock() {
  return (
    <Svg>
      <circle cx="12" cy="12" r="10" />
      <polyline points="12 6 12 12 16 14" />
    </Svg>
  );
}

function IconBadgeCheck() {
  return (
    <Svg>
      <path d="M3.85 8.62a4 4 0 0 1 4.78-4.77 4 4 0 0 1 6.74 0 4 4 0 0 1 4.78 4.78 4 4 0 0 1 0 6.74 4 4 0 0 1-4.77 4.78 4 4 0 0 1-6.75 0 4 4 0 0 1-4.78-4.77 4 4 0 0 1 0-6.76Z" />
      <path d="m9 12 2 2 4-4" />
    </Svg>
  );
}

function IconClipboard() {
  return (
    <Svg>
      <rect width="8" height="4" x="8" y="2" rx="1" ry="1" />
      <path d="M16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2" />
    </Svg>
  );
}

function IconX() {
  return (
    <Svg>
      <path d="M18 6 6 18" />
      <path d="m6 6 12 12" />
    </Svg>
  );
}
