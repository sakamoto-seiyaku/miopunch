package org.miopunch.host;

import android.app.Instrumentation;
import android.app.NotificationManager;
import android.content.Context;
import android.content.Intent;
import android.os.Bundle;
import android.os.SystemClock;
import java.io.File;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.BooleanSupplier;
import org.json.JSONObject;

/** Real Android Service/notification/wake lock; the JNI bridge below is controlled. */
public final class HostServiceLifecycleProbe extends Instrumentation {
    private void require(boolean condition, String message) {
        if (!condition) throw new AssertionError(message);
    }

    private void await(BooleanSupplier ready, String message) {
        long deadline = SystemClock.elapsedRealtime() + 5000;
        while (!ready.getAsBoolean() && SystemClock.elapsedRealtime() < deadline) SystemClock.sleep(10);
        require(ready.getAsBoolean(), message);
    }

    private JSONObject state(HostService service) {
        try { return service.snapshot(); }
        catch (Exception failure) { throw new AssertionError(failure); }
    }

    private JSONObject journal() throws Exception {
        return new JSONObject(new String(Files.readAllBytes(
            new File(getTargetContext().getFilesDir(), "host-state.json").toPath()), StandardCharsets.UTF_8));
    }

    private boolean notification() {
        return getTargetContext().getSystemService(NotificationManager.class).getActiveNotifications().length != 0;
    }

    private HostService startService() throws Exception {
        require(!NativeHost.owner, "previous native owner was not released");
        getTargetContext().startForegroundService(new Intent(getTargetContext(), HostService.class).setAction(HostService.OPEN));
        await(() -> HostService.current != null, "Service did not start");
        HostService service = HostService.current;
        if (new File(getTargetContext().getFilesDir(), "node/node.key").isFile()) {
            await(() -> state(service).optBoolean("running"), "retained node did not reopen");
        } else {
            require(service.startNode(new JSONObject().put("action", "create"), null).getBoolean("ok"), "initial start failed");
        }
        require(state(service).getBoolean("wake_lock_held") && notification(), "foreground resources were not acquired");
        return service;
    }

    private void ended(HostService service, boolean failed) throws Exception {
        await(() -> HostService.current == null, "Service retained after native owner ended: " + state(service));
        require(!state(service).getBoolean("running") && !state(service).getBoolean("wake_lock_held"), "ended owner retained its wake lock");
        require(!notification(), "ended owner retained its foreground notification");
        JSONObject saved = journal();
        require("stopped".equals(saved.getString("state")), "terminal state was overwritten: " + saved);
        require(!saved.getBoolean("running") && !saved.getBoolean("wake_lock_held"), "terminal journal retained foreground ownership");
        if (failed) require(saved.optBoolean("shutdown_failed"), "stop failure was not retained in the terminal journal");
    }

    private void stopCases() throws Exception {
        HostService clean = startService();
        NativeHost.stopMode = "clean";
        clean.quit();
        ended(clean, false);
        System.out.println("HOST_LIFECYCLE clean_stop_reopen=true");

        for (String mode : new String[] {"released_error", "released_exception"}) {
            HostService service = startService();
            NativeHost.stopMode = mode;
            service.quit();
            ended(service, true);
            System.out.println("HOST_LIFECYCLE " + mode + "_releases_resources=true");
        }

        HostService retained = startService();
        NativeHost.stopMode = "retained_error";
        int before = NativeHost.stopCalls;
        retained.quit();
        await(() -> NativeHost.stopCalls > before && !state(retained).optBoolean("stopping"), "failed occupied stop was not retryable");
        require(HostService.current == retained && NativeHost.owner && state(retained).getBoolean("wake_lock_held") && notification(), "occupied owner lost foreground resources");
        NativeHost.stopMode = "clean";
        retained.quit();
        ended(retained, true);
        System.out.println("HOST_LIFECYCLE occupied_failure_retry=true");

        HostService unknown = startService();
        NativeHost.runningFails = true;
        NativeHost.stopMode = "released_error";
        int queried = NativeHost.runningCalls;
        unknown.quit();
        await(() -> NativeHost.runningCalls > queried && !state(unknown).optBoolean("stopping"), "unknown ownership was not retryable");
        require(HostService.current == unknown && state(unknown).getBoolean("wake_lock_held"), "unknown ownership was treated as ended");
        NativeHost.runningFails = false;
        NativeHost.stopMode = "clean";
        unknown.quit();
        ended(unknown, true);
        System.out.println("HOST_LIFECYCLE ownership_query_failure_retry=true");
    }

    private void concurrentStart() throws Exception {
        HostService service = startService();
        NativeHost.stopMode = "released_error";
        NativeHost.stopEntered = new CountDownLatch(1);
        NativeHost.stopResume = new CountDownLatch(1);
        service.quit();
        require(NativeHost.stopEntered.await(5, TimeUnit.SECONDS), "stop did not enter native bridge");
        AtomicReference<Throwable> failure = new AtomicReference<>();
        Thread starter = new Thread(() -> {
            try {
                service.startNode(new JSONObject().put("action", "open"), null);
                failure.set(new AssertionError("start was accepted by a stopping Service"));
            } catch (IllegalStateException expected) { }
            catch (Throwable unexpected) { failure.set(unexpected); }
        });
        starter.start();
        NativeHost.stopResume.countDown();
        starter.join(5000);
        require(!starter.isAlive() && failure.get() == null, "concurrent start did not settle: " + failure.get());
        NativeHost.stopEntered = null;
        NativeHost.stopResume = null;
        ended(service, true);
        System.out.println("HOST_LIFECYCLE concurrent_start_rejected_then_reopen=true");
    }

    private void replacementStart() throws Exception {
        HostService service = startService();
        NativeHost.replacementReleased = new CountDownLatch(1);
        NativeHost.replacementResume = new CountDownLatch(1);
        AtomicReference<Throwable> failure = new AtomicReference<>();
        Thread replacement = new Thread(() -> {
            try { service.request(new JSONObject().put("id", 1).put("op", "replacement_prepare")); }
            catch (Throwable unexpected) { failure.set(unexpected); }
        });
        replacement.start();
        require(NativeHost.replacementReleased.await(5, TimeUnit.SECONDS), "replacement did not release its owner");
        require(service.startNode(new JSONObject().put("action", "open"), null).getBoolean("ok"), "new owner did not start after replacement");
        NativeHost.replacementResume.countDown();
        replacement.join(5000);
        require(!replacement.isAlive() && failure.get() == null, "replacement did not settle: " + failure.get());
        require(HostService.current == service && NativeHost.owner && state(service).getBoolean("running") && state(service).getBoolean("wake_lock_held"), "old replacement stopped the new owner");
        NativeHost.replacementReleased = null;
        NativeHost.replacementResume = null;
        NativeHost.stopMode = "clean";
        service.quit();
        ended(service, false);
        System.out.println("HOST_LIFECYCLE replacement_preserves_concurrent_new_owner=true");
    }

    @Override public void onCreate(Bundle arguments) { super.onCreate(arguments); start(); }
    @Override public void onStart() {
        Bundle result = new Bundle();
        int code = 1;
        try {
            getUiAutomation().adoptShellPermissionIdentity("android.permission.START_FOREGROUND_SERVICES_FROM_BACKGROUND");
            stopCases();
            concurrentStart();
            replacementStart();
            HostService finalReopen = startService();
            NativeHost.stopMode = "clean";
            finalReopen.quit();
            ended(finalReopen, false);
            result.putString("status", "owned_service_lifecycle_passed");
            code = 0;
        } catch (Throwable failure) {
            result.putString("failure", failure.toString());
        } finally {
            if (NativeHost.stopResume != null) NativeHost.stopResume.countDown();
            if (NativeHost.replacementResume != null) NativeHost.replacementResume.countDown();
            NativeHost.stopMode = "clean";
            NativeHost.runningFails = false;
            HostService service = HostService.current;
            if (service != null) service.quit();
            getUiAutomation().dropShellPermissionIdentity();
        }
        finish(code, result);
    }
}

/** Test-only bridge: no JNI library, network node, credentials or business data. */
final class NativeHost {
    static volatile boolean owner, runningFails;
    static volatile String stopMode = "clean";
    static volatile int stopCalls, runningCalls;
    static volatile CountDownLatch stopEntered, stopResume, replacementReleased, replacementResume;
    public static String initialize(Context context) { return "{\"ok\":true}"; }
    public static synchronized String start(String directory, String mode, String resources) throws Exception {
        if (owner) return "{\"ok\":false}";
        File node = new File(directory);
        node.mkdirs();
        Files.write(new File(node, "node.key").toPath(), "test-bridge-owner".getBytes(StandardCharsets.UTF_8));
        owner = true;
        return "{\"ok\":true}";
    }
    public static String request(String input) throws Exception {
        JSONObject request = new JSONObject(input);
        if ("replacement_prepare".equals(request.optString("op"))) {
            owner = false;
            replacementReleased.countDown();
            if (!replacementResume.await(5, TimeUnit.SECONDS)) throw new IllegalStateException("replacement fixture deadline");
            return "{\"id\":1,\"ok\":false,\"error\":\"operation_failed\",\"host_session_ended\":true}";
        }
        return "{\"ok\":true,\"result\":{\"controlled_bridge\":true}}";
    }
    public static String stop() throws Exception {
        stopCalls++;
        if (stopEntered != null) {
            stopEntered.countDown();
            if (!stopResume.await(5, TimeUnit.SECONDS)) throw new IllegalStateException("stop fixture deadline");
        }
        if ("retained_error".equals(stopMode)) return "{\"ok\":false}";
        owner = false;
        if ("released_exception".equals(stopMode)) throw new IllegalStateException("controlled stop completion failure");
        return "released_error".equals(stopMode) ? "{\"ok\":false}" : "{\"ok\":true}";
    }
    static String running() {
        runningCalls++;
        return runningFails ? "{\"ok\":false,\"error\":\"host_operation_failed\"}" : "{\"running\":" + owner + "}";
    }
    public static void clipboardFocus(long window, boolean focused) { }
}
