//! yt-dlp stream resolution: per-video locks, retry, size verification, the
//! size-capped LRU disk cache, and post-download polish (duration probe +
//! cover-art caching).  All blocking — callers must be on worker threads.
//!
//! Resolution order in [`resolve_with`]: cache hit → Piped/Invidious
//! direct-URL fast path ([`super::sources`], own ~10 s budget, no child
//! process, works without yt-dlp installed) → the yt-dlp attempts below.
//! The fast path spends its budget BEFORE the yt-dlp budgets start; on any
//! fast-path failure the yt-dlp loop runs unchanged and remains the honest
//! last resort.
//!
//! Resource discipline:
//! - one process-wide cap on concurrent yt-dlp children (batch self-limits,
//!   but interactive play, pre-resolve and radio warmup spawn independently)
//! - resolve budgets are TOTAL wall-clock bounds, split across attempts
//!   (the old per-attempt timeout silently multiplied by the retry loop)
//! - killed downloads leave `.part`/`.ytdl` sidecars — swept by prune, counted
//!   by usage reporting, so failed downloads can't grow the disk forever

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use super::client::http_client;
use super::models::OnlineTrack;
use musico_playback::SongInfo;

/// Cache size cap (LRU-pruned after each download).
const CACHE_MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// After pruning kicks in, shrink to this fraction of the cap (hysteresis).
const CACHE_PRUNE_TARGET: f64 = 0.8;
/// A downloaded file smaller than this is considered broken.
pub(crate) const MIN_FILE_BYTES: u64 = 10 * 1024;
/// Partial-download sidecars older than this are residue from killed runs
/// (the timeout path kills yt-dlp mid-download by design) — swept by prune.
const SIDECAR_MAX_AGE: Duration = Duration::from_secs(24 * 3600);
/// Upper bound on a single art download — thumbnails are ~100 KB; never
/// buffer an unbounded response body.
const MAX_ART_BYTES: u64 = 5 * 1024 * 1024;

/// Resolve attempts for background work.  Budgets are TOTAL wall-clock
/// bounds split across attempts — a "240 s" budget is 2 × 120 s, not the
/// ~8 min the old per-attempt timeout silently produced.
pub(crate) const RESOLVE_ATTEMPTS: u32 = 2;

/// Interactive play: ONE attempt, bounded — a wedged download must fail the
/// click with an honest error instead of pinning "resolving" for minutes.
pub const PLAY_RESOLVE_BUDGET: Duration = Duration::from_secs(90);

/// Background resolve (queue fill, batch, radio warmup): two attempts of
/// this length — 240 s total, matching the documented budget.
const BG_PER_ATTEMPT: Duration = Duration::from_secs(120);

/// Global cap on concurrent yt-dlp child processes.  The batch manager
/// self-limits to 2, but interactive play, pre-resolve and radio warmup
/// each spawn independently — without a process-wide cap they stack.
const MAX_YT_DLP_PROCS: usize = 3;

static YT_DLP_SLOTS: LazyLock<(Mutex<usize>, Condvar)> =
    LazyLock::new(|| (Mutex::new(MAX_YT_DLP_PROCS), Condvar::new()));

/// A held yt-dlp process slot; released on drop.
struct YtDlpSlot {
    _private: (),
}

impl Drop for YtDlpSlot {
    fn drop(&mut self) {
        let (lock, cv) = &*YT_DLP_SLOTS;
        let mut free = lock.lock().unwrap_or_else(|e| e.into_inner());
        *free += 1;
        cv.notify_one();
    }
}

fn acquire_yt_dlp_slot() -> YtDlpSlot {
    let (lock, cv) = &*YT_DLP_SLOTS;
    let mut free = lock.lock().unwrap_or_else(|e| e.into_inner());
    while *free == 0 {
        free = cv.wait(free).unwrap_or_else(|e| e.into_inner());
    }
    *free -= 1;
    YtDlpSlot { _private: () }
}

/// Bounded variant: gives up instead of parking indefinitely.  The
/// interactive path needs this — with three background resolves (120 s × 2
/// attempts) ahead of it, an unbounded wait pinned "resolving" for minutes
/// even though the click's own download budget was 90 s.
fn acquire_yt_dlp_slot_bounded(bound: Duration) -> Option<YtDlpSlot> {
    let (lock, cv) = &*YT_DLP_SLOTS;
    let deadline = Instant::now() + bound;
    let mut free = lock.lock().unwrap_or_else(|e| e.into_inner());
    while *free == 0 {
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let (guard, _) = cv
            .wait_timeout(free, deadline - now)
            .unwrap_or_else(|e| e.into_inner());
        free = guard;
    }
    *free -= 1;
    Some(YtDlpSlot { _private: () })
}

/// Runtime cap override set from the storage settings UI (MB).  Precedence
/// in [`cap_from`]: `MUSICO_ONLINE_CACHE_MB` env > this override > default.
static CAP_OVERRIDE_MB: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Sets the runtime cache cap in MB (0 = back to default).
pub fn set_cache_cap_override_mb(mb: u64) {
    CAP_OVERRIDE_MB.store(mb, std::sync::atomic::Ordering::Relaxed);
}

/// Pure cap precedence — env wins over the settings override, default last.
fn cap_from(env_mb: Option<u64>, override_mb: u64) -> u64 {
    let mb = env_mb.unwrap_or(if override_mb == 0 { CACHE_MAX_BYTES / (1024 * 1024) } else { override_mb });
    mb.max(64).saturating_mul(1024 * 1024)
}

/// The effective cap in MB (what the storage UI shows as the ceiling).
pub fn effective_cap_mb() -> u64 {
    cache_cap_bytes() / (1024 * 1024)
}

/// Prunes the stream cache to the currently effective cap.
pub fn prune_cache_to_cap() -> u64 {
    prune_cache(cache_cap_bytes())
}

/// Cache cap — `MUSICO_ONLINE_CACHE_MB` env override (for tests / small disks)
/// beats the storage-settings slider; both beat the 1 GB default.
fn cache_cap_bytes() -> u64 {
    cap_from(
        std::env::var("MUSICO_ONLINE_CACHE_MB").ok().and_then(|v| v.parse::<u64>().ok()),
        CAP_OVERRIDE_MB.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Total bytes on disk in the stream cache — including partial-download
/// sidecars, so the storage UI shows disk truth (the sweeper bounds them).
pub fn cache_usage_bytes() -> u64 {
    let dir = cache_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else { return 0 };
    entries
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

/// Disk cache for downloaded streams: ~/.cache/musico-online/online/{videoId}.*
/// `MUSICO_CACHE_DIR` overrides the root entirely — tests MUST point it at a
/// tempdir, because prune/usage code paths genuinely delete files and a test
/// that ran against the real cache deleted a user's downloads once (#48).
pub fn cache_dir() -> PathBuf {
    if let Ok(root) = std::env::var("MUSICO_CACHE_DIR") {
        if !root.trim().is_empty() {
            return PathBuf::from(root);
        }
    }
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(crate::identity::DATA_SUBDIR)
        .join("online")
}

/// In-memory index of the stream cache: video id → file.  Search parsing
/// badges every result row with `cached` — a hash lookup here replaces a
/// directory scan per row.  Every miss still falls back to one scan, so the
/// index cannot go stale in a way that matters; prune/clear keep it exact.
static CACHE_INDEX: LazyLock<RwLock<HashMap<String, PathBuf>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Encodes a song id (`yt:…`, `saavn:…`) into a cache FILE stem.  `:` is a
/// legal filename byte on Linux/macOS but RESERVED on Windows (os error 87
/// on rename) — namespaced ids substitute `_` while the in-memory index
/// keeps the raw id as its key.  Single choke point: landing and lookups
/// must both go through this or the two sides drift apart.
pub(crate) fn cache_file_name(song_id: &str, ext: &str) -> String {
    format!("{}.{}", song_id.replace(':', "_"), ext)
}

/// Stream-cache hit test.  Exact `{videoId}.` prefix — a short or empty id
/// from a malformed response must never match another video's file.  Shared
/// with the parser so search results can be badged as cached before any
/// download happens.
pub(crate) fn cached_file(video_id: &str) -> Option<PathBuf> {
    if video_id.is_empty() {
        return None;
    }
    // Windows-sanitized encoding first; the raw id as a fallback so cache
    // files written by pre-0.7.0 Linux builds (raw `saavn:…` names) still hit.
    let prefix = format!("{}.", video_id.replace(':', "_"));
    let raw_prefix = format!("{video_id}.");
    if let Ok(index) = CACHE_INDEX.read() {
        if let Some(path) = index.get(video_id) {
            // Re-validate: a prune or external wipe may have removed it.
            if path.exists() {
                return Some(path.clone());
            }
        }
    }
    let found = scan_dir_for(&prefix).or_else(|| scan_dir_for(&raw_prefix));
    if let Ok(mut index) = CACHE_INDEX.write() {
        match &found {
            Some(path) => {
                index.insert(video_id.to_string(), path.clone());
            }
            None => {
                index.remove(video_id);
            }
        }
    }
    found
}

fn is_non_audio_sidecar(name: &str) -> bool {
    name.ends_with(".part")
        || name.ends_with(".ytdl")
        || name.ends_with(".meta.json")
        || name.ends_with(".tmp")
}

/// Companion metadata file (`{stem}.meta.json`) stored beside each downloaded
/// audio file so Offline Downloads retains titles/artists across DB resets.
pub(crate) fn sidecar_meta_path(audio_path: &Path) -> PathBuf {
    audio_path.with_extension("meta.json")
}

/// Persists track display metadata next to a cached audio file (best-effort).
pub fn write_track_sidecar(audio_path: &Path, track: &OnlineTrack) {
    if track.video_id.trim().is_empty()
        || track.title.trim().is_empty()
        || track.title.trim() == track.video_id.trim()
    {
        return;
    }
    let sidecar = sidecar_meta_path(audio_path);
    if let Ok(bytes) = serde_json::to_vec(track) {
        let tmp = sidecar.with_extension("json.tmp");
        if std::fs::write(&tmp, &bytes).is_ok() {
            if std::fs::rename(&tmp, &sidecar).is_err() {
                let _ = std::fs::remove_file(&tmp);
                let _ = std::fs::write(&sidecar, &bytes);
            }
        }
    }
}

/// Loads companion display metadata stored beside a cached audio file.
pub fn read_track_sidecar(audio_path: &Path) -> Option<OnlineTrack> {
    let sidecar = sidecar_meta_path(audio_path);
    let bytes = std::fs::read(&sidecar).ok()?;
    let mut track: OnlineTrack = serde_json::from_slice(&bytes).ok()?;
    if track.title.trim().is_empty() {
        return None;
    }
    track.cached = true;
    Some(track)
}

fn scan_dir_for(prefix: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(cache_dir()).ok()?;
    entries.flatten().map(|e| e.path()).find(|path| {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(prefix) && !is_non_audio_sidecar(n))
    })
}

/// Public lookup for whether `song_id` (or raw `video_id`) is already in the
/// local stream cache — lets mobile playback serve offline tracks without
/// touching the network or tripping Airplane Mode.
pub fn cached_file_for(song_id: &str) -> Option<PathBuf> {
    cached_file(song_id)
}

/// Enumerates every completed audio file currently sitting in the stream cache
/// as `(file_stem, path, size_bytes)` sorted newest-first by mtime.
/// Skips partial `.part`/`.ytdl` and `.meta.json` sidecars and broken sub-threshold files.
pub fn list_cached_files() -> Vec<(String, PathBuf, u64)> {
    let dir = cache_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut rows: Vec<(SystemTime, String, PathBuf, u64)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            if is_non_audio_sidecar(name) {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() || meta.len() < MIN_FILE_BYTES {
                return None;
            }
            let stem = path.file_stem()?.to_str()?.to_string();
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            Some((modified, stem, path, meta.len()))
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    rows.into_iter().map(|(_, stem, path, len)| (stem, path, len)).collect()
}

/// Per-video download locks: two concurrent requests for the same video wait
/// on the same mutex; the second one then finds the fresh cache entry.
fn video_lock(video_id: &str) -> Arc<Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let mut map = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(video_id.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Cached yt-dlp presence: the check spawns a process per call and resolve
/// runs on every play — a hidden per-play cost.  Both results cached; a user
/// who installs yt-dlp mid-session waits out the TTL (or restarts).
const YTDLP_CHECK_TTL: Duration = Duration::from_secs(600);
static YTDLP_CHECK: LazyLock<Mutex<Option<(Instant, bool)>>> = LazyLock::new(|| Mutex::new(None));

/// Returns `true` when the yt-dlp binary is available and runnable.
pub fn yt_dlp_available() -> bool {
    if let Ok(guard) = YTDLP_CHECK.lock() {
        if let Some((at, ok)) = *guard {
            if at.elapsed() < YTDLP_CHECK_TTL {
                return ok;
            }
        }
    }
    let ok = Command::new("yt-dlp")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok();
    if let Ok(mut guard) = YTDLP_CHECK.lock() {
        *guard = Some((Instant::now(), ok));
    }
    ok
}

/// Resolves `video_id` to a local audio file: returns the cached file when
/// present, otherwise runs yt-dlp (best AAC, falling back to best audio).
/// `budget` is the TOTAL wall-clock bound, split across
/// [`RESOLVE_ATTEMPTS`] attempts.  Concurrent calls for the same video are
/// serialized; one retry covers transient extractor failures.  Blocks —
/// call from a worker thread.
pub fn resolve_stream(video_id: &str, budget: Duration) -> Result<PathBuf, String> {
    resolve_with(video_id, RESOLVE_ATTEMPTS, budget / RESOLVE_ATTEMPTS, None)
}

/// Track-aware resolve: hides the cover-art fetch under the download (the
/// thumbnail URL is in hand here, and the art must be on disk before the
/// `Playing` event — the frontend caches a null cover forever on a miss).
/// `interactive` selects the one-attempt bounded budget for click-to-play;
/// the slot wait counts against that budget too, so a click fails honestly
/// when all three children are busy instead of pinning "resolving".
/// Worst interactive case ≈ fast-path budget (10 s, spent first by design,
/// #53) + [`PLAY_RESOLVE_BUDGET`] (90 s).
/// Best-effort post-failure rescue using YouTube's lightweight `oEmbed`
/// metadata endpoint (~200 ms) to recover clean `(title, artist)` and retry
/// JioSaavn direct CDN resolution — especially critical on Android where
/// `yt-dlp` is not available and tracks may arrive with empty/noisy metadata
/// or lose the initial parallel race under mobile latency.
fn oembed_enriched_track(track: &OnlineTrack) -> Option<OnlineTrack> {
    let mut meta = super::sources::fetch_video_metadata(&track.video_id)?;
    if meta.duration_secs.is_none() {
        meta.duration_secs = track.duration_secs;
    }
    Some(meta)
}

fn try_oembed_saavn_rescue_file(track: &OnlineTrack) -> Option<PathBuf> {
    let enriched = oembed_enriched_track(track)?;
    log::info!(
        "oembed->saavn file rescue for {}: title={:?} artist={:?}",
        track.video_id,
        enriched.title,
        enriched.artist
    );
    let path = super::saavn::try_cross_source_resolve(&enriched)?;
    write_track_sidecar(&path, track);
    Some(path)
}

fn try_oembed_saavn_rescue_stream(track: &OnlineTrack) -> Option<super::saavn::CrossSourceStream> {
    let enriched = oembed_enriched_track(track)?;
    log::info!(
        "oembed->saavn stream rescue for {}: title={:?} artist={:?}",
        track.video_id,
        enriched.title,
        enriched.artist
    );
    super::saavn::try_cross_source_open_stream(&enriched)
}

pub fn resolve_track(track: &OnlineTrack, interactive: bool) -> Result<PathBuf, String> {
    // Multi-source dispatch (#54): saavn tracks resolve through the direct-URL
    // path (no yt-dlp anywhere); the yt-dlp flow below is untouched for YT ids.
    if track.source == super::saavn::SOURCE {
        return super::saavn::resolve_track(track, interactive);
    }
    // A future/typo'd source string must not silently fall into the yt-dlp
    // path with a non-YT id — fail honestly instead.
    if !track.source.is_empty() && track.source != "yt" {
        return Err(format!("unknown online source `{}`", track.source));
    }
    if let Some(cached) = cached_file(&track.video_id) {
        return Ok(cached);
    }
    let cover = CoverJob::spawn(&track.song_id(), track.thumbnail.as_deref());
    // Interactive playback: race JioSaavn cross-source CDN vs InnerTube/Piped
    // direct-URL fast path in parallel so the fastest upstream wins instead of
    // blocking 3–6 s sequentially on a JioSaavn miss before YouTube starts.
    if interactive && !track.title.trim().is_empty() {
        let (tx, rx) = std::sync::mpsc::channel::<Result<PathBuf, String>>();
        let t_saavn = track.clone();
        let tx_saavn = tx.clone();
        let _ = std::thread::Builder::new()
            .name("musico-race-saavn".into())
            .spawn(move || {
                let res = super::saavn::try_cross_source_resolve(&t_saavn)
                    .ok_or_else(|| "saavn cross-source miss".to_string());
                let _ = tx_saavn.send(res);
            });
        let vid_direct = track.video_id.clone();
        let tx_direct = tx;
        let _ = std::thread::Builder::new()
            .name("musico-race-direct".into())
            .spawn(move || {
                let _guard = video_lock(&vid_direct);
                if let Some(hit) = cached_file(&vid_direct) {
                    let _ = tx_direct.send(Ok(hit));
                    return;
                }
                let res = super::sources::try_fast_path(&vid_direct);
                if res.is_ok() {
                    prune_cache(cache_cap_bytes());
                }
                let _ = tx_direct.send(res);
            });
        for _ in 0..2 {
            if let Ok(Ok(path)) = rx.recv() {
                write_track_sidecar(&path, track);
                return Ok(path);
            }
        }
    } else if !track.title.trim().is_empty() {
        if let Some(saavn_path) = super::saavn::try_cross_source_resolve(track) {
            return Ok(saavn_path);
        }
    }
    let result = if interactive {
        // When `interactive && !title.is_empty()` ran the parallel race above,
        // `try_fast_path` already executed — skip directly to yt-dlp instead of
        // burning another 10 s retrying the exact same pool.
        let already_tried_fast_path = !track.title.trim().is_empty();
        resolve_with_mode(
            &track.video_id,
            1,
            PLAY_RESOLVE_BUDGET,
            Some(PLAY_RESOLVE_BUDGET),
            !already_tried_fast_path,
        )
    } else {
        resolve_with_mode(&track.video_id, RESOLVE_ATTEMPTS, BG_PER_ATTEMPT, None, true)
    };
    let result = match result {
        Ok(path) => Ok(path),
        Err(err) => {
            if let Some(rescued) = try_oembed_saavn_rescue_file(track) {
                Ok(rescued)
            } else {
                Err(err)
            }
        }
    };
    if !interactive {
        cover.join();
    }
    if let Ok(ref path) = result {
        write_track_sidecar(path, track);
    }
    result
}

/// Monotonic suffix for live `.part` files so overlapping retries for the same
/// track never clobber an in-flight download before atomic rename.
static PART_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn unique_part_path(dir: &Path, cache_key: &str) -> PathBuf {
    let seq = PART_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let safe_stem = cache_key.replace(':', "_");
    dir.join(format!("{safe_stem}.{seq}.part"))
}

fn cache_ext_for_content_type(content_type: &str) -> &'static str {
    let ct = content_type.to_ascii_lowercase();
    if ct.contains("webm") || ct.contains("opus") {
        "webm"
    } else if ct.contains("mpeg") || ct.contains("mp3") {
        "mp3"
    } else if ct.contains("ogg") {
        "ogg"
    } else if ct.contains("mp4") || ct.contains("aac") {
        "m4a"
    } else {
        "m4a"
    }
}

/// Interactive streaming resolver for mobile playback (T11):
/// 1. Returns cached local file paths immediately (works in Airplane Mode).
/// 2. Opens an upstream audio stream (JioSaavn CDN or YouTube fast path),
///    pumps it into a `.part` file on a worker thread, and returns a local
///    loopback HTTP/1.1 range URL (`http://127.0.0.1:<port>/stream/<token>`)
///    as soon as initial audio bytes arrive (~1–2 s instead of ~20 s).
/// 3. On stream completion, verifies size, atomically renames `.part` → final
///    cache path, updates the cache index, prunes to cap, and invokes `on_finalized`.
/// 4. Falls back cleanly to whole-file [`resolve_track`] if loopback streaming
///    cannot start.
pub fn resolve_track_streaming<F>(
    track: &OnlineTrack,
    on_finalized: F,
) -> Result<String, String>
where
    F: FnOnce(PathBuf) + Send + 'static,
{
    if let Some(hit) = cached_file(&track.song_id()).or_else(|| cached_file(&track.video_id)) {
        return Ok(hit.display().to_string());
    }
    if !track.source.is_empty() && track.source != "yt" && track.source != super::saavn::SOURCE {
        return Err(format!("unknown online source `{}`", track.source));
    }

    let t_start = Instant::now();
    let _cover = CoverJob::spawn(&track.song_id(), track.thumbnail.as_deref());
    let dir = cache_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("cache dir: {e}"))?;

    let on_finalized = std::sync::Arc::new(std::sync::Mutex::new(Some(on_finalized)));
    // Helper that registers a loopback session and wires cache finalize + callback.
    let mut start_loopback = |opened: super::sources::OpenedAudioStream,
                              cache_key: String,
                              ext: &str|
     -> Result<String, String> {
        let t_resolve_ms = t_start.elapsed().as_millis();
        let t_fb = Instant::now();
        let server = super::stream_server::global_server()?;
        let final_path = dir.join(cache_file_name(&cache_key, ext));
        let part_path = unique_part_path(&dir, &cache_key);
        let cfg = super::stream_server::StreamSessionConfig {
            part_path,
            final_path,
            content_type: opened.content_type,
            expected_total: opened.content_length,
            min_file_bytes: MIN_FILE_BYTES,
            max_file_bytes: super::sources::MAX_SOURCE_BYTES,
            initial_ready_bytes: super::stream_server::INITIAL_READY_BYTES,
            initial_ready_timeout: super::stream_server::INITIAL_READY_TIMEOUT,
        };
        let key_for_index = cache_key.clone();
        let source_name = opened.source_name;
        let sidecar_track = track.clone();
        let cb_slot = std::sync::Arc::clone(&on_finalized);
        let url = server.start_session(opened.reader, cfg, move |landed| {
            write_track_sidecar(&landed, &sidecar_track);
            if let Ok(mut index) = CACHE_INDEX.write() {
                index.insert(key_for_index, landed.clone());
            }
            prune_cache_to_cap();
            let cb = cb_slot.lock().ok().and_then(|mut g| g.take());
            if let Some(cb) = cb {
                cb(landed);
            }
        })?;
        log::info!(
            "resolve_track_streaming {}: source={source_name} resolve_ms={t_resolve_ms} first_byte_ms={} total_ms={}",
            track.video_id,
            t_fb.elapsed().as_millis(),
            t_start.elapsed().as_millis()
        );
        Ok(url)
    };

    if track.source == super::saavn::SOURCE {
        let opened = super::saavn::open_saavn_stream(track, true)?;
        return start_loopback(opened, track.song_id(), "mp4");
    }

    let fallback_to_yt_dlp_or_file =
        |loopback: &mut dyn FnMut(super::sources::OpenedAudioStream, String, &str) -> Result<String, String>| {
            #[cfg(not(target_os = "android"))]
            if yt_dlp_available() {
                if let Ok(opened) = open_yt_dlp_stream(&track.video_id) {
                    let ext = cache_ext_for_content_type(&opened.content_type);
                    if let Ok(url) = loopback(opened, track.video_id.clone(), ext) {
                        return Ok(url);
                    }
                }
            }
            // Rescue via YouTube oEmbed -> JioSaavn direct CDN before failing
            // (crucial on Android where yt-dlp is absent, or when the initial
            // track had empty/noisy metadata or timed out during the race).
            match try_oembed_saavn_rescue_stream(track) {
                Some(super::saavn::CrossSourceStream::Cached(hit)) => {
                    return Ok(hit.display().to_string());
                }
                Some(super::saavn::CrossSourceStream::Opened(matched, opened)) => {
                    if let Ok(url) = loopback(opened, matched.song_id(), "mp4") {
                        return Ok(url);
                    }
                }
                None => {}
            }
            resolve_with_mode(
                &track.video_id,
                1,
                PLAY_RESOLVE_BUDGET,
                Some(PLAY_RESOLVE_BUDGET),
                false,
            )
            .map(|p| p.display().to_string())
        };

    // YouTube track: race JioSaavn cross-source CDN vs InnerTube/Piped direct
    // streaming in parallel, and on desktop hedge `yt-dlp -g` after 1.5 s if
    // neither fast path has won yet so tracks never stall for 10+ seconds.
    enum StreamRaceHit {
        Saavn(super::saavn::CrossSourceStream),
        Direct(super::sources::OpenedAudioStream),
        #[cfg(not(target_os = "android"))]
        YtDlp(super::sources::OpenedAudioStream),
    }

    if !track.title.trim().is_empty() {
        let (tx, rx) = std::sync::mpsc::channel::<Result<StreamRaceHit, String>>();
        let t_saavn = track.clone();
        let tx_saavn = tx.clone();
        let _ = std::thread::Builder::new()
            .name("musico-stream-race-saavn".into())
            .spawn(move || {
                let res = super::saavn::try_cross_source_open_stream(&t_saavn)
                    .map(StreamRaceHit::Saavn)
                    .ok_or_else(|| "saavn miss".to_string());
                let _ = tx_saavn.send(res);
            });
        let vid_direct = track.video_id.clone();
        let tx_direct = tx.clone();
        let _ = std::thread::Builder::new()
            .name("musico-stream-race-direct".into())
            .spawn(move || {
                let res = super::sources::try_fast_path_open_stream(&vid_direct)
                    .map(StreamRaceHit::Direct);
                let _ = tx_direct.send(res);
            });

        let mut remaining_racers = 2usize;
        #[cfg(not(target_os = "android"))]
        let mut ytdlp_hedged = false;
        #[cfg(not(target_os = "android"))]
        let ytdlp_hedge_at = Instant::now() + Duration::from_millis(1_500);
        let mut last_err = String::new();

        while remaining_racers > 0 {
            #[cfg(not(target_os = "android"))]
            let recv_res = if !ytdlp_hedged && yt_dlp_available() {
                let wait = ytdlp_hedge_at.saturating_duration_since(Instant::now());
                match rx.recv_timeout(wait) {
                    Ok(msg) => Ok(msg),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        ytdlp_hedged = true;
                        remaining_racers += 1;
                        let vid_ytdlp = track.video_id.clone();
                        let tx_ytdlp = tx.clone();
                        let _ = std::thread::Builder::new()
                            .name("musico-stream-race-ytdlp".into())
                            .spawn(move || {
                                let res = open_yt_dlp_stream(&vid_ytdlp).map(StreamRaceHit::YtDlp);
                                let _ = tx_ytdlp.send(res);
                            });
                        continue;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(()),
                }
            } else {
                rx.recv().map_err(|_| ())
            };
            #[cfg(target_os = "android")]
            let recv_res = rx.recv().map_err(|_| ());

            match recv_res {
                Ok(Ok(StreamRaceHit::Saavn(super::saavn::CrossSourceStream::Cached(hit)))) => {
                    return Ok(hit.display().to_string());
                }
                Ok(Ok(StreamRaceHit::Saavn(super::saavn::CrossSourceStream::Opened(
                    matched,
                    opened,
                )))) => {
                    remaining_racers = remaining_racers.saturating_sub(1);
                    match start_loopback(opened, matched.song_id(), "mp4") {
                        Ok(url) => return Ok(url),
                        Err(e) => {
                            log::info!(
                                "saavn loopback failed for {} ({e}) — continuing stream race",
                                track.video_id
                            );
                            last_err = e;
                        }
                    }
                }
                Ok(Ok(StreamRaceHit::Direct(opened))) => {
                    remaining_racers = remaining_racers.saturating_sub(1);
                    let ext = cache_ext_for_content_type(&opened.content_type);
                    match start_loopback(opened, track.video_id.clone(), ext) {
                        Ok(url) => return Ok(url),
                        Err(e) => {
                            log::info!(
                                "direct loopback failed for {} ({e}) — continuing stream race",
                                track.video_id
                            );
                            last_err = e;
                        }
                    }
                }
                #[cfg(not(target_os = "android"))]
                Ok(Ok(StreamRaceHit::YtDlp(opened))) => {
                    remaining_racers = remaining_racers.saturating_sub(1);
                    let ext = cache_ext_for_content_type(&opened.content_type);
                    match start_loopback(opened, track.video_id.clone(), ext) {
                        Ok(url) => return Ok(url),
                        Err(e) => {
                            log::info!(
                                "yt-dlp loopback failed for {} ({e}) — continuing stream race",
                                track.video_id
                            );
                            last_err = e;
                        }
                    }
                }
                Ok(Err(e)) => {
                    remaining_racers = remaining_racers.saturating_sub(1);
                    last_err = e;
                }
                Err(()) => break,
            }
        }
        drop(tx);
        log::info!(
            "parallel stream race exhausted for {} after {}ms ({last_err}) — falling back to whole-file",
            track.video_id,
            t_start.elapsed().as_millis()
        );
        #[cfg(not(target_os = "android"))]
        if ytdlp_hedged {
            // yt-dlp -g already raced above; fall straight to whole-file download.
            return resolve_with_mode(
                &track.video_id,
                1,
                PLAY_RESOLVE_BUDGET,
                Some(PLAY_RESOLVE_BUDGET),
                false,
            )
            .map(|p| p.display().to_string());
        }
        return fallback_to_yt_dlp_or_file(&mut start_loopback);
    }

    // Untitled YouTube track: direct-URL streaming fast path only.
    match super::sources::try_fast_path_open_stream(&track.video_id) {
        Ok(opened) => {
            let ext = cache_ext_for_content_type(&opened.content_type);
            match start_loopback(opened, track.video_id.clone(), ext) {
                Ok(url) => Ok(url),
                Err(e) => {
                    log::info!(
                        "stream loopback failed for {} ({e}) — falling back to yt-dlp",
                        track.video_id
                    );
                    fallback_to_yt_dlp_or_file(&mut start_loopback)
                }
            }
        }
        Err(e) => {
            log::info!(
                "fast-path stream open exhausted for {} after {}ms ({e}) — falling back to yt-dlp",
                track.video_id,
                t_start.elapsed().as_millis()
            );
            fallback_to_yt_dlp_or_file(&mut start_loopback)
        }
    }
}

/// Joins a background cover fetch spawned alongside a download.
pub(crate) struct CoverJob(Option<std::thread::JoinHandle<()>>);

impl CoverJob {
    pub(crate) fn spawn(song_id: &str, thumbnail: Option<&str>) -> Self {
        let sid = song_id.to_string();
        let url = thumbnail.map(str::to_string);
        let handle = std::thread::Builder::new()
            .name("online-cover".into())
            .spawn(move || cache_cover_art(&sid, url.as_deref()))
            .ok();
        CoverJob(handle)
    }

    pub(crate) fn join(self) {
        if let Some(handle) = self.0 {
            let _ = handle.join();
        }
    }
}

fn resolve_with(
    video_id: &str,
    attempts: u32,
    per_attempt: Duration,
    slot_wait: Option<Duration>,
) -> Result<PathBuf, String> {
    resolve_with_mode(video_id, attempts, per_attempt, slot_wait, true)
}

fn resolve_with_mode(
    video_id: &str,
    attempts: u32,
    per_attempt: Duration,
    slot_wait: Option<Duration>,
    run_fast_path: bool,
) -> Result<PathBuf, String> {
    let _guard = video_lock(video_id);

    // Cache hit: instant, and independent of any extractor being installed.
    if let Some(path) = cached_file(video_id) {
        return Ok(path);
    }

    // Fast path first (skipped when caller already ran the parallel fast-path
    // race so we never burn a duplicate 10 s retry before trying yt-dlp).
    if run_fast_path {
        let resolve_started = std::time::Instant::now();
        match super::sources::try_fast_path(video_id) {
            Ok(path) => {
                log::info!(
                    "resolve {video_id}: fast path served in {:.2}s",
                    resolve_started.elapsed().as_secs_f32()
                );
                prune_cache(cache_cap_bytes());
                return Ok(path);
            }
            Err(e) => {
                // Info, not debug: on-device (Android) this is the one line that
                // explains the toast — per-instance reasons stay at debug.
                log::info!(
                    "fast path exhausted for {video_id} after {:.2}s: {e} — falling back to yt-dlp",
                    resolve_started.elapsed().as_secs_f32()
                );
            }
        }
    }

    if !yt_dlp_available() {
        // Android has no yt-dlp (desktop Python binary) — the honest message
        // there is "the direct-URL sources failed", not an install hint.
        #[cfg(target_os = "android")]
        return Err("Direct-URL sources (Piped/Invidious) failed — instances churn by the minute; try again in a minute, or check your connection".into());
        #[cfg(not(target_os = "android"))]
        return Err("yt-dlp is not installed and the direct-URL sources failed — install yt-dlp (e.g. pacman -S yt-dlp) to play online music".into());
    }

    let dir = cache_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("cache dir: {e}"))?;
    let template = dir.join("%(id)s.%(ext)s");
    let url = format!("https://www.youtube.com/watch?v={video_id}");

    let mut last_err = String::new();
    for attempt in 0..attempts {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(600));
        }
        // Held for the attempt's whole run — the process-wide child cap.
        // Interactive resolves bound the wait; background work parks.
        let mut waited = Duration::ZERO;
        let _slot = match slot_wait {
            Some(bound) => {
                let t0 = Instant::now();
                match acquire_yt_dlp_slot_bounded(bound) {
                    Some(slot) => {
                        waited = t0.elapsed();
                        slot
                    }
                    None => {
                        return Err(
                            "resolve budget exhausted waiting for a free downloader (other downloads in progress?)"
                                .into(),
                        )
                    }
                }
            }
            None => acquire_yt_dlp_slot(),
        };
        // The interactive budget covers the slot wait: whatever waiting
        // consumed comes off this attempt's timeout, so the click's total
        // stays ≤ the budget (the doc on resolve_track promises this).
        let attempt_timeout = per_attempt.saturating_sub(waited);
        match run_yt_dlp(&url, &template, attempt_timeout) {
            Ok(()) => {}
            Err(e) => {
                last_err = e;
                continue;
            }
        }

        // Verify the output is real and non-trivial before trusting it.
        match cached_file(video_id) {
            Some(path) => {
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                if size < MIN_FILE_BYTES {
                    let _ = std::fs::remove_file(&path);
                    last_err = format!("downloaded file suspiciously small ({size} B)");
                    continue;
                }
                prune_cache(cache_cap_bytes());
                return Ok(path);
            }
            None => {
                last_err = "yt-dlp reported success but no file appeared in cache".into();
            }
        }
    }
    Err(last_err)
}

fn yt_dlp_format_selector() -> &'static str {
    let settings = crate::config::AppSettings::load();
    match settings.download_quality.as_str() {
        "low" => "139/140/bestaudio[abr<=96]/bestaudio",
        "normal" => "140/bestaudio[abr<=160]/bestaudio",
        "lossless" | "high" => "141/140/bestaudio[ext=m4a]/bestaudio",
        _ => match settings.streaming_quality.as_str() {
            "low" => "139/140/bestaudio[abr<=96]/bestaudio",
            "normal" => "140/bestaudio[abr<=160]/bestaudio",
            _ => "140/bestaudio[ext=m4a]/bestaudio",
        },
    }
}

fn run_yt_dlp(url: &str, template: &Path, timeout: Duration) -> Result<(), String> {
    let fmt = yt_dlp_format_selector();
    let mut child = Command::new("yt-dlp")
        .args([
            "--no-playlist",
            "--no-progress",
            "--quiet",
            "-f",
            fmt,
            "-o",
        ])
        .arg(template)
        .arg(url)
        // Output is unused (--quiet, --no-progress): piping without reading
        // can fill the 64 KB pipe buffer and wedge a chatty child until the
        // timeout kill turns a would-be success into a failure.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to launch yt-dlp: {e}"))?;

    // Poll instead of a wait-thread: lets us kill the child directly on
    // timeout (portable — no external `kill` binary needed on Windows).
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait(); // reap so no zombie remains
                    break Err(format!("yt-dlp timed out after {}s", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => break Err(format!("yt-dlp wait: {e}")),
        }
    }?;

    if !status.success() {
        // Extraction failures are usually transient (bot-walls come and go by
        // the minute) — say so instead of implying a permanent region lock.
        return Err(format!(
            "yt-dlp exited with {status} — often transient; try again in a minute, or update yt-dlp if it keeps failing"
        ));
    }
    Ok(())
}

/// Desktop streaming fallback via `yt-dlp -g`: extracts a direct HTTPS audio
/// URL (~1–2 s) and opens it with our streaming client so even yt-dlp fallback
/// plays progressively over the loopback server instead of waiting for a full
/// file download. Any non-HTTPS / HLS / 403 result falls back to whole-file
/// `run_yt_dlp`.
#[cfg(not(target_os = "android"))]
fn open_yt_dlp_stream(video_id: &str) -> Result<super::sources::OpenedAudioStream, String> {
    use std::io::Read as _;

    let _slot = acquire_yt_dlp_slot_bounded(Duration::from_secs(4))
        .ok_or_else(|| "yt-dlp slot busy".to_string())?;
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    let mut child = Command::new("yt-dlp")
        .args([
            "--no-playlist",
            "--no-warnings",
            "--no-progress",
            "--socket-timeout",
            "5",
            "-f",
            "140/139/bestaudio[ext=m4a][protocol=https]/bestaudio[protocol=https]",
            "-g",
        ])
        .arg(&url)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to launch yt-dlp -g: {e}"))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "yt-dlp stdout unavailable".to_string())?;
    let (out_tx, out_rx) = std::sync::mpsc::channel::<String>();
    let _ = std::thread::Builder::new()
        .name("musico-ytdlp-url".into())
        .spawn(move || {
            let mut buf = String::new();
            let _ = stdout.take(16 * 1024).read_to_string(&mut buf);
            let _ = out_tx.send(buf);
        });

    let deadline = Instant::now() + Duration::from_secs(8);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err("yt-dlp -g timed out".to_string());
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            Err(e) => break Err(format!("yt-dlp -g wait: {e}")),
        }
    }?;
    if !status.success() {
        return Err(format!("yt-dlp -g exited with {status}"));
    }

    let raw = out_rx
        .recv_timeout(Duration::from_millis(500))
        .map_err(|_| "yt-dlp -g output timeout".to_string())?;
    let direct_url = raw
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("https://") && !l.contains(".m3u8"))
        .ok_or_else(|| "yt-dlp -g returned no direct https audio URL".to_string())?;

    let client = super::sources::stream_http_client()
        .ok_or_else(|| "stream HTTP client unavailable".to_string())?;
    let resp = client
        .get(direct_url)
        .send()
        .map_err(|e| format!("yt-dlp stream GET: {e}"))?;
    super::sources::validate_audio_response(
        resp,
        super::sources::MAX_SOURCE_BYTES,
        true,
        "yt-dlp-stream".into(),
        "yt-dlp stream",
    )
}

/// LRU-prunes the stream cache to the cap by mtime (oldest first), keeping
/// everything above the hysteresis target.  Also sweeps stale `.part`/`.ytdl`
/// sidecars from killed downloads (they never count toward the LRU math but
/// must not accumulate forever).  Returns bytes freed.
pub fn prune_cache(max_bytes: u64) -> u64 {
    let dir = cache_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else { return 0 };
    let sidecar_cutoff = SystemTime::now() - SIDECAR_MAX_AGE;

    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut swept: Vec<(PathBuf, u64)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let n = name.to_string_lossy();
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        if n.ends_with(".part") || n.ends_with(".ytdl") || n.ends_with(".tmp") {
            if meta.modified().ok().is_some_and(|m| m < sidecar_cutoff) {
                swept.push((entry.path(), meta.len()));
            }
            continue;
        }
        if n.ends_with(".meta.json") {
            // Companion metadata files are tiny and removed alongside their audio file.
            continue;
        }
        let Some(mtime) = meta.modified().ok() else { continue };
        files.push((entry.path(), meta.len(), mtime));
    }
    let mut swept_bytes = 0u64;
    for (path, size) in &swept {
        if std::fs::remove_file(path).is_ok() {
            swept_bytes += size;
        }
    }
    if swept_bytes > 0 {
        log::info!("Swept {} KB of stale download sidecars", swept_bytes / 1024);
    }

    let total: u64 = files.iter().map(|(_, s, _)| s).sum();
    let mut freed = swept_bytes;
    if total > max_bytes {
        let target = (max_bytes as f64 * CACHE_PRUNE_TARGET) as u64;

        files.sort_by_key(|(_, _, mtime)| *mtime); // oldest first
        let mut lru_freed = 0u64;
        let mut pruned_paths = Vec::new();
        for (path, size, _) in files {
            if total - lru_freed <= target {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                let _ = std::fs::remove_file(sidecar_meta_path(&path));
                lru_freed += size;
                pruned_paths.push(path);
            }
        }
        freed += lru_freed;
        if !pruned_paths.is_empty() {
            if let Ok(mut index) = CACHE_INDEX.write() {
                index.retain(|_, v| !pruned_paths.contains(v));
            }
        }
    }
    if freed > 0 {
        log::info!("Pruned {} MB from the online stream cache", freed / 1024 / 1024);
    }
    freed
}

/// Clears the stream cache entirely; returns bytes removed.
pub fn clear_cache() -> Result<u64, String> {
    let dir = cache_dir();
    let mut freed = 0u64;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                freed += meta.len();
            }
            let _ = std::fs::remove_file(entry.path());
        }
    }
    if let Ok(mut index) = CACHE_INDEX.write() {
        index.clear();
    }
    Ok(freed)
}

// ---------------------------------------------------------------------------
// Post-download polish — duration probe + cover art
// ---------------------------------------------------------------------------

/// Best-effort duration probe of a downloaded file via symphonia.
pub fn probe_duration_secs(path: &Path) -> Option<f32> {
    use symphonia::core::codecs::CODEC_TYPE_NULL;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let file = std::fs::File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension() {
        hint.with_extension(&ext.to_string_lossy());
    }
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .ok()?;
    probed
        .format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .and_then(|t| {
            t.codec_params
                .n_frames
                .map(|n| n as f32 / t.codec_params.sample_rate.unwrap_or(44100) as f32)
        })
        .filter(|d| *d > 0.0)
}

/// Art may only come from the YouTube or JioSaavn image CDNs over https —
/// the URL arrives from response JSON, and this client must never be
/// pointed elsewhere.
fn is_safe_art_url(url: &str) -> bool {
    match reqwest::Url::parse(url) {
        Ok(parsed) => {
            parsed.scheme() == "https"
                && parsed.host_str().is_some_and(|h| {
                    h == "ytimg.com"
                        || h.ends_with(".ytimg.com")
                        || h == "saavncdn.com"
                        || h.ends_with(".saavncdn.com")
                })
        }
        Err(_) => false,
    }
}

/// Downloads the track thumbnail into the shared cover cache so get_cover /
/// vinyl label / MPRIS art all work for online songs.  Best-effort.  The
/// response body is size-capped ([`MAX_ART_BYTES`]) before it hits disk.
pub fn cache_cover_art(song_id: &str, thumbnail: Option<&str>) {
    let Some(url) = thumbnail else { return };
    if !is_safe_art_url(url) {
        log::debug!("cover art url rejected (not an allowlisted https art url)");
        return;
    }
    let cover = crate::cover::cover_path(song_id);
    if cover.exists() {
        return;
    }
    let Some(parent) = cover.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(client) = http_client() else { return };
    let Ok(resp) = client.get(url).timeout(Duration::from_secs(8)).send() else { return };
    if !resp.status().is_success() {
        return;
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    if resp.take(MAX_ART_BYTES + 1).read_to_end(&mut bytes).is_err() {
        return;
    }
    if bytes.len() > 1024 && (bytes.len() as u64) <= MAX_ART_BYTES {
        let _ = std::fs::write(&cover, &bytes);
    }
}

/// Builds the final SongInfo for the engine: probes duration when the search
/// metadata lacked it, and warms the cover cache (a no-op when
/// [`resolve_track`] already fetched it under the download).
pub fn to_song_info(track: &OnlineTrack, file_path: &Path) -> SongInfo {
    let duration = track
        .duration_secs
        .map(|d| d as f32)
        .or_else(|| probe_duration_secs(file_path))
        .unwrap_or(0.0);
    cache_cover_art(&track.song_id(), track.thumbnail.as_deref());
    SongInfo {
        id: track.song_id(),
        file_path: file_path.to_string_lossy().to_string(),
        title: track.title.clone(),
        artist: track.artist.clone(),
        album: track.album.clone(),
        duration_secs: duration,
        cover_art: None,
    }
}

#[cfg(test)]
mod cap_tests {
    use super::cap_from;
    const GB_MB: u64 = 1024;

    #[test]
    fn env_wins_over_override_and_default() {
        assert_eq!(cap_from(Some(256), 4096), 256 * 1024 * 1024);
    }

    #[test]
    fn override_wins_over_default() {
        assert_eq!(cap_from(None, 512), 512 * 1024 * 1024);
        assert_eq!(cap_from(None, 0), GB_MB * 1024 * 1024, "0 = built-in default");
    }

    #[test]
    fn floor_is_64_mb() {
        assert_eq!(cap_from(Some(1), 0), 64 * 1024 * 1024);
        assert_eq!(cap_from(None, 1), 64 * 1024 * 1024);
    }
}

/// Shared test cache isolation. `sources` (and the JioSaavn source) reuse
/// this gate so NO test anywhere can ever read the real user cache (#48).
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::{LazyLock, Mutex};

    /// `MUSICO_CACHE_DIR` is process-global, so cache-touching tests hold
    /// this gate while each one points it at a fresh tempdir — no test ever
    /// sees another's files, and the REAL user cache is unreachable (#48).
    /// ANY test that reads `cache_dir()` (directly or transitively) MUST go
    /// through `TestCache` — a bare read outside the gate races `set_var`.
    static CACHE_DIR_GATE: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    /// Isolated cache root for one test: holds the gate + sets the env
    /// override.  Drop order matters: the `Drop` impl removes the env var
    /// while the gate is still held, then the tempdir is deleted.
    /// `pub(crate)`: the saavn tests share this gate (single process-wide
    /// `MUSICO_CACHE_DIR`, one gate for all of them).
    pub(crate) struct TestCache {
        _gate: std::sync::MutexGuard<'static, ()>,
        pub(crate) dir: tempfile::TempDir,
    }

    impl TestCache {
        pub(crate) fn acquire() -> Self {
            let gate = CACHE_DIR_GATE.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().expect("tempdir for cache test");
            std::env::set_var("MUSICO_CACHE_DIR", dir.path());
            Self { _gate: gate, dir }
        }
    }

    impl Drop for TestCache {
        fn drop(&mut self) {
            std::env::remove_var("MUSICO_CACHE_DIR");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::test_support::TestCache;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn cached_file_matches_exact_prefix_only() {
        let tc = TestCache::acquire();
        let dir = tc.dir.path().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("exactmatch1.m4a");
        let b = dir.join("exactmatch12.m4a");
        std::fs::write(&a, b"data").unwrap();
        std::fs::write(&b, b"data").unwrap();

        let hit = cached_file("exactmatch1").expect("exact file found");
        assert!(hit.ends_with("exactmatch1.m4a"), "wrong file matched: {hit:?}");
        // Repeat hit comes from the index and must be identical.
        assert_eq!(cached_file("exactmatch1"), Some(hit));
        // A shorter id never resolves onto another video's file.
        assert!(cached_file("exactmatch").is_none());
        // Empty ids match nothing (the old starts_with("") matched everything).
        assert!(cached_file("").is_none());

        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
        // Post-cleanup, the index must not resurrect the deleted file.
        assert!(cached_file("exactmatch1").is_none());
    }

    #[test]
    fn namespaced_ids_never_reach_windows_filenames() {
        // `:` is reserved on Windows (os error 87 on rename — caught live by
        // the v0.7.0 tag's native Windows test run).  Landing and lookup
        // must encode identically, and legacy raw-named files still hit.
        let _tc = TestCache::acquire();
        let dir = cache_dir();
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(cache_file_name("saavn:a1", "mp4"), "saavn_a1.mp4");
        assert_eq!(cache_file_name("yt:xyz", "part"), "yt_xyz.part");
        assert_eq!(cache_file_name("plainid", "mp4"), "plainid.mp4");

        // Sanitized landing → sanitized lookup hits via the index and scan.
        let landed = dir.join(cache_file_name("saavn:win", "mp4"));
        std::fs::write(&landed, vec![0u8; 2048]).unwrap();
        let hit = cached_file("saavn:win").expect("sanitized file found");
        assert!(hit.file_name().and_then(|n| n.to_str()).unwrap() == "saavn_win.mp4");

        // Legacy raw-named file (pre-0.7.0 Linux caches) still resolves.
        // Unix-only: Windows FORBIDS creating a ':' filename — the very bug
        // this fixes — so the raw fallback can only be exercised where such
        // files can exist.
        #[cfg(unix)]
        {
            let legacy = dir.join("saavn:legacy.mp4");
            std::fs::write(&legacy, vec![0u8; 2048]).unwrap();
            assert!(cached_file("saavn:legacy").is_some(), "raw fallback failed");
            let _ = std::fs::remove_file(&legacy);
        }
        // …but the sanitized encoding never matches a DIFFERENT id's file.
        assert!(cached_file("saavn:win2").is_none());

        let _ = std::fs::remove_file(&landed);
    }

    #[test]
    fn stale_sidecars_are_swept_fresh_survive() {
        let _tc = TestCache::acquire();
        let dir = cache_dir();
        std::fs::create_dir_all(&dir).unwrap();

        let stale = dir.join("sidetest.m4a.part");
        std::fs::write(&stale, vec![0u8; 2048]).unwrap();
        let old = SystemTime::now() - Duration::from_secs(25 * 3600);
        {
            let f = std::fs::File::options().write(true).open(&stale).unwrap();
            f.set_times(std::fs::FileTimes::new().set_modified(old)).unwrap();
        }
        let fresh = dir.join("sidetest_fresh.m4a.part");
        std::fs::write(&fresh, vec![0u8; 2048]).unwrap();

        // Cap far above any real content — only the sweep can free bytes.
        let freed = prune_cache(u64::MAX / 2);
        assert!(freed >= 2048, "stale sidecar swept, freed {freed}");
        assert!(!stale.exists(), "stale sidecar removed");
        assert!(fresh.exists(), "live download's sidecar untouched");
        let _ = std::fs::remove_file(&fresh);
    }

    #[test]
    fn yt_dlp_slots_cap_concurrency() {
        // Drain all slots, confirm a 4th acquisition blocks, then release.
        let s1 = acquire_yt_dlp_slot();
        let s2 = acquire_yt_dlp_slot();
        let s3 = acquire_yt_dlp_slot();
        let acquired = Arc::new(AtomicUsize::new(0));
        let a2 = acquired.clone();
        let h = std::thread::spawn(move || {
            let _p = acquire_yt_dlp_slot();
            a2.fetch_add(1, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(acquired.load(Ordering::SeqCst), 0, "4th yt-dlp child must wait");
        drop(s1);
        h.join().expect("waiter proceeds after a slot frees");
        drop(s2);
        drop(s3);
        // Churn restores full capacity (Condvar wakeup regression guard).
        for _ in 0..MAX_YT_DLP_PROCS * 2 {
            let _p = acquire_yt_dlp_slot();
        }
    }

    #[test]
    fn art_urls_are_allowlisted() {
        assert!(is_safe_art_url("https://i.ytimg.com/vi/abc/maxresdefault.jpg"));
        assert!(is_safe_art_url("https://ytimg.com/x.jpg"));
        assert!(!is_safe_art_url("http://i.ytimg.com/vi/abc/x.jpg"), "https only");
        assert!(!is_safe_art_url("https://evil.example.com/a.jpg"));
        assert!(!is_safe_art_url("file:///etc/passwd"));
        assert!(!is_safe_art_url("not a url"));
        // A lookalike host must not pass the suffix check.
        assert!(!is_safe_art_url("https://evilytimg.com/a.jpg"));
        // JioSaavn cover CDN (#54).
        assert!(is_safe_art_url("https://c.saavncdn.com/248/Evolve-English-2018-150x150.jpg"));
        assert!(!is_safe_art_url("https://evil-saavncdn.com/a.jpg"), "lookalike suffix fails");
        assert!(!is_safe_art_url("http://c.saavncdn.com/a.jpg"), "https only");
    }

    #[test]
    fn prune_cache_respects_cap_and_removes_oldest() {
        let _tc = TestCache::acquire();
        let dir = cache_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("pruneold.m4a");
        let new = dir.join("prunenew.m4a");
        std::fs::write(&old, vec![0u8; 1024]).unwrap();
        // Small delay guarantees the newer file has a strictly greater mtime.
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(&new, vec![0u8; 512]).unwrap();

        // 1536 bytes held, 1536 cap → nothing to prune.
        assert_eq!(prune_cache(1536), 0);
        // Shrink the cap so only `new` fits.
        let freed = prune_cache(640);
        assert!(freed >= 1024, "old file should be pruned, freed {freed}");
        assert!(!old.exists(), "oldest file removed");
        assert!(new.exists(), "newest file survives");
        let _ = std::fs::remove_file(&new);
    }

    #[test]
    fn per_video_lock_is_shared() {
        let a = video_lock("locktest");
        let b = video_lock("locktest");
        let c = video_lock("othervideo");
        assert!(Arc::ptr_eq(&a, &b), "same video → same lock");
        assert!(!Arc::ptr_eq(&a, &c), "different video → different lock");
    }

    #[test]
    fn probe_duration_rejects_garbage() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("notaudio.m4a");
        std::fs::write(&p, b"definitely not an audio file").unwrap();
        assert!(probe_duration_secs(&p).is_none());
        assert!(probe_duration_secs(Path::new("/nonexistent/file.m4a")).is_none());
    }

    #[test]
    fn sidecar_metadata_roundtrips_and_prunes_with_audio() {
        let _tc = TestCache::acquire();
        let dir = cache_dir();
        std::fs::create_dir_all(&dir).unwrap();

        let audio = dir.join("sj342ms.m4a");
        std::fs::write(&audio, vec![0x5Au8; (MIN_FILE_BYTES as usize) + 2048]).unwrap();
        let meta = OnlineTrack {
            video_id: "sj342ms".into(),
            title: "Starlight Drive".into(),
            artist: "Nova Echo".into(),
            album: "Night Run".into(),
            duration_secs: Some(214),
            thumbnail: None,
            cached: false,
            source: String::new(),
            artist_browse_id: None,
        };
        write_track_sidecar(&audio, &meta);

        let sidecar = sidecar_meta_path(&audio);
        assert!(sidecar.exists(), "sidecar must be written beside audio");

        // Sidecar must never masquerade as a cached audio file.
        let listed = list_cached_files();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, "sj342ms");
        assert_eq!(cached_file("sj342ms"), Some(audio.clone()));

        let read_back = read_track_sidecar(&audio).expect("sidecar reads back");
        assert_eq!(read_back.title, "Starlight Drive");
        assert_eq!(read_back.artist, "Nova Echo");
        assert!(read_back.cached);

        // Pruning the audio file removes its paired sidecar too.
        let freed = prune_cache(1);
        assert!(freed >= MIN_FILE_BYTES);
        assert!(!audio.exists());
        assert!(!sidecar.exists());
    }
}
