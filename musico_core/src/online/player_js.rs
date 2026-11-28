//! YouTube `base.js` discovery, `signatureTimestamp` / public WAA API key
//! extraction, live `base.js` URL-builder instrumentation, `signatureCipher` +
//! `n`-parameter URL rewriting, and the platform-agnostic bridge for Android
//! headless-WebView BotGuard PoToken minting & V8 execution.
//!
//! Security invariants:
//! - Player script URLs are strictly allowlisted to `https://www.youtube.com`
//!   and `https://music.youtube.com` under `/s/player/.../base.js` (port 443,
//!   no userinfo, no path traversal).
//! - Response bodies are strictly capped (`6 MiB` for `base.js`, `512 KiB`
//!   for bootstrap pages).
//! - Zero hardcoded Google/YouTube API keys: the public JNN/WAA key is
//!   extracted dynamically from YouTube's own `base.js` at runtime (supporting
//!   both `player_ias` assignment `=` and `player_es6` object-literal `:` forms).

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

const IFRAME_API_URL: &str = "https://www.youtube.com/iframe_api";
const EMBED_BOOTSTRAP_URL: &str = "https://www.youtube.com/embed/dQw4w9WgXcQ";
const UA_WEB: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const PLAYER_TTL: Duration = Duration::from_secs(6 * 3600);
const PLAYER_FAIL_COOLDOWN: Duration = Duration::from_secs(60);
const MAX_BOOTSTRAP_BYTES: u64 = 512 * 1024;
const MAX_PLAYER_JS_BYTES: u64 = 6 * 1024 * 1024;
const MAX_TRANSFORM_OUTPUT_LEN: usize = 4096;
const TRANSFORM_CACHE_CAP: usize = 256;
const MIN_BRIDGE_TIMEOUT_MS: u64 = 300;
const MAX_BRIDGE_TIMEOUT_MS: u64 = 18_000;

/// Minted BotGuard Proof-of-Origin tokens bound to a visitor session & video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoTokenBundle {
    /// Bound to `visitorData` — sent in `serviceIntegrityDimensions.poToken`.
    pub player_token: String,
    /// Bound to `videoId` — appended as `&pot=` on `googlevideo.com` URLs.
    pub video_token: String,
    /// The `visitorData` session identifier the tokens were bound to.
    pub visitor_data: String,
}

/// Platform bridge registered by Android (headless locked-down WebView) or
/// unit-test mocks. Desktop builds leave this unregistered and continue using
/// tokenless InnerTube clients + `yt-dlp`.
pub trait PlatformYouTubeBridge: Send + Sync {
    /// Mints a BotGuard PoToken pair for `(video_id, visitor_data)` using the
    /// dynamically extracted public WAA/JNN API key within `timeout_ms`.
    fn mint_po_token(
        &self,
        video_id: &str,
        visitor_data: &str,
        waa_api_key: &str,
        timeout_ms: u64,
    ) -> Option<PoTokenBundle>;

    /// Loads an instrumented YouTube `base.js` once per `player_hash` into the
    /// isolated network-blocked V8 WebView, exposing `globalThis.__musico_url_builder`.
    fn load_player_js(
        &self,
        player_hash: &str,
        instrumented_js: &str,
        timeout_ms: u64,
    ) -> bool;

    /// Invokes `globalThis.__musico_url_builder(media_url, sig_param, signature)`
    /// inside the loaded V8 isolate and returns the solved URL string (from which
    /// Rust extracts only the solved `n` and `sig_param` values, dropping `alr=yes`).
    fn solve_player_url(
        &self,
        player_hash: &str,
        media_url: &str,
        sig_param: &str,
        signature: &str,
        timeout_ms: u64,
    ) -> Option<String>;
}

static PLATFORM_BRIDGE: OnceLock<Arc<dyn PlatformYouTubeBridge>> = OnceLock::new();

/// Registers the platform YouTube bridge once during native initialization.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn register_platform_bridge(bridge: Arc<dyn PlatformYouTubeBridge>) {
    let _ = PLATFORM_BRIDGE.set(bridge);
}

/// Returns true when a platform bridge (e.g. Android WebView BotGuard/V8) is
/// available in this process.
pub(crate) fn has_platform_bridge() -> bool {
    PLATFORM_BRIDGE.get().is_some()
}

/// Parsed artifacts extracted from the active YouTube `base.js` player script.
/// Note: the full ~3 MB JS body is NOT retained in Rust heap once loaded into
/// the Android V8 isolate.
#[derive(Debug, Clone)]
pub(crate) struct PlayerJsInfo {
    pub player_hash: String,
    pub player_url: String,
    pub signature_timestamp: Option<u64>,
    pub waa_api_key: Option<String>,
    pub url_builder_fn: Option<String>,
    pub v8_loaded: bool,
}

type PlayerCacheState = Option<Result<(PlayerJsInfo, Instant), Instant>>;

#[allow(clippy::incompatible_msrv)]
static PLAYER_CACHE: LazyLock<Mutex<PlayerCacheState>> = LazyLock::new(|| Mutex::new(None));

#[allow(clippy::incompatible_msrv)]
static N_CACHE: LazyLock<Mutex<HashMap<(String, String), String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[allow(clippy::incompatible_msrv)]
static SIG_CACHE: LazyLock<Mutex<HashMap<(String, String), String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[allow(clippy::incompatible_msrv)]
static PLAYER_HTTP: LazyLock<Option<reqwest::blocking::Client>> = LazyLock::new(|| {
    reqwest::blocking::Client::builder()
        .user_agent(UA_WEB)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::none())
        .tcp_nodelay(true)
        .pool_max_idle_per_host(2)
        .build()
        .ok()
});

fn remaining_timeout_ms(deadline: Instant) -> Option<u64> {
    let rem = deadline.saturating_duration_since(Instant::now());
    let ms = rem.as_millis() as u64;
    if ms < MIN_BRIDGE_TIMEOUT_MS {
        None
    } else {
        Some(ms.min(MAX_BRIDGE_TIMEOUT_MS))
    }
}

/// Strictly validates a YouTube `base.js` player script URL.
pub(crate) fn is_trusted_player_js_url(raw: &str) -> bool {
    if raw.len() > 512 || raw.contains("..") || raw.contains('\\') || raw.contains('\0') {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    if url.scheme() != "https" || url.port().is_some() {
        return false;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    if !matches!(host, "www.youtube.com" | "music.youtube.com") {
        return false;
    }
    let path = url.path();
    path.starts_with("/s/player/") && path.ends_with("/base.js")
}

/// Extracts `signatureTimestamp` (numeric `sts`) from `base.js`.
pub(crate) fn extract_signature_timestamp(js: &str) -> Option<u64> {
    let marker = "signatureTimestamp:";
    let idx = js.find(marker)?;
    let rest = &js[idx + marker.len()..];
    let digits: String = rest
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .map(|b| b as char)
        .collect();
    if digits.len() < 4 || digits.len() > 8 {
        return None;
    }
    digits.parse::<u64>().ok()
}

/// Extracts the public JNN/WAA `X-Goog-Api-Key` from `base.js` without
/// hardcoding any key literal in source code.
///
/// Supports both `player_ias` assignment (`c["X-Goog-Api-Key"]="..."`) and
/// `player_es6` object-literal (`{["X-Goog-Api-Key"]:"..."}` / `"X-Goog-Api-Key":"..."`).
pub(crate) fn extract_waa_api_key(js: &str) -> Option<String> {
    let marker = "X-Goog-Api-Key";
    let bytes = js.as_bytes();
    let mut offset = 0usize;
    while let Some(rel) = js[offset..].find(marker) {
        let mut i = offset + rel + marker.len();
        offset = i;
        // Skip closing quote (if any), optional `]`, whitespace, and `=` or `:`.
        if matches!(bytes.get(i), Some(b'"' | b'\'')) {
            i += 1;
        }
        while matches!(bytes.get(i), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            i += 1;
        }
        if bytes.get(i) == Some(&b']') {
            i += 1;
        }
        while matches!(bytes.get(i), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            i += 1;
        }
        if !matches!(bytes.get(i), Some(b'=' | b':')) {
            continue;
        }
        i += 1;
        while matches!(bytes.get(i), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            i += 1;
        }
        let Some(&quote) = bytes.get(i).filter(|&&b| b == b'"' || b == b'\'') else {
            continue;
        };
        i += 1;
        let start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i >= bytes.len() {
            continue;
        }
        let candidate = &js[start..i];
        if (25..=64).contains(&candidate.len())
            && candidate
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Some(candidate.to_string());
        }
    }
    None
}

/// Extracts the player hash segment from a `/s/player/<hash>/...` URL.
pub(crate) fn extract_player_hash(url: &str) -> Option<String> {
    let rest = url.split("/s/player/").nth(1)?;
    let hash = rest.split('/').next()?;
    if (6..=32).contains(&hash.len())
        && hash
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(hash.to_string())
    } else {
        None
    }
}

/// Extracts the `player/<hash>/` identifier from YouTube's `iframe_api` stub.
fn extract_hash_from_iframe_api(body: &str) -> Option<String> {
    for prefix in ["player\\/", "player/"] {
        if let Some(idx) = body.find(prefix) {
            let rest = &body[idx + prefix.len()..];
            let hash: String = rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .map(|b| b as char)
                .collect();
            if (6..=32).contains(&hash.len()) {
                return Some(hash);
            }
        }
    }
    None
}

/// Extracts `"jsUrl":"/s/player/.../base.js"` from a YouTube embed/watch page.
fn extract_js_url_from_html(html: &str) -> Option<String> {
    let key = "\"jsUrl\":\"";
    let idx = html.find(key)?;
    let rest = &html[idx + key.len()..];
    let end = rest.find('"')?;
    let raw = rest[..end].replace("\\/", "/");
    let full = if raw.starts_with('/') {
        format!("https://www.youtube.com{raw}")
    } else {
        raw
    };
    if is_trusted_player_js_url(&full) {
        Some(full)
    } else {
        None
    }
}

fn is_js_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_js_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn is_valid_js_ident(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && is_js_ident_start(bytes[0])
        && bytes[1..].iter().all(|&b| is_js_ident_continue(b))
}

/// Locates YouTube's internal 3-parameter playback URL builder function inside
/// `base.js` (e.g. `$o=function(a,b,c){...a.set("alr","yes");c&&(c=...)}` in
/// `player_ias` or `ZH=function(a,b="",c=""){...a.set("alr","yes");c&&(c=...)}`
/// in `player_es6`).
///
/// Calling this function inside the player closure with `(url, sp, s)` runs
/// YouTube's own exact `signatureCipher` decipher AND `n`-challenge transform
/// regardless of string-table / XOR obfuscation changes.
pub(crate) fn extract_url_builder_fn(js: &str) -> Option<String> {
    let marker = ".set(\"alr\",\"yes\");";
    let mut offset = 0usize;
    while let Some(rel) = js[offset..].find(marker) {
        let pos = offset + rel;
        offset = pos + marker.len();
        // Check that immediately after `.set("alr","yes");` comes `<c>&&(<c>=`
        // (the signature assignment branch on the 3rd parameter).
        let after_end = (pos + marker.len() + 24).min(js.len());
        let after = &js[pos + marker.len()..after_end];
        if !after.contains("&&(") {
            continue;
        }
        // Look backward up to 160 bytes for `<ident>=function(<p1>,<p2>,<p3>){`
        let win_start = pos.saturating_sub(160);
        let before = &js[win_start..pos];
        let Some(fn_rel) = before.rfind("=function(") else {
            continue;
        };
        let eq_pos = win_start + fn_rel;
        // Parse the parameter list inside `function(...)` and require 3 params.
        let params_start = eq_pos + "=function(".len();
        let Some(params_close_rel) = js[params_start..pos].find(')') else {
            continue;
        };
        let params = &js[params_start..params_start + params_close_rel];
        let param_count = params.split(',').filter(|p| !p.trim().is_empty()).count();
        if param_count != 3 {
            continue;
        }
        let third_param = params
            .split(',')
            .nth(2)
            .map(|p| p.split('=').next().unwrap_or("").trim())
            .unwrap_or("");
        if third_param.is_empty() || !after.starts_with(&format!("{third_param}&&({third_param}=")) {
            continue;
        }
        // Extract `<ident>` immediately preceding `=function(`.
        let bytes = js.as_bytes();
        let mut id_start = eq_pos;
        while id_start > 0 && is_js_ident_continue(bytes[id_start - 1]) {
            id_start -= 1;
        }
        let ident = &js[id_start..eq_pos];
        if is_valid_js_ident(ident) {
            return Some(ident.to_string());
        }
    }
    None
}

/// Injects `globalThis.__musico_url_builder = <fn_name>;` right before the
/// player closure's closing `})(_yt_player);` so the isolated V8 WebView can
/// invoke YouTube's own playback URL builder cleanly without modifying any
/// internal obfuscated functions.
pub(crate) fn instrument_player_js(js: &str, fn_name: &str) -> Option<String> {
    if !is_valid_js_ident(fn_name) {
        return None;
    }
    let tail_marker = "})(_yt_player);";
    let tail_pos = js.rfind(tail_marker)?;
    let hook = format!("\nglobalThis.__musico_url_builder = {fn_name};\n");
    let mut out = String::with_capacity(js.len() + hook.len());
    out.push_str(&js[..tail_pos]);
    out.push_str(&hook);
    out.push_str(&js[tail_pos..]);
    Some(out)
}

fn read_capped(resp: reqwest::blocking::Response, cap: u64) -> Result<String, String> {
    let mut buf = Vec::new();
    resp.take(cap + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read: {e}"))?;
    if buf.len() as u64 > cap {
        return Err(format!("response exceeds {cap} B cap"));
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn discover_player_js_urls(client: &reqwest::blocking::Client, budget: Duration) -> Vec<String> {
    let mut urls = Vec::new();
    // 1) Tiny `iframe_api` stub (~1 KB) gives the current player hash.
    if let Ok(resp) = client.get(IFRAME_API_URL).timeout(budget).send() {
        if resp.status().is_success() {
            if let Ok(body) = read_capped(resp, MAX_BOOTSTRAP_BYTES) {
                if let Some(hash) = extract_hash_from_iframe_api(&body) {
                    for variant in [
                        format!("https://www.youtube.com/s/player/{hash}/player_ias.vflset/en_US/base.js"),
                        format!("https://www.youtube.com/s/player/{hash}/player_es6.vflset/en_US/base.js"),
                    ] {
                        if is_trusted_player_js_url(&variant) {
                            urls.push(variant);
                        }
                    }
                }
            }
        }
    }
    // 2) Fallback: embed page `"jsUrl"` extraction.
    if urls.is_empty() {
        if let Ok(resp) = client
            .get(EMBED_BOOTSTRAP_URL)
            .header("Cookie", "SOCS=CAI")
            .timeout(budget)
            .send()
        {
            if resp.status().is_success() {
                if let Ok(html) = read_capped(resp, MAX_BOOTSTRAP_BYTES) {
                    if let Some(u) = extract_js_url_from_html(&html) {
                        urls.push(u);
                    }
                }
            }
        }
    }
    urls
}

fn download_player_js_text(url: &str, deadline: Instant) -> Option<String> {
    if !is_trusted_player_js_url(url) {
        return None;
    }
    let client = PLAYER_HTTP.as_ref()?;
    let now = Instant::now();
    if now >= deadline {
        return None;
    }
    let dl_budget = (deadline - now).min(Duration::from_secs(8));
    let resp = client
        .get(url)
        .header(reqwest::header::REFERER, "https://www.youtube.com/")
        .timeout(dl_budget)
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    read_capped(resp, MAX_PLAYER_JS_BYTES).ok()
}

fn fetch_player_info_uncached(deadline: Instant) -> Option<PlayerJsInfo> {
    let client = PLAYER_HTTP.as_ref()?;
    let now = Instant::now();
    if now >= deadline {
        return None;
    }
    let discover_budget = (deadline - now).min(Duration::from_secs(4));
    let candidates = discover_player_js_urls(client, discover_budget);
    for url in candidates {
        let Some(js) = download_player_js_text(&url, deadline) else {
            continue;
        };
        let player_hash = extract_player_hash(&url).unwrap_or_else(|| "unknown".into());
        let signature_timestamp = extract_signature_timestamp(&js);
        let waa_api_key = extract_waa_api_key(&js);
        let url_builder_fn = extract_url_builder_fn(&js);
        let mut v8_loaded = false;
        if let (Some(bridge), Some(ref fn_name)) = (PLATFORM_BRIDGE.get(), &url_builder_fn) {
            if let (Some(instrumented), Some(timeout_ms)) = (
                instrument_player_js(&js, fn_name),
                remaining_timeout_ms(deadline),
            ) {
                v8_loaded = bridge.load_player_js(&player_hash, &instrumented, timeout_ms);
            }
        }
        log::info!(
            "player_js: loaded player={player_hash} sts={signature_timestamp:?} waa_key={} url_builder={url_builder_fn:?} v8_loaded={v8_loaded}",
            waa_api_key.is_some(),
        );
        return Some(PlayerJsInfo {
            player_hash,
            player_url: url,
            signature_timestamp,
            waa_api_key,
            url_builder_fn,
            v8_loaded,
        });
    }
    None
}

/// Ensures the cached player script has been loaded into the Android V8 isolate
/// (handles the case where `player_js` prewarmed slightly before the Android
/// bridge finished registering).
fn ensure_v8_loaded(info: &mut PlayerJsInfo, bridge: &dyn PlatformYouTubeBridge, deadline: Instant) -> bool {
    if info.v8_loaded {
        return true;
    }
    let Some(ref fn_name) = info.url_builder_fn else {
        return false;
    };
    let Some(js) = download_player_js_text(&info.player_url, deadline) else {
        return false;
    };
    let Some(instrumented) = instrument_player_js(&js, fn_name) else {
        return false;
    };
    let Some(timeout_ms) = remaining_timeout_ms(deadline) else {
        return false;
    };
    if bridge.load_player_js(&info.player_hash, &instrumented, timeout_ms) {
        info.v8_loaded = true;
        if let Ok(mut guard) = PLAYER_CACHE.lock() {
            if let Some(Ok((ref mut cached, _))) = *guard {
                if cached.player_hash == info.player_hash {
                    cached.v8_loaded = true;
                }
            }
        }
        return true;
    }
    false
}

/// Returns cached `PlayerJsInfo` without performing network I/O.
pub(crate) fn cached_player_info() -> Option<PlayerJsInfo> {
    let guard = PLAYER_CACHE.lock().ok()?;
    match &*guard {
        Some(Ok((info, fetched_at))) if fetched_at.elapsed() < PLAYER_TTL => Some(info.clone()),
        _ => None,
    }
}

/// Returns cached or freshly fetched `PlayerJsInfo` within `deadline`.
pub(crate) fn player_info_bounded(deadline: Instant) -> Option<PlayerJsInfo> {
    if let Ok(guard) = PLAYER_CACHE.lock() {
        match &*guard {
            Some(Ok((info, fetched_at))) if fetched_at.elapsed() < PLAYER_TTL => {
                return Some(info.clone());
            }
            Some(Err(until)) if Instant::now() < *until => return None,
            _ => {}
        }
    }
    let fetched = fetch_player_info_uncached(deadline);
    if let Ok(mut guard) = PLAYER_CACHE.lock() {
        match &fetched {
            Some(info) => *guard = Some(Ok((info.clone(), Instant::now()))),
            None => *guard = Some(Err(Instant::now() + PLAYER_FAIL_COOLDOWN)),
        }
    }
    fetched
}

/// Pre-warms `base.js` metadata off-thread at app launch so `signatureTimestamp`,
/// the public WAA key, and the V8 isolate are warm before the first track tap.
pub(crate) fn prewarm_async() {
    let _ = std::thread::Builder::new()
        .name("musico-playerjs-prewarm".into())
        .spawn(|| {
            if crate::config::AppSettings::load().offline_mode {
                return;
            }
            let _ = player_info_bounded(Instant::now() + Duration::from_secs(12));
        });
}

/// Android launch prewarm: warms `visitorData`, `base.js` (+ V8 isolate), and
/// initializes the BotGuard PoToken minter once off-thread so the first track
/// tap skips cold WebView/BotGuard initialization (~50 ms per-video mint).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn prewarm_android_botguard_async() {
    let _ = std::thread::Builder::new()
        .name("musico-botguard-prewarm".into())
        .spawn(|| {
            if crate::config::AppSettings::load().offline_mode {
                return;
            }
            let Some(bridge) = PLATFORM_BRIDGE.get() else {
                return;
            };
            let deadline = Instant::now() + Duration::from_secs(20);
            let Some(visitor) = super::sources::warm_visitor_for_bridge(deadline) else {
                log::info!("botguard prewarm: visitorData unavailable");
                return;
            };
            let Some(mut info) = player_info_bounded(deadline) else {
                log::info!("botguard prewarm: player_js unavailable");
                return;
            };
            let _ = ensure_v8_loaded(&mut info, bridge.as_ref(), deadline);
            if let Some(waa_key) = info.waa_api_key.as_deref() {
                if let Some(timeout_ms) = remaining_timeout_ms(deadline) {
                    let ok = bridge
                        .mint_po_token("dQw4w9WgXcQ", &visitor, waa_key, timeout_ms)
                        .is_some();
                    log::info!(
                        "botguard prewarm: finished ok={ok} v8_loaded={}",
                        info.v8_loaded
                    );
                }
            }
        });
}

/// Requests a BotGuard PoToken bundle from the registered Android WebView
/// bridge, supplying the dynamically extracted public WAA API key and Rust's
/// remaining deadline budget.
pub(crate) fn mint_po_token_if_available(
    video_id: &str,
    visitor_data: &str,
    deadline: Instant,
) -> Option<PoTokenBundle> {
    let bridge = PLATFORM_BRIDGE.get()?;
    let info = player_info_bounded(deadline)?;
    let waa_key = info.waa_api_key.as_deref()?;
    let timeout_ms = remaining_timeout_ms(deadline)?;
    bridge.mint_po_token(video_id, visitor_data, waa_key, timeout_ms)
}

/// Parsed fields of a YouTube `signatureCipher` / `cipher` query blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CipherParts {
    pub url: String,
    pub signature: String,
    pub sig_param: String,
}

pub(crate) fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hi = (bytes[i + 1] as char).to_digit(16)?;
                let lo = (bytes[i + 2] as char).to_digit(16)?;
                out.push(((hi << 4) | lo) as u8);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

pub(crate) fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn valid_query_param_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && name.len() <= 32
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '-'))
}

/// Parses a `signatureCipher` string (`url=...&s=...&sp=sig`) into components.
pub(crate) fn parse_signature_cipher(cipher: &str) -> Option<CipherParts> {
    if cipher.len() > 16 * 1024 {
        return None;
    }
    let mut url: Option<String> = None;
    let mut signature: Option<String> = None;
    let mut sig_param = String::from("signature");
    for pair in cipher.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        match k {
            "url" => url = percent_decode(v),
            "s" => signature = percent_decode(v),
            "sp" => {
                let decoded = percent_decode(v)?;
                if !valid_query_param_name(&decoded) {
                    return None;
                }
                sig_param = decoded;
            }
            _ => {}
        }
    }
    Some(CipherParts {
        url: url?,
        signature: signature?,
        sig_param,
    })
}

/// Extracts and percent-decodes a query parameter (e.g. `n` or `clen`).
pub(crate) fn extract_query_param(url: &str, name: &str) -> Option<String> {
    let (_, query_and_frag) = url.split_once('?')?;
    let query = query_and_frag.split('#').next().unwrap_or(query_and_frag);
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k.eq_ignore_ascii_case(name) {
                return percent_decode(v);
            }
        }
    }
    None
}

/// Inserts or replaces a query parameter on an HTTP/HTTPS URL, percent-encoding
/// the value and preserving all other parameters and any fragment.
pub(crate) fn upsert_query_param(url: &str, name: &str, value: &str) -> String {
    let (without_frag, frag) = match url.split_once('#') {
        Some((l, r)) => (l, Some(r)),
        None => (url, None),
    };
    let encoded_val = percent_encode_component(value);
    let rebuilt = match without_frag.split_once('?') {
        Some((base, query)) => {
            let mut replaced = false;
            let mut parts: Vec<String> = query
                .split('&')
                .filter(|p| !p.is_empty())
                .map(|pair| {
                    if let Some((k, _)) = pair.split_once('=') {
                        if k.eq_ignore_ascii_case(name) {
                            replaced = true;
                            return format!("{name}={encoded_val}");
                        }
                    }
                    pair.to_string()
                })
                .collect();
            if !replaced {
                parts.push(format!("{name}={encoded_val}"));
            }
            format!("{base}?{}", parts.join("&"))
        }
        None => format!("{without_frag}?{name}={encoded_val}"),
    };
    match frag {
        Some(f) => format!("{rebuilt}#{f}"),
        None => rebuilt,
    }
}

/// Appends or replaces `&pot=<po_token>` on a `googlevideo.com` URL.
pub(crate) fn append_po_token(url: &str, po_token: &str) -> String {
    if po_token.is_empty() {
        return url.to_string();
    }
    upsert_query_param(url, "pot", po_token)
}

fn cache_get(
    cache: &Mutex<HashMap<(String, String), String>>,
    player_hash: &str,
    input: &str,
) -> Option<String> {
    cache
        .lock()
        .ok()?
        .get(&(player_hash.to_string(), input.to_string()))
        .cloned()
}

fn cache_put(
    cache: &Mutex<HashMap<(String, String), String>>,
    player_hash: &str,
    input: &str,
    output: &str,
) {
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= TRANSFORM_CACHE_CAP {
            guard.clear();
        }
        guard.insert(
            (player_hash.to_string(), input.to_string()),
            output.to_string(),
        );
    }
}

/// Sentinel returned by the Android V8 bridge when its WebView renderer was
/// evicted by Android under memory pressure and needs `load_player_js` re-run.
pub(crate) const RELOAD_REQUIRED_SENTINEL: &str = "__MUSICO_RELOAD_REQUIRED__";

fn invalidate_v8_loaded(player_hash: &str) {
    if let Ok(mut guard) = PLAYER_CACHE.lock() {
        if let Some(Ok((ref mut cached, _))) = *guard {
            if cached.player_hash == player_hash {
                cached.v8_loaded = false;
            }
        }
    }
}

fn solve_url_with_reload(
    info: &mut PlayerJsInfo,
    bridge: &dyn PlatformYouTubeBridge,
    media_url: &str,
    sig_param: &str,
    signature: &str,
    deadline: Instant,
) -> Option<String> {
    let timeout_ms = remaining_timeout_ms(deadline)?;
    let first = bridge.solve_player_url(&info.player_hash, media_url, sig_param, signature, timeout_ms)?;
    if first != RELOAD_REQUIRED_SENTINEL {
        return Some(first);
    }
    info.v8_loaded = false;
    invalidate_v8_loaded(&info.player_hash);
    if !ensure_v8_loaded(info, bridge, deadline) {
        return None;
    }
    let retry_ms = remaining_timeout_ms(deadline)?;
    let second = bridge.solve_player_url(&info.player_hash, media_url, sig_param, signature, retry_ms)?;
    if second == RELOAD_REQUIRED_SENTINEL {
        None
    } else {
        Some(second)
    }
}

/// Deciphers a `signatureCipher` blob (and solves its `n` parameter in the same
/// V8 call when present!) using the loaded `base.js` player URL builder.
/// Applies only the solved `{sp}` and `n` values onto the original clean URL
/// (never keeping `alr=yes`).
pub(crate) fn decipher_signature_cipher(cipher: &str, deadline: Instant) -> Option<String> {
    let bridge = PLATFORM_BRIDGE.get()?;
    let mut info = player_info_bounded(deadline)?;
    if !ensure_v8_loaded(&mut info, bridge.as_ref(), deadline) {
        return None;
    }
    decipher_signature_cipher_with(cipher, &mut info, bridge.as_ref(), deadline)
}

fn decipher_signature_cipher_with(
    cipher: &str,
    info: &mut PlayerJsInfo,
    bridge: &dyn PlatformYouTubeBridge,
    deadline: Instant,
) -> Option<String> {
    let parts = parse_signature_cipher(cipher)?;
    let orig_n = extract_query_param(&parts.url, "n");
    let cached_sig = cache_get(&SIG_CACHE, &info.player_hash, &parts.signature);
    let cached_n = orig_n
        .as_deref()
        .and_then(|n| cache_get(&N_CACHE, &info.player_hash, n));

    let (solved_sig, solved_n) = match (cached_sig, &orig_n, cached_n) {
        (Some(s), None, _) => (s, None),
        (Some(s), Some(_), Some(n)) => (s, Some(n)),
        _ => {
            let raw_solved_url = solve_url_with_reload(
                info,
                bridge,
                &parts.url,
                &parts.sig_param,
                &parts.signature,
                deadline,
            )?;
            let sig = extract_query_param(&raw_solved_url, &parts.sig_param)?;
            if sig.is_empty() || sig.len() > MAX_TRANSFORM_OUTPUT_LEN {
                return None;
            }
            cache_put(&SIG_CACHE, &info.player_hash, &parts.signature, &sig);

            let maybe_n = if let Some(ref on) = orig_n {
                extract_query_param(&raw_solved_url, "n").and_then(|sn| {
                    if sn.is_empty()
                        || sn.len() > MAX_TRANSFORM_OUTPUT_LEN
                        || sn == *on
                        || sn.starts_with("enhanced_except_")
                    {
                        None
                    } else {
                        cache_put(&N_CACHE, &info.player_hash, on, &sn);
                        Some(sn)
                    }
                })
            } else {
                None
            };
            (sig, maybe_n)
        }
    };

    let mut out = upsert_query_param(&parts.url, &parts.sig_param, &solved_sig);
    if let Some(sn) = solved_n {
        out = upsert_query_param(&out, "n", &sn);
    }
    Some(out)
}

/// Transforms a direct stream URL's `n` query parameter using the loaded
/// `base.js` player URL builder. Returns `Some(updated_url)` with ONLY `n=`
/// rewritten (never keeping `alr=yes`), or `None` if unavailable/unsolved.
pub(crate) fn transform_n_param(url: &str, deadline: Instant) -> Option<String> {
    let bridge = PLATFORM_BRIDGE.get()?;
    let mut info = player_info_bounded(deadline)?;
    if !ensure_v8_loaded(&mut info, bridge.as_ref(), deadline) {
        return None;
    }
    transform_n_param_with(url, &mut info, bridge.as_ref(), deadline)
}

fn transform_n_param_with(
    url: &str,
    info: &mut PlayerJsInfo,
    bridge: &dyn PlatformYouTubeBridge,
    deadline: Instant,
) -> Option<String> {
    let orig_n = extract_query_param(url, "n")?;
    if orig_n.is_empty() {
        return None;
    }
    if let Some(cached) = cache_get(&N_CACHE, &info.player_hash, &orig_n) {
        return Some(upsert_query_param(url, "n", &cached));
    }
    let raw_solved_url = solve_url_with_reload(info, bridge, url, "", "", deadline)?;
    let solved_n = extract_query_param(&raw_solved_url, "n")?;
    if solved_n.is_empty()
        || solved_n.len() > MAX_TRANSFORM_OUTPUT_LEN
        || solved_n == orig_n
        || solved_n.starts_with("enhanced_except_")
    {
        return None;
    }
    cache_put(&N_CACHE, &info.player_hash, &orig_n, &solved_n);
    Some(upsert_query_param(url, "n", &solved_n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockBridge {
        solve_calls: AtomicUsize,
    }

    impl PlatformYouTubeBridge for MockBridge {
        fn mint_po_token(&self, _: &str, _: &str, _: &str, _: u64) -> Option<PoTokenBundle> {
            None
        }

        fn load_player_js(&self, _: &str, _: &str, _: u64) -> bool {
            true
        }

        fn solve_player_url(
            &self,
            _: &str,
            media_url: &str,
            sig_param: &str,
            signature: &str,
            _: u64,
        ) -> Option<String> {
            self.solve_calls.fetch_add(1, Ordering::SeqCst);
            let mut out = upsert_query_param(media_url, "alr", "yes");
            if let Some(n) = extract_query_param(media_url, "n") {
                let rev_n: String = n.chars().rev().collect();
                out = upsert_query_param(&out, "n", &rev_n);
            }
            if !signature.is_empty() {
                let rev_s: String = signature.chars().rev().collect();
                let sp = if sig_param.is_empty() { "signature" } else { sig_param };
                out = upsert_query_param(&out, sp, &rev_s);
            }
            Some(out)
        }
    }

    #[test]
    fn trusted_player_js_url_allowlist() {
        assert!(is_trusted_player_js_url(
            "https://www.youtube.com/s/player/b485e332/player_ias.vflset/en_US/base.js"
        ));
        assert!(is_trusted_player_js_url(
            "https://music.youtube.com/s/player/9244921b/player_es6.vflset/en_US/base.js"
        ));
        assert!(!is_trusted_player_js_url(
            "http://www.youtube.com/s/player/b485e332/base.js"
        ));
        assert!(!is_trusted_player_js_url(
            "https://evil.example/s/player/b485e332/base.js"
        ));
        assert!(!is_trusted_player_js_url(
            "https://www.youtube.com:8443/s/player/b485e332/base.js"
        ));
        assert!(!is_trusted_player_js_url(
            "https://user:pass@www.youtube.com/s/player/b485e332/base.js"
        ));
        assert!(!is_trusted_player_js_url(
            "https://www.youtube.com/s/player/../evil/base.js"
        ));
    }

    #[test]
    fn extracts_waa_key_in_both_player_ias_assignment_and_es6_literal_shapes() {
        let ias_sample = r#"var x={signatureTimestamp:20779};var c={};c["X-Goog-Api-Key"]="TestPublicWaaKey_0123456789abcdef_IAS";"#;
        let es6_sample = r#"var x={signatureTimestamp:20779};var c={["X-Goog-Api-Key"]:"TestPublicWaaKey_0123456789abcdef_ES6"};"#;
        assert_eq!(extract_signature_timestamp(ias_sample), Some(20779));
        assert_eq!(
            extract_waa_api_key(ias_sample).as_deref(),
            Some("TestPublicWaaKey_0123456789abcdef_IAS")
        );
        assert_eq!(
            extract_waa_api_key(es6_sample).as_deref(),
            Some("TestPublicWaaKey_0123456789abcdef_ES6")
        );
    }

    #[test]
    fn extracts_and_instruments_b485e332_url_builder_in_ias_and_es6_shapes() {
        let ias_js = r#"var _yt_player={};(function(g){$o=function(a,b,c){b=b===void 0?"":b;c=c===void 0?"":c;a=new g.Xo(a,!0);a.set("alr","yes");c&&(c=Yo(2,7910,Zo(18,237,c)),a[ca[20]](b,se(8,5744,c)));return a};})(_yt_player);"#;
        let es6_js = r#"var _yt_player={};(function(g){ZH=function(a,b="",c=""){a=new g.LF(a,!0);a.set("alr","yes");c&&(c=Zl(1,5684,ge(32,4906,c)),a[w[41]](b,Xt(19,2957,c)));return a};})(_yt_player);"#;

        let ias_fn = extract_url_builder_fn(ias_js).expect("player_ias url builder");
        assert_eq!(ias_fn, "$o");
        let instrumented = instrument_player_js(ias_js, &ias_fn).expect("instrumented");
        assert!(instrumented.contains("globalThis.__musico_url_builder = $o;"));
        assert!(instrumented.ends_with("})(_yt_player);"));

        let es6_fn = extract_url_builder_fn(es6_js).expect("player_es6 url builder");
        assert_eq!(es6_fn, "ZH");
    }

    #[test]
    fn parse_cipher_and_upsert_params() {
        let cipher = "s=abc%2Bdef&sp=sig&url=https%3A%2F%2Frr1.googlevideo.com%2Fvideoplayback%3Fid%3D1%26n%3DoldN";
        let parts = parse_signature_cipher(cipher).expect("valid cipher");
        assert_eq!(parts.signature, "abc+def");
        assert_eq!(parts.sig_param, "sig");
        assert_eq!(
            parts.url,
            "https://rr1.googlevideo.com/videoplayback?id=1&n=oldN"
        );
        let updated = upsert_query_param(&parts.url, "n", "newN+1");
        assert_eq!(
            updated,
            "https://rr1.googlevideo.com/videoplayback?id=1&n=newN%2B1"
        );
        let with_pot = append_po_token(&updated, "tok_123=");
        assert!(with_pot.ends_with("&pot=tok_123%3D"));
    }

    #[test]
    fn solve_url_strips_alr_and_caches_per_player_hash() {
        let bridge = MockBridge {
            solve_calls: AtomicUsize::new(0),
        };
        let mut info = PlayerJsInfo {
            player_hash: "b485e332_test_cache".into(),
            player_url: "https://www.youtube.com/s/player/b485e332/player_ias.vflset/en_US/base.js".into(),
            signature_timestamp: Some(20779),
            waa_api_key: None,
            url_builder_fn: Some("$o".into()),
            v8_loaded: true,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let url = "https://rr1.googlevideo.com/videoplayback?itag=140&n=hello123";
        let first = transform_n_param_with(url, &mut info, &bridge, deadline).expect("first solve");
        let second = transform_n_param_with(url, &mut info, &bridge, deadline).expect("cached solve");
        assert_eq!(first, "https://rr1.googlevideo.com/videoplayback?itag=140&n=321olleh");
        assert!(!first.contains("alr=yes"), "must never leak alr=yes onto googlevideo URL");
        assert_eq!(first, second);
        assert_eq!(bridge.solve_calls.load(Ordering::SeqCst), 1);

        let cipher = "s=SIG123&sp=sig&url=https%3A%2F%2Frr1.googlevideo.com%2Fvideoplayback%3Fitag%3D140%26n%3Dhello123";
        let dec = decipher_signature_cipher_with(cipher, &mut info, &bridge, deadline).expect("decipher");
        assert!(dec.contains("sig=321GIS"));
        assert!(dec.contains("n=321olleh"));
        assert!(!dec.contains("alr=yes"));
    }
}
