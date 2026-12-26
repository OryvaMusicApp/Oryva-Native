package app.oryva;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.graphics.Color;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.view.ViewGroup;
import android.webkit.CookieManager;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import java.lang.ref.WeakReference;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;

// In-app Spotify sign-in, the Android counterpart of Electron's login window:
// a WebView on accounts.spotify.com hands back only the `sp_dc` cookie. Oryva
// itself then requests the web player token and the Web API from Rust, so no
// OAuth application (and no per-app account allowlist) is involved.
public final class SpotifyLogin extends Activity {
    private static final String LOGIN =
        "https://accounts.spotify.com/login?continue=https%3A%2F%2Fopen.spotify.com%2F";
    private static final String WEB = "https://open.spotify.com/";
    private static final String ACCOUNTS = "https://accounts.spotify.com/";
    private static volatile CompletableFuture<String> pending;
    private static volatile WeakReference<SpotifyLogin> shown = new WeakReference<>(null);
    private WebView web;
    private boolean done;

    // Called on a Rust worker thread; waits while the user signs in.
    static String signIn(Context host) throws Exception {
        final CompletableFuture<String> result = new CompletableFuture<>();
        pending = result;
        new Handler(Looper.getMainLooper()).post(() -> {
            try {
                host.startActivity(new Intent(host, SpotifyLogin.class)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
            } catch (RuntimeException error) {
                result.completeExceptionally(error);
            }
        });
        try {
            return result.get(10, TimeUnit.MINUTES);
        } catch (java.util.concurrent.TimeoutException expired) {
            cancel();
            throw expired;
        } finally {
            if (pending == result) pending = null;
        }
    }

    static void cancel() {
        CompletableFuture<String> result = pending;
        pending = null;
        if (result != null) result.complete(null);
        final SpotifyLogin activity = shown.get();
        if (activity != null) activity.runOnUiThread(activity::finish);
    }

    static void clear() {
        clearCookies();
    }

    // Expire only Spotify cookies, as Electron's Android login plugin does.
    // The next sign-in also starts clean, so switching Oryva accounts cannot
    // reuse the previous owner's Spotify session.
    private static void clearCookies() {
        CookieManager cookies = CookieManager.getInstance();
        for (String url : new String[] {"https://open.spotify.com", "https://accounts.spotify.com", "https://www.spotify.com"}) {
            String header = cookies.getCookie(url);
            if (header == null) continue;
            for (String part : header.split(";")) {
                String name = part.split("=")[0].trim();
                if (name.isEmpty()) continue;
                cookies.setCookie(url, name + "=; Max-Age=0; Path=/; Domain=.spotify.com");
                cookies.setCookie(url, name + "=; Max-Age=0; Path=/");
            }
        }
        cookies.flush();
    }

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        shown = new WeakReference<>(this);
        web = new WebView(this);
        web.setBackgroundColor(Color.parseColor("#121212"));
        WebSettings settings = web.getSettings();
        settings.setJavaScriptEnabled(true);
        settings.setDomStorageEnabled(true);
        web.setWebViewClient(new WebViewClient() {
            @Override public void onPageFinished(WebView view, String url) {
                check();
            }
        });
        CookieManager cookies = CookieManager.getInstance();
        cookies.setAcceptCookie(true);
        cookies.setAcceptThirdPartyCookies(web, true);
        setContentView(web, new ViewGroup.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        clearCookies();
        web.loadUrl(LOGIN);
    }

    private void check() {
        if (done) return;
        String cookie = cookie(WEB);
        if (cookie == null) cookie = cookie(ACCOUNTS);
        if (cookie != null) complete(cookie);
    }

    private static String cookie(String url) {
        String header = CookieManager.getInstance().getCookie(url);
        if (header == null) return null;
        for (String part : header.split(";")) {
            String entry = part.trim();
            if (entry.startsWith("sp_dc=") && entry.length() > 6) return header;
        }
        return null;
    }

    private void complete(String cookie) {
        if (done) return;
        done = true;
        CookieManager.getInstance().flush();
        CompletableFuture<String> result = pending;
        pending = null;
        if (result != null) result.complete(cookie);
        finish();
    }

    @Override public void onBackPressed() {
        check();
        complete(null);
    }

    @Override protected void onDestroy() {
        if (shown.get() == this) shown = new WeakReference<>(null);
        // Match Electron's plugin: dismissing the WebView still returns a
        // session cookie stored by the final page.
        String cookie = cookie(WEB);
        if (cookie == null) cookie = cookie(ACCOUNTS);
        WebView view = web;
        web = null;
        if (view != null) view.destroy();
        complete(cookie);
        super.onDestroy();
    }
}
