# Changelog

All notable changes to Music0 (Musico Online) are documented here. The format
follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and since
`v0.9.0` the project uses standard
[Semantic Versioning](https://semver.org/spec/v2.0.0.html) without an
`-online` prerelease suffix (`v1.0.0`, `v1.0.1`, `v1.0.2`, `v1.0.3`, …).

The app version lives in five places and must stay in sync:
`musico_core/Cargo.toml`, `android/app/build.gradle.kts`,
`android/desktopApp/build.gradle.kts`,
`android/shared/src/desktopMain/.../DesktopPlatform.kt`, and
`flatpak/io.github.aryan007h.Music0.metainfo.xml`. Release tags are
`v<version>` (for example `v1.0.3`). Any tag containing a hyphen is published
as a GitHub prerelease.

## [Unreleased]

## [1.0.3] - 2026-11-29

### Added

- **Metrolist-grade stream extraction (PR #140):** ported Metrolist's online
  playback stack into `musico_core` — Android BotGuard PoToken minting through
  a locked-down WebView bridge (`player_js.rs` + `AndroidYouTubeBridge` with a
  sandboxed V8 `base.js` evaluator), range-chunked media reads
  (`RangeChunkedReader`), WEB_REMIX InnerTube client priority, and an
  oEmbed → JioSaavn rescue path for unplayable tracks.

### Fixed / Changed

- **visitorData bootstrap (PR #141):** fetch InnerTube visitorData via the
  `visitor_id` endpoint and parse the XSSI `sw.js_data` string-array format.
- Hardened the `base.js` V8 solver, `RangeChunkedReader`, WEB_REMIX priority
  handling, and JNI bridge timeouts; removed ANDROID_VR from the InnerTube
  client catalog per regression guard.

### Documentation

- Refreshed the README gallery and `docs/screenshots/` for the v1.0.2 Material
  3 Expressive redesign; added IPC, testing, and online-stack deep dives and
  ADR-0007 (Android BotGuard WebView bridge).

## [1.0.2] - 2026-11-28

### Removed / Retired

- **Retired legacy web/PWA preview & TypeScript engine (PR #138):** removed
  `frontend/`, `server.ts`, `src/`, `package.json`, `package-lock.json`,
  `tsconfig.json`, the 11 Playwright browser/contrast scripts in `scripts/`, and
  the `web-engine` CI job in `.github/workflows/ci.yml`. Compose Multiplatform
  (`android/`) is now the sole UI in the repository.

### Fixed / Changed

- **Android `libc++_shared.so` crash & release check (PR #138):** bundled
  `libc++_shared.so` in `jniLibs/arm64-v8a` via `.cargo/config.toml` /
  `.github/workflows/release.yml` and added a fail-closed `llvm-readelf`
  verification guard asserting `NEEDED libc++_shared.so`.
- **Playback engine overhaul & URL hardening (PR #138):** tuned progressive
  streaming budgets (`STREAM_FAST_PATH_BUDGET = 6 s`,
  `STREAM_HEDGE_DELAY = 400 ms`, `STREAM_HEDGE_BATCH = 3`,
  `METADATA_TIMEOUT = 1,800 ms`, `CONNECT_TIMEOUT = 1,500 ms`,
  `INITIAL_READY_TIMEOUT = 4 s`), expanded `InnerTubeDirectSource` to 6 client
  profiles with top-2 racing, 3-strike / 90 s cooldown circuit breaker, `n`-param
  secondary fallback, Android Opus/WebM fallback, Desktop `1.5 s` `yt-dlp -g`
  hedge, `strip_video_noise` JioSaavn matching, and strict HTTPS / DNS /
  `StreamHostPolicy` / custom redirect validation in `sources.rs` (max 5 hops)
  and `saavn.rs` (`MEDIA_CLIENT` `*.saavncdn.com` / `API_CLIENT` max 3 hops).
- **Native Pixel Material 3 Expressive Light/Dark UI & battery gating (PR #138):**
  added Light/Dark/System `ThemeMode` persistence (`PREF_THEME_MODE`), bespoke
  5-palette light & dark tonal ladders, zero-blur / zero-gradient solid M3E tonal
  surfaces and geometric backdrops (`Backdrops.kt`), `ExpressiveControls.kt`,
  `ExpressiveShapes.kt`, and battery gating for Android high-refresh mode
  (`MainActivity.kt`) and hidden mini-player loops (`MusicoApp.kt`).

## [1.0.1] - 2026-11-26

### Added

- **Linux AppImage & Flatpak packaging (PR #134):** added
  `scripts/package_appimage.sh`, `scripts/package_flatpak.sh`, and
  `flatpak/` AppStream/desktop manifests to `.github/workflows/release.yml`,
  shipping `music0-linux-x86_64.AppImage` and `music0-linux-x86_64.flatpak`
  with `yt-dlp` (`2026.10.26` built offline via `make yt-dlp-extra` with
  `yt-dlp-ejs 0.8.0`) and `deno` (`v2.9.8`) bundled in `/app/bin`
  ([`docs/flatpak.md`](docs/flatpak.md)).
- **Download verification guide:** added
  [`docs/verify-downloads.md`](docs/verify-downloads.md) documenting
  `SHA256SUMS.txt` verification across OSes, VirusTotal checks, Android signing
  certificate fingerprint checks, and Play Protect install guidance.

### Changed

- **Dial-Zero brand kit & screenshots:** applied the flat Teenage Engineering
  Dial-Zero visual identity (`docs/brand/`) across desktop, Android, web/PWA
  icons, and docs, and refreshed `README.md` screenshots for the Compose
  Multiplatform release.
- **Repository cleanup (PR #135):** removed retired/obsolete artifacts
  (`bun.lock`, `musico_playback/Cargo.lock`, `musico_playback/scratch.rs`,
  `handout.md`, `docs/ux-review.md`) and aligned `CONTRIBUTING.md`,
  `docs/development.md`, `docs/testing.md`, and `docs/README.md` with Compose
  Multiplatform.

### Fixed / Performance

- **Near-instant progressive playback on Desktop & Android (PR #133):**
  - Added SSRF-safe `LoopbackHttpMediaSource` range-streaming from `.part`
    files in `musico_playback` with `16 KiB` loopback startup gate
    (`INITIAL_READY_BYTES` lowered from `32 KiB`), 64 KiB PCM prefill, CPAL
    prewarm, and Media3 `DefaultLoadControl` tuning (500 ms startup / 1.5 s
    rebuffer).
  - Implemented hedged stream failover, `reqwest 0.12.28` streaming client
    stall protection (`saavn.rs`, `sources.rs`), generation-race / early-EOF /
    loopback stall cancellation fixes (`http_source.rs`, `lib.rs`), progressive
    `yt-dlp -g` fallback (`stream.rs`), and restored workspace `Cargo.lock`.

## [1.0.0] - 2026-11-22

**All-in Compose Multiplatform release** across **Android**, **Linux**,
**macOS**, and **Windows** — sharing one Material 3 Expressive `:shared` UI and
a pure-Rust JNI core (`musico_core`), with the legacy Tauri WebView shell fully
retired.

### Removed / Retired

- **Retired Tauri 2 desktop shell (`src-tauri/`) and legacy Flatpak manifest (`flatpak/`):**
  removed the Tauri runtime, WebKitGTK/GTK Linux build dependencies,
  `tauri.conf.json`, and `@tauri-apps/cli`.
- **Extracted pure-Rust `musico_core` crate:** moved the shared JNI engine
  (`mobile.rs`, `online/`, `config.rs`, `identity.rs`, `lyrics.rs`, `cover.rs`)
  into `musico_core/` (compiling to `libmusico_online_lib.{so,dylib,dll}`) with
  zero Tauri or WebView dependencies.

### Changed (CI & Release Engineering)

- **Compose Multiplatform release pipeline (`.github/workflows/release.yml`):**
  all desktop releases now ship native Compose Multiplatform packages with the
  Rust JNI core bundled automatically via `appResourcesRootDir`:
  - Linux x86_64: `.deb`, `.rpm`, and portable `.tar.gz`
  - macOS arm64: `.dmg` and `.app.tar.gz`
  - Windows x86_64: `.msi` and portable `.zip`
  - Android aarch64: signed `musico-online-native-aarch64.apk`
- **Lean CI (`.github/workflows/ci.yml`):** dropped WebKitGTK/GTK deps in favor
  of `libasound2-dev pkg-config`, added release `musico_core` cdylib build
  verification, pinned Gradle `8.10.2`, and added web-engine TypeScript tests.
- **Cross-platform in-app update matching:** `app.update.check` now selects the
  matching installer asset per OS (`.apk` on Android, `.dmg` on macOS,
  `.msi`/`.zip` on Windows, `.deb`/`.tar.gz` on Linux).

### Added (Android & Desktop CMP)

- **Compose Multiplatform desktop app (`android/desktopApp` + `:shared`):**
  Android and Desktop now share one Material 3 Expressive UI, ViewModel,
  palettes, Lyrics Studio, Library, and Rust JNI bridge (`musico_online_lib`),
  with a native Rust `musico_playback` audio backend on Desktop and Media3
  ExoPlayer on Android.
- **Stream-while-downloading playback:** a loopback-only HTTP/1.1 range server
  (`127.0.0.1`, 32-hex CSPRNG session tokens) streams audio from `.part` files
  as bytes arrive (32 KiB startup gate) before atomically renaming into the
  disk cache; already-cached tracks still short-circuit immediately in Airplane
  Mode.
- **Playlist Import (URL + File):** import playlists from public Spotify
  (`open.spotify.com/playlist/...`) and Apple Music
  (`music.apple.com/.../playlist/...`) links, or from exported CSV (Exportify,
  TuneMyMusic, Soundiiz), JSON (Spotify / Music0), and M3U/M3U8 files via
  Android SAF `OpenDocument` or Desktop `FileDialog`. Runs as a single-flight,
  cancelable Rust job (`library.playlist.import`) with live `"Matching X of M…"`
  progress, InnerTube track matching, sled persistence, and an expandable list
  of unmatched tracks. Reachable from **Settings → Library** and **Onboarding**.
- **Downloads metadata enrichment:** companion `{stem}.meta.json` sidecars are
  written at download time and pruned alongside audio; legacy cache files are
  enriched in the background (rate-limited, cached in sled, with offline
  fallback).
- **Equalizer parity:** Android AudioFX equalizer now reliably attaches on
  session changes and track transitions with read-back diagnostics; Desktop
  maps the 5-band UI + bass boost onto the 10-band Rust biquad DSP equalizer
  and persists settings across restarts.
- **Desktop floating squircle pill dock:** the widescreen bottom player floats
  cleanly above content with cover-tinted wash, inline resolve progress, volume
  control, and quick Lyrics Studio / Queue access.

### Changed & Polished (Android & Desktop CMP)

- **Seamless gradients & backdrop overhaul:** introduced reusable
  `Modifier.musicoWash(...)` (offscreen cubic alpha feathering to 0.0 before
  bounds) and `musicoScrimBrush(...)` to eliminate hard horizontal gradient
  cutoffs across every screen, palette, and window size; overhauled **Aurora**
  (volumetric 3-curtain boreal rays + starfield) and **Rain** (realistic rain
  on dark glass with bokeh, tapered streaks, droplets, and sliding rivulets).
- **Uniform Material 3 Expressive audit:** completed the 5-rung palette-tinted
  tonal surface ladder, 4 dp spacing tokens, and unified typography scale across
  all 12 screens; added matching-geometry shimmer skeletons on Search, Radio,
  and Detail, inline Retry on Detail, and flattened nested cards in Settings
  and Profile.
- **Faster cold-start playback:** core startup pre-warms the loopback stream
  server, TLS/visitor caches, and JioSaavn client off-thread; interactive track
  resolution races JioSaavn and InnerTube in parallel; Android pre-binds
  `MediaController` during startup.

### Fixed (Android & Desktop CMP)

- **Persistent `"Couldn't build shelves for: English"` banner:** added
  `resolveLanguageGenreStyle` regional genre-alias mapping + search-backed
  shelf fallback, gated the Home banner so it only appears when no shelves can
  be built, and added Retry & Dismiss controls.
- **Version consistency:** synchronized reported versions across About,
  `app.update.check`, Desktop rail, and package manifests (`1.0.0-cmp` / `1.0.0`).
- **Stability & edge-to-edge fixes:** clamped dynamic spring corners/scales to
  prevent negative-corner crashes, unified top cutouts via `musicoTopInset()`,
  fixed the Settings stream-cache slider drag/snap behavior, stopped Desktop
  keyboard shortcuts from hijacking focused text inputs, preserved tab state
  across the 840 dp resize breakpoint (`movableContentOf`), and eliminated
  silent track swapping when a user-tapped track fails to resolve.

## [0.9.5] - 2026-11-12

### Changed (Android native)

- **The top bar is gone.** No app name, no floating avatar: content owns
  the screen from the very top (status-bar padding only), and the
  profile avatar now lives in the bottom pill as the fifth option —
  opening the profile (Settings/Equalizer remain reachable from there).
  The update popup still floats over everything, untouched.
- Same screen budget story on the home feed:

### Fixed (Android native)

- The home feed's endless genre chain surfaced YTM's FULL mood catalog —
  including the "Family" card, i.e. a wall of CoComelon and nursery
  rhymes in a music app. The home chain is now limited to a curated
  style list (languages, Punjabi, international hits, classic/decades,
  Metal, Jazz, Hip-hop/Desi hip-hop, Pop, K-Pop, J-Pop, Rock, Indie,
  Romance/Party/Chill moods); Trending and the "Because you like …"
  recommendations are untouched. The Radio grid keeps every mood —
  Sleep/Workout/Commute included — except kids/family-shaped cards.


## [0.9.4] - 2026-11-12

### Fixed (Android native)

- International recommendations (the J-POP shelf: "死ぬのがいいわ -
  Shinunoga E-Wa", "すずめ - Suzume (feat. Toaka)") failed to play while
  Indian/English songs worked. Three compounding causes in the JioSaavn
  cross-source fast path, the layer everything rides on: a ±4 s duration
  veto rejected the right song outright (releases drift across platforms
  — YTM 215 s vs saavn's 185 s single edit), the 3 s API timeout missed
  on carrier networks, and mixed-script titles ("すずめ - Suzume") got
  zero search results. Duration now RANKS candidates instead of vetoing
  them (>20% relative drift still disqualifies a different recording),
  the artist match ignores punctuation ("RADWIMPS, Toaka"), query
  variants cover YTM's "native - romanized" convention, and the API
  timeout doubles to 6 s. Proven live on both reported tracks.
- The InnerTube-direct director now chains per-profile failure reasons
  in its error (only the last was visible before), for diagnosability.

## [0.9.3] - 2026-11-12

The update experience becomes first-class, and the shell looks the way a
floating dock always should. Proven end-to-end on-device (Android 17):
release check → notification + banner → download → sha256 verification →
system installer hand-off.

### Added (Android native)

- Release notifications: the updater checks GitHub releases on **every
  app launch** (the old once-per-24 h gate buried the only update
  channel), and a newly discovered release posts a system notification —
  once per version, tapping it opens the app and starts the download
  immediately. POST_NOTIFICATIONS is requested once on first launch
  (Android 13+).
- The in-app update banner is a floating popup now: docked below the
  status bar, never pushing the page down or sliding under the clock,
  with live MB download progress in place of the label.
- A fully downloaded + digest-verified APK is reused when retrying
  (e.g. after granting "Install unknown apps") — no 40 MB re-download
  for the same release.
- Dispatch builds can pose as an older version (compile-time
  MUSICO_VERSION_OVERRIDE via the release workflow inputs) to exercise
  the whole update flow against the latest published release without
  cutting a fake tag or tripping downgrade protection.

### Fixed (Android native)

- The mini player + pill dock no longer reserve an opaque black band at
  the bottom of the screen: the feed scrolls behind the floating pills
  (the screens' bottom content padding keeps the last rows reachable),
  which is how a floating dock was always meant to look.

## [0.9.2] - 2026-11-12

First release delivered **through the in-app updater itself**: installs on
0.9.1 see the banner, download with progress, verify the published sha256
digest, and hand off to the system installer — the end-to-end exercise of
the 0.9.1 updater on a real device (Android 17).

## [0.9.1] - 2026-11-11

Bug-fix round from the first external testers' reports.

### Fixed

- Lyrics could come from a completely different song: shelf-built tracks
  carry no duration, and the LRCLIB duration-less fallback handed the
  SHORTEST same-titled song worldwide to the lyric stage ("lyrics are a
  mix of english and chinese" on Backbone). Shelf items now carry
  `duration_secs` (list rows on detail pages + two-row subtitle tails),
  and duration-less LRCLIB matches pass a title/artist word-set
  similarity gate — foreign songs are rejected and the YTM plain-text
  fallback (always the right song's lyrics) takes over. Proven by
  `live_lyrics_durationless_no_foreign_song`.
- "First one is not playing": a failed resolve skipped to the next track
  SILENTLY — the skip now names the track ("Couldn't play X — skipped to
  the next song") so dead tracks aren't mistaken for wrong taps. The skip
  path was also reworked after the pre-merge review: it no longer races
  live queue state (stale failures can't remove the track the user just
  asked for), never auto-skips in Airplane Mode (where every track fails
  and the old chain deleted the entire queue one track per instant), and
  caps consecutive auto-skips at 3 with one honest message.
- 15–20 s first-play latency, mitigated: the next two queue tracks are
  resolved in the background the moment a song starts (on the core's
  generous background budget, never holding the interactive slot — a
  `{"background":true}` flag on `track.resolve`), so advances hit the
  stream cache instead of the 10 s fast-path pool; `resolve` also logs
  its fast-path timing (info) for on-device diagnosis via logcat.
  Offline page saves ("Save offline") run on the same background budget.
- Release years no longer poison lyrics matching: a two-row subtitle
  ending in a year ("… • 2023") parsed as a 33-minute duration, which
  silently disabled the LRCLIB exact-duration path for that track.
  Duration extraction now requires an explicit `m:ss` colon shape.

### Hardened (pre-merge security review)

- Updater integrity: the downloaded APK is verified against the GitHub
  release's published sha256 digest before the installer is offered
  anything (exact-size fallback on digest-less assets), a size ceiling
  aborts oversized streams mid-flight, and the download is genuinely
  cancellable (cooperative suspension between chunks).
- A release year / bare number can no longer smuggle a bogus duration
  into the lyrics path (see above); LRCLIB's exact endpoint is also
  tried with artist+title alone for duration-less tracks, behind the
  same word-set gate.
- JNI/init robustness: `initNative` is idempotent and panic-safe (an
  Activity recreation can no longer trip the logger's init_once and
  abort the app), an OOM while building a bridge reply throws a real
  Java exception instead of returning a null ref, `videoId` args are
  charset-gated, and `settings.save` serializes its read-merge-write
  cycle so overlapping toggles can't lose a write.
- Toast timer restarts for identical consecutive messages (keyed on a
  monotonic error id, not the text); loadMore failures log breadcrumbs
  instead of vanishing; personalized shelves now carry durations; the
  mini-player equalizer stops ticking the frame clock while paused; the
  Android release workflow derives versionCode/versionName from the
  release tag instead of a five-way manual lockstep.
## [0.9.0] - 2026-11-11

The native Android app release: the phone experience moves from the Tauri
webview to a full native Kotlin (Compose + Media3) app over the same Rust
core. Desktop is unchanged in behavior and ships the 0.8.2-era core
improvements (InnerTube-direct multi-client director, 48 kHz oboe output).

### Added (Android native)

- Full app shell: Home / Radio / Library / Search under a Material 3
  expressive pill island, big-brand top bar with profile avatar menu,
  mini player with live progress, animated tab transitions.
- Home: Apple-Music-style layout — auto-advancing hero carousel, signature
  "Made for you" / "Trending" grids with rank numerals, cover carousels,
  skeleton loading. Truly endless browsing: continuation paging when the
  feed offers it, then editorial charts and an endlessly-deep genre chain
  (mood/genre style pages are browsed two at a time on every scroll-to-end).
- Onboarding: pick preferred languages and at least three favorite
  artists; the home feed gets "Because you like …" radio shelves and
  language pick shelves prepended, persisted locally, rebuilt only when
  missing.
- Radio tab: the whole mood/genre station grid as tinted tiles; every
  tile opens a detail page of station playlists.
- Detail pages (album / playlist / artist / genre): hero header, Play /
  Queue all / Save offline actions, numbered track list, remaining
  shelves. Nested navigation (album → artist → …).
- Full-screen player: artwork / lyrics / Up Next swipe pages, squishy M3
  play FAB, seek, buffering + resolving states, frame-clock position
  interpolation for word-accurate lyrics.
- Word-by-word lyrics: one huge fill-animated word with small previous /
  next neighbors, tap-to-seek, line-granularity fallback — the same
  LRCLIB word-timing synthesis the desktop uses (single implementation
  shared with the JNI bridge).
- Backdrops: Midnight (black), hand-rolled Canvas Rain, Aurora veils,
  blurred Artwork Glow (default; RenderEffect on API 31+).
- Equalizer: real audiofx Equalizer + BassBoost bound to the ExoPlayer
  session, band sliders, gain-curve presets, bass boost; Settings gains
  Skip silence and playback speed.
- Themes: five color-theory palettes (Nebula, Ocean, Ember, Forest, Mono)
  with runtime switching and swatch previews.
- Long-press track sheet: play next, add to queue, save offline, like.
- Settings: streaming-quality chips, cache usage + cap slider + clear
  (new `online.cache.usage/clear` bridge commands), airplane mode,
  autoplay — core values round-trip through `settings.save`.

### Fixed

- Android silent audio root cause: cpal/oboe enumerated a real device as
  a degenerate "5512 Hz, 1 ch" range — the engine now refuses capped
  ranges and requests 48 kHz on Android (desktop logic unchanged).
- Launch crash of the first native APK: JNI symbol naming must carry the
  full Kotlin package path.
- Mobile JNI bridge contract: `data` is object-shaped; array-shaped
  replies (`online.related`) collapsed to `{}` silently — the Rust side
  wraps arrays and the Kotlin bridge is strict (loud error, plus
  `callElement` for raw shapes).
- Lazy list key collisions: YTM mood cards share one browseId
  (`FEmusic_moods_and_genres_category`), which crashed Radio and deep
  Home scrolls; every Lazy key carries its index.
- Genre shelf decoding: unknown `ItemKind` values degrade gracefully
  instead of failing whole pages.

### Changed

- Android release APKs are built by the native gradle job (version 0.9.0,
  code 90000); the Tauri android job retires at native parity (#111).
## [0.8.1-online] - 2026-11-06

Packaging release: the repository is now `ARYAN007H/Music0` and the bundle
identity follows it.

### Changed

- GitHub repository renamed from `Musico-online` to `Music0`; all project,
  release, clone and screenshot URLs use the new name.
- Tauri identifier, Flatpak app id, desktop entry and AppStream metadata are
  now `io.github.aryan007h.Music0`. Storage paths are unchanged
  (`~/.local/share/musico-online`, `~/.cache/musico-online`,
  `~/.config/musico-online`), so there is no data migration.
- Flatpak runtime updated to `org.gnome.Platform//51`.
- Flatpak builds `yt-dlp` from its shipped Python sources instead of
  installing the prebuilt zipapp from the release tarball.
- Removed the unnecessary `xdg-download` filesystem permission; downloads stay
  in the app-private cache.
- Removed the redundant `--own-name` for the app id (Flatpak grants the app's
  own name automatically).

### Fixed

- Bundle homepage and packaging metadata point at the new repository URL.

## [0.8.0-online] - 2026-11-06

Packaging release: the app is now distributed as a Flatpak, and the bundle
identity moved to a GitHub namespace.

### Added

- Flatpak manifest, AppStream metadata and desktop entry under `flatpak/`, with
  `yt-dlp` bundled inside the sandbox so downloads work out of the box.
- `docs/flatpak.md` covering local builds, sandbox differences and permissions.

### Changed

- Tauri identifier is now `io.github.aryan007h.MusicoOnline`. Storage paths are
  unchanged (`~/.local/share/musico-online`, `~/.cache/musico-online`,
  `~/.config/musico-online`), so there is no data migration.
- `frontend/icons/icon-512.png` is a real 512×512 render instead of a 256×256
  file named as if it were 512.

### Fixed

- Windows: namespaced stream-cache files replace `:` with `_` in the filename
  (the colon is reserved on Windows). Legacy raw-named cache files still
  resolve.
- Windows release builds run the Tauri CLI under bash so the `msi,nsis` bundle
  list is passed intact instead of being split by PowerShell.

## [0.7.0-online] - 2026-11-05

Cross-platform release: native macOS and Windows window chrome, macOS/Windows
builds on the release train, synced-lyrics customization, and quality tiers
that are actually applied.

### Added

- **macOS support** — universal `.dmg`/`.app` builds (Apple Silicon + Intel),
  native App/Edit/View/Window menus with standard shortcuts, overlay traffic
  lights in the sidebar strip, and SF Pro system typography.
- **Windows support** — `.msi`/NSIS installers and a standalone executable,
  with the native title bar removed at runtime and drawn min/max/close
  controls wired to the Tauri window API.
- **Lyrics customization** — romanized pronunciation and English translation
  overlays for synced lyrics, plus expanded-player lyric controls.
- **Streaming and download quality tiers** — `low` (96 kbps), `normal`
  (160 kbps), `high` (320 kbps), `lossless` where the source provides it.
  JioSaavn direct URLs and yt-dlp format selection both honor the setting.
- **Platform capabilities command** — exposes the platform name and the
  resolvers available on it (for example: no `yt-dlp` on Android).
- **Mobile/PWA polish** — responsive layout and install/lock-screen metadata
  improvements.

### Changed

- Playback configuration is applied consistently at startup and after settings
  changes.
- Download quality is no longer an echo-only setting: background resolves use
  `download_quality`, interactive playback uses `streaming_quality`.
- Removed the output sample-rate pills. The output stream follows the device's
  native rate; the old control did not change engine behavior.

### Fixed

- Windows cache filenames sanitize namespaced song ids (`yt:…`, `saavn:…`), so
  a colon can no longer produce an invalid path.
- Windows-specific cache-name contract tests.
- Windows release builds run `tauri build` under bash, avoiding PowerShell
  argument splitting for `--bundles msi,nsis`.
- `extract_visuals` now uses the first visual instead of relying on a loop
  that never executed.

## [0.6.1-online] - 2026-11-02

Lyrics and UX follow-up release.

### Added

- **Synced (karaoke) lyrics via LRCLIB** — timed line highlighting for online
  songs, with an exact metadata lookup followed by a `±2 s` duration-filtered
  search. `MUSICO_LRCLIB_API` points the client at a mirror or proxy.
- **Guided empty states** for Home, Browse, search, library, and playlists.
- **Real playlist-name modal** — `window.prompt` retired.
- **Header status collapse** — the empty browse status line no longer takes
  space when there is nothing to report.
- **Favorite online songs** — liked `yt:`/`saavn:` tracks now appear in
  Favorites and survive a restart.

### Fixed

- Expanded-player likes persist for online references.
- IPC argument casing in the synced-lyrics path (`camelCase` from JS).
- Local-like data is not polluted by online placeholders.
- Accessibility and review follow-ups from the round-4 UX pass.
- LRCLIB environment override is honored by tests and live runs.

## [0.6.0-online] - 2026-11-02

Multi-source playback and catalog-depth release.

### Added

- **JioSaavn catalog source** — independent search merged into the first YT
  results page, with direct 320 kbps media URLs and instant playback.
- **Piped/Invidious direct-URL fast path** — resolves the same YouTube catalog
  without spawning `yt-dlp`, under a bounded ~10 s budget, with per-instance
  health ordering and environment overrides.
- **Cross-source resolution** — exact title/artist/duration matches on
  JioSaavn can satisfy a YouTube track before extraction is attempted.
- **User playlists** — local, sled-backed, ordered playlists with create,
  rename, delete, add/remove/move, and restart-safe tracks.
- **Library pages** — albums, artists, tracks, Recently Added, and Favorites.
- **Batch downloads** — album/playlist Download All with at most two
  concurrent resolves, persistent pending work, retry-failed, and cancel.
- **Airplane mode** — online commands fast-fail; cached views keep working;
  downloads queue and resume when the mode is lifted.
- **Search typeahead** — debounced InnerTube suggestions with keyboard
  navigation and silent degradation.
- **First-run onboarding** and a never-empty Home feed (YT Music charts
  backfill sparse personalized shelves).
- **Apple Music-style shell** — persistent transport pill, expanded player,
  queue panel with reorder/jump, context menus, Liquid Glass materials.
- **PWA/mobile runtime** — manifest, service worker, install flow, and
  MediaSession lock-screen controls.

### Changed

- The playback pill and expanded player are a single player surface: the pill
  hides while the full player is open.
- Download badges and storage usage reflect partial downloads and sidecars.

### Fixed

- Review findings across search routing, row badges, playlists, and queue
  mutations.
- Playback of queued entries whose files disappeared.
- Asset cache-busting for the WebKit webview.

## [0.5.0-online] - 2026-10-29

First tagged Musico Online release. This is the initial public baseline for the
online companion app and its release pipeline.

### Added

- **InnerTube search** against YouTube Music with the `WEB_REMIX` client,
  Songs/Videos filters, tolerant parsing, and continuation paging.
- **Online playback** through a resolved local file and the shared offline
  audio engine — no second streaming path.
- **Tiered stream resolution** — cache hit, then direct-URL sources, then
  `yt-dlp`, with per-video locks, one retry, size verification, and a hard
  timeout.
- **YouTube Music radio** via the `next` endpoint, a 12-entry recent-play ring
  buffer, and background auto-continue.
- **Download hardening** — duplicate-download locks, transient retry, minimum
  size checks, duration probing, and cover-art caching.
- **Cache hygiene** — 1 GB default cap, mtime-based LRU pruning to 80%, and
  `MUSICO_ONLINE_CACHE_MB` override.
- **Browse home screen** with skeleton shimmer, quick picks, and
  click-to-play rows; fullscreen-only vinyl.
- **Release pipeline** — tag-driven Linux and macOS builds with checksums and
  GitHub Releases.

[Unreleased]: https://github.com/ARYAN007H/Music0/compare/v1.0.3...HEAD
[1.0.3]: https://github.com/ARYAN007H/Music0/compare/v1.0.2...v1.0.3
[1.0.2]: https://github.com/ARYAN007H/Music0/compare/v1.0.1...v1.0.2
[1.0.1]: https://github.com/ARYAN007H/Music0/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/ARYAN007H/Music0/compare/v0.9.5...v1.0.0
[0.9.5]: https://github.com/ARYAN007H/Music0/compare/v0.9.4...v0.9.5
[0.9.4]: https://github.com/ARYAN007H/Music0/compare/v0.9.3...v0.9.4
[0.9.3]: https://github.com/ARYAN007H/Music0/compare/v0.9.2...v0.9.3
[0.9.2]: https://github.com/ARYAN007H/Music0/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/ARYAN007H/Music0/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/ARYAN007H/Music0/compare/v0.8.1-online...v0.9.0
[0.8.1-online]: https://github.com/ARYAN007H/Music0/compare/v0.8.0-online...v0.8.1-online
[0.8.0-online]: https://github.com/ARYAN007H/Music0/compare/v0.7.0-online...v0.8.0-online
[0.7.0-online]: https://github.com/ARYAN007H/Music0/compare/v0.6.1-online...v0.7.0-online
[0.6.1-online]: https://github.com/ARYAN007H/Music0/compare/v0.6.0-online...v0.6.1-online
[0.6.0-online]: https://github.com/ARYAN007H/Music0/compare/v0.5.0-online...v0.6.0-online
[0.5.0-online]: https://github.com/ARYAN007H/Music0/releases/tag/v0.5.0-online
