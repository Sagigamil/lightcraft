package com.lightcraft.android;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.net.wifi.WifiManager;
import android.os.Build;
import android.os.IBinder;
import android.os.PowerManager;

/**
 * Keeps a destination sync alive while the screen is locked or the app is in the background.
 *
 * It is a dataSync foreground service holding a partial wake lock and a high-performance Wi-Fi
 * lock. The Rust worker owns the transfer; this service only gives the process a foreground
 * lifetime and shows progress. It never starts work on its own (START_NOT_STICKY).
 */
public final class SyncService extends Service {
    static final String CHANNEL = "lightcraft-sync";
    static final int NOTIFICATION_ID = 0x5101;
    private static final long MAX_LOCK_MS = 6L * 60L * 60L * 1000L;
    private static final java.util.concurrent.atomic.AtomicInteger ACTIVE = new java.util.concurrent.atomic.AtomicInteger();
    private static volatile SyncService INSTANCE;
    private static final java.util.concurrent.atomic.AtomicBoolean PAUSED = new java.util.concurrent.atomic.AtomicBoolean();

    /** Start (or keep) the service for one album job; multiple jobs share one service/locks. */
    static synchronized void start(Context context, String title, long total) {
        ACTIVE.incrementAndGet();
        Intent intent = new Intent(context, SyncService.class)
            .putExtra("title", title)
            .putExtra("total", total);
        try {
            context.startForegroundService(intent);
        } catch (RuntimeException e) {
            ACTIVE.decrementAndGet();
            throw e;
        }
    }

    /** Finish one album job; the locks/service go away with the last one. */
    static synchronized void finish(Context context) {
        int left = ACTIVE.decrementAndGet();
        if (left <= 0) {
            ACTIVE.set(0);
            context.stopService(new Intent(context, SyncService.class));
        }
    }

    /**
     * Release the wake/Wi-Fi locks while paused (the foreground service keeps the process alive),
     * and reacquire them on resume.
     */
    static void setPaused(boolean paused) {
        PAUSED.set(paused);
        SyncService service = INSTANCE;
        if (service == null) return;
        if (paused) service.releaseLocks();
        else service.acquireLocks();
    }

    private PowerManager.WakeLock wakeLock;
    private WifiManager.WifiLock wifiLock;
    private String title = "Syncing";
    private long completed = 0;
    private long total = 0;
    private double speed = 0;
    /** Re-acquires the wake lock on a timer: the system can drop it (timeout, doze) while the
     *  Rust worker keeps running, and the sync must not lose the CPU mid-album. */
    private final android.os.Handler keepalive = new android.os.Handler(android.os.Looper.getMainLooper());
    private final Runnable keepaliveTick = new Runnable() {
        @Override public void run() {
            if (ACTIVE.get() > 0) {
                if (!PAUSED.get()) acquireLocks();
                keepalive.postDelayed(this, 5L * 60L * 1000L);
            }
        }
    };

    @Override public void onCreate() {
        super.onCreate();
        INSTANCE = this;
        acquireLocks();
        keepalive.postDelayed(keepaliveTick, 5L * 60L * 1000L);
    }

    private void acquireLocks() {
        if (PAUSED.get()) return;
        if (wakeLock == null) {
            PowerManager power = (PowerManager) getSystemService(POWER_SERVICE);
            if (power != null) {
                wakeLock = power.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "LightCraft:Sync");
                wakeLock.setReferenceCounted(false);
            }
        }
        if (wakeLock != null && !wakeLock.isHeld()) wakeLock.acquire(MAX_LOCK_MS);
        if (wifiLock == null) {
            WifiManager wifi = (WifiManager) getApplicationContext().getSystemService(WIFI_SERVICE);
            if (wifi != null) {
                wifiLock = wifi.createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "LightCraft:Sync");
                wifiLock.setReferenceCounted(false);
            }
        }
        if (wifiLock != null && !wifiLock.isHeld()) wifiLock.acquire();
    }

    private void releaseLocks() {
        if (wakeLock != null && wakeLock.isHeld()) wakeLock.release();
        if (wifiLock != null && wifiLock.isHeld()) wifiLock.release();
    }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null) {
            title = intent.getStringExtra("title");
            if (title == null || title.isEmpty()) title = "Syncing";
            total = intent.getLongExtra("total", 0);
        }
        startForegroundCompat(build(this, title, completed, total, speed));
        if (PAUSED.get()) releaseLocks();
        else acquireLocks();
        return START_NOT_STICKY;
    }

    /** Update the ongoing notification without touching the service lifetime. */
    static void update(Context context, String title, long completed, long total, double speed) {
        // The partial wake lock is acquired with a timeout; a long album outlives it, so refresh it
        // with the progress updates (the CPU must not sleep in the middle of a sync).
        SyncService service = INSTANCE;
        if (service != null && !PAUSED.get()) service.acquireLocks();
        NotificationManager manager = (NotificationManager) context.getSystemService(NOTIFICATION_SERVICE);
        if (manager == null) return;
        manager.notify(NOTIFICATION_ID, build(context, title, completed, total, speed));
    }

    private void startForegroundCompat(Notification notification) {
        if (Build.VERSION.SDK_INT >= 29) {
            startForeground(NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC);
        } else {
            startForeground(NOTIFICATION_ID, notification);
        }
    }

    private static Notification build(Context context, String title, long completed, long total, double speed) {
        NotificationManager manager = (NotificationManager) context.getSystemService(NOTIFICATION_SERVICE);
        if (manager != null && Build.VERSION.SDK_INT >= 26) {
            NotificationChannel channel = new NotificationChannel(CHANNEL, "Album sync", NotificationManager.IMPORTANCE_LOW);
            channel.setDescription("Uploading albums to the destination");
            channel.setShowBadge(false);
            manager.createNotificationChannel(channel);
        }
        Intent open = new Intent(context, MainActivity.class).setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP);
        PendingIntent content = PendingIntent.getActivity(context, 0, open, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        Notification.Builder builder = Build.VERSION.SDK_INT >= 26 ? new Notification.Builder(context, CHANNEL) : new Notification.Builder(context);
        builder.setSmallIcon(android.R.drawable.stat_sys_upload)
            .setContentTitle(title)
            .setContentText(bytes(completed) + " / " + bytes(total) + " · " + rate(speed) + albums())
            .setContentIntent(content)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setShowWhen(false)
            .setCategory(Notification.CATEGORY_PROGRESS);
        if (total > 0) {
            int permille = (int) Math.min(1000L, completed * 1000L / total);
            builder.setProgress(1000, permille, false);
        } else {
            builder.setProgress(0, 0, true);
        }
        if (Build.VERSION.SDK_INT >= 31) builder.setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE);
        return builder.build();
    }

    private static String albums() {
        int active = ACTIVE.get();
        return active > 1 ? " · " + active + " albums" : "";
    }

    private static String bytes(long value) {
        if (value >= 1L << 30) return String.format(java.util.Locale.US, "%.1f GB", value / (double) (1L << 30));
        if (value >= 1L << 20) return String.format(java.util.Locale.US, "%.1f MB", value / (double) (1L << 20));
        if (value >= 1L << 10) return String.format(java.util.Locale.US, "%.0f KB", value / (double) (1L << 10));
        return value + " B";
    }

    private static String rate(double bytesPerSecond) {
        if (bytesPerSecond >= 1_000_000.0) return String.format(java.util.Locale.US, "%.1f MB/s", bytesPerSecond / 1_000_000.0);
        if (bytesPerSecond >= 1_000.0) return String.format(java.util.Locale.US, "%.0f KB/s", bytesPerSecond / 1_000.0);
        return "0 KB/s";
    }

    @Override public void onDestroy() {
        keepalive.removeCallbacks(keepaliveTick);
        releaseLocks();
        INSTANCE = null;
        super.onDestroy();
    }

    @Override public IBinder onBind(Intent intent) {
        return null;
    }
}
