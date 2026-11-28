# JNI bridge — the entry symbols are looked up by name from Rust.
-keep class io.github.aryan007h.musicoonline.MusicoCore { *; }
# kotlinx-serialization DTOs mirror the Rust wire format.
-keepattributes *Annotation*, InnerClasses
-dontnote kotlinx.serialization.**
-keepclassmembers class io.github.aryan007h.musicoonline.** {
    *** Companion;
}
-keepclasseswithmembers class io.github.aryan007h.musicoonline.** {
    kotlinx.serialization.KSerializer serializer(...);
}

# JNI bridge & Android WebView BotGuard/V8 callbacks (looked up by name from Rust JNI and WebView JS).
-keep class io.github.aryan007h.musicoonline.core.MusicoCore { *; }
-keep class io.github.aryan007h.musicoonline.platform.AndroidYouTubeBridge { *; }
-keepclassmembers class io.github.aryan007h.musicoonline.platform.** {
    @android.webkit.JavascriptInterface <methods>;
}
