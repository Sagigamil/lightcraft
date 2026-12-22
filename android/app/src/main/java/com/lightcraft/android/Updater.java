package com.lightcraft.android;

import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.PackageInstaller;
import android.os.Build;
import android.widget.Toast;

import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;

/**
 * One-tap update from the LAN build server: reads update.json, compares the APK it names with the
 * installed one (SHA-256), downloads it to the cache and hands it to the system installer, which
 * asks the user to confirm. The new APK must be signed with the same key to install in place; with
 * a different key Android refuses and keeps the installed app.
 */
final class Updater {
    /** Where the release build and its update.json are served on the home network. */
    static final String BASE = "http://192.168.1.241:8123/";
    private static final String ACTION_RESULT = "com.lightcraft.android.UPDATE_RESULT";
    private static volatile boolean running = false;

    private Updater() {}

    static void register(MainActivity activity) {
        IntentFilter filter = new IntentFilter(ACTION_RESULT);
        if (Build.VERSION.SDK_INT >= 33) activity.registerReceiver(result, filter, Context.RECEIVER_NOT_EXPORTED);
        else activity.registerReceiver(result, filter);
    }

    /** Ask the server for the current APK and, when it differs from this one, install it. */
    static void start(MainActivity activity) {
        if (running) {
            Toast.makeText(activity, "Update check is already running", Toast.LENGTH_SHORT).show();
            return;
        }
        running = true;
        new Thread(() -> {
            try {
                File apk = new File(activity.getApplicationInfo().sourceDir);
                String local = sha256(apk);
                JSONObject info = new JSONObject(get(BASE + "update.json"));
                String remote = info.optString("sha256", "");
                if (remote.isEmpty() || remote.equalsIgnoreCase(local)) {
                    toast(activity, "LightCraft is up to date");
                    return;
                }
                toast(activity, "Downloading LightCraft " + info.optString("built", "update") + "…");
                File out = new File(activity.getCacheDir(), "update.apk");
                download(BASE + "Lightcraft-MobileSAM.apk", out);
                if (!sha256(out).equalsIgnoreCase(remote)) {
                    out.delete();
                    toast(activity, "Update download was incomplete — try again");
                    return;
                }
                install(activity, out);
            } catch (Exception e) {
                toast(activity, "Update check failed: " + e);
            } finally {
                running = false;
            }
        }, "lc-update").start();
    }

    private static void toast(MainActivity activity, String text) {
        activity.runOnUiThread(() -> Toast.makeText(activity, text, Toast.LENGTH_LONG).show());
    }

    private static String get(String url) throws Exception {
        HttpURLConnection c = (HttpURLConnection) new URL(url).openConnection();
        c.setConnectTimeout(8000);
        c.setReadTimeout(15000);
        c.setUseCaches(false);
        try (InputStream in = c.getInputStream()) {
            ByteArrayOutputStream buf = new ByteArrayOutputStream();
            byte[] b = new byte[8192];
            int n;
            while ((n = in.read(b)) > 0) buf.write(b, 0, n);
            return new String(buf.toByteArray(), StandardCharsets.UTF_8);
        } finally {
            c.disconnect();
        }
    }

    private static void download(String url, File file) throws Exception {
        HttpURLConnection c = (HttpURLConnection) new URL(url).openConnection();
        c.setConnectTimeout(8000);
        c.setReadTimeout(30000);
        c.setUseCaches(false);
        try (InputStream in = c.getInputStream(); OutputStream out = new FileOutputStream(file)) {
            c.setInstanceFollowRedirects(true);
            byte[] b = new byte[1 << 16];
            int n;
            while ((n = in.read(b)) > 0) out.write(b, 0, n);
        } finally {
            c.disconnect();
        }
    }

    private static String sha256(File file) throws Exception {
        MessageDigest md = MessageDigest.getInstance("SHA-256");
        try (InputStream in = new FileInputStream(file)) {
            byte[] b = new byte[1 << 16];
            int n;
            while ((n = in.read(b)) > 0) md.update(b, 0, n);
        }
        StringBuilder hex = new StringBuilder();
        for (byte x : md.digest()) hex.append(String.format("%02x", x));
        return hex.toString();
    }

    private static void install(MainActivity activity, File file) throws Exception {
        PackageInstaller pi = activity.getPackageManager().getPackageInstaller();
        PackageInstaller.SessionParams sp = new PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL);
        sp.setSize(file.length());
        int id = pi.createSession(sp);
        try (PackageInstaller.Session session = pi.openSession(id); InputStream in = new FileInputStream(file)) {
            try (OutputStream out = session.openWrite("base.apk", 0, file.length())) {
                byte[] b = new byte[1 << 16];
                int n;
                while ((n = in.read(b)) > 0) out.write(b, 0, n);
                session.fsync(out);
            }
            Intent intent = new Intent(ACTION_RESULT).setPackage(activity.getPackageName());
            PendingIntent pending = PendingIntent.getBroadcast(activity, id, intent, PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_MUTABLE);
            session.commit(pending.getIntentSender());
        }
    }

    private static final BroadcastReceiver result = new BroadcastReceiver() {
        @Override public void onReceive(Context context, Intent intent) {
            int status = intent.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE);
            if (status == PackageInstaller.STATUS_PENDING_USER_ACTION) {
                @SuppressWarnings("deprecation")
                Intent confirm = intent.getParcelableExtra(Intent.EXTRA_INTENT);
                if (confirm != null) {
                    confirm.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                    context.startActivity(confirm);
                }
            } else if (status == PackageInstaller.STATUS_SUCCESS) {
                Toast.makeText(context, "LightCraft updated", Toast.LENGTH_LONG).show();
            } else {
                String msg = intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE);
                Toast.makeText(context, "Update not installed: " + (msg == null ? "status " + status : msg), Toast.LENGTH_LONG).show();
            }
        }
    };
}
