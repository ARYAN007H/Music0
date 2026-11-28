# 0007. Android BotGuard PoToken and `base.js` solving via a locked-down headless WebView

- Status: Accepted
- Recorded: 2026-11-29
- Deciders: maintainers

## Context

Android cannot spawn child processes, so the Desktop escape hatch of shelling out to `yt-dlp` (see [ADR-0003](0003-tiered-stream-resolution.md) and [ADR-0006](0006-loopback-progressive-streaming.md)) does not exist there. That leaves Android dependent on InnerTube client profiles that return tokenless streams — and YouTube increasingly truncates or rejects those with HTTP `403` past the first ~256 KiB–1 MB when the request lacks a valid **PoToken** (BotGuard service-integrity attestation). In practice a profile could win the 256 KiB initial probe and then fail mid-stream, producing truncated playback that the circuit breaker could not distinguish from a bad source.

YouTube's WEB-family clients (`WEB_REMIX`, the YouTube Music web client) accept an attested `serviceIntegrityDimensions.poToken` on the player request and a matching `&pot=` parameter on media URLs — but minting that token requires running Google's obfuscated **BotGuard** interpreter, and direct `googlevideo` URLs for that client additionally require solving the `signatureCipher` / `n`-challenge transforms from the page's `base.js`.

## Decision

Add an **in-process Android bridge** that mints PoTokens and solves `base.js` transforms locally, with Rust owning the policy and Kotlin owning the two sandboxed WebView surfaces:

- **Registration:** `MusicoCore.registerAndroidBridge(...)` is called from `MainActivity` after `initNative`; it invokes the Android-only JNI export `registerAndroidBridgeNative` (`musico_core/src/mobile.rs`) and hands the Kotlin `AndroidYouTubeBridge` to `online/player_js.rs`. Desktop builds never register a bridge and continue with tokenless clients plus `yt-dlp`.
- **Two locked-down headless WebViews** (`AndroidYouTubeBridge.kt`):
  - a **BotGuard PoToken minter** (player token + per-video token, single-flight deduplication, TTL cache, failure cooldown), and
  - a **sandboxed V8 evaluator** that loads instrumented `base.js` and solves `signatureCipher` / `n`-challenge transforms.
  Both set `blockNetworkLoads = true`, disable file/content access, mixed content, and popups; the V8 sandbox additionally disables DOM storage and database. BotGuard interpreter fetches are HTTPS-only against `www.google.com` / `www.gstatic.com` with redirects disabled and response bodies capped. All cross-boundary inputs (`videoId`, WAA API key, player hash) are regex-validated, and render-process-gone events are handled defensively.
- **Rust contract (`online/player_js.rs`):** discovers `base.js`, extracts `signatureTimestamp` and the public WAA API key, instruments the URL builder, and keeps bounded caches — player info for `6 h` (`PLAYER_TTL`, `60 s` failure cooldown), up to `256` transforms (`TRANSFORM_CACHE_CAP`), `512 KiB` bootstrap and `6 MiB` `base.js` body caps, and per-call bridge timeouts bounded to `300 ms`–`18 s`.
- **Playback integration (`online/sources.rs`):** when the bridge is registered, `WEB_REMIX` runs **solo first** (so a fast tokenless profile cannot win the probe and then 403 past 1 MB), attaches the PoToken to the player request and `&pot=` to media URLs, and reads responses through `RangeChunkedReader` (rejecting mid-stream `200 OK`, `Content-Range` start mismatches, and empty `206` chunks). Remaining profiles race only if `WEB_REMIX` fails.

## Consequences

Positive:

- Android regains a WEB-family InnerTube client with full-stream playback (no more mid-stream `403` truncation) without any child process or third-party PoToken server.
- Tokens and transforms are minted on-device; no user data or playback identifiers leave the device beyond Google's own BotGuard endpoints.
- The Rust side keeps a single narrow contract (`registerAndroidBridgeNative` + three sync entry points), so Desktop behavior is byte-for-byte unchanged.

Negative:

- The Android app now embeds a WebView surface (albeit headless, network-blocked, and UI-less) — a real attack surface that depends on the listed lockdown invariants holding.
- Playback startup on Android pays a one-time BotGuard bootstrap cost (bounded by the `512 KiB` / `18 s` caps), and `base.js` transform solving must track YouTube rotations.
- Bridge availability becomes a playback dependency on Android; `player_js.rs`'s cooldown/TTL semantics exist so failures degrade to the pre-#140 tokenless ladder rather than hard-failing.

## Alternatives considered

- **Third-party PoToken/attestation servers.** Rejected: routes playback attestations through an untrusted intermediary and adds an availability dependency.
- **Tokenless clients only (status quo ante).** Rejected: mid-stream `403` truncation on WEB-family clients is not recoverable client-side.
- **Port BotGuard to Rust/JNI without a WebView.** Rejected: the interpreter is an obfuscated moving target; a V8 environment loading Google's own `base.js` is the approach upstream tooling uses and is far cheaper to maintain.

## References

- `musico_core/src/mobile.rs` (`registerAndroidBridgeNative`, `system.trim_memory`)
- `android/shared/src/androidMain/kotlin/io/github/aryan007h/musicoonline/platform/AndroidYouTubeBridge.kt`
- `musico_core/src/online/player_js.rs`
- `musico_core/src/online/sources.rs` (`WEB_REMIX` solo-first, `RangeChunkedReader`)
- [docs/online-stack.md](../online-stack.md)
- [ADR-0003](0003-tiered-stream-resolution.md), [ADR-0005](0005-compose-multiplatform-and-jni-core.md), [ADR-0006](0006-loopback-progressive-streaming.md)
