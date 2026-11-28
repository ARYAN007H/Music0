# Online stack

The online stack is the bridge between a UI request (`online.*`, `track.resolve`, `lyrics.enhanced`, `library.playlist.import`) and playable audio or catalog metadata. All modules live under [`musico_core/src/online/`](../musico_core/src/online/mod.rs), shared identically by Android and Desktop CMP builds and integrated with `musico_recommender` in [`musico_core/src/mobile.rs`](../musico_core/src/mobile.rs).

---

## 1. Module map

| File | Concern |
|---|---|
| `mod.rs` | Re-exports, `fetch_track_metadata`, and 12 cross-module `live_*` tests (19 total across `online/`) |
| `client.rs` | Shared HTTP client, InnerTube `WEB_REMIX` identity, auto-refreshing `clientVersion`, RAII concurrency cap (`2`), 1 retry |
| `models.rs` | Wire structs (`OnlineTrack`, `BrowsePage`, `SearchResultPage`, `ShelfItem`, `song_id()`) |
| `parse.rs` | All InnerTube JSON shape parsing (the only drift-sensitive file) |
| `catalog.rs` | Home feed (`SWR` cache), Moods & Genres, Browse + continuations |
| `search.rs` | InnerTube search + JioSaavn merge + autocomplete suggestions + 5-min TTL cache |
| `radio.rs` | `RD<videoId>` radio via InnerTube `next`, avoiding the last `12` played tracks |
| `saavn.rs` | JioSaavn native `api.php`, DES-ECB URL decryption, `saavn:` cache stem, cross-source matching & streaming |
| `sources.rs` | `InnerTubeDirectSource` (first) + EWMA-ranked `Piped` & `Invidious` pools, hedged stream opening, `RangeChunkedReader` 206 streaming, BotGuard PoToken attachment, `STREAM_LOUDNESS` capture |
| `stream.rs` | Cache index/LRU pruning, `resolve_track`, `resolve_track_streaming`, Desktop `yt-dlp -g` / `run_yt_dlp`, oEmbed→JioSaavn rescue, `.meta.json` sidecars |
| `stream_server.rs` | Loopback HTTP/1.1 range server (`127.0.0.1:0`, 32-hex `OsRng` tokens, `16 KiB` startup gate) |
| `player_js.rs` | Android BotGuard PoToken bridge contract, `base.js` discovery/instrumentation, `signatureCipher` / `n` transforms, bounded caches |
| `playlist_import.rs` | Zero-OAuth CSV/JSON/M3U parser (`4 MiB` / `500` tracks) + HTTPS allowlisted Spotify/Apple Music URL importer |
| `lrclib.rs` | LRCLIB.net synced & plain lyrics with duration matching |
| `lyrics.rs` | InnerTube `next` → `MPLYt_` → `browse` plain lyrics fallback |
| `download.rs` | Legacy session download stage tracker (unused by `mobile.rs` dispatcher) |

---

## 2. InnerTube (`client.rs`, `catalog.rs`, `search.rs`, `radio.rs`, `parse.rs`)

- **Client identity:** Emulates YouTube Music's `WEB_REMIX` web client. `clientVersion` is scraped from `music.youtube.com` on first use (24-hour TTL, fallback stamped version if offline/blocked) and invalidated immediately on HTTP `400` / `403`.
- **Concurrency & retry:** A semaphore caps simultaneous InnerTube requests at **2**. Transient `5xx` or network errors retry once after `250 ms`.
- **Search (`search.rs`):** Normalizes queries, keeps a 5-minute in-memory TTL cache (64 entries), and merges up to `SEARCH_MERGE_LIMIT = 10` JioSaavn tracks after InnerTube results.
- **Radio (`radio.rs`):** Calls `next` with `RD<videoId>` and filters out the seed track plus the last `12` played tracks (`RADIO_REMEMBER = 12`).

---

## 3. Progressive stream resolution (`stream.rs`, `stream_server.rs`, `sources.rs`, `saavn.rs`)

See [ADR-0003](adr/0003-tiered-stream-resolution.md) and [ADR-0006](adr/0006-loopback-progressive-streaming.md) for the full design rationale.

### Dispatch (`OnlineTrack.source`)
- `""` or `"yt"` → YouTube resolution path.
- `"saavn"` → JioSaavn direct path (`saavn:<id>`).
- Anything else → immediate error (never falls through to `yt-dlp`).

### Android BotGuard PoToken & `base.js` solving (`player_js.rs`, `AndroidYouTubeBridge.kt`)

Android cannot spawn `yt-dlp`, so `main` adds an in-process bridge for YouTube's `WEB_REMIX` client:

- **Registration:** `MainActivity.kt` calls `MusicoCore.registerAndroidBridge(...)` after `initNative`; that invokes the Android-only JNI `registerAndroidBridgeNative` and registers `AndroidYouTubeBridge` with `online/player_js.rs`.
- **Two locked-down headless WebViews:** a BotGuard PoToken minter (player token + per-video token, single-flight, TTL cache, failure cooldown) and a sandboxed V8 evaluator that loads instrumented `base.js` and solves `signatureCipher` / `n`-challenge transforms.
- **Rust side (`player_js.rs`):** discovers `base.js`, extracts `signatureTimestamp` and the public WAA/JNN key, instruments the URL builder, caches player info for `6 h`, caches up to `256` transforms, and caps bootstrap (`512 KiB`) and player-JS (`6 MiB`) bodies. Calls are bounded to `300 ms–18 s`.
- **Security invariants:** both WebViews set `blockNetworkLoads = true` and disable file/content access, mixed content, and popups; the V8 sandbox also disables DOM storage/database. BotGuard interpreter fetches are HTTPS-only on `www.google.com` / `www.gstatic.com`, redirects are disabled, and response bodies are capped.
- **Desktop:** the bridge is never registered; Desktop continues with tokenless InnerTube clients + `yt-dlp`.

### Interactive streaming path (`resolve_track_streaming`, `allowStream = true`)
1. **Local cache check:** Checks `cached_file(song_id)` and `cached_file(video_id)`. A hit returns the disk path immediately (works in Airplane Mode) and writes `{stem}.meta.json` if missing.
2. **Spawn async cover fetch:** `CoverJob::spawn` runs without blocking playback start.
3. **Parallel race (YouTube tracks with a title):**
   - **Branch A — JioSaavn cross-source (`saavn.rs`):** Strips video noise (`strip_video_noise`, e.g. `(Official Video)`, `[Lyrics]`, trailing `| HD` tags while preserving `Artist | Title`) first, searches `6` results (`CROSS_SOURCE_SEARCH_TIMEOUT = 2,500 ms`) across cleaned primary, raw, and romanized `" - "` tail queries, normalizes titles alphanumerically, checks artist word overlap, disqualifies `> 6 s` AND `> 20%` relative duration drift, ranks by minimum duration drift, and decrypts `encrypted_media_url` (DES-ECB key `"38346591"`).
   - **Branch B — Direct-URL hedged fast path (`sources.rs`):** Tries `InnerTubeDirectSource` **first**, followed by EWMA-sorted `Piped` (`6` defaults) and `Invidious` (`4` defaults) pools under a `6 s` `STREAM_FAST_PATH_BUDGET` (`10 s` `FAST_PATH_BUDGET` for whole-file downloads). Uses `try_sources_open_stream_hedged` (`STREAM_HEDGE_DELAY = 400 ms`, `STREAM_HEDGE_BATCH = 3`, `METADATA_TIMEOUT = 1,800 ms`, `CONNECT_TIMEOUT = 1,500 ms`, `STREAM_READ_TIMEOUT = 15 s`).
   - **Android PoToken path (`WEB_REMIX`):** When the BotGuard bridge is registered, `WEB_REMIX` runs **solo first** so `IOS_20` cannot win the 256 KiB probe and then 403 past 1 MB. It attaches `serviceIntegrityDimensions.poToken` to the player request and `&pot=` to the media URL, and reads 206 responses through `RangeChunkedReader` (rejecting mid-stream `200 OK`, mismatched `Content-Range` starts, and empty `206` chunks).
   - **Desktop `yt-dlp -g` hedge (non-Android only):** If neither fast-path branch has won within `1.5 s` and `yt-dlp` is available, Desktop hedges `open_yt_dlp_stream` (`yt-dlp -g`) into the same race so tracks never stall for `10+` seconds.
4. **Loopback HTTP/1.1 range stream (`stream_server.rs`):** Whichever branch opens first hands its reader to `LoopbackStreamServer`, which pumps bytes into `{stem}.{seq}.part`, waits up to `4 s` (`INITIAL_READY_TIMEOUT`) for `INITIAL_READY_BYTES = 16 KiB`, and returns `http://127.0.0.1:<port>/stream/<32-hex-OsRng-token>`. Both Android Media3 and Desktop `LoopbackHttpMediaSource` play directly from this URL while the download completes and atomically renames `.part` → final cache file.
5. **Desktop `yt-dlp` fallback (non-Android only):** If the stream race misses (or `yt-dlp -g` was not yet hedged), Desktop checks `yt_dlp_available()`, tries `yt-dlp -g` progressive streaming (`open_yt_dlp_stream`) through the same loopback server, and falls back to whole-file `run_yt_dlp` (`90 s` interactive / `2 × 120 s` background, global semaphore cap `3`). Android has no `yt-dlp` child process.
6. **oEmbed→JioSaavn rescue:** If every direct/`yt-dlp` path fails, `stream.rs` enriches the track via YouTube oEmbed and retries JioSaavn cross-source (file or stream) before returning an error.

### `InnerTubeDirectSource` & audio selection details (`sources.rs`)
- **No `ANDROID_VR`:** `ANDROID_VR` was removed (YouTube returns `403` after `512 KiB`).
- **6 client profiles (`IT_CLIENTS`):** `VISIONOS_0_1` (`music.youtube.com`, visitor-gated), `VISIONOS_1_02` (`music.youtube.com`), `IOS_20` (`www.youtube.com`), `ANDROID_MUSIC` (`music.youtube.com`), `TV_EMBEDDED` (`www.youtube.com`), and `WEB_REMIX` (`www.youtube.com`, PoToken-capable).
- **Cold-start ordering & top-2 race:** Remembers `LAST_GOOD_IT_CLIENT`; on cold start when `visitorData` is not yet warm, tries visitor-free profiles before visitor-gated ones so playback never stalls `4–9 s` bootstrapping `sw.js_data`. Races the **top 2** eligible profiles in parallel, then walks remaining profiles sequentially if needed. On Android with the BotGuard bridge, `WEB_REMIX` runs **solo first**; the remaining profiles race only if it fails.
- **Range-chunked reads:** `RangeChunkedReader` opens `googlevideo` media through `Range` requests instead of one long GET, rejecting mid-stream `200 OK` after position 0, `Content-Range` start mismatches, and empty `206` chunks. This avoids truncated/403-prone single requests on Android.
- **Circuit breaker & `n`-param fallback:** Demotes a profile for `90 s` (`IT_DEMOTE`) only after `3` consecutive transport/HTTP failures (`IT_DEMOTE_THRESHOLD = 3`; per-video playability errors never demote a profile, and any clean success immediately rehabilitates it). Filters out `n`-param URLs first (`playback_ready`), falling back to `n`-param URLs only if no non-`n` stream exists (without pinning the profile as `LAST_GOOD_IT_CLIENT`).
- **Bitrate, Opus/WebM fallback & loudness:** Default fast-path cap is `192_000` bps; `high` / `lossless` quality settings unlock `256_000` bps (`HIGH_TIER_AUDIO_BITRATE`). Selects `audio/mp4` within cap, then uncapped `audio/mp4` up to `512 kbps`; on Android only (`#[cfg(target_os = "android")]`), falls back to `audio/webm` (Opus/WebM, which ExoPlayer decodes natively while Desktop Symphonia 0.5.5 does not). Captures `playerConfig.audioConfig` loudness into `STREAM_LOUDNESS` (up to `4096` entries).
- **Stream-URL & redirect hardening (`sources.rs`, `saavn.rs`):**
  - `parse_safe_https_url` / `is_safe_https_url` requires `https://`, rejects whitespace/control chars, userinfo (`username`/`password`/`@`), explicit non-default ports (`port().is_none()`), IPv4/IPv6 literals, single-label/numeric-TLD/trailing-dot hosts, and private/internal suffixes (`.localhost`, `.local`, `.internal`, `.arpa`, `.lan`, `.localdomain`, `.home`, `.corp`, `.intranet`, `.private`), using dot-boundary matching (`host_matches_domain`).
  - `StreamHostPolicy` constrains `InnerTubeDirectSource` to `*.googlevideo.com`; `PipedSource` to `self.host`/subdomains, safe sibling proxies under the same non-public-suffix parent domain (e.g. `pipedapi.kavin.rocks` → `pipedproxy.kavin.rocks`), or `*.googlevideo.com`; and `InvidiousSource` validates configured `self.host`.
  - `SOURCE_CLIENT` and `STREAM_CLIENT` enforce `Policy::custom` (max `5` hops), blocking HTTP downgrades, IP literals, userinfo, non-default ports, and off-trust redirects across both initial and previous hops (`youtube.com` → `youtube.com`; `googlevideo.com` → `googlevideo.com`; Piped/Invidious → same/safe-sibling or narrowing into `*.googlevideo.com`), also protecting Desktop `yt-dlp -g` (`stream_http_client()`).
  - In `saavn.rs`, `decrypt_media_url` validates `https://aac.saavncdn.com/...` (`_96.` path), `MEDIA_CLIENT` (`Policy::custom`, max `3` hops) restricts redirects to HTTPS `*.saavncdn.com`, and `API_CLIENT` (`Policy::custom`, max `3` hops) restricts redirects to HTTPS `*.jiosaavn.com`/initial host (or exact same origin for `http://` `MUSICO_SAAVN_API` dev overrides).

### Background download path (`resolve_track`, `allowStream = false`)
Pre-warming and offline downloads run the same cache check and parallel JioSaavn-vs-Direct / `yt-dlp` ladder without `stream_server.rs`, writing `{stem}.{seq}.part` → atomic rename + `.meta.json` sidecar + LRU pruning (`1 GiB` default cap, `80%` prune target, `MIN_FILE_BYTES = 10 KiB`, `MAX_SOURCE_BYTES = 64 MiB` direct / `32 MiB` Saavn, `24 h` `.part`/`.ytdl`/`.tmp` sweep). The same oEmbed→JioSaavn rescue runs before a background download is reported as failed.

---

## 4. Playlist import (`playlist_import.rs`)

- **File import (`mode = "file"`):** Parses Exportify/TuneMyMusic/Soundiiz CSV, Spotify/Music0 JSON, or M3U/M3U8 (hard capped at `4 MiB` and `500` tracks).
- **Public URL import (`mode = "url"`):** Strict HTTPS + exact host allowlist (`open.spotify.com` embed `__NEXT_DATA__`, `music.apple.com` `application/ld+json` `MusicPlaylist`), redirect-validated, `5 s` connect / `10 s` total timeout, `4 MiB` body cap.
- **Matching:** Resolves tracks sequentially against `online.search` with `200 ms` pacing, cancelable via `library.playlist.import.cancel`.

---

## 5. Lyrics (`lrclib.rs`, `lyrics.rs`, `musico_core/src/lyrics.rs`)

`lyrics.enhanced` (gated by `ensure_online()`) checks:
1. **LRCLIB (`lrclib.rs`):** Queries `lrclib.net` with artist, title, and optional duration (`±2 s` tolerance when duration is known; filters durationless tracks cleanly). Synced LRC lines are passed to `lyrics::build_enhanced_lines_from_timed` for word-sync / romanization / translation DTOs; plain lyrics are returned as unsynced lines.
2. **YouTube Music (`lyrics.rs`):** If LRCLIB misses and `videoId` is present, walks `next` → `MPLYt_` → `browse` for plain lyrics.

---

## 6. Environment overrides & timeouts summary

| Env Var | Default | Effect |
|---|---|---|
| `MUSICO_PIPED_INSTANCES` | 6 default Piped hosts | Comma-separated override; blank `""` disables Piped |
| `MUSICO_INVIDIOUS_INSTANCES` | 4 default Invidious hosts | Comma-separated override; blank `""` disables Invidious |
| `MUSICO_INNERTUBE_DIRECT` | Enabled | Blank `""` disables `InnerTubeDirectSource` (hermetic tests) |
| `MUSICO_SAAVN_API` | `https://www.jiosaavn.com/api.php` | Overrides JioSaavn endpoint; blank `""` falls back to default |
| `MUSICO_ONLINE_CACHE_MB` | `1024` (over `settings.json`) | Stream cache cap in MiB |

| Operation | Budget / Timeout |
|---|---|
| Piped / Invidious / InnerTube Direct metadata | `1,800 ms` (`1,500 ms` connect) |
| Fast-path hedged stream opening | `6 s` streaming (`STREAM_FAST_PATH_BUDGET`) / `10 s` download (`FAST_PATH_BUDGET`), `400 ms` hedge delay, batch `3`, `15 s` read idle |
| Desktop `yt-dlp -g` stream-race hedge | `1.5 s` after stream race starts |
| Android BotGuard / V8 bridge | `300 ms–18 s` per call; `512 KiB` bootstrap / `6 MiB` `base.js` caps; `6 h` player-info TTL; `256` transform cache |
| Loopback startup gate (`INITIAL_READY_BYTES`) | `16 KiB` within `4 s` (`INITIAL_READY_TIMEOUT`) |
| JioSaavn cross-source search / full API | `2,500 ms` / `6 s` |
| `yt-dlp` interactive / background | `90 s` (1 attempt) / `2 × 120 s` |
| Playlist URL import | `10 s` (`5 s` connect) |
