//! YouTube `base.js` discovery, `signatureTimestamp` / public WAA API key
//! extraction, `signatureCipher` + `n`-parameter URL rewriting, and the
//! platform-agnostic bridge for Android headless-WebView BotGuard PoToken
//! minting & V8 JS evaluation.
//!
//! Security invariants:
//! - Player script URLs are strictly allowlisted to `https://www.youtube.com`
//!   and `https://music.youtube.com` under `/s/player/.../base.js` (port 443,
//!   no userinfo, no path traversal).
//! - Response bodies are strictly capped (`6 MiB` for `base.js`, `256 KiB`
//!   for bootstrap pages).
//! - Zero hardcoded Google/YouTube API keys: the public JNN/WAA key is
//!   extracted dynamically from YouTube's own `base.js` at runtime.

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
const MAX_SNIPPET_BYTES: usize = 128 * 1024;
const MAX_TRANSFORM_OUTPUT_LEN: usize = 4096;
const TRANSFORM_CACHE_CAP: usize = 256;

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
    /// dynamically extracted public WAA/JNN API key.
    fn mint_po_token(
        &self,
        video_id: &str,
        visitor_data: &str,
        waa_api_key: &str,
    ) -> Option<PoTokenBundle>;

    /// Evaluates a self-contained JS snippet that expects `__musico_arg` (a
    /// JSON-encoded string) and returns a transformed string.
    fn eval_js(&self, script: &str, arg: &str) -> Option<String>;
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
#[derive(Debug, Clone)]
pub(crate) struct PlayerJsInfo {
    pub player_hash: String,
    pub signature_timestamp: Option<u64>,
    pub waa_api_key: Option<String>,
    pub sig_script: Option<String>,
    pub n_script: Option<String>,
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
pub(crate) fn extract_waa_api_key(js: &str) -> Option<String> {
    // YouTube's `base.js` binds the WAA client headers as:
    // `["X-Goog-Api-Key"]:"<key>"` or `"X-Goog-Api-Key":"<key>"`.
    for needle in [
        "[\"X-Goog-Api-Key\"]:\"",
        "\"X-Goog-Api-Key\":\"",
        "['X-Goog-Api-Key']:'",
        "'X-Goog-Api-Key':'",
    ] {
        let mut offset = 0usize;
        while let Some(pos) = js[offset..].find(needle) {
            let start = offset + pos + needle.len();
            let quote = needle.as_bytes()[needle.len() - 1];
            let rest = &js[start..];
            if let Some(end) = rest.as_bytes().iter().position(|&b| b == quote) {
                let candidate = &rest[..end];
                if (25..=64).contains(&candidate.len())
                    && candidate
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                {
                    return Some(candidate.to_string());
                }
            }
            offset = start;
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

/// Scans forward from `open_brace` (`{`) to find the matching closing `}`,
/// respecting JS single/double quotes and backslash escapes.
fn find_matching_brace(src: &str, open_brace: usize, max_span: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    if bytes.get(open_brace) != Some(&b'{') {
        return None;
    }
    let limit = (open_brace + max_span).min(bytes.len());
    let mut depth = 0i32;
    let mut i = open_brace;
    let mut quote: Option<u8> = None;
    while i < limit {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
        } else {
            match b {
                b'\'' | b'"' | b'`' => quote = Some(b),
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// Extracts a self-contained JS snippet for YouTube's classic `signatureCipher`
/// transform (`a=a.split(""); <obj>.<fn>(a,...); return a.join("")`).
pub(crate) fn extract_sig_solver_script(js: &str) -> Option<String> {
    // Classic YouTube signature decipher body contains `.split("")` and `.join("")`.
    let split_marker = ".split(\"\")";
    let mut search_from = 0usize;
    while let Some(rel) = js[search_from..].find(split_marker) {
        let pos = search_from + rel;
        search_from = pos + split_marker.len();
        let window_start = pos.saturating_sub(80);
        let window_end = (pos + 600).min(js.len());
        let window = &js[window_start..window_end];
        if !window.contains(".join(\"\")") {
            continue;
        }
        // Locate the enclosing `function(a){` before `pos`.
        let before = &js[window_start..pos];
        let Some(fn_rel) = before.rfind("function(") else {
            continue;
        };
        let fn_start = window_start + fn_rel;
        let Some(open_rel) = js[fn_start..pos].find('{') else {
            continue;
        };
        let open_brace = fn_start + open_rel;
        let Some(close_brace) = find_matching_brace(js, open_brace, 2048) else {
            continue;
        };
        let fn_code = &js[fn_start..=close_brace];
        if !fn_code.contains(".join(\"\")") {
            continue;
        }
        // Find the helper object name `<obj>.<method>(` invoked inside the body.
        let body = &js[open_brace + 1..close_brace];
        let helper_name = find_sig_helper_name(body);
        let helper_decl = if let Some(ref name) = helper_name {
            extract_var_object_decl(js, name).unwrap_or_default()
        } else {
            String::new()
        };
        let snippet = format!(
            "(function(){{\n{helper_decl}\nvar __dec = {fn_code};\nreturn String(__dec(__musico_arg));\n}})()"
        );
        if snippet.len() <= MAX_SNIPPET_BYTES {
            return Some(snippet);
        }
    }
    None
}

fn find_sig_helper_name(body: &str) -> Option<String> {
    // Body looks like: `a=a.split("");Xy.ab(a,3);Xy.cd(a,1);return a.join("")`
    for stmt in body.split(';') {
        let s = stmt.trim();
        if s.contains(".split(") || s.contains(".join(") || s.starts_with("return") {
            continue;
        }
        if let Some(dot) = s.find('.') {
            let candidate = s[..dot].trim();
            if !candidate.is_empty()
                && candidate.len() <= 16
                && candidate.bytes().all(is_ident_byte)
                && !candidate.as_bytes()[0].is_ascii_digit()
            {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

fn extract_var_object_decl(js: &str, name: &str) -> Option<String> {
    let needle = format!("var {name}={{");
    let start = js.find(&needle)?;
    let open_brace = start + needle.len() - 1;
    let close_brace = find_matching_brace(js, open_brace, 8192)?;
    Some(format!("{};", &js[start..=close_brace]))
}

/// Extracts a self-contained JS snippet for YouTube's `n`-challenge transform
/// by locating the `"enhanced_except_"` guard inside the transform function.
pub(crate) fn extract_n_solver_script(js: &str) -> Option<String> {
    let marker = "enhanced_except_";
    let marker_pos = js.find(marker)?;
    // Walk backward up to 48 KiB to find the enclosing `function(a){` whose
    // matching `}` encloses `marker_pos`.
    let scan_start = marker_pos.saturating_sub(48 * 1024);
    let prefix = &js[scan_start..marker_pos];
    let mut cursor = prefix.len();
    while let Some(rel) = prefix[..cursor].rfind("function(") {
        let fn_start = scan_start + rel;
        if let Some(open_rel) = js[fn_start..marker_pos].find('{') {
            let open_brace = fn_start + open_rel;
            if let Some(close_brace) = find_matching_brace(js, open_brace, 64 * 1024) {
                if close_brace > marker_pos {
                    let fn_code = &js[fn_start..=close_brace];
                    let snippet = format!(
                        "(function(){{\nvar __nfn = {fn_code};\nreturn String(__nfn(__musico_arg));\n}})()"
                    );
                    if snippet.len() <= MAX_SNIPPET_BYTES {
                        return Some(snippet);
                    }
                    return None;
                }
            }
        }
        cursor = rel;
    }
    None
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

fn fetch_player_info_uncached(deadline: Instant) -> Option<PlayerJsInfo> {
    let client = PLAYER_HTTP.as_ref()?;
    let now = Instant::now();
    if now >= deadline {
        return None;
    }
    let discover_budget = (deadline - now).min(Duration::from_secs(4));
    let candidates = discover_player_js_urls(client, discover_budget);
    for url in candidates {
        if !is_trusted_player_js_url(&url) {
            continue;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let dl_budget = (deadline - now).min(Duration::from_secs(8));
        let Ok(resp) = client
            .get(&url)
            .header(reqwest::header::REFERER, "https://www.youtube.com/")
            .timeout(dl_budget)
            .send()
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(js) = read_capped(resp, MAX_PLAYER_JS_BYTES) else {
            continue;
        };
        let player_hash = extract_player_hash(&url).unwrap_or_else(|| "unknown".into());
        let signature_timestamp = extract_signature_timestamp(&js);
        let waa_api_key = extract_waa_api_key(&js);
        let sig_script = extract_sig_solver_script(&js);
        let n_script = extract_n_solver_script(&js);
        log::info!(
            "player_js: loaded player={player_hash} sts={signature_timestamp:?} waa_key={} sig={} n={}",
            waa_api_key.is_some(),
            sig_script.is_some(),
            n_script.is_some()
        );
        return Some(PlayerJsInfo {
            player_hash,
            signature_timestamp,
            waa_api_key,
            sig_script,
            n_script,
        });
    }
    None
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

/// Pre-warms `base.js` metadata off-thread at app launch so `signatureTimestamp`
/// and the public WAA key are already ready on the first track tap.
pub(crate) fn prewarm_async() {
    let _ = std::thread::Builder::new()
        .name("musico-playerjs-prewarm".into())
        .spawn(|| {
            if crate::config::AppSettings::load().offline_mode {
                return;
            }
            let _ = player_info_bounded(Instant::now() + Duration::from_secs(10));
        });
}

/// Requests a BotGuard PoToken bundle from the registered Android WebView
/// bridge, supplying the dynamically extracted public WAA API key.
pub(crate) fn mint_po_token_if_available(
    video_id: &str,
    visitor_data: &str,
    deadline: Instant,
) -> Option<PoTokenBundle> {
    let bridge = PLATFORM_BRIDGE.get()?;
    let info = player_info_bounded(deadline)?;
    let waa_key = info.waa_api_key.as_deref()?;
    bridge.mint_po_token(video_id, visitor_data, waa_key)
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

fn eval_cached(
    bridge: &dyn PlatformYouTubeBridge,
    cache: &Mutex<HashMap<(String, String), String>>,
    player_hash: &str,
    script: &str,
    input: &str,
    is_n_param: bool,
) -> Option<String> {
    let key = (player_hash.to_string(), input.to_string());
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(&key) {
            return Some(hit.clone());
        }
    }
    let output = bridge.eval_js(script, input)?;
    let trimmed = output.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_TRANSFORM_OUTPUT_LEN {
        return None;
    }
    if is_n_param && (trimmed == input || trimmed.starts_with("enhanced_except_")) {
        return None;
    }
    let result = trimmed.to_string();
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= TRANSFORM_CACHE_CAP {
            guard.clear();
        }
        guard.insert(key, result.clone());
    }
    Some(result)
}

/// Deciphers a `signatureCipher` blob using the active `base.js` + platform JS
/// bridge. Returns `None` if no platform bridge or solver script is available.
pub(crate) fn decipher_signature_cipher(cipher: &str, deadline: Instant) -> Option<String> {
    let bridge = PLATFORM_BRIDGE.get()?;
    let info = player_info_bounded(deadline)?;
    decipher_signature_cipher_with(cipher, &info, bridge.as_ref())
}

fn decipher_signature_cipher_with(
    cipher: &str,
    info: &PlayerJsInfo,
    bridge: &dyn PlatformYouTubeBridge,
) -> Option<String> {
    let parts = parse_signature_cipher(cipher)?;
    let script = info.sig_script.as_deref()?;
    let solved = eval_cached(
        bridge,
        &SIG_CACHE,
        &info.player_hash,
        script,
        &parts.signature,
        false,
    )?;
    Some(upsert_query_param(&parts.url, &parts.sig_param, &solved))
}

/// Transforms a stream URL's `n` query parameter using the active `base.js` +
/// platform JS bridge. Returns `Some(updated_url)` on success, or `None` if
/// unavailable/unsolved.
pub(crate) fn transform_n_param(url: &str, deadline: Instant) -> Option<String> {
    let bridge = PLATFORM_BRIDGE.get()?;
    let info = player_info_bounded(deadline)?;
    transform_n_param_with(url, &info, bridge.as_ref())
}

fn transform_n_param_with(
    url: &str,
    info: &PlayerJsInfo,
    bridge: &dyn PlatformYouTubeBridge,
) -> Option<String> {
    let n_val = extract_query_param(url, "n")?;
    if n_val.is_empty() {
        return None;
    }
    let script = info.n_script.as_deref()?;
    let solved = eval_cached(bridge, &N_CACHE, &info.player_hash, script, &n_val, true)?;
    Some(upsert_query_param(url, "n", &solved))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockBridge {
        calls: AtomicUsize,
    }

    impl PlatformYouTubeBridge for MockBridge {
        fn mint_po_token(&self, _: &str, _: &str, _: &str) -> Option<PoTokenBundle> {
            None
        }

        fn eval_js(&self, _script: &str, arg: &str) -> Option<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Some(arg.chars().rev().collect())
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
    fn extracts_sts_and_waa_key_from_minified_js() {
        let sample = r#"var x={signatureTimestamp:20779};var c={["X-Goog-Api-Key"]:"TestPublicWaaKey_0123456789abcdef_XYZ"};"#;
        assert_eq!(extract_signature_timestamp(sample), Some(20779));
        assert_eq!(
            extract_waa_api_key(sample).as_deref(),
            Some("TestPublicWaaKey_0123456789abcdef_XYZ")
        );
    }

    #[test]
    fn extracts_sig_and_n_solver_snippets() {
        let sample = r#"
            var Ab={c1:function(a){a.reverse()},c2:function(a,b){a.splice(0,b)}};
            var dec=function(a){a=a.split("");Ab.c1(a);Ab.c2(a,1);return a.join("")};
            var nfn=function(a){var b=a.split("");try{b.reverse()}catch(e){return "enhanced_except_12345_"+a}return b.join("")};
        "#;
        let sig = extract_sig_solver_script(sample).expect("sig snippet");
        assert!(sig.contains("var Ab={"));
        assert!(sig.contains(".split(\"\")"));
        let n = extract_n_solver_script(sample).expect("n snippet");
        assert!(n.contains("enhanced_except_"));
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
    fn n_transform_caches_per_player_hash() {
        let bridge = MockBridge {
            calls: AtomicUsize::new(0),
        };
        let info = PlayerJsInfo {
            player_hash: "test_hash_cache_1".into(),
            signature_timestamp: Some(20779),
            waa_api_key: None,
            sig_script: Some("sig".into()),
            n_script: Some("n".into()),
        };
        let url = "https://rr1.googlevideo.com/videoplayback?itag=140&n=hello123";
        let first = transform_n_param_with(url, &info, &bridge).expect("first solve");
        let second = transform_n_param_with(url, &info, &bridge).expect("cached solve");
        assert_eq!(first, "https://rr1.googlevideo.com/videoplayback?itag=140&n=321olleh");
        assert_eq!(first, second);
        assert_eq!(bridge.calls.load(Ordering::SeqCst), 1);
    }
}
