//! JioSaavn catalog source (issue #54): independent search results + instant
//! 320 kbps direct-URL playback, so music keeps working when the YouTube-side
//! extraction stack is down.
//!
//! # API shape — live-verified 2026-11-01
//!
//! The planned saavn.dev wrapper (`/api/search/songs`, issue #54) is dead:
//! its project is discontinued (2026-06) and the domain no longer resolves
//! (NXDOMAIN via Google + Cloudflare DoH).  This module therefore talks to
//! the NATIVE web API every community wrapper fronts:
//!
//! - search:  `{BASE}?__call=search.getResults&q={q}&n={n}&_format=json&_marker=0&api_version=4&ctx=web6dot0`
//!   → `{ "results": [ { id, type: "song", title, subtitle, image, year,
//!       more_info: { album, duration: "204", "320kbps": "true",
//!       encrypted_media_url, artistMap: { primary_artists: [{ name }] } } } ] }`
//! - details: `{BASE}?__call=song.getDetails&pids={id}&…` → `{ "songs": [ …same song shape… ] }`
//! - media:   `more_info.encrypted_media_url` is base64(DES-ECB(key
//!   `"38346591"`, PKCS7)) → `https://aac.saavncdn.com/…_96.mp4`; the `_96`
//!   segment swaps to `_320` when `"320kbps"` is `"true"`.  Live check:
//!   Believer → HTTP 200, `audio/mp4`, 8.5 MB for 204 s.
//!
//! The "encryption" is a fixed public key shipped in every community client —
//! obfuscation, not a security boundary.  Unofficial upstream: expect shape
//! drift, so every field parses tolerantly (defaults + per-item skip +
//! string/number coercion) and titles arrive HTML-escaped (`&quot;`) —
//! decoded here.  Any failure degrades to "no saavn results" / an honest
//! resolve error; YT search and playback are never touched.
//!
//! `MUSICO_SAAVN_API` overrides the API base URL (proxy / self-hosted shim
//! speaking the same query interface) without a rebuild.
//!
//! Cache files land under stem `saavn:{id}` — the colon cannot appear in a
//! YT id, so [`stream::cached_file`]'s `{key}.` prefix matching can never
//! cross namespaces.  Linux-target app: `:` is a legal filename char here.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::models::OnlineTrack;
use super::sources::{host_matches_domain, is_safe_https_url, parse_safe_https_url};
use super::stream;

/// Native JioSaavn web API (verified shape in the module docs).  Overridable
/// via `MUSICO_SAAVN_API` — see [`base_from`].
const API_BASE: &str = "https://www.jiosaavn.com/api.php";
/// Shared query params of the web client context (see module docs).
const API_PARAMS: &str = "_format=json&_marker=0&api_version=4&ctx=web6dot0";
/// DES-ECB key (8 ASCII bytes) of the fixed public "encryption".
const MEDIA_KEY: &[u8; 8] = b"38346591";
/// Source tag on every track this module produces (`""` stays YouTube).
pub(crate) const SOURCE: &str = "saavn";
/// Cap on the saavn block merged after the YT results in `online_search`.
pub const SEARCH_MERGE_LIMIT: usize = 10;
/// Metadata lookups are best-effort — 3 s total each (#54).
// 3 s was tuned for desktop broadband — on carrier networks the search
// response (~50 KB) can miss it entirely and the cross-source path
// silently covers nothing. 6 s is still well inside the interactive
// resolve budget (saavn is the first stage).
const API_TIMEOUT: Duration = Duration::from_secs(6);
/// Tight timeout for best-effort cross-source lookup while racing InnerTube
/// Direct so a slow JioSaavn lookup never drags cold-start playback.
const CROSS_SOURCE_SEARCH_TIMEOUT: Duration = Duration::from_millis(5_500);
/// Background resolve budget, mirroring stream.rs's 2 × 120 s total.
const RESOLVE_BUDGET: Duration = Duration::from_secs(240);
/// Interactive resolve budget, mirroring `stream::PLAY_RESOLVE_BUDGET`.
const PLAY_BUDGET: Duration = Duration::from_secs(90);
/// Download hard cap — 3× a full-length 320 kbps track (~10 MB); anything
/// past this is not a song.  Buffering whole-body means the cap is also the
/// worst-case RAM spike per resolve.
const MAX_AUDIO_BYTES: u64 = 32 * 1024 * 1024;
const MAX_REDIRECT_HOPS: usize = 3;

fn validate_saavn_api_redirect(
    previous: &[reqwest::Url],
    target: &reqwest::Url,
) -> Result<(), &'static str> {
    if previous.len() >= MAX_REDIRECT_HOPS {
        return Err("too many redirects");
    }
    if !target.username().is_empty()
        || target.password().is_some()
        || target.authority().contains('@')
    {
        return Err("blocked userinfo in redirect");
    }
    let Some(initial) = previous.first() else {
        return Err("missing initial request url");
    };
    if initial.scheme() == "https" {
        if !is_safe_https_url(target) {
            return Err("blocked unsafe redirect target");
        }
        let initial_host = initial.host_str().unwrap_or_default();
        let target_host = target.host_str().unwrap_or_default();
        if host_matches_domain(target_host, "jiosaavn.com")
            || host_matches_domain(target_host, initial_host)
        {
            Ok(())
        } else {
            Err("blocked redirect to untrusted host")
        }
    } else if target.scheme() == initial.scheme()
        && target.host_str() == initial.host_str()
        && target.port() == initial.port()
    {
        // Local dev/test override via MUSICO_SAAVN_API stays locked to its own origin.
        Ok(())
    } else {
        Err("blocked cross-origin redirect from override base")
    }
}

fn validate_saavn_media_redirect(
    previous: &[reqwest::Url],
    target: &reqwest::Url,
) -> Result<(), &'static str> {
    if previous.len() >= MAX_REDIRECT_HOPS {
        return Err("too many redirects");
    }
    if !is_safe_https_url(target) {
        return Err("blocked unsafe media redirect target");
    }
    let target_host = target.host_str().unwrap_or_default();
    if host_matches_domain(target_host, "saavncdn.com") {
        Ok(())
    } else {
        Err("blocked media redirect off saavncdn.com")
    }
}

fn is_safe_saavn_media_url(url: &str) -> bool {
    parse_safe_https_url(url)
        .and_then(|u| u.host_str().map(|h| host_matches_domain(h, "saavncdn.com")))
        .unwrap_or(false)
}

const SAAVN_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

fn build_saavn_client(policy: reqwest::redirect::Policy) -> Option<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(SAAVN_USER_AGENT)
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(15))
        .redirect(policy)
        .tcp_nodelay(true)
        .pool_max_idle_per_host(4)
        .pool_idle_timeout(Duration::from_secs(60))
        .build()
        .ok()
}

/// Single shared JioSaavn client (one Tokio runtime thread + TLS store) whose
/// redirect policy dispatches strictly on the initial request origin: CDN media
/// URLs (`*.saavncdn.com`) stay confined to `*.saavncdn.com`, while API calls
/// follow `validate_saavn_api_redirect`.
static API_CLIENT: LazyLock<Option<reqwest::blocking::Client>> = LazyLock::new(|| {
    build_saavn_client(reqwest::redirect::Policy::custom(|attempt| {
        let prev = attempt.previous();
        let res = if prev.first().is_some_and(|u| is_safe_saavn_media_url(u.as_str())) {
            validate_saavn_media_redirect(prev, attempt.url())
        } else {
            validate_saavn_api_redirect(prev, attempt.url())
        };
        match res {
            Ok(()) => attempt.follow(),
            Err(reason) => attempt.error(reason),
        }
    }))
});

/// Shares the underlying `Arc` client & Tokio runtime with `API_CLIENT`.
static MEDIA_CLIENT: LazyLock<Option<reqwest::blocking::Client>> = LazyLock::new(|| {
    API_CLIENT.clone()
});

/// Warms the shared JioSaavn HTTP client's TLS root store off the UI/play path.
pub(crate) fn prewarm_client() {
    let _ = LazyLock::force(&API_CLIENT);
}

/// API base with `MUSICO_SAAVN_API` override applied (trailing `/` trimmed
/// so both `https://host/api.php` and `https://host/api.php/` work).
fn api_base() -> String {
    base_from(std::env::var("MUSICO_SAAVN_API").ok().as_deref())
}

/// Pure override precedence — env beats the verified default; blank values
/// fall back to the default (an empty env var must not break playback).
fn base_from(env: Option<&str>) -> String {
    match env.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => v.trim_end_matches('/').to_string(),
        None => API_BASE.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Tolerant wire types — every field optional, strings coerce from numbers,
// unknown items are skipped one-by-one instead of failing the whole page.
// ---------------------------------------------------------------------------

fn opt_loose_string<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => Some(s),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    })
}

#[derive(Deserialize, Default)]
struct SearchJson {
    #[serde(default)]
    results: Vec<serde_json::Value>,
}

#[derive(Deserialize, Default)]
struct DetailsJson {
    #[serde(default)]
    songs: Vec<serde_json::Value>,
}

#[derive(Deserialize, Default)]
struct SongJson {
    #[serde(default, deserialize_with = "opt_loose_string")]
    id: Option<String>,
    #[serde(rename = "type", default, deserialize_with = "opt_loose_string")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "opt_loose_string")]
    title: Option<String>,
    #[serde(default, deserialize_with = "opt_loose_string")]
    subtitle: Option<String>,
    #[serde(default, deserialize_with = "opt_loose_string")]
    image: Option<String>,
    #[serde(default)]
    more_info: Option<MoreInfoJson>,
}

#[derive(Deserialize, Default)]
struct MoreInfoJson {
    #[serde(default, deserialize_with = "opt_loose_string")]
    album: Option<String>,
    /// Seconds, arrives as a JSON string ("204") — numeric drift coerced.
    #[serde(default, deserialize_with = "opt_loose_string")]
    duration: Option<String>,
    /// "true"/"false" as a string.
    #[serde(
        default,
        rename = "320kbps",
        deserialize_with = "opt_loose_string"
    )]
    has_320: Option<String>,
    #[serde(
        default,
        rename = "encrypted_media_url",
        deserialize_with = "opt_loose_string"
    )]
    encrypted_media_url: Option<String>,
    #[serde(default, rename = "artistMap")]
    artist_map: Option<ArtistMapJson>,
}

#[derive(Deserialize, Default)]
struct ArtistMapJson {
    #[serde(default, rename = "primary_artists")]
    primary_artists: Vec<ArtistJson>,
}

#[derive(Deserialize, Default)]
struct ArtistJson {
    #[serde(default, deserialize_with = "opt_loose_string")]
    name: Option<String>,
}

// ---------------------------------------------------------------------------
// Search (merged into online_search's first page)
// ---------------------------------------------------------------------------

/// Searches JioSaavn songs.  Best-effort by contract: ANY failure (network,
/// timeout, parse, shape drift) returns an empty vec — saavn is a bonus
/// source merged after the YT results and must never poison them (#54).
pub fn search_songs(query: &str, limit: usize) -> Vec<OnlineTrack> {
    search_songs_with_timeout(query, limit, API_TIMEOUT)
}

/// Internal search hit keeping `encrypted_media_url` + `has_320` returned by
/// `search.getResults` so cross-source instant resolve skips the extra
/// `song.getDetails` round-trip (cutting cold start from 3 RTTs to 2 RTTs).
struct SearchHit {
    track: OnlineTrack,
    encrypted_media_url: Option<String>,
    has_320: bool,
}

fn parse_search_hits(body: &str, limit: usize) -> Vec<SearchHit> {
    let parsed: SearchJson = match serde_json::from_str(body) {
        Ok(p) => p,
        Err(_) => return Vec::new(),
    };
    parsed
        .results
        .iter()
        .filter_map(|v| serde_json::from_value::<SongJson>(v.clone()).ok())
        .filter_map(|song| {
            let encrypted_media_url = song
                .more_info
                .as_ref()
                .and_then(|m| m.encrypted_media_url.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let has_320 = song
                .more_info
                .as_ref()
                .and_then(|m| m.has_320.as_deref())
                == Some("true");
            let track = song_to_track(song)?;
            Some(SearchHit {
                track,
                encrypted_media_url,
                has_320,
            })
        })
        .take(limit)
        .collect()
}

fn search_hits_with_timeout(query: &str, limit: usize, timeout: Duration) -> Vec<SearchHit> {
    let q = query.trim();
    if q.is_empty() || limit == 0 {
        return Vec::new();
    }
    let url = format!("{}?__call=search.getResults&{API_PARAMS}", api_base());
    let n = limit.to_string();
    let Some(client) = API_CLIENT.as_ref() else {
        return Vec::new();
    };
    let resp = client
        .get(&url)
        .query(&[("q", q), ("n", n.as_str()), ("p", "1")])
        .timeout(timeout)
        .send();
    let body = match resp {
        Ok(r) if r.status().is_success() => r.text().ok(),
        _ => None,
    };
    let Some(body) = body else {
        return Vec::new();
    };
    parse_search_hits(&body, limit)
}

fn search_songs_with_timeout(query: &str, limit: usize, timeout: Duration) -> Vec<OnlineTrack> {
    search_hits_with_timeout(query, limit, timeout)
        .into_iter()
        .map(|h| h.track)
        .collect()
}

/// Maps one verified-shape song object to an [`OnlineTrack`], badge included.
/// Owns the song (no Clone plumbing) and rejects non-song rows / rows with
/// no usable id or title.
fn song_to_track(s: SongJson) -> Option<OnlineTrack> {
    if s.kind.as_deref().unwrap_or("song") != "song" {
        return None;
    }
    let id = s.id?.trim().to_string();
    if !valid_saavn_id(&id) {
        return None;
    }
    let title = unescape_html(s.title.as_deref().unwrap_or_default().trim());
    if title.is_empty() {
        return None;
    }
    let info = s.more_info.unwrap_or_default();
    // Primary artists first (the real credit); subtitle ("A - B") as fallback.
    let artist = info
        .artist_map
        .unwrap_or_default()
        .primary_artists
        .iter()
        .filter_map(|a| a.name.as_deref())
        .map(|n| unescape_html(n.trim()))
        .filter(|n| !n.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let artist = if artist.is_empty() {
        unescape_html(s.subtitle.as_deref().unwrap_or_default())
    } else {
        artist
    };
    let track = OnlineTrack {
        video_id: id,
        title,
        artist,
        album: info
            .album
            .map(|a| unescape_html(a.trim()))
            .unwrap_or_default(),
        duration_secs: info
            .duration
            .as_deref()
            .and_then(|d| d.trim().parse::<u32>().ok()),
        thumbnail: s.image.as_deref().map(upscale_image),
        cached: false,
        source: SOURCE.to_string(),
        artist_browse_id: None,
    };
    Some(badge_cached(track))
}

/// Saavn ids become cache filenames (`saavn:{id}.mp4`), and they arrive both
/// from the untrusted API and verbatim from webview IPC — only a strict
/// charset may touch a path join.  `[A-Za-z0-9_-]` (same class as YT ids)
/// excludes `.`, `/`, and separators, so traversal is impossible.
fn valid_saavn_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Recomputes the instant-playback badge from the stream cache (`saavn:{id}`
/// namespace — a cached saavn track never crosses a YT cache entry).
fn badge_cached(mut track: OnlineTrack) -> OnlineTrack {
    track.cached = stream::cached_file(&track.song_id()).is_some();
    track
}

/// Fetches human-readable display metadata for a JioSaavn song id (used for
/// one-time online enrichment of legacy cached files missing metadata).
pub(crate) fn fetch_track_metadata(saavn_id: &str) -> Option<OnlineTrack> {
    if !valid_saavn_id(saavn_id) {
        return None;
    }
    song_details(saavn_id).ok().and_then(song_to_track)
}

// ---------------------------------------------------------------------------
// Resolve — dispatched from stream::resolve_track for `source == "saavn"`
// ---------------------------------------------------------------------------

/// Resolve entry for saavn tracks: cache hit → details → decrypt → direct
/// download → size verify → `.part` atomic rename → prune → cover polish.
/// Same contract as the yt-dlp path, minus yt-dlp (the URL is direct).
pub(crate) fn resolve_track(track: &OnlineTrack, interactive: bool) -> Result<PathBuf, String> {
    let _lock = id_lock(&track.video_id);
    // The round-tripped track is as untrusted as the API row — the id never
    // reaches a path join unchecked (P1 review fix; `song_to_track` gates
    // the search side).
    if !valid_saavn_id(&track.video_id) {
        return Err("saavn resolve: invalid track id".into());
    }
    if let Some(path) = stream::cached_file(&track.song_id()) {
        return Ok(path);
    }
    // Art fetch runs asynchronously on interactive play so playback starts
    // without waiting on thumbnail HTTP round-trips.
    let cover = stream::CoverJob::spawn(&track.song_id(), track.thumbnail.as_deref());
    let deadline = Instant::now() + if interactive { PLAY_BUDGET } else { RESOLVE_BUDGET };

    let song = song_details(&track.video_id)?;
    let enc = song
        .more_info
        .as_ref()
        .and_then(|m| m.encrypted_media_url.as_deref())
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .ok_or("saavn resolve: no encrypted media url")?;
    let base = decrypt_media_url(enc).ok_or("saavn resolve: media url decrypt failed")?;
    let has_320 = song.more_info.as_ref().and_then(|m| m.has_320.as_deref()) == Some("true");
    // Live playback honors the streaming tier; background resolves
    // (offline downloads/batch) honor the download tier — before this the
    // download_quality setting was echo-only.
    let settings = crate::config::AppSettings::load();
    let pref_quality = if interactive {
        settings.streaming_quality
    } else {
        settings.download_quality
    };

    let mut last_err = String::new();
    for url in media_candidates_with_quality(&base, has_320, &pref_quality) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match fetch_audio(&url, remaining).and_then(|bytes| land_audio(track, &bytes)) {
            Ok(path) => {
                if !interactive {
                    cover.join();
                }
                return Ok(path);
            }
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// Outcome of a cross-source JioSaavn lookup for streaming playback: either an
/// instant local cache hit or an open CDN HTTP body ready to pump over loopback.
pub(crate) enum CrossSourceStream {
    Cached(PathBuf),
    Opened(OnlineTrack, super::sources::OpenedAudioStream),
}

/// Opens a direct JioSaavn CDN audio stream given an already-fetched
/// `encrypted_media_url` + `has_320` flag (zero extra `song.getDetails` RTT).
fn open_saavn_stream_from_encrypted(
    enc: &str,
    has_320: bool,
    interactive: bool,
) -> Result<super::sources::OpenedAudioStream, String> {
    let base = decrypt_media_url(enc).ok_or("saavn stream: media url decrypt failed")?;
    let settings = crate::config::AppSettings::load();
    let pref_quality = if interactive {
        settings.streaming_quality
    } else {
        settings.download_quality
    };
    let client = MEDIA_CLIENT
        .as_ref()
        .ok_or_else(|| "saavn stream: HTTP client unavailable".to_string())?;
    let mut last_err = String::from("saavn stream: no candidates");
    for url in media_candidates_with_quality(&base, has_320, &pref_quality) {
        if !is_safe_saavn_media_url(&url) {
            last_err = "saavn stream: rejected untrusted media url".into();
            continue;
        }
        // MEDIA_CLIENT has connect_timeout(2s) + client-level 15s chunk wait, so
        // headers fail fast on a stalled CDN while slow-network full songs
        // never hit an artificial whole-request cutoff.
        let resp = match client.get(&url).send() {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("saavn stream: {e}");
                continue;
            }
        };
        match super::sources::validate_audio_response(
            resp,
            MAX_AUDIO_BYTES,
            false,
            SOURCE.to_string(),
            "saavn stream",
        ) {
            Ok(opened) => return Ok(opened),
            Err(e) => {
                last_err = e;
                continue;
            }
        }
    }
    Err(last_err)
}

/// Opens a direct JioSaavn CDN audio response for stream-while-download without
/// buffering the entire body into RAM first.
pub(crate) fn open_saavn_stream(
    track: &OnlineTrack,
    interactive: bool,
) -> Result<super::sources::OpenedAudioStream, String> {
    if !valid_saavn_id(&track.video_id) {
        return Err("saavn stream: invalid track id".into());
    }
    let song = song_details(&track.video_id)?;
    let enc = song
        .more_info
        .as_ref()
        .and_then(|m| m.encrypted_media_url.as_deref())
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .ok_or("saavn stream: no encrypted media url")?;
    let has_320 = song.more_info.as_ref().and_then(|m| m.has_320.as_deref()) == Some("true");
    open_saavn_stream_from_encrypted(enc, has_320, interactive)
}

/// Returns true when a pipe-delimited trailing segment looks like YouTube video
/// or label boilerplate (e.g. `Official Video`, `4K`, `T-Series`) rather than
/// part of an `"Artist | Title"` string.
fn is_pipe_video_noise(segment: &str) -> bool {
    let lower = segment.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    const NOISE_TOKENS: &[&str] = &[
        "official",
        "video",
        "audio",
        "lyrics",
        "lyric",
        "full song",
        "full video",
        "music video",
        "visualizer",
        "jukebox",
        "slowed",
        "reverb",
        "4k",
        "uhd",
        "t-series",
        "sony music",
        "zee music",
        "vevo",
        "saregama",
        "tips",
        "yrf",
        "speed records",
    ];
    lower == "hd"
        || lower == "hq"
        || NOISE_TOKENS.iter().any(|tok| lower.contains(tok))
}

/// Strips common YouTube video suffixes like "(Official Video)",
/// "(Official Music Video)", "[Lyrics]", "(Audio)", "(HD)", or trailing
/// noise-only `| ...` tags while preserving `"Artist | Title"` strings.
fn strip_video_noise(title: &str) -> String {
    let mut parts: Vec<&str> = title.split('|').map(str::trim).collect();
    while parts.len() > 1 && is_pipe_video_noise(parts[parts.len() - 1]) {
        parts.pop();
    }
    let mut out = parts.join(" | ");
    for tag in [
        "(official music video)",
        "(official video)",
        "(official audio)",
        "(official lyric video)",
        "(lyric video)",
        "(lyrics)",
        "(audio)",
        "(full video)",
        "(full song)",
        "(hd)",
        "(4k)",
        "[official music video]",
        "[official video]",
        "[official audio]",
        "[lyric video]",
        "[lyrics]",
        "[audio]",
        "[hd]",
        "[4k]",
    ] {
        let lower = out.to_ascii_lowercase();
        if let Some(pos) = lower.find(tag) {
            out.replace_range(pos..pos + tag.len(), "");
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Builds noise-stripped + primary + romanized-tail query variants for
/// cross-source matching.
///
/// The cleaned title runs FIRST so JioSaavn hits direct 320 kbps matches on
/// attempt #1 without wasting an RTT on "(Official Video)" noise. YTM also
/// renders international songs as `"native - romanized"` (e.g.
/// `"すずめ - Suzume (feat. Toaka)"`), so the romanized tail follows cleanly.
/// Strips YouTube's auto-generated topic channel suffix (`" - Topic"`, `"- Topic"`)
/// so artist queries and token matching stay clean across catalogs.
fn strip_topic_suffix(artist: &str) -> &str {
    let trimmed = artist.trim();
    let lower = trimmed.to_ascii_lowercase();
    for suffix in [" - topic", "- topic", " – topic", " — topic"] {
        if lower.ends_with(suffix) {
            return trimmed[..trimmed.len() - suffix.len()].trim();
        }
    }
    trimmed
}

fn cross_source_queries(track: &OnlineTrack) -> Option<(String, String, Vec<String>)> {
    let title = track.title.trim();
    if title.is_empty() {
        return None;
    }
    let cleaned = strip_video_noise(title);
    let primary = if cleaned.is_empty() { title } else { &cleaned };
    let req_title = norm_title(primary);
    if req_title.is_empty() {
        return None;
    }
    let clean_artist = strip_topic_suffix(&track.artist);
    let req_artist = clean_artist.to_lowercase();
    let mut queries: Vec<String> = Vec::new();
    let mut push_unique = |q: String| {
        let trimmed = q.trim().to_string();
        if !trimmed.is_empty() && !queries.contains(&trimmed) {
            queries.push(trimmed);
        }
    };
    let join_q = |t: &str| {
        if clean_artist.is_empty() {
            t.to_string()
        } else {
            format!("{t} {clean_artist}")
        }
    };
    push_unique(join_q(primary));
    if primary != title {
        push_unique(join_q(title));
    }
    if let Some(pos) = title.rfind(" - ") {
        let tail = title[pos + 3..].trim();
        if !tail.is_empty() && tail != title {
            let cleaned_tail = strip_video_noise(tail);
            if !cleaned_tail.is_empty() {
                push_unique(join_q(&cleaned_tail));
            }
            push_unique(join_q(tail));
        }
    }
    Some((req_title, req_artist, queries))
}

/// Checks title containment, artist-word overlap, and plausible duration.
///
/// Identity anchors are bidirectional alphanumeric title containment + artist
/// word overlap. Duration is a ranking signal (releases legitimately drift
/// 15–40 s across platforms) and only > 20% drift disqualifies.
fn cross_source_candidate_matches(
    req_title: &str,
    req_artist: &str,
    req_duration: Option<u32>,
    candidate: &OnlineTrack,
) -> bool {
    let ct = norm_title(&candidate.title);
    let ca = candidate.artist.to_lowercase();
    let title_ok = !ct.is_empty() && (ct.contains(req_title) || req_title.contains(&ct));
    let artist_ok = req_artist.is_empty()
        || req_artist
            .split(|c: char| !c.is_alphanumeric())
            .filter(|tok| tok.chars().all(char::is_alphanumeric))
            .any(|tok| tok.len() >= 2 && ca.contains(tok));
    title_ok && artist_ok && duration_plausible(req_duration, candidate.duration_secs)
}

/// Picks the best-matching candidate ranked by minimum duration drift.
fn pick_best_cross_source<T>(
    candidates: Vec<T>,
    req_title: &str,
    req_artist: &str,
    req_duration: Option<u32>,
    track_of: impl Fn(&T) -> &OnlineTrack,
) -> Option<T> {
    candidates
        .into_iter()
        .filter(|c| cross_source_candidate_matches(req_title, req_artist, req_duration, track_of(c)))
        .min_by_key(|c| duration_drift(req_duration, track_of(c).duration_secs))
}

/// Streaming variant of [`try_cross_source_resolve`]: returns either an already
/// cached JioSaavn file or an open CDN stream ready for the loopback range server.
pub(crate) fn try_cross_source_open_stream(track: &OnlineTrack) -> Option<CrossSourceStream> {
    let Some((req_title, req_artist, queries)) = cross_source_queries(track) else {
        log::info!("saavn cross-source stream skipped for {}: empty title", track.video_id);
        return None;
    };
    let mut total_candidates = 0usize;
    let mut last_cdn_err: Option<String> = None;
    for query in queries {
        let candidates = search_hits_with_timeout(&query, 6, CROSS_SOURCE_SEARCH_TIMEOUT);
        total_candidates += candidates.len();
        let matched = pick_best_cross_source(
            candidates,
            &req_title,
            &req_artist,
            track.duration_secs,
            |h| &h.track,
        );
        if let Some(matched) = matched {
            if let Some(hit) = stream::cached_file(&matched.track.song_id()) {
                log::info!(
                    "saavn cross-source stream cache hit for {} -> {}",
                    track.video_id,
                    matched.track.song_id()
                );
                return Some(CrossSourceStream::Cached(hit));
            }
            // Fast 2-RTT path: decrypt encrypted_media_url directly from the
            // search result without a redundant `song.getDetails` round-trip.
            let opened = match matched.encrypted_media_url.as_deref() {
                Some(enc) => open_saavn_stream_from_encrypted(enc, matched.has_320, true)
                    .or_else(|_| open_saavn_stream(&matched.track, true)),
                None => open_saavn_stream(&matched.track, true),
            };
            match opened {
                Ok(opened) => {
                    log::info!(
                        "saavn cross-source stream opened for {} -> {} ({:?})",
                        track.video_id,
                        matched.track.song_id(),
                        matched.track.title
                    );
                    return Some(CrossSourceStream::Opened(matched.track, opened));
                }
                Err(e) => {
                    log::info!(
                        "saavn cross-source CDN open failed for {} -> {}: {e}",
                        track.video_id,
                        matched.track.song_id()
                    );
                    last_cdn_err = Some(e);
                }
            }
        }
    }
    log::info!(
        "saavn cross-source stream miss for {} (title={:?}, artist={:?}, candidates={total_candidates}, cdn_err={:?})",
        track.video_id,
        track.title,
        track.artist,
        last_cdn_err
    );
    None
}

/// Phase 1 Cross-Source Instant Resolver: attempts to find an exact title + artist + duration
/// match on JioSaavn's direct CDN for a track from another source (e.g. YouTube) so it can
/// resolve in ~200ms via direct HTTPS instead of waiting on slow extractors.
pub(crate) fn try_cross_source_resolve(track: &OnlineTrack) -> Option<PathBuf> {
    let Some((req_title, req_artist, queries)) = cross_source_queries(track) else {
        log::info!("saavn cross-source file skipped for {}: empty title", track.video_id);
        return None;
    };
    let mut total_candidates = 0usize;
    let mut last_cdn_err: Option<String> = None;
    for query in queries {
        let candidates = search_songs_with_timeout(&query, 6, CROSS_SOURCE_SEARCH_TIMEOUT);
        total_candidates += candidates.len();
        let matched = pick_best_cross_source(
            candidates,
            &req_title,
            &req_artist,
            track.duration_secs,
            |t| t,
        );
        if let Some(matched) = matched {
            match resolve_track(&matched, true) {
                Ok(path) => {
                    log::info!(
                        "saavn cross-source file hit for {} -> {}",
                        track.video_id,
                        matched.song_id()
                    );
                    return Some(path);
                }
                Err(e) => {
                    log::info!(
                        "saavn cross-source file download failed for {} -> {}: {e}",
                        track.video_id,
                        matched.song_id()
                    );
                    last_cdn_err = Some(e);
                }
            }
            // The best identity match failed to resolve (dead saavn id?) —
            // keep trying query variants / candidates rather than giving up.
        }
    }
    log::info!(
        "saavn cross-source file miss for {} (title={:?}, artist={:?}, candidates={total_candidates}, cdn_err={:?})",
        track.video_id,
        track.title,
        track.artist,
        last_cdn_err
    );
    None
}

/// Comparison key: lowercase, alphanumeric-only. YTM titles carry
/// punctuation variants ("(feat. Toaka)" vs "feat. Toaka", "E-Wa" vs
/// "E Wa") that break naive substring matching; the kana/kanji/latin
/// letters and digits are all that identify a song.
fn norm_title(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect()
}

/// Relative duration drift (per-mille) between two tracks; `u32::MAX`
/// when either side is unknown — unknown ranks last but never
/// disqualifies.
fn duration_drift(a: Option<u32>, b: Option<u32>) -> u32 {
    match (a, b) {
        (Some(x), Some(y)) if x > 0 && y > 0 => x.abs_diff(y) * 1000 / x.max(y),
        _ => u32::MAX,
    }
}

/// Drift gate: unknown on either side is fine; known drift beyond 20%
/// relative (with a 6 s absolute floor for very short clips) is a
/// different recording — a live/sped-up cut, which differs in title
/// anyway.
fn duration_plausible(a: Option<u32>, b: Option<u32>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) if x > 0 && y > 0 => {
            x.abs_diff(y) <= 6 || x.abs_diff(y) * 100 / x.max(y) <= 20
        }
        _ => true,
    }
}

/// Fetches song details by id (the resolve path — the [`OnlineTrack`] the
/// frontend round-trips carries only the id, not the encrypted URL).
fn song_details(id: &str) -> Result<SongJson, String> {
    let url = format!("{}?__call=song.getDetails&{API_PARAMS}", api_base());
    let client = API_CLIENT
        .as_ref()
        .ok_or_else(|| "saavn details: HTTP client unavailable".to_string())?;
    let resp = client
        .get(&url)
        .query(&[("pids", id)])
        .timeout(API_TIMEOUT)
        .send()
        .map_err(|e| format!("saavn details: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("saavn details: HTTP {}", resp.status()));
    }
    let text = resp.text().map_err(|e| format!("saavn details: {e}"))?;
    let parsed: DetailsJson =
        serde_json::from_str(&text).map_err(|e| format!("saavn details: shape drift ({e})"))?;
    parsed
        .songs
        .iter()
        .filter_map(|v| serde_json::from_value::<SongJson>(v.clone()).ok())
        .find(|s| s.id.as_deref().is_some_and(|sid| sid == id))
        .ok_or_else(|| "saavn details: song missing from response".into())
}

/// Decrypts `encrypted_media_url`: base64 → DES-ECB(`MEDIA_KEY`) with PKCS7
/// unpadding via the `ecb` crate → `https://aac.saavncdn.com/…_96.mp4`
/// (live-verified 2026-11-01).  Defense in depth: the plaintext must be an
/// https aac.saavncdn.com URL — it came from a third-party API and is about
/// to be fetched.
fn decrypt_media_url(enc: &str) -> Option<String> {
    use base64::Engine as _;
    use des::cipher::generic_array::GenericArray;
    use des::cipher::{BlockDecryptMut, KeyInit, block_padding::Pkcs7};

    type DesEcb = ecb::Decryptor<des::Des>;

    let mut buf = base64::engine::general_purpose::STANDARD
        .decode(enc.trim())
        .ok()?;
    if buf.is_empty() || buf.len() % 8 != 0 {
        return None;
    }
    let url = String::from_utf8(
        DesEcb::new(GenericArray::from_slice(MEDIA_KEY))
            .decrypt_padded_vec_mut::<Pkcs7>(&mut buf)
            .ok()?,
    )
    .ok()?;
    let valid = parse_safe_https_url(&url).is_some_and(|parsed| {
        parsed.host_str() == Some("aac.saavncdn.com") && parsed.path().contains("_96.")
    });
    valid.then_some(url)
}

/// Quality-aware bitrate ladder (#54 + audio quality settings).
fn media_candidates_with_quality(base: &str, has_320: bool, quality: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    match quality {
        "low" => {
            candidates.push(base.to_string());
        }
        "normal" => {
            candidates.push(base.replace("_96.mp4", "_160.mp4"));
            candidates.push(base.to_string());
        }
        _ => {
            if has_320 {
                candidates.push(base.replace("_96.mp4", "_320.mp4"));
            }
            candidates.push(base.replace("_96.mp4", "_160.mp4"));
            candidates.push(base.to_string());
        }
    }
    candidates.dedup();
    candidates
}

#[cfg(test)]
fn media_candidates(base: &str, has_320: bool) -> Vec<String> {
    let mut candidates = Vec::new();
    if has_320 {
        candidates.push(base.replace("_96.mp4", "_320.mp4"));
    }
    candidates.push(base.to_string());
    candidates
}

/// Real fetcher: GET the direct CDN URL, size-capped, whole-body buffer
/// (a track is ~10 MB; streaming to disk adds failure modes the buffer
/// doesn't have).
fn fetch_audio(url: &str, timeout: Duration) -> Result<Vec<u8>, String> {
    if !is_safe_saavn_media_url(url) {
        return Err("saavn download: rejected untrusted media url".into());
    }
    let client = MEDIA_CLIENT
        .as_ref()
        .ok_or_else(|| "saavn download: HTTP client unavailable".to_string())?;
    let resp = client
        .get(url)
        .timeout(timeout)
        .send()
        .map_err(|e| format!("saavn download: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("saavn download: HTTP {}", resp.status()));
    }
    // A 200 with a non-audio body (bot wall, error page) ≥ MIN_FILE_BYTES
    // would otherwise land as a cached "track" forever — same gate as the
    // Piped/Invidious fast path.
    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !ctype.starts_with("audio/") {
        return Err(format!("saavn download: content-type `{ctype}` is not audio"));
    }
    // Cap BEFORE reading so a drifted/renamed URL can't buffer gigabytes.
    let len = resp.content_length().unwrap_or(0);
    if len > MAX_AUDIO_BYTES {
        return Err(format!("saavn download: {len} B exceeds the cap"));
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    resp.take(MAX_AUDIO_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("saavn download: {e}"))?;
    Ok(bytes)
}

/// Verifies + lands the audio in the stream cache: `MIN_FILE_BYTES` check,
/// `.part` first → atomic rename (a killed resolve never leaves a
/// "complete" file short of bytes), prune.  Cover art is shadowed by
/// [`resolve_track`] (spawned before the download, joined on success).
/// Split from the network path so tests can land fixture bytes hermetically.
fn land_audio(track: &OnlineTrack, bytes: &[u8]) -> Result<PathBuf, String> {
    if (bytes.len() as u64) < stream::MIN_FILE_BYTES {
        return Err(format!(
            "saavn download suspiciously small ({} B)",
            bytes.len()
        ));
    }
    let dir = stream::cache_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("cache dir: {e}"))?;
    // Windows-safe encoding (`:` is reserved there — os error 87 on rename);
    // the lookup side sanitizes identically via stream::cache_file_name.
    let final_path = dir.join(stream::cache_file_name(&track.song_id(), "mp4"));
    let part = dir.join(stream::cache_file_name(&track.song_id(), "part"));
    std::fs::write(&part, bytes).map_err(|e| format!("saavn cache write: {e}"))?;
    std::fs::rename(&part, &final_path).map_err(|e| format!("saavn cache rename: {e}"))?;
    stream::write_track_sidecar(&final_path, track);
    stream::prune_cache_to_cap();
    Ok(final_path)
}

/// Per-id download locks (the saavn twin of stream.rs's `video_lock`).
fn id_lock(id: &str) -> Arc<Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let mut map = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(id.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

// ---------------------------------------------------------------------------
// String helpers
// ---------------------------------------------------------------------------

/// JioSaavn HTML-escapes user-visible strings ("Believer&quot;") — the web
/// client renders them; we must decode.  `&amp;` LAST so escaped entities
/// survive one pass intact.
fn unescape_html(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&#039;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// 150×150 search thumbs → 500×500 (the CDN serves any size in the URL).
fn upscale_image(url: &str) -> String {
    url.replace("150x150", "500x500")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::online::stream::test_support::TestCache;

    /// Real ciphertext captured live 2026-11-01 (Believer — Imagine Dragons),
    /// decrypts to the exact URL HEAD-verified at HTTP 200 / audio/mp4.
    const LIVE_CT: &str = "ID2ieOjCrwfgWvL5sXl4B1ImC5QfbsDy3oAkJDMbq8VkXOZU65DcFdrDhsTWIRT7u/8vMld9DHecVMFCBmD5/Rw7tS9a8Gtq";
    const LIVE_PT_96: &str = "https://aac.saavncdn.com/248/46944eb7b4b31f5b0abf5eb2e1be2d2a_96.mp4";

    #[test]
    fn decrypt_matches_live_verified_url() {
        assert_eq!(decrypt_media_url(LIVE_CT).as_deref(), Some(LIVE_PT_96));
    }

    #[test]
    fn decrypt_rejects_garbage() {
        assert!(decrypt_media_url("").is_none());
        assert!(decrypt_media_url("   ").is_none());
        assert!(decrypt_media_url("!!! not base64 !!!").is_none());
        // 5 bytes — not block-aligned.
        assert!(decrypt_media_url("c2hvcnQ=").is_none());
        // 19 bytes — also not block-aligned.
        assert!(decrypt_media_url("AAAAAAAAAAAAAAAAAAAAAAAAAA==").is_none());
    }

    #[test]
    fn decrypt_allowlist_rejects_non_saavncdn_plaintext() {
        // Valid PKCS7-padded DES-ECB ciphertext of a well-formed but
        // non-saavncdn URL — exercises the URL allowlist branch (the last
        // defense before the app fetches a third-party-chosen URL).
        use base64::Engine as _;
        use des::cipher::generic_array::GenericArray;
        use des::cipher::block_padding::Pkcs7;
        use des::cipher::{BlockEncryptMut, KeyInit};

        type DesEcbEnc = ecb::Encryptor<des::Des>;
        let plaintext = b"https://evil.example.com/a_96.mp4";
        let ct = DesEcbEnc::new(GenericArray::from_slice(MEDIA_KEY))
            .encrypt_padded_vec_mut::<Pkcs7>(plaintext);
        let enc = base64::engine::general_purpose::STANDARD.encode(ct);
        assert!(decrypt_media_url(&enc).is_none(), "allowlist must reject");
    }

    #[test]
    fn quality_ladder_respects_tiers() {
        let base = "https://aac.saavncdn.com/248/x_96.mp4";
        // Streaming default (high): 320 first when declared, then 160, 96.
        let high = media_candidates_with_quality(base, true, "high");
        assert_eq!(high[0], "https://aac.saavncdn.com/248/x_320.mp4");
        assert!(high.contains(&base.to_string()));
        // "lossless" is not a saavn rung — falls into the high ladder.
        assert_eq!(media_candidates_with_quality(base, true, "lossless"), high);
        // Download tier "normal": 160 first, never 320 even when declared.
        let normal_dl = media_candidates_with_quality(base, true, "normal");
        assert_eq!(normal_dl[0], "https://aac.saavncdn.com/248/x_160.mp4");
        assert!(!normal_dl.iter().any(|u| u.contains("_320")));
        // "low" streams/downloads the 96 baseline only.
        assert_eq!(media_candidates_with_quality(base, true, "low"), vec![base.to_string()]);
        // No 320 declared: the high ladder skips straight past it.
        assert!(!media_candidates_with_quality(base, false, "high")
            .iter()
            .any(|u| u.contains("_320")));
    }

    #[test]
    fn ids_outside_the_charset_never_resolve_or_map() {
        assert!(valid_saavn_id("BeXBcbVK"));
        assert!(valid_saavn_id("0W6DtW_N"));
        assert!(!valid_saavn_id(""));
        assert!(!valid_saavn_id("../evil"));
        assert!(!valid_saavn_id("a/b"));
        assert!(!valid_saavn_id("with space"));
        assert!(!valid_saavn_id("a.mp4"));
        // Search rows with hostile ids are dropped, not mapped.
        let row: SongJson = serde_json::from_str(
            r#"{"id":"../evil","type":"song","title":"T"}"#,
        )
        .expect("row parses");
        assert!(song_to_track(row).is_none());
        // And the resolve path rejects them even round-tripped from IPC.
        let bad = OnlineTrack {
            video_id: "../evil".into(),
            title: "T".into(),
            artist: String::new(),
            album: String::new(),
            duration_secs: None,
            thumbnail: None,
            cached: false,
            source: SOURCE.into(),
            artist_browse_id: None,
        };
        assert!(resolve_track(&bad, true).is_err());
    }

    #[test]
    fn env_overrides_base_url() {
        assert_eq!(base_from(Some("http://localhost:8080/")), "http://localhost:8080");
        assert_eq!(base_from(Some("  ")), API_BASE, "blank env = default");
        assert_eq!(base_from(None), API_BASE);
    }

    #[test]
    fn media_ladder_prefers_320_and_always_keeps_the_baseline() {
        let ladder = media_candidates(LIVE_PT_96, true);
        assert_eq!(ladder.len(), 2, "_320 rung + baseline");
        assert!(ladder[0].ends_with("_320.mp4"), "anchored substitution: {}", ladder[0]);
        assert_eq!(ladder[1], LIVE_PT_96);
        // Without a 320 declaration: baseline only.
        assert_eq!(media_candidates(LIVE_PT_96, false), vec![LIVE_PT_96.to_string()]);
    }

    #[test]
    fn search_parse_survives_drift_and_html_entities() {
        // Cache-touching via badge_cached → must hold the cache gate (#48).
        let _tc = TestCache::acquire();
        // Malformed rows (skipped, not fatal), numeric duration (coerced),
        // HTML entities (decoded), null artist name (dropped).
        let body = r#"{"results":[
            {"id":"a1","type":"song","title":"A &amp; B","image":"https://c.saavncdn.com/x/150x150.jpg",
             "more_info":{"duration":204,"album":"X &quot;Y&quot;","320kbps":"true",
                          "encrypted_media_url":"CT",
                          "artistMap":{"primary_artists":[{"name":"P1"},{"name":null}]}}},
            {"id":"r1","type":"radio","title":"mix"},
            {"garbage":true},
            42
        ]}"#;
        let parsed: SearchJson = serde_json::from_str(body).expect("outer parse");
        let tracks: Vec<OnlineTrack> = parsed
            .results
            .iter()
            .filter_map(|v| serde_json::from_value::<SongJson>(v.clone()).ok())
            .filter_map(song_to_track)
            .collect();
        assert_eq!(tracks.len(), 1, "only the valid song row survives");
        let t = &tracks[0];
        assert_eq!(t.video_id, "a1");
        assert_eq!(t.title, "A & B");
        assert_eq!(t.album, "X \"Y\"");
        assert_eq!(t.artist, "P1");
        assert_eq!(t.duration_secs, Some(204));
        assert_eq!(t.source, "saavn");
        assert_eq!(
            t.thumbnail.as_deref(),
            Some("https://c.saavncdn.com/x/500x500.jpg")
        );
        assert_eq!(t.song_id(), "saavn:a1");
    }

    #[test]
    fn resolve_lands_verified_file_in_cache() {
        let _tc = TestCache::acquire();
        let track = OnlineTrack {
            video_id: "BeXBcbVK".into(),
            title: "Believer".into(),
            artist: "Imagine Dragons".into(),
            album: String::new(),
            duration_secs: Some(204),
            thumbnail: None,
            cached: false,
            source: SOURCE.into(),
            artist_browse_id: None,
        };
        // Below MIN_FILE_BYTES → honest error, nothing on disk.
        assert!(land_audio(&track, &[0u8; 1024]).is_err());
        // Fixture bytes, no network: lands under the saavn: namespace with
        // the Windows-safe encoding (`:` is a reserved filename byte there
        // — os error 87; the raw id stays the namespace/index key).
        let path = land_audio(&track, &[0xA5u8; 64 * 1024]).expect("resolve lands");
        assert!(
            path.file_name().and_then(|n| n.to_str()) == Some("saavn_BeXBcbVK.mp4"),
            "wrong cache stem: {path:?}"
        );
        // Windows note: only the FILE NAME may be checked — the full path
        // legitimately contains the drive colon (`C:`).
        assert!(!path.file_name().unwrap().to_str().unwrap().contains(':'), "colon in filename");
        assert_eq!(stream::cached_file(&track.song_id()), Some(path.clone()));
        // No .part residue after the atomic rename (sanitized too).
        assert!(!stream::cache_dir().join("saavn_BeXBcbVK.part").exists());
    }

    /// Live end-to-end: search → resolve → playable file on disk.  Opt-in:
    ///   MUSICO_LIVE_TESTS=1 cargo test -p musico_core live_saavn -- --ignored --nocapture
    #[test]
    #[ignore = "network test — run with MUSICO_LIVE_TESTS=1"]
    fn live_saavn_search_and_resolve() {
        let _tc = TestCache::acquire();
        let tracks = search_songs("believer imagine dragons", SEARCH_MERGE_LIMIT);
        assert!(!tracks.is_empty(), "saavn search returned nothing");
        assert!(tracks.iter().all(|t| t.source == SOURCE), "source tag missing");
        let first = tracks.first().expect("checked non-empty");
        let path = resolve_track(first, true).expect("resolve");
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        assert!(size >= 1024 * 1024, "320 kbps track suspiciously small: {size} B");
        println!(
            "saavn resolved {} → {} B ({} s metadata)",
            path.display(),
            size,
            first.duration_secs.unwrap_or(0)
        );
        let _ = std::fs::remove_file(&path);
    }

    // -- cross-source matching gates (hermetic) ------------------------------

    #[test]
    fn duration_drift_and_plausibility() {
        // Shinunoga E-Wa: YTM 215 s, saavn's single edit 185 s — 14% drift
        // (139‰), the case the old ±4 s window rejected outright.
        assert!(duration_plausible(Some(215), Some(185)));
        assert_eq!(duration_drift(Some(215), Some(185)), 139);
    }

    #[test]
    fn duration_plausible_rejects_different_recordings() {
        // A live/sped-up cut at ~2x length is a different recording.
        assert!(!duration_plausible(Some(215), Some(430)));
        // Tiny-clip floor: 6 s absolute always passes.
        assert!(duration_plausible(Some(20), Some(24)));
        // Unknown on either side never disqualifies.
        assert!(duration_plausible(None, Some(185)));
        assert!(duration_plausible(Some(215), None));
        assert!(duration_plausible(Some(0), Some(185)));
    }

    #[test]
    fn norm_title_ignores_punctuation_and_scripts_mix() {
        // "(feat. Toaka)" vs "feat. Toaka" — parens/periods must vanish.
        assert_eq!(norm_title("Suzume (feat. Toaka)"), norm_title("Suzume feat. Toaka"));
        // "E-Wa" vs "E Wa".
        assert_eq!(norm_title("Shinunoga E-Wa"), norm_title("Shinunoga E Wa"));
        // Kana survives as identity, casing does not.
        assert_eq!(norm_title("すずめ - Suzume"), norm_title("すずめ - SUZUME"));
    }

    #[test]
    fn search_hits_preserve_direct_encrypted_media_url() {
        let _tc = TestCache::acquire();
        let body = format!(
            r#"{{"results":[{{"id":"BeXBcbVK","type":"song","title":"Believer",
            "more_info":{{"duration":"204","320kbps":"true","encrypted_media_url":"{LIVE_CT}",
            "artistMap":{{"primary_artists":[{{"name":"Imagine Dragons"}}]}}}}}}]}}"#
        );
        let hits = parse_search_hits(&body, 6);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].has_320);
        assert_eq!(hits[0].encrypted_media_url.as_deref(), Some(LIVE_CT));
        assert_eq!(
            decrypt_media_url(hits[0].encrypted_media_url.as_deref().unwrap()).as_deref(),
            Some(LIVE_PT_96)
        );
    }

    fn test_track(video_id: &str, title: &str, artist: &str, duration_secs: Option<u32>) -> OnlineTrack {
        OnlineTrack {
            video_id: video_id.into(),
            title: title.into(),
            artist: artist.into(),
            album: String::new(),
            duration_secs,
            thumbnail: None,
            cached: false,
            source: String::new(),
            artist_browse_id: None,
        }
    }

    #[test]
    fn cross_source_queries_includes_romanized_tail_and_skips_blank() {
        let blank = test_track("x", "   ", "Artist", None);
        assert!(cross_source_queries(&blank).is_none());

        let mixed = test_track("v1", "すずめ - Suzume (feat. Toaka)", "RADWIMPS", Some(236));
        let (req_title, req_artist, queries) = cross_source_queries(&mixed).unwrap();
        assert_eq!(req_title, "すずめsuzumefeattoaka");
        assert_eq!(req_artist, "radwimps");
        assert_eq!(
            queries,
            vec![
                "すずめ - Suzume (feat. Toaka) RADWIMPS",
                "Suzume (feat. Toaka) RADWIMPS",
            ]
        );
    }

    #[test]
    fn pick_best_cross_source_matches_punctuation_and_ranks_by_duration() {
        let candidates = vec![
            test_track("far", "Suzume feat. Toaka", "RADWIMPS", Some(210)),
            test_track("best", "Suzume (feat. Toaka)", "Radwimps, Toaka", Some(235)),
            test_track("wrong-artist", "Suzume", "Cover Band", Some(236)),
        ];
        let best = pick_best_cross_source(
            candidates,
            &norm_title("Suzume (feat. Toaka)"),
            "radwimps",
            Some(236),
            |t| t,
        )
        .expect("matching candidate expected");
        assert_eq!(best.video_id, "best");
    }

    #[test]
    fn strip_video_noise_cleans_youtube_suffixes_and_preserves_artist_pipe_title() {
        assert_eq!(
            strip_video_noise("Blinding Lights (Official Audio)"),
            "Blinding Lights"
        );
        assert_eq!(
            strip_video_noise("Starboy [Official Music Video] | HD"),
            "Starboy"
        );
        assert_eq!(
            strip_video_noise("Tum Hi Ho | Official Video | T-Series"),
            "Tum Hi Ho"
        );
        assert_eq!(
            strip_video_noise("Arijit Singh | Tum Hi Ho"),
            "Arijit Singh | Tum Hi Ho"
        );
        let yt = test_track("v2", "Blinding Lights (Official Video)", "The Weeknd", Some(200));
        let (_, _, queries) = cross_source_queries(&yt).unwrap();
        assert_eq!(
            queries.first().map(String::as_str),
            Some("Blinding Lights The Weeknd"),
            "cleaned title must be tried before noisy raw title"
        );
    }

    #[test]
    fn decrypt_rejects_userinfo_port_http_and_query_smuggling() {
        use base64::Engine as _;
        use des::cipher::block_padding::Pkcs7;
        use des::cipher::generic_array::GenericArray;
        use des::cipher::{BlockEncryptMut, KeyInit};

        type DesEcbEnc = ecb::Encryptor<des::Des>;
        for plaintext in [
            "http://aac.saavncdn.com/248/a_96.mp4",
            "https://evil.com@aac.saavncdn.com/248/a_96.mp4",
            "https://aac.saavncdn.com:8443/248/a_96.mp4",
            "https://aac.saavncdn.com/248/a.mp4?q=_96.",
        ] {
            let ct = DesEcbEnc::new(GenericArray::from_slice(MEDIA_KEY))
                .encrypt_padded_vec_mut::<Pkcs7>(plaintext.as_bytes());
            let enc = base64::engine::general_purpose::STANDARD.encode(ct);
            assert!(decrypt_media_url(&enc).is_none(), "must reject {plaintext}");
        }
    }

    #[test]
    fn saavn_redirect_policies_block_downgrades_ips_and_off_cdn_hosts() {
        let u = |s: &str| reqwest::Url::parse(s).unwrap();

        assert!(validate_saavn_media_redirect(
            &[u("https://aac.saavncdn.com/248/a_320.mp4")],
            &u("https://cdn.saavncdn.com/248/a_320.mp4"),
        )
        .is_ok());
        assert!(validate_saavn_media_redirect(
            &[u("https://aac.saavncdn.com/248/a_320.mp4")],
            &u("http://aac.saavncdn.com/248/a_320.mp4"),
        )
        .is_err());
        assert!(validate_saavn_media_redirect(
            &[u("https://aac.saavncdn.com/248/a_320.mp4")],
            &u("https://evilsaavncdn.com/a_320.mp4"),
        )
        .is_err());
        assert!(validate_saavn_media_redirect(
            &[u("https://aac.saavncdn.com/248/a_320.mp4")],
            &u("https://127.0.0.1/a_320.mp4"),
        )
        .is_err());

        assert!(validate_saavn_api_redirect(
            &[u("https://www.jiosaavn.com/api.php")],
            &u("https://api.jiosaavn.com/api.php"),
        )
        .is_ok());
        assert!(validate_saavn_api_redirect(
            &[u("https://www.jiosaavn.com/api.php")],
            &u("https://evil.example.com/api.php"),
        )
        .is_err());
        assert!(validate_saavn_api_redirect(
            &[u("http://localhost:8080/api.php")],
            &u("http://localhost:8080/v2/api.php"),
        )
        .is_ok());
        assert!(validate_saavn_api_redirect(
            &[u("http://localhost:8080/api.php")],
            &u("http://169.254.169.254/latest/meta-data"),
        )
        .is_err());
    }

    #[test]
    fn strip_topic_suffix_cleans_ytm_topic_channels() {
        assert_eq!(strip_topic_suffix("Mehul Mahesh - Topic"), "Mehul Mahesh");
        assert_eq!(strip_topic_suffix("Arijit Singh - topic "), "Arijit Singh");
        assert_eq!(strip_topic_suffix("RADWIMPS"), "RADWIMPS");
    }

    #[test]
    fn cross_source_queries_strips_topic_and_matches_candidate() {
        let track = OnlineTrack {
            video_id: "a-HEb1vJhQ0".into(),
            title: "Zulfein (Official Video)".into(),
            artist: "Mehul Mahesh - Topic".into(),
            album: String::new(),
            duration_secs: Some(192),
            thumbnail: None,
            cached: false,
            source: "yt".into(),
            artist_browse_id: None,
        };
        let (req_title, req_artist, queries) = cross_source_queries(&track).expect("queries");
        assert_eq!(req_title, "zulfein");
        assert_eq!(req_artist, "mehul mahesh");
        assert_eq!(queries[0], "Zulfein Mehul Mahesh");

        let candidate = OnlineTrack {
            video_id: "98P7gblJ".into(),
            title: "Zulfein".into(),
            artist: "Mehul Mahesh".into(),
            album: "Zulfein".into(),
            duration_secs: Some(195),
            thumbnail: None,
            cached: false,
            source: SOURCE.into(),
            artist_browse_id: None,
        };
        assert!(cross_source_candidate_matches(
            &req_title,
            &req_artist,
            track.duration_secs,
            &candidate
        ));
    }
}
