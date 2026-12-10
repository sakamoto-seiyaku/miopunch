package org.miopunch.host;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.os.Binder;
import android.os.Build;
import android.os.IBinder;
import android.os.PowerManager;
import android.util.Log;
import java.io.File;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.UUID;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;
import org.json.JSONObject;

/** Foreground ownership belongs to the Service; Activities only attach. */
public final class HostService extends Service {
    public static final String OPEN = "org.miopunch.host.OPEN";
    public static final String QUIT = "org.miopunch.host.QUIT";
    private static final String CHANNEL = "miopunch-node";
    private static final String TAG = "MioCubeHost";
    private static final Object NATIVE_LOCK = new Object();
    private static final Object STATE_FILE_LOCK = new Object();
    private static final AtomicLong NEXT_GENERATION = new AtomicLong();
    private static final AtomicLong ACTIVE_GENERATION = new AtomicLong();
    private static long ownedNodeGeneration;
    public static volatile HostService current;
    public final String generation = UUID.randomUUID().toString();
    private final long serviceGeneration = NEXT_GENERATION.incrementAndGet();
    private final AtomicBoolean stopping = new AtomicBoolean();
    private final AtomicBoolean autoOpenQueued = new AtomicBoolean();
    private final ThreadPoolExecutor workers = new ThreadPoolExecutor(
        2, 2, 0, TimeUnit.MILLISECONDS, new ArrayBlockingQueue<Runnable>(16));
    private final Binder binder = new Binder();
    private PowerManager.WakeLock wakeLock;
    private volatile boolean running;
    private volatile boolean shutdownFailed;

    @Override public void onCreate() {
        super.onCreate();
        ACTIVE_GENERATION.set(serviceGeneration);
        current = this;
        NotificationManager manager = getSystemService(NotificationManager.class);
        manager.createNotificationChannel(new NotificationChannel(CHANNEL, "Device connection", NotificationManager.IMPORTANCE_LOW));
        Intent open = new Intent(this, VerificationActivity.class);
        Intent quit = new Intent(this, HostService.class).setAction(QUIT);
        Notification notification = new Notification.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_notify_sync)
            .setContentTitle("miopunch device connection")
            .setContentText("The node stays active when its window is closed")
            .setOngoing(true)
            .setContentIntent(PendingIntent.getActivity(this, 1, open, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT))
            .addAction(new Notification.Action.Builder(null, "Quit", PendingIntent.getService(this, 2, quit, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT)).build())
            .build();
        if (Build.VERSION.SDK_INT >= 29) startForeground(121, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE);
        else startForeground(121, notification);
        wakeLock = getSystemService(PowerManager.class).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "miopunch:node");
        wakeLock.setReferenceCounted(false);
    }

    @Override public int onStartCommand(Intent intent, int flags, int id) {
        if (intent != null && QUIT.equals(intent.getAction())) { quit(); return START_NOT_STICKY; }
        if (stopping.get() || !isActiveGeneration()) return START_NOT_STICKY;
        if (!autoOpenQueued.compareAndSet(false, true)) return START_STICKY;
        try {
            workers.execute(() -> {
                autoOpenQueued.set(false);
                if (stopping.get() || !isActiveGeneration()) return;
                try {
                    JSONObject initialized = new JSONObject(NativeHost.initialize(getApplicationContext()));
                    if (!initialized.optBoolean("ok")) throw new IllegalStateException("initialization failed");
                    synchronized (NATIVE_LOCK) {
                        if (!stopping.get() && isActiveGeneration() && !running && new File(getFilesDir(), "node/node.key").isFile()) {
                            JSONObject started = startNode(new JSONObject().put("action", "open"), null);
                            if (!started.optBoolean("ok")) {
                                Log.w(TAG, "Auto-open failed: " + started.optString("error", "start_failed"));
                                if (!stopping.get() && isActiveGeneration()) writeState("startup_failed");
                            }
                        }
                    }
                } catch (Exception failure) {
                    Log.w(TAG, "Startup worker failed: " + failure.getClass().getSimpleName());
                    if (!stopping.get() && isActiveGeneration()) writeState("startup_failed");
                }
            });
        } catch (RejectedExecutionException rejected) {
            autoOpenQueued.set(false);
            if (stopping.get() || workers.isShutdown() || !isActiveGeneration()) return START_NOT_STICKY;
            Log.w(TAG, "Worker pool saturated; skipping duplicate startup command");
            return START_STICKY;
        }
        return START_STICKY;
    }

    /** The app's trusted command adapter uses these same methods in any Activity. */
    public JSONObject startNode(JSONObject mode, JSONObject resources) throws Exception {
        synchronized (NATIVE_LOCK) {
            if (stopping.get() || !isActiveGeneration()) throw new IllegalStateException("host is stopping");
            JSONObject initialized = new JSONObject(NativeHost.initialize(getApplicationContext()));
            if (!initialized.optBoolean("ok")) return initialized;
            if (ownedNodeGeneration != 0 && ownedNodeGeneration != serviceGeneration) {
                boolean staleStopped = false;
                try { staleStopped = new JSONObject(NativeHost.stop()).optBoolean("ok"); }
                catch (Exception failure) { /* rechecked below without secret input */ }
                if (!staleStopped) {
                    try { staleStopped = !new JSONObject(NativeHost.running()).getBoolean("running"); }
                    catch (Exception unknown) { /* treat stale session as still active */ }
                }
                if (!staleStopped) {
                    Log.w(TAG, "Failed to stop superseded native node owned by generation " + ownedNodeGeneration);
                    return new JSONObject().put("ok", false).put("error", "previous_generation_stop_failed");
                }
                ownedNodeGeneration = 0;
            }
            JSONObject result = new JSONObject(NativeHost.start(new File(getFilesDir(), "node").getAbsolutePath(), mode.toString(), resources == null ? "null" : resources.toString()));
            if (result.optBoolean("ok")) {
                ownedNodeGeneration = serviceGeneration;
                running = true;
                if (wakeLock != null && !wakeLock.isHeld()) wakeLock.acquire();
                writeState("running");
            } else if (ownedNodeGeneration != serviceGeneration) {
                running = false;
                if (wakeLock != null && wakeLock.isHeld()) wakeLock.release();
            }
            return result;
        }
    }

    public JSONObject request(JSONObject input) throws Exception {
        if (stopping.get() || !isActiveGeneration()) throw new IllegalStateException("host is stopping");
        if ("stop".equals(input.optString("op"))) throw new IllegalArgumentException("use the Service quit operation");
        JSONObject result = new JSONObject(NativeHost.request(input.toString()));
        if (Boolean.TRUE.equals(result.remove("host_session_ended"))) {
            synchronized (NATIVE_LOCK) {
                // A start may have completed after replacement released the SDK.
                if (ownedNodeGeneration == serviceGeneration
                    && !workers.isShutdown()
                    && !new JSONObject(NativeHost.running()).getBoolean("running")) {
                    ownedNodeGeneration = 0;
                    stopping.set(true);
                    finishStopped(isActiveGeneration());
                }
            }
        }
        return result;
    }

    public JSONObject snapshot() throws Exception {
        JSONObject value = new JSONObject().put("service_generation", generation).put("running", running)
            .put("stopping", stopping.get()).put("wake_lock_held", wakeLock != null && wakeLock.isHeld())
            .put("shutdown_failed", shutdownFailed)
            .put("restore_after_reboot", getSharedPreferences("host", MODE_PRIVATE).getBoolean("restore_after_reboot", true))
            .put("pid", android.os.Process.myPid()).put("boot_elapsed_ms", android.os.SystemClock.elapsedRealtime());
        if (running && isActiveGeneration()) {
            // The boot Service has no Activity or test mailbox. Its private
            // journal records current public node/address observations so a
            // real peer can verify restoration before any window is opened.
            JSONObject status = new JSONObject(NativeHost.request("{\"id\":0,\"op\":\"status\"}"));
            JSONObject address = new JSONObject(NativeHost.request("{\"id\":0,\"op\":\"address\"}"));
            if (status.optBoolean("ok")) value.put("node", status.get("result"));
            if (address.optBoolean("ok")) value.put("address", address.get("result"));
        }
        return value;
    }

    public void quit() {
        if (!stopping.compareAndSet(false, true)) return;
        final long stopGeneration = serviceGeneration;
        // Stop is independent of the bounded normal command workers, so a held
        // command cannot prevent the native owner from cancelling its work.
        new Thread(() -> {
            synchronized (NATIVE_LOCK) {
                if (workers.isShutdown()) return;
                if (ownedNodeGeneration == stopGeneration) {
                    boolean closed = false;
                    try { closed = new JSONObject(NativeHost.stop()).optBoolean("ok"); }
                    catch (Exception failure) { /* recorded below without secret input */ }
                    if (!closed) {
                        shutdownFailed = true;
                        Log.w(TAG, "Native stop failed; rechecking session ownership");
                        try { closed = !new JSONObject(NativeHost.running()).getBoolean("running"); }
                        catch (Exception unknown) { /* keep ownership until a later quit can confirm it */ }
                        if (!closed) {
                            if (isActiveGeneration()) {
                                stopping.set(false);
                                writeState("shutdown_failed");
                            } else {
                                Log.w(TAG, "Superseded service generation " + stopGeneration + " could not stop native node");
                                finishStopped(false);
                            }
                            return;
                        }
                    }
                    ownedNodeGeneration = 0;
                } else if (ownedNodeGeneration != 0) {
                    Log.i(TAG, "Skipping native stop for superseded generation " + stopGeneration
                        + " (owner=" + ownedNodeGeneration + ")");
                }
                finishStopped(isActiveGeneration());
            }
        }, "miopunch-stop").start();
    }

    private void finishStopped(boolean updateSharedState) {
        running = false;
        if (wakeLock != null && wakeLock.isHeld()) wakeLock.release();
        if (updateSharedState && isActiveGeneration()) writeState("stopped");
        workers.shutdown();
        stopForeground(STOP_FOREGROUND_REMOVE);
        stopSelf();
    }

    private void writeState(String state) {
        synchronized (STATE_FILE_LOCK) {
            if (!isActiveGeneration()) return;
            File temporary = new File(getFilesDir(), "host-state-" + serviceGeneration + ".pending");
            try {
                JSONObject value = snapshot().put("state", state);
                Files.write(temporary.toPath(), value.toString().getBytes(StandardCharsets.UTF_8));
                if (!isActiveGeneration()) {
                    Files.deleteIfExists(temporary.toPath());
                    return;
                }
                Files.move(temporary.toPath(), new File(getFilesDir(), "host-state.json").toPath(), java.nio.file.StandardCopyOption.REPLACE_EXISTING);
            } catch (Exception ignored) {
                try { Files.deleteIfExists(temporary.toPath()); } catch (Exception cleanupIgnored) { /* best effort */ }
                /* operational status only; never a saved-node claim */
            }
        }
    }

    private boolean isActiveGeneration() {
        return ACTIVE_GENERATION.get() == serviceGeneration;
    }

    @Override public IBinder onBind(Intent intent) { return binder; }
    @Override public void onDestroy() {
        if (current == this) current = null;
        if (!stopping.get()) quit();
        super.onDestroy();
    }
}
