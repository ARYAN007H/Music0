package io.github.aryan007h.musicoonline.platform

import android.annotation.SuppressLint
import android.content.Context
import android.os.Looper
import android.util.Base64
import android.util.Log
import android.webkit.JavascriptInterface
import android.webkit.RenderProcessGoneDetail
import android.webkit.WebChromeClient
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import kotlinx.coroutines.CancellableContinuation
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineExceptionHandler
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.TimeoutCancellationException
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.long
import kotlinx.serialization.json.put
import java.io.ByteArrayOutputStream
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URI
import java.net.URL
import java.net.URLEncoder
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException
import kotlin.time.Duration.Companion.milliseconds

/**
 * Android platform bridge invoked from Rust (`musico_core::online::player_js`)
 * on background worker threads to provide:
 * 1. BotGuard Proof-of-Origin (`PoToken`) minting via a locked-down headless
 *    Android [WebView] (ported from Metrolist's `BotGuardPoTokenMinter` +
 *    `AndroidTokenProvider` with single-flight deduplication, TTL cache, and
 *    failure cooldown).
 * 2. Sandboxed V8 evaluation of extracted `base.js` `signatureCipher` and
 *    `n`-challenge transform snippets inside an isolated network-blocked
 *    headless [WebView].
 *
 * Security invariants:
 * - Both headless WebViews disable network loads (`blockNetworkLoads = true`),
 *   file/content access, mixed content, and popup windows.
 * - BotGuard interpreter URLs are strictly allowlisted to HTTPS port 443 on
 *   `www.google.com` / `www.gstatic.com` with validated paths; redirects are
 *   disabled on all outbound HTTP calls and response bodies are size-capped.
 * - Zero hardcoded Google API keys: the public JNN/WAA key is extracted
 *   dynamically from YouTube's `base.js` in Rust and passed per call.
 */
class AndroidYouTubeBridge(context: Context) {
    private val appContext: Context = context.applicationContext
    private val poMutex = Mutex()
    private val jsMutex = Mutex()

    @Volatile
    private var activeMinter: BotGuardPoTokenMinter? = null

    @Volatile
    private var activeVisitorData: String? = null

    @Volatile
    private var cachedPlayerToken: String? = null

    @Volatile
    private var lastFailureAtMs: Long = 0L

    private val videoTokenCache = ConcurrentHashMap<String, CachedToken>()

    @Volatile
    private var jsSandbox: SandboxedJsEvaluator? = null

    private data class CachedToken(val token: String, val expiresAtMs: Long)

    /**
     * Synchronous JNI entrypoint called from Rust background threads.
     * Respects Rust's remaining deadline (`timeoutMs`) so Kotlin never holds
     * `poMutex` or runs outbound BotGuard HTTP calls after Rust stops waiting.
     * Returns JSON `{"playerToken":"...","videoToken":"...","visitorData":"..."}`
     * or `null` if unavailable, on cooldown, or timed out.
     */
    @Suppress("unused")
    fun mintPoTokenSync(
        videoId: String,
        visitorData: String,
        waaApiKey: String,
        timeoutMs: Long,
    ): String? {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            Log.w(TAG, "mintPoTokenSync refused on main thread")
            return null
        }
        if (!isValidVideoId(videoId) || visitorData.isBlank() || visitorData.length > IDENTIFIER_LIMIT) {
            return null
        }
        if (!isValidWaaApiKey(waaApiKey)) {
            return null
        }
        val effectiveTimeoutMs = timeoutMs.coerceIn(MIN_TIMEOUT_MS, MAX_MINT_TIMEOUT_MS)
        val deadlineMs = System.currentTimeMillis() + effectiveTimeoutMs
        return runCatching {
            runBlocking {
                withTimeout(effectiveTimeoutMs.milliseconds) {
                    mintPoToken(videoId, visitorData, waaApiKey, deadlineMs)
                }
            }
        }.onFailure { err ->
            Log.w(TAG, "PoToken mint failed: ${err::class.simpleName}")
        }.getOrNull()
    }

    /**
     * Synchronous JNI entrypoint called from Rust background threads to load an
     * instrumented `base.js` once per `playerHash` into a locked-down
     * network-blocked V8 WebView.
     */
    @Suppress("unused")
    fun loadPlayerJsSync(
        playerHash: String,
        instrumentedJs: String,
        timeoutMs: Long,
    ): Boolean {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            Log.w(TAG, "loadPlayerJsSync refused on main thread")
            return false
        }
        if (!isValidPlayerHash(playerHash) ||
            instrumentedJs.isBlank() ||
            instrumentedJs.length > MAX_PLAYER_JS_CHARS
        ) {
            return false
        }
        val effectiveTimeoutMs = timeoutMs.coerceIn(MIN_TIMEOUT_MS, MAX_PLAYER_LOAD_TIMEOUT_MS)
        val deadlineMs = System.currentTimeMillis() + effectiveTimeoutMs
        return runCatching {
            runBlocking {
                withTimeout(effectiveTimeoutMs.milliseconds) {
                    loadPlayerJs(playerHash, instrumentedJs, deadlineMs)
                }
            }
        }.onFailure { err ->
            Log.w(TAG, "Player JS load failed: ${err::class.simpleName}")
        }.getOrDefault(false)
    }

    /**
     * Synchronous JNI entrypoint called from Rust background threads to solve a
     * playback URL (`n`-challenge and optional `signatureCipher`) using the
     * loaded `base.js` player URL builder inside the locked-down V8 WebView.
     *
     * Returns the solved URL string, `"__MUSICO_RELOAD_REQUIRED__"` if the
     * WebView renderer was evicted and needs `loadPlayerJsSync` re-run, or
     * `null` on failure/timeout.
     */
    @Suppress("unused")
    fun solvePlayerUrlSync(
        playerHash: String,
        mediaUrl: String,
        sigParam: String,
        signature: String,
        timeoutMs: Long,
    ): String? {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            Log.w(TAG, "solvePlayerUrlSync refused on main thread")
            return null
        }
        if (!isValidPlayerHash(playerHash) ||
            mediaUrl.isBlank() ||
            mediaUrl.length > MAX_URL_CHARS ||
            sigParam.length > MAX_SIG_PARAM_CHARS ||
            signature.length > MAX_SIG_CHARS
        ) {
            return null
        }
        val effectiveTimeoutMs = timeoutMs.coerceIn(MIN_TIMEOUT_MS, MAX_SOLVE_TIMEOUT_MS)
        val deadlineMs = System.currentTimeMillis() + effectiveTimeoutMs
        return runCatching {
            runBlocking {
                withTimeout(effectiveTimeoutMs.milliseconds) {
                    solvePlayerUrl(playerHash, mediaUrl, sigParam, signature, deadlineMs)
                }
            }
        }.onFailure { err ->
            Log.w(TAG, "Player URL solve failed: ${err::class.simpleName}")
        }.getOrNull()
    }

    private suspend fun mintPoToken(
        videoId: String,
        visitorData: String,
        waaApiKey: String,
        deadlineMs: Long,
    ): String? = poMutex.withLock {
        val now = System.currentTimeMillis()
        if (lastFailureAtMs > 0L && now - lastFailureAtMs < FAILURE_COOLDOWN_MS) {
            return null
        }

        val current = activeMinter
        val needsNewMinter = current == null ||
            current.isDead ||
            current.isExpired ||
            activeVisitorData != visitorData

        val minter = if (needsNewMinter) {
            val initBudgetMs = (deadlineMs - System.currentTimeMillis()).coerceAtLeast(0L)
            if (initBudgetMs < MIN_OPERATION_BUDGET_MS) return null
            current?.close()
            activeMinter = null
            cachedPlayerToken = null
            videoTokenCache.clear()
            try {
                BotGuardPoTokenMinter.create(
                    context = appContext,
                    visitorData = visitorData,
                    videoId = videoId,
                    waaApiKey = waaApiKey,
                    initTimeoutMs = initBudgetMs,
                ).also { created ->
                    activeMinter = created
                    activeVisitorData = visitorData
                    lastFailureAtMs = 0L
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                lastFailureAtMs = System.currentTimeMillis()
                throw e
            }
        } else {
            current!!
        }

        val playerToken = cachedPlayerToken ?: try {
            val genBudgetMs = (deadlineMs - System.currentTimeMillis()).coerceAtLeast(0L)
            if (genBudgetMs < MIN_OPERATION_BUDGET_MS) return null
            minter.generate(visitorData, genBudgetMs).also { cachedPlayerToken = it }
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            invalidateMinterLocked()
            throw e
        }

        val cacheKey = "$visitorData|$videoId"
        val cachedVid = videoTokenCache[cacheKey]?.takeIf { it.expiresAtMs > System.currentTimeMillis() }
        val videoToken = cachedVid?.token ?: try {
            val genBudgetMs = (deadlineMs - System.currentTimeMillis()).coerceAtLeast(0L)
            if (genBudgetMs < MIN_OPERATION_BUDGET_MS) return null
            minter.generate(videoId, genBudgetMs).also { tok ->
                if (videoTokenCache.size >= MAX_VIDEO_TOKEN_CACHE) {
                    videoTokenCache.clear()
                }
                videoTokenCache[cacheKey] = CachedToken(tok, minter.expiresAtMs)
            }
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            invalidateMinterLocked()
            throw e
        }

        buildJsonObject {
            put("playerToken", playerToken)
            put("videoToken", videoToken)
            put("visitorData", visitorData)
        }.toString()
    }

    private fun invalidateMinterLocked() {
        activeMinter?.close()
        activeMinter = null
        cachedPlayerToken = null
        videoTokenCache.clear()
        lastFailureAtMs = System.currentTimeMillis()
    }

    private suspend fun loadPlayerJs(
        playerHash: String,
        instrumentedJs: String,
        deadlineMs: Long,
    ): Boolean = jsMutex.withLock {
        val existing = jsSandbox
        if (existing != null && !existing.isDead && existing.loadedPlayerHash == playerHash) {
            return true
        }
        val budgetMs = (deadlineMs - System.currentTimeMillis()).coerceAtLeast(0L)
        if (budgetMs < MIN_OPERATION_BUDGET_MS) return false

        // Always start a clean WebView when switching player hashes or recovering
        // from renderer death so previous 3 MB closure memory is released.
        existing?.close()
        jsSandbox = null
        val evaluator = SandboxedJsEvaluator.create(appContext)
        return try {
            val ok = evaluator.loadPlayer(playerHash, instrumentedJs, budgetMs)
            if (ok) {
                jsSandbox = evaluator
            } else {
                evaluator.close()
            }
            ok
        } catch (e: CancellationException) {
            evaluator.close()
            throw e
        } catch (e: Exception) {
            evaluator.close()
            throw e
        }
    }

    private suspend fun solvePlayerUrl(
        playerHash: String,
        mediaUrl: String,
        sigParam: String,
        signature: String,
        deadlineMs: Long,
    ): String? = jsMutex.withLock {
        val evaluator = jsSandbox?.takeUnless { it.isDead }
        if (evaluator == null || evaluator.loadedPlayerHash != playerHash) {
            return RELOAD_REQUIRED_SENTINEL
        }
        val budgetMs = (deadlineMs - System.currentTimeMillis()).coerceAtLeast(0L)
        if (budgetMs < MIN_OPERATION_BUDGET_MS) return null
        return try {
            evaluator.solveUrl(mediaUrl, sigParam, signature, budgetMs)
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            evaluator.close()
            if (jsSandbox === evaluator) jsSandbox = null
            throw e
        }
    }

    companion object {
        private const val TAG = "AndroidYouTubeBridge"
        private const val RELOAD_REQUIRED_SENTINEL = "__MUSICO_RELOAD_REQUIRED__"
        private const val MIN_TIMEOUT_MS = 1_000L
        private const val MIN_OPERATION_BUDGET_MS = 250L
        private const val MAX_MINT_TIMEOUT_MS = 20_000L
        private const val MAX_PLAYER_LOAD_TIMEOUT_MS = 12_000L
        private const val MAX_SOLVE_TIMEOUT_MS = 6_000L
        private const val FAILURE_COOLDOWN_MS = 30_000L
        private const val MAX_VIDEO_TOKEN_CACHE = 128
        private const val IDENTIFIER_LIMIT = 1024
        private const val MAX_PLAYER_JS_CHARS = 8 * 1024 * 1024
        private const val MAX_URL_CHARS = 8192
        private const val MAX_SIG_PARAM_CHARS = 32
        private const val MAX_SIG_CHARS = 4096

        private val VIDEO_ID_REGEX = Regex("^[A-Za-z0-9_-]{6,32}$")
        private val WAA_KEY_REGEX = Regex("^[A-Za-z0-9_-]{25,64}$")
        private val PLAYER_HASH_REGEX = Regex("^[A-Za-z0-9_-]{4,64}$")

        private fun isValidVideoId(id: String): Boolean = VIDEO_ID_REGEX.matches(id)
        private fun isValidWaaApiKey(key: String): Boolean = WAA_KEY_REGEX.matches(key)
        private fun isValidPlayerHash(hash: String): Boolean = PLAYER_HASH_REGEX.matches(hash)
    }
}

private class PoTokenException(message: String) : Exception(message)

/**
 * Isolated network-blocked headless [WebView] dedicated solely to loading an
 * instrumented `base.js` once per player version and invoking YouTube's own
 * internal playback URL builder (`signatureCipher` + `n`-challenge) via V8.
 */
@SuppressLint("SetJavaScriptEnabled")
private class SandboxedJsEvaluator private constructor(
    private val webView: WebView,
) {
    private val counter = AtomicLong(0L)
    private val pageReady = CompletableDeferred<Unit>()
    private val pending = ConcurrentHashMap<String, CancellableContinuation<String?>>()

    @Volatile
    var loadedPlayerHash: String? = null
        private set

    @Volatile
    var isDead: Boolean = false
        private set

    init {
        webView.settings.apply {
            javaScriptEnabled = true
            blockNetworkLoads = true
            allowFileAccess = false
            allowContentAccess = false
            mixedContentMode = WebSettings.MIXED_CONTENT_NEVER_ALLOW
            javaScriptCanOpenWindowsAutomatically = false
            setSupportMultipleWindows(false)
            domStorageEnabled = false
            databaseEnabled = false
        }
        webView.addJavascriptInterface(this, JS_BRIDGE_NAME)
        webView.webChromeClient = WebChromeClient()
        webView.webViewClient = object : WebViewClient() {
            override fun onPageFinished(view: WebView?, url: String?) {
                pageReady.complete(Unit)
            }

            override fun onRenderProcessGone(
                view: WebView,
                detail: RenderProcessGoneDetail,
            ): Boolean {
                isDead = true
                loadedPlayerHash = null
                val err = IllegalStateException("JS sandbox renderer exited")
                pageReady.completeExceptionally(err)
                pending.keys.toList().forEach { k ->
                    pending.remove(k)?.resumeWithException(err)
                }
                return true
            }
        }
        webView.loadDataWithBaseURL(
            "https://www.youtube.com/",
            "<!DOCTYPE html><html><head></head><body></body></html>",
            "text/html",
            "utf-8",
            null,
        )
    }

    suspend fun loadPlayer(
        playerHash: String,
        instrumentedJs: String,
        timeoutMs: Long,
    ): Boolean {
        if (isDead) throw IllegalStateException("JS sandbox unavailable")
        val reqId = counter.incrementAndGet().toString()
        // Queue base.js in true global script scope via evaluateJavascript (no
        // HTML <script> escaping hazards), followed FIFO by installing the URL
        // solver wrapper that dynamically locates the URL object's zero-arg
        // prototype serializer returning "https://".
        val installWrapper = """
            (function() {
                var __reqId = "$reqId";
                try {
                    if (typeof globalThis.__musico_url_builder !== "function") {
                        $JS_BRIDGE_NAME.onError(__reqId, "url_builder missing");
                        return;
                    }
                    globalThis.__musico_solve_url = function(url, sp, sig) {
                        var obj = globalThis.__musico_url_builder(url, sp || "", sig || "");
                        if (typeof obj === "string") return obj;
                        if (!obj || typeof obj !== "object") return null;
                        var proto = Object.getPrototypeOf(obj);
                        var keys = proto ? Object.getOwnPropertyNames(proto) : [];
                        for (var i = 0; i < keys.length; i++) {
                            var k = keys[i];
                            if (k === "constructor" || k === "clone" || k === "get" || k === "set") continue;
                            var fn = obj[k];
                            if (typeof fn === "function" && fn.length === 0) {
                                try {
                                    var out = fn.call(obj);
                                    if (typeof out === "string" && out.indexOf("https://") === 0) {
                                        return out;
                                    }
                                } catch (_) {}
                            }
                        }
                        return null;
                    };
                    $JS_BRIDGE_NAME.onResult(__reqId, "ok");
                } catch (e) {
                    $JS_BRIDGE_NAME.onError(__reqId, String(e));
                }
            })();
        """.trimIndent()

        return try {
            val res = withTimeout(timeoutMs.milliseconds) {
                pageReady.await()
                withContext(Dispatchers.Main) {
                    suspendCancellableCoroutine<String?> { cont ->
                        pending[reqId] = cont
                        cont.invokeOnCancellation { pending.remove(reqId) }
                        webView.evaluateJavascript(instrumentedJs, null)
                        webView.evaluateJavascript(installWrapper, null)
                    }
                }
            }
            if (res == "ok") {
                loadedPlayerHash = playerHash
                true
            } else {
                false
            }
        } catch (e: TimeoutCancellationException) {
            isDead = true
            loadedPlayerHash = null
            pending.remove(reqId)
            throw e
        }
    }

    suspend fun solveUrl(
        mediaUrl: String,
        sigParam: String,
        signature: String,
        timeoutMs: Long,
    ): String? {
        if (isDead) throw IllegalStateException("JS sandbox unavailable")
        val reqId = counter.incrementAndGet().toString()
        val urlLiteral = JsonPrimitive(mediaUrl).toString()
        val spLiteral = JsonPrimitive(sigParam).toString()
        val sigLiteral = JsonPrimitive(signature).toString()
        val callScript = """
            (function() {
                var __reqId = "$reqId";
                try {
                    if (typeof globalThis.__musico_solve_url !== "function") {
                        $JS_BRIDGE_NAME.onError(__reqId, "solver missing");
                        return;
                    }
                    var __out = globalThis.__musico_solve_url($urlLiteral, $spLiteral, $sigLiteral);
                    if (typeof __out === "string" && __out.length > 0 && __out.length <= $MAX_OUTPUT_CHARS) {
                        $JS_BRIDGE_NAME.onResult(__reqId, __out);
                    } else {
                        $JS_BRIDGE_NAME.onError(__reqId, "invalid solved url");
                    }
                } catch (e) {
                    $JS_BRIDGE_NAME.onError(__reqId, String(e));
                }
            })();
        """.trimIndent()
        return try {
            withTimeout(timeoutMs.milliseconds) {
                withContext(Dispatchers.Main) {
                    suspendCancellableCoroutine<String?> { cont ->
                        pending[reqId] = cont
                        cont.invokeOnCancellation { pending.remove(reqId) }
                        webView.evaluateJavascript(callScript, null)
                    }
                }
            }
        } catch (e: TimeoutCancellationException) {
            isDead = true
            loadedPlayerHash = null
            pending.remove(reqId)
            throw e
        }
    }

    @JavascriptInterface
    fun onResult(reqId: String, value: String) {
        pending.remove(reqId)?.resume(value)
    }

    @JavascriptInterface
    fun onError(reqId: String, error: String) {
        pending.remove(reqId)?.resumeWithException(IllegalStateException(error))
    }

    fun close() {
        isDead = true
        loadedPlayerHash = null
        pageReady.cancel()
        pending.keys.toList().forEach { k ->
            pending.remove(k)?.cancel()
        }
        MainScope().launch {
            runCatching {
                webView.removeJavascriptInterface(JS_BRIDGE_NAME)
                webView.stopLoading()
                webView.destroy()
            }
        }
    }

    companion object {
        private const val JS_BRIDGE_NAME = "MusicoJsBridge"
        private const val MAX_OUTPUT_CHARS = 8192

        suspend fun create(context: Context): SandboxedJsEvaluator =
            withContext(Dispatchers.Main) {
                SandboxedJsEvaluator(WebView(context.applicationContext))
            }
    }
}

/**
 * Headless locked-down Android [WebView] BotGuard PoToken minter, ported from
 * Metrolist's `BotGuardPoTokenMinter` + `WebPageAttestationChallenge` +
 * `PoTokenJavaScript`.
 */
@SuppressLint("SetJavaScriptEnabled")
private class BotGuardPoTokenMinter private constructor(
    private val webView: WebView,
    private val visitorData: String,
    private val challengeVideoId: String,
    private val waaApiKey: String,
    private val initDeadlineMs: Long,
    private val initialization: CancellableContinuation<BotGuardPoTokenMinter>,
) {
    private val scope = MainScope()
    private val initializationCompleted = AtomicBoolean(false)
    private val requestCounter = AtomicLong()
    private val pendingTokens = ConcurrentHashMap<String, CancellableContinuation<String>>()
    private val exceptionHandler = CoroutineExceptionHandler { _, error -> failInitialization(error) }

    @Volatile
    var expiresAtMs: Long = Long.MAX_VALUE
        private set

    @Volatile
    private var initializationStage: String = "bootstrap"

    @Volatile
    private var closed: Boolean = false

    @Volatile
    var isDead: Boolean = false
        private set

    init {
        webView.settings.apply {
            javaScriptEnabled = true
            userAgentString = USER_AGENT
            blockNetworkLoads = true
            allowFileAccess = false
            allowContentAccess = false
            mixedContentMode = WebSettings.MIXED_CONTENT_NEVER_ALLOW
            javaScriptCanOpenWindowsAutomatically = false
            setSupportMultipleWindows(false)
        }
        webView.addJavascriptInterface(this, JS_INTERFACE)
        webView.webChromeClient = WebChromeClient()
        webView.webViewClient = object : WebViewClient() {
            override fun onRenderProcessGone(
                view: WebView,
                detail: RenderProcessGoneDetail,
            ): Boolean {
                isDead = true
                val error = PoTokenException("BotGuard WebView renderer exited")
                failInitialization(error)
                failPendingTokens(error)
                return true
            }
        }
    }

    val isExpired: Boolean
        get() = System.currentTimeMillis() >= expiresAtMs

    private fun initialize() {
        val data = PO_TOKEN_HTML.replaceFirst("</script>", "\n$JS_INTERFACE.downloadAndRunBotguard()</script>")
        initializationStage = "bootstrap"
        webView.loadDataWithBaseURL("https://www.youtube.com", data, "text/html", "utf-8", null)
    }

    @JavascriptInterface
    fun downloadAndRunBotguard() {
        initializationStage = "challenge-request"
        scope.launch(exceptionHandler) {
            val encodedVid = URLEncoder.encode(challengeVideoId, "UTF-8")
            val webPage = withContext(Dispatchers.IO) {
                httpGetLimited(
                    urlStr = "$WEB_PAGE_URL?v=$encodedVid",
                    headers = mapOf(
                        "User-Agent" to USER_AGENT,
                        "Accept" to "text/html",
                        "X-Goog-Visitor-Id" to visitorData,
                        "Cookie" to CONSENT_COOKIE,
                    ),
                    maxBytes = WATCH_PAGE_BODY_LIMIT_BYTES,
                    timeoutMs = remainingHttpTimeoutMs(),
                )
            }
            initializationStage = "challenge-parse"
            val attestation = parseWebPageAttestationContext(webPage)
            initializationStage = "interpreter-request"
            val interpreterUrl = requireTrustedAttestationInterpreterUrl(
                parseAttestationInterpreterUrl(attestation.challenge),
            )
            val interpreterJs = withContext(Dispatchers.IO) {
                httpGetLimited(
                    urlStr = interpreterUrl,
                    headers = mapOf("User-Agent" to USER_AGENT),
                    maxBytes = INTERPRETER_BODY_LIMIT_BYTES,
                    timeoutMs = remainingHttpTimeoutMs(),
                )
            }
            initializationStage = "challenge-javascript"
            val challengeData = parseAttestationChallengeData(attestation.challenge, interpreterJs)
            val eventIdLiteral = JsonPrimitive(attestation.eventId).toString()
            webView.evaluateJavascript(
                """
                try {
                    globalThis.yt = { config_: { EVENT_ID: $eventIdLiteral } };
                    window.yt = globalThis.yt;
                    const data = $challengeData;
                    runBotGuard(data).then(function(result) {
                        globalThis.webPoSignalOutput = result.webPoSignalOutput;
                        $JS_INTERFACE.onRunBotguardResult(result.botguardResponse);
                    }).catch(function(error) {
                        $JS_INTERFACE.onJsInitializationError(String(error));
                    });
                } catch (error) {
                    $JS_INTERFACE.onJsInitializationError(String(error));
                }
                """.trimIndent(),
                null,
            )
        }
    }

    @JavascriptInterface
    fun onRunBotguardResult(botguardResponse: String) {
        initializationStage = "integrity-request"
        scope.launch(exceptionHandler) {
            val payload = "[\"$REQUEST_KEY\",${JsonPrimitive(botguardResponse)}]"
            val responseBody = withContext(Dispatchers.IO) {
                httpPostLimited(
                    urlStr = GENERATE_IT_URL,
                    body = payload,
                    contentType = "application/json+protobuf",
                    headers = mapOf(
                        "User-Agent" to USER_AGENT,
                        "Accept" to "application/json",
                        "x-goog-api-key" to waaApiKey,
                        "x-user-agent" to "grpc-web-javascript/0.1",
                    ),
                    maxBytes = BOTGUARD_BODY_LIMIT_BYTES,
                    timeoutMs = remainingHttpTimeoutMs(),
                )
            }
            initializationStage = "minter-javascript"
            val integrity = parseIntegrityTokenData(responseBody)
            expiresAtMs = System.currentTimeMillis() +
                (integrity.lifetimeSeconds - EXPIRY_MARGIN_SECONDS).coerceAtLeast(60L) * 1_000L
            webView.evaluateJavascript(
                """
                try {
                    globalThis.integrityToken = ${integrity.tokenJavaScript};
                    createPoTokenMinter(webPoSignalOutput, integrityToken).then(function() {
                        $JS_INTERFACE.onMinterCreated();
                    }).catch(function(error) {
                        $JS_INTERFACE.onJsInitializationError(String(error));
                    });
                } catch (error) {
                    $JS_INTERFACE.onJsInitializationError(String(error));
                }
                """.trimIndent(),
                null,
            )
        }
    }

    @JavascriptInterface
    fun onJsInitializationProgress(stage: String) {
        if (stage in setOf("empty", "invalid", "factory", "await", "result")) {
            initializationStage = "minter-$stage"
        }
    }

    @JavascriptInterface
    fun onMinterCreated() {
        initializationStage = "ready"
        if (initializationCompleted.compareAndSet(false, true) && initialization.isActive) {
            initialization.resume(this)
        }
    }

    @JavascriptInterface
    fun onJsInitializationError(error: String) {
        initializationStage = "minter-error"
        failInitialization(PoTokenException("BotGuard JS error: ${error.take(120)}"))
    }

    private fun remainingHttpTimeoutMs(): Int {
        val rem = initDeadlineMs - System.currentTimeMillis()
        if (rem <= 0L) throw PoTokenException("BotGuard init deadline exhausted")
        return rem.coerceIn(1_500L, HTTP_READ_TIMEOUT_MS.toLong()).toInt()
    }

    suspend fun generate(identifier: String, timeoutMs: Long = GENERATE_TIMEOUT_MS): String {
        if (closed || isDead || isExpired) throw PoTokenException("BotGuard minter is unavailable")
        val effectiveTimeoutMs = timeoutMs.coerceIn(250L, GENERATE_TIMEOUT_MS)
        val requestKey = "${requestCounter.incrementAndGet()}"
        return try {
            withTimeout(effectiveTimeoutMs.milliseconds) {
                withContext(Dispatchers.Main) {
                    suspendCancellableCoroutine<String> { continuation ->
                        pendingTokens[requestKey] = continuation
                        continuation.invokeOnCancellation { pendingTokens.remove(requestKey) }
                        webView.evaluateJavascript(
                            """
                            (function() {
                                const requestKey = "$requestKey";
                                try {
                                    obtainPoToken(${stringToU8(identifier)}).then(function(token) {
                                        $JS_INTERFACE.onTokenResult(requestKey, token.join(","));
                                    }).catch(function(error) {
                                        $JS_INTERFACE.onTokenError(requestKey, String(error));
                                    });
                                } catch (error) {
                                    $JS_INTERFACE.onTokenError(requestKey, String(error));
                                }
                            })();
                            """.trimIndent(),
                            null,
                        )
                    }
                }
            }
        } catch (error: TimeoutCancellationException) {
            isDead = true
            pendingTokens.remove(requestKey)
            throw PoTokenException("BotGuard token generation timed out")
        }
    }

    @JavascriptInterface
    fun onTokenResult(requestKey: String, tokenBytes: String) {
        val continuation = pendingTokens.remove(requestKey) ?: return
        runCatching { u8ToBase64(tokenBytes) }
            .onSuccess { continuation.resume(it) }
            .onFailure { continuation.resumeWithException(it) }
    }

    @JavascriptInterface
    fun onTokenError(requestKey: String, error: String) {
        pendingTokens.remove(requestKey)?.resumeWithException(PoTokenException(error))
    }

    private fun failInitialization(error: Throwable) {
        if (initializationCompleted.compareAndSet(false, true) && initialization.isActive) {
            val wrapped = if (error is PoTokenException) error else PoTokenException(error.message ?: "BotGuard init failed")
            initialization.resumeWithException(wrapped)
        }
    }

    private fun failPendingTokens(error: Throwable) {
        pendingTokens.keys.toList().forEach { key ->
            pendingTokens.remove(key)?.resumeWithException(error)
        }
    }

    fun close() {
        if (closed) return
        closed = true
        isDead = true
        failPendingTokens(PoTokenException("BotGuard minter closed"))
        scope.launch {
            runCatching {
                webView.removeJavascriptInterface(JS_INTERFACE)
                webView.stopLoading()
                webView.destroy()
            }
            scope.cancel()
        }
    }

    companion object {
        private const val TAG = "BotGuardPoTokenMinter"
        private const val JS_INTERFACE = "PoTokenBridge"
        private const val REQUEST_KEY = "O43z0dpjhgX20SCx4KAo"
        private const val WEB_PAGE_URL = "https://www.youtube.com/watch"
        private const val GENERATE_IT_URL = "https://www.youtube.com/api/jnn/v1/GenerateIT"
        private const val CONSENT_COOKIE = "SOCS=CAI"
        private const val USER_AGENT =
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) " +
                "AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
        private const val INITIALIZATION_TIMEOUT_MS = 16_000L
        private const val GENERATE_TIMEOUT_MS = 5_000L
        private const val EXPIRY_MARGIN_SECONDS = 600L
        private const val BOTGUARD_BODY_LIMIT_BYTES = 1 * 1024 * 1024
        private const val WATCH_PAGE_BODY_LIMIT_BYTES = 4 * 1024 * 1024
        private const val INTERPRETER_BODY_LIMIT_BYTES = 8 * 1024 * 1024
        private const val HTTP_CONNECT_TIMEOUT_MS = 7_000
        private const val HTTP_READ_TIMEOUT_MS = 10_000

        private const val PO_TOKEN_HTML = """<!DOCTYPE html>
<html lang="en">
<head>
  <title></title>
  <script>
    var bgVmFunctions = null;
    var poTokenMinter = null;
    function loadBotGuard(challengeData) {
      var bgVm = window[challengeData.globalName];
      bgVmFunctions = null;
      if (!bgVm || !bgVm.a) throw new Error("BotGuard VM is unavailable");
      var vmLoad = bgVm.a(challengeData.program, function(asyncSnapshotFunction, shutdownFunction, passEventFunction, checkCameraFunction) {
        bgVmFunctions = {
          asyncSnapshotFunction: asyncSnapshotFunction,
          shutdownFunction: shutdownFunction,
          passEventFunction: passEventFunction,
          checkCameraFunction: checkCameraFunction
        };
      }, true, undefined, function() {}, [[], []], undefined, false,
          [function() {}, function() {}, function() {}, function() {}, function() {}]);
      return Promise.resolve(vmLoad).then(function() {
        return new Promise(function(resolve, reject) {
          var attempts = 0;
          var interval = setInterval(function() {
            if (bgVmFunctions && bgVmFunctions.asyncSnapshotFunction) {
              clearInterval(interval);
              resolve(bgVmFunctions);
            } else if (++attempts >= 10000) {
              clearInterval(interval);
              reject(new Error("Timed out waiting for BotGuard snapshot function"));
            }
          }, 1);
        });
      });
    }
    function snapshot(vmFunctions, webPoSignalOutput) {
      return new Promise(function(resolve, reject) {
        try {
          vmFunctions.asyncSnapshotFunction(function(response) { resolve(response); }, [
            undefined,
            undefined,
            webPoSignalOutput,
            undefined
          ]);
        } catch (error) {
          reject(error);
        }
      });
    }
    function runBotGuard(challengeData) {
      var interpreter = challengeData.interpreterJavascript.privateDoNotAccessOrElseSafeScriptWrappedValue;
      if (!interpreter) throw new Error("BotGuard interpreter is unavailable");
      new Function(interpreter)();
      var webPoSignalOutput = [];
      return loadBotGuard({
        globalName: challengeData.globalName,
        program: challengeData.program
      }).then(function(vmFunctions) {
        return snapshot(vmFunctions, webPoSignalOutput);
      }).then(function(botguardResponse) {
        return { webPoSignalOutput: webPoSignalOutput, botguardResponse: botguardResponse };
      });
    }
    async function createPoTokenMinter(webPoSignalOutput, integrityToken) {
      var getMinter = webPoSignalOutput[0];
      if (typeof getMinter !== "function") {
        PoTokenBridge.onJsInitializationProgress(webPoSignalOutput.length === 0 ? "empty" : "invalid");
        throw new Error("BotGuard minter factory is unavailable");
      }
      PoTokenBridge.onJsInitializationProgress("factory");
      var minter = getMinter(integrityToken);
      PoTokenBridge.onJsInitializationProgress("await");
      poTokenMinter = await minter;
      PoTokenBridge.onJsInitializationProgress("result");
      if (typeof poTokenMinter !== "function") throw new Error("BotGuard minter is unavailable");
    }
    async function obtainPoToken(identifier) {
      if (!poTokenMinter) throw new Error("BotGuard minter has not been initialized");
      var result = await poTokenMinter(identifier);
      if (!(result instanceof Uint8Array)) throw new Error("BotGuard returned an invalid token");
      return result;
    }
  </script>
</head>
<body></body>
</html>"""

        suspend fun create(
            context: Context,
            visitorData: String,
            videoId: String,
            waaApiKey: String,
            initTimeoutMs: Long = INITIALIZATION_TIMEOUT_MS,
        ): BotGuardPoTokenMinter {
            val effectiveInitMs = initTimeoutMs.coerceIn(500L, INITIALIZATION_TIMEOUT_MS)
            val initDeadlineMs = System.currentTimeMillis() + effectiveInitMs
            var created: BotGuardPoTokenMinter? = null
            try {
                return withTimeout(effectiveInitMs.milliseconds) {
                    withContext(Dispatchers.Main) {
                        suspendCancellableCoroutine<BotGuardPoTokenMinter> { continuation ->
                            BotGuardPoTokenMinter(
                                WebView(context.applicationContext),
                                visitorData,
                                videoId,
                                waaApiKey,
                                initDeadlineMs,
                                continuation,
                            ).also { minter ->
                                created = minter
                                continuation.invokeOnCancellation { minter.close() }
                                minter.initialize()
                            }
                        }
                    }
                }
            } catch (error: CancellationException) {
                withContext(NonCancellable + Dispatchers.Main) {
                    created?.close()
                }
                throw error
            } catch (error: Exception) {
                Log.w(
                    TAG,
                    "BotGuard minter init failed stage=${created?.initializationStage ?: "create"} " +
                        "type=${error::class.simpleName}",
                )
                withContext(NonCancellable + Dispatchers.Main) {
                    created?.close()
                }
                throw error
            }
        }

        private fun httpGetLimited(
            urlStr: String,
            headers: Map<String, String>,
            maxBytes: Int,
            timeoutMs: Int,
        ): String {
            val conn = (URL(urlStr).openConnection() as HttpURLConnection).apply {
                requestMethod = "GET"
                instanceFollowRedirects = false
                connectTimeout = minOf(HTTP_CONNECT_TIMEOUT_MS, timeoutMs)
                readTimeout = timeoutMs
                headers.forEach { (k, v) -> setRequestProperty(k, v) }
            }
            return try {
                val code = conn.responseCode
                if (code !in 200..299) {
                    throw PoTokenException("BotGuard GET failed with HTTP $code")
                }
                conn.inputStream.readTextLimited(maxBytes).takeIf { it.isNotBlank() }
                    ?: throw PoTokenException("BotGuard GET returned empty body")
            } finally {
                conn.disconnect()
            }
        }

        private fun httpPostLimited(
            urlStr: String,
            body: String,
            contentType: String,
            headers: Map<String, String>,
            maxBytes: Int,
            timeoutMs: Int,
        ): String {
            val bodyBytes = body.toByteArray(Charsets.UTF_8)
            val conn = (URL(urlStr).openConnection() as HttpURLConnection).apply {
                requestMethod = "POST"
                doOutput = true
                instanceFollowRedirects = false
                connectTimeout = minOf(HTTP_CONNECT_TIMEOUT_MS, timeoutMs)
                readTimeout = timeoutMs
                setRequestProperty("Content-Type", contentType)
                headers.forEach { (k, v) -> setRequestProperty(k, v) }
                setFixedLengthStreamingMode(bodyBytes.size)
            }
            return try {
                conn.outputStream.use { it.write(bodyBytes) }
                val code = conn.responseCode
                if (code !in 200..299) {
                    throw PoTokenException("BotGuard POST failed with HTTP $code")
                }
                conn.inputStream.readTextLimited(maxBytes).takeIf { it.isNotBlank() }
                    ?: throw PoTokenException("BotGuard POST returned empty body")
            } finally {
                conn.disconnect()
            }
        }

        private fun InputStream.readTextLimited(maxBytes: Int): String = use { input ->
            val out = ByteArrayOutputStream(minOf(maxBytes, 8 * 1024))
            val buf = ByteArray(8 * 1024)
            var total = 0
            while (true) {
                val n = input.read(buf)
                if (n < 0) break
                total += n
                if (total > maxBytes) {
                    throw PoTokenException("Response exceeded $maxBytes byte limit")
                }
                out.write(buf, 0, n)
            }
            out.toString(Charsets.UTF_8.name())
        }
    }
}

// ---------------------------------------------------------------------------
// Watch-page attestation challenge & BotGuard payload parsers
// (ported from MetrolistGroup/innertubex extraction/potoken)
// ---------------------------------------------------------------------------

private const val WEB_PAGE_LIMIT = 4 * 1024 * 1024
private const val ATTESTATION_LIMIT = 4 * 1024 * 1024
private const val INTERPRETER_LIMIT = 8 * 1024 * 1024
private const val INTEGRITY_LIMIT = 1 * 1024 * 1024
private const val DECODED_LIMIT = 64 * 1024
private const val LIST_COUNT_LIMIT = 64 * 1024
private const val IDENTIFIER_PARSE_LIMIT = 1024
private const val JSON_FIELD_LIMIT = 256

private val YT_CONFIG_SET = Regex("ytcfg\\s*\\.\\s*set")
private val YT_AT_N = Regex("window\\s*\\.\\s*ytAtN")
private val CHALLENGE_KEY = Regex("(?:[\"']R[\"']|\\bR)\\s*:")
private val YT_AT_R = Regex("window\\s*\\.\\s*ytAtR")
private val TRUSTED_INTERPRETER_HOSTS = setOf("www.google.com", "www.gstatic.com")
private val GOOGLE_INTERPRETER_PATH = Regex("^/js/th/[A-Za-z0-9_-]{20,256}\\.js$")

private class WebPageAttestationContext(
    val challenge: String,
    val eventId: String,
)

private class IntegrityTokenData(
    val tokenJavaScript: String,
    val lifetimeSeconds: Long,
)

private data class JsScan(val value: String?, val end: Int)

private fun requireSize(value: String, limit: Int, name: String) {
    if (value.length > limit) throw PoTokenException("$name exceeds size limit")
}

private fun requireFieldCount(obj: JsonObject) {
    if (obj.size > JSON_FIELD_LIMIT) throw PoTokenException("JSON object has too many fields")
}

private fun parseWebPageAttestationContext(webPage: String): WebPageAttestationContext {
    requireSize(webPage, WEB_PAGE_LIMIT, "web page")
    val challenge = extractYtAtN(webPage) ?: extractYtAtR(webPage)?.let(::validatedChallenge)
        ?: throw PoTokenException("Web page has no BotGuard attestation challenge")
    val eventId = extractYtConfigEventId(webPage)
        ?: throw PoTokenException("Web page has no ytcfg EVENT_ID")
    return WebPageAttestationContext(challenge = challenge, eventId = eventId)
}

private fun validatedChallenge(rawChallengeData: String): String? {
    val challenge = runCatching {
        val root = Json.parseToJsonElement(rawChallengeData).jsonObject
        requireFieldCount(root)
        root["bgChallenge"] ?: return@runCatching null
    }.getOrNull() ?: return null
    return Json.encodeToString(JsonObject.serializer(), JsonObject(mapOf("bgChallenge" to challenge)))
}

private fun extractYtConfigEventId(webPage: String): String? {
    var position = 0
    while (position < webPage.length) {
        val call = YT_CONFIG_SET.find(webPage, position) ?: break
        val openParen = webPage.indexOf('(', call.range.last + 1)
        if (openParen < 0) break
        val scan = extractJavaScriptObject(webPage, openParen + 1)
        position = scan.end
        val rawConfig = scan.value ?: continue
        val eventId = runCatching {
            val config = Json.parseToJsonElement(rawConfig).jsonObject
            requireFieldCount(config)
            config["EVENT_ID"]?.jsonPrimitive?.contentOrNull
        }.getOrNull()
        if (!eventId.isNullOrBlank() && eventId.length <= IDENTIFIER_PARSE_LIMIT) return eventId
    }
    return null
}

private fun extractYtAtN(webPage: CharSequence): String? {
    var position = 0
    while (position < webPage.length) {
        val call = YT_AT_N.find(webPage, position) ?: break
        val scan = extractYtAtNCall(webPage, call.range.last + 1)
        scan.value?.let(::validatedChallenge)?.let { return it }
        position = scan.end
    }
    return null
}

private fun extractYtAtNCall(webPage: CharSequence, callEnd: Int): JsScan {
    val openParen = webPage.indexOf('(', callEnd)
    if (openParen < 0) return JsScan(null, webPage.length)
    var position = openParen + 1
    var quote: Char? = null
    var escaped = false
    while (position < webPage.length) {
        val c = webPage[position]
        if (quote != null) {
            if (escaped) escaped = false
            else if (c == '\\') escaped = true
            else if (c == quote) quote = null
        } else {
            when (c) {
                '\'', '"' -> quote = c
                '{' -> break
                ')' -> return JsScan(null, position + 1)
            }
        }
        position++
    }
    if (position >= webPage.length) return JsScan(null, webPage.length)
    val scan = extractJavaScriptObject(webPage, position)
    return scan.copy(value = scan.value?.let(::extractYtAtNRawChallenge))
}

private fun extractJavaScriptObject(source: CharSequence, start: Int): JsScan {
    var position = start
    while (position < source.length && source[position].isWhitespace()) position++
    if (position >= source.length || source[position] != '{') return JsScan(null, position)
    val objectStart = position
    var depth = 0
    var quote: Char? = null
    var escaped = false
    while (position < source.length) {
        val c = source[position++]
        if (quote != null) {
            if (escaped) escaped = false
            else if (c == '\\') escaped = true
            else if (c == quote) quote = null
            continue
        }
        when (c) {
            '\'', '"' -> quote = c
            '{' -> depth++
            '}' -> {
                depth--
                if (depth == 0) return JsScan(source.subSequence(objectStart, position).toString(), position)
            }
        }
    }
    return JsScan(null, source.length)
}

private fun extractYtAtNRawChallenge(wrapper: String): String? {
    val key = CHALLENGE_KEY.find(wrapper) ?: return null
    var position = key.range.last + 1
    while (position < wrapper.length && wrapper[position].isWhitespace()) position++
    return when (wrapper.getOrNull(position)) {
        '\'', '"' -> decodeJavaScriptString(wrapper, position)
        '{' -> extractJavaScriptObject(wrapper, position).value
        else -> null
    }
}

private fun extractYtAtR(webPage: String): String? {
    val assignment = YT_AT_R.find(webPage) ?: return null
    val equals = webPage.indexOf('=', assignment.range.last + 1)
    if (equals < 0) return null
    var position = equals + 1
    while (position < webPage.length && webPage[position].isWhitespace()) position++
    return decodeJavaScriptString(webPage, position)
}

private fun decodeJavaScriptString(source: String, start: Int): String? {
    var position = start
    if (position >= source.length || source[position] !in charArrayOf('\'', '"')) return null
    val quote = source[position++]
    val decoded = StringBuilder()
    while (position < source.length) {
        val c = source[position++]
        if (c == quote) return decoded.toString()
        if (c != '\\') {
            decoded.append(c)
            continue
        }
        if (position >= source.length) return null
        when (val escaped = source[position++]) {
            '\'', '"', '\\', '/' -> decoded.append(escaped)
            'b' -> decoded.append('\b')
            'f' -> decoded.append('\u000c')
            'n' -> decoded.append('\n')
            'r' -> decoded.append('\r')
            't' -> decoded.append('\t')
            'u', 'x' -> {
                val digits = if (escaped == 'u') 4 else 2
                if (position + digits > source.length) return null
                val cp = source.substring(position, position + digits).toIntOrNull(16) ?: return null
                decoded.append(cp.toChar())
                position += digits
            }
            '\n' -> continue
            else -> decoded.append(escaped)
        }
    }
    return null
}

private fun parseAttestationInterpreterUrl(rawAttestation: String): String {
    requireSize(rawAttestation, ATTESTATION_LIMIT, "attestation response")
    return runCatching {
        val root = Json.parseToJsonElement(rawAttestation).jsonObject
        requireFieldCount(root)
        val challenge = root["bgChallenge"]?.jsonObject
            ?: throw PoTokenException("Attestation missing bgChallenge")
        requireFieldCount(challenge)
        attestationInterpreterUrl(challenge)
    }.getOrElse { err ->
        if (err is PoTokenException) throw err
        throw PoTokenException("Invalid BotGuard attestation response")
    }
}

private fun attestationInterpreterUrl(challenge: JsonObject): String {
    val interpreterUrlObj = challenge["interpreterUrl"]?.jsonObject
        ?: throw PoTokenException("Attestation missing interpreterUrl")
    requireFieldCount(interpreterUrlObj)
    val value = interpreterUrlObj["privateDoNotAccessOrElseTrustedResourceUrlWrappedValue"]
        ?.jsonPrimitive
        ?.content
        ?: throw PoTokenException("Attestation missing trusted interpreter URL")
    requireSize(value, 2048, "interpreter URL")
    return requireTrustedAttestationInterpreterUrl(value)
}

private fun requireTrustedAttestationInterpreterUrl(value: String): String {
    requireSize(value, 2048, "interpreter URL")
    val rawUrl = if (value.startsWith("//")) "https:$value" else value
    val uri = runCatching { URI(rawUrl) }.getOrElse {
        throw PoTokenException("Invalid interpreter URL")
    }
    val host = uri.host ?: throw PoTokenException("Interpreter URL missing host")
    val path = uri.rawPath ?: ""
    val trustedPath = path == "/botguard.js" ||
        (host == "www.google.com" && GOOGLE_INTERPRETER_PATH.matches(path))
    if (
        uri.scheme != "https" ||
        (uri.port != -1 && uri.port != 443) ||
        uri.userInfo != null ||
        host !in TRUSTED_INTERPRETER_HOSTS ||
        !trustedPath
    ) {
        throw PoTokenException("Untrusted BotGuard interpreter URL")
    }
    return uri.toASCIIString()
}

private fun parseAttestationChallengeData(
    rawAttestation: String,
    interpreterJavascript: String,
): String {
    requireSize(rawAttestation, ATTESTATION_LIMIT, "attestation response")
    requireSize(interpreterJavascript, INTERPRETER_LIMIT, "interpreter")
    return runCatching {
        val root = Json.parseToJsonElement(rawAttestation).jsonObject
        requireFieldCount(root)
        val challenge = root["bgChallenge"]?.jsonObject
            ?: throw PoTokenException("Attestation missing bgChallenge")
        requireFieldCount(challenge)
        val interpreterUrl = attestationInterpreterUrl(challenge)
        val result = JsonObject(
            mapOf(
                "interpreterJavascript" to JsonObject(
                    mapOf(
                        "privateDoNotAccessOrElseSafeScriptWrappedValue" to JsonPrimitive(interpreterJavascript),
                        "privateDoNotAccessOrElseTrustedResourceUrlWrappedValue" to JsonPrimitive(interpreterUrl),
                    ),
                ),
                "interpreterHash" to (challenge["interpreterHash"] ?: throw PoTokenException("Missing interpreterHash")),
                "program" to (challenge["program"] ?: throw PoTokenException("Missing program")),
                "globalName" to (challenge["globalName"] ?: throw PoTokenException("Missing globalName")),
            ),
        )
        Json.encodeToString(JsonObject.serializer(), result)
    }.getOrElse { err ->
        if (err is PoTokenException) throw err
        throw PoTokenException("Invalid BotGuard challenge data")
    }
}

private fun parseIntegrityTokenData(rawIntegrity: String): IntegrityTokenData {
    requireSize(rawIntegrity, INTEGRITY_LIMIT, "integrity response")
    return runCatching {
        val data = Json.parseToJsonElement(rawIntegrity).jsonArray
        if (data.size !in 2..3) throw PoTokenException("Invalid integrity array")
        val tokenJs = base64ToU8(data[0].jsonPrimitive.content)
        IntegrityTokenData(tokenJs, data[1].jsonPrimitive.long)
    }.getOrElse { err ->
        if (err is PoTokenException) throw err
        throw PoTokenException("Invalid BotGuard integrity response")
    }
}

private fun stringToU8(identifier: String): String {
    requireSize(identifier, IDENTIFIER_PARSE_LIMIT, "identifier")
    val bytes = identifier.encodeToByteArray()
    if (bytes.size > IDENTIFIER_PARSE_LIMIT) throw PoTokenException("identifier too large")
    return newUint8Array(bytes)
}

private fun u8ToBase64(poToken: String): String {
    requireSize(poToken, DECODED_LIMIT, "token byte list")
    val values = poToken.split(',')
    if (values.size > LIST_COUNT_LIMIT || values.any { it.isEmpty() || it.length > 3 }) {
        throw PoTokenException("Invalid BotGuard token byte list")
    }
    val bytes = ByteArray(values.size)
    values.forEachIndexed { idx, value ->
        val num = value.toIntOrNull() ?: throw PoTokenException("Invalid token byte")
        if (num !in 0..255) throw PoTokenException("Token byte out of range")
        bytes[idx] = num.toByte()
    }
    return Base64.encodeToString(bytes, Base64.URL_SAFE or Base64.NO_WRAP)
}

private fun base64ToU8(base64: String): String {
    requireSize(base64, DECODED_LIMIT, "integrity token")
    val normalized = base64.replace('+', '-').replace('/', '_').replace('.', '=')
    if (normalized.length % 4 == 1 || normalized.dropLastWhile { it == '=' }.contains('=')) {
        throw PoTokenException("Malformed BotGuard base64 payload")
    }
    val padded = normalized + "=".repeat((4 - normalized.length % 4) % 4)
    val bytes = runCatching {
        Base64.decode(padded, Base64.URL_SAFE)
    }.getOrElse {
        throw PoTokenException("Failed to decode BotGuard base64 payload")
    }
    if (bytes.size > DECODED_LIMIT) throw PoTokenException("Integrity token too large")
    return newUint8Array(bytes)
}

private fun newUint8Array(contents: ByteArray): String =
    "new Uint8Array([${contents.joinToString(",") { (it.toInt() and 0xff).toString() }}])"
