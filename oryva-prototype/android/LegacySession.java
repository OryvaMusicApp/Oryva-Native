package app.oryva;

import android.app.Application;
import android.os.Handler;
import android.os.Looper;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import java.io.File;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import org.json.JSONArray;
import org.json.JSONObject;

/** Read the 1.8.21 Capacitor origin once, without loading the old application. */
final class LegacySession {
    static byte[] read(Application app) throws Exception {
        if (!new File(app.getApplicationInfo().dataDir, "app_webview").isDirectory()) return null;
        if (Looper.myLooper() == Looper.getMainLooper()) throw new IllegalStateException();
        CompletableFuture<String> result = new CompletableFuture<>();
        Handler main = new Handler(Looper.getMainLooper());
        main.post(() -> {
            if (result.isDone()) return;
            try {
                WebView view = new WebView(app);
                result.whenComplete((data, error) -> main.post(view::destroy));
                view.getSettings().setBlockNetworkLoads(true);
                view.getSettings().setAllowFileAccess(false);
                view.getSettings().setAllowContentAccess(false);
                view.getSettings().setDomStorageEnabled(true);
                view.getSettings().setJavaScriptEnabled(true);
                view.setWebViewClient(new WebViewClient() {
                    @Override public void onPageFinished(WebView page, String url) {
                        if (!result.isDone() && "https://localhost/".equals(url)) {
                            page.evaluateJavascript("location.origin === 'https://localhost' && " +
                                "[localStorage.getItem('liner_auth_session')," +
                                "localStorage.getItem('liner_player_session_v2')]", result::complete);
                        }
                    }
                });
                view.loadDataWithBaseURL("https://localhost/", "<!doctype html>", "text/html", "UTF-8", null);
            } catch (RuntimeException error) {
                result.completeExceptionally(error);
            }
        });
        String raw;
        try {
            raw = result.get(10, TimeUnit.SECONDS);
        } finally {
            result.cancel(false);
        }
        JSONArray values = new JSONArray(raw);
        if (values.length() != 2) throw new IllegalStateException();
        if (values.isNull(0)) return null;
        JSONObject auth = new JSONObject(values.getString(0));
        String backend = auth.optString("authBackend", "liner");
        String id = auth.getJSONObject("user").getString("id");
        if (!("liner".equals(backend) || "hyprr".equals(backend)) || id.isEmpty()
                || auth.optString("accessToken").isEmpty() || auth.optString("refreshToken").isEmpty())
            throw new IllegalArgumentException();
        JSONObject tokens = new JSONObject(auth, new String[]{
            "accessToken", "refreshToken", "accessTokenExpiresAt", "expiresAt"});
        JSONObject session = new JSONObject().put("backend", backend).put("tokens", tokens);
        if (!values.isNull(1)) session.put("legacy_player",
            new JSONArray().put(backend + ":" + id).put(values.getString(1)));
        return session.toString().getBytes(StandardCharsets.UTF_8);
    }
}
