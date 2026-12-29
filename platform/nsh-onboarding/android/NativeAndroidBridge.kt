package org.miocube.onboarding

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.view.View
import com.longbridge.nsh.NshView
import java.lang.ref.WeakReference
import java.nio.ByteBuffer
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executors
import java.util.concurrent.FutureTask
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import java.util.concurrent.atomic.AtomicBoolean
import org.json.JSONObject

object NativeAndroidBridge {
    private val initLock = Any()
    private var libraryLoaded = false
    @Volatile private var appContext: Context? = null
    private val main = Handler(Looper.getMainLooper())
    private val workbenches = mutableSetOf<MioCubeAppActivity>()
    private var activeActivity = WeakReference<Activity>(null)
    private var resumed = WeakReference<Activity>(null)
    private var latestClipboardGeneration = 0L
    internal var clipboardSessionGeneration = 0L
        private set
    @Volatile internal var latestDarkBars: Boolean? = null
        private set

    internal fun loadLibrary() = synchronized(initLock) {
        if (!libraryLoaded) {
            System.loadLibrary("nsh")
            libraryLoaded = true
        }
    }

    fun initAppContext(context: Context) {
        if (appContext != null) return
        val app = context.applicationContext
        loadLibrary()
        synchronized(initLock) {
            if (appContext == null) {
                nativeInitAppContext(app, app.filesDir.absolutePath)
                nativeNotificationInit()
                appContext = app
                try {
                    MioCubeVpnService.observeWifi(app)
                } catch (failure: RuntimeException) {
                    android.util.Log.w("MioCubeVpn", "Wi-Fi exits unavailable", failure)
                }
            }
        }
    }

    // Activity tracking and all UI callbacks run on the main looper.
    internal fun registerWorkbench(activity: MioCubeAppActivity) {
        workbenches.add(activity)
        latestDarkBars?.let { activity.applySystemBarAppearance(it) }
    }

    internal fun unregisterWorkbench(activity: MioCubeAppActivity) {
        workbenches.remove(activity)
    }

    // Native.runRust constructs the root synchronously, but its engine can mount
    // later, after another Activity has resumed. Bind observations to this view.
    private var mountingId = View.NO_ID

    internal fun runWorkbench(view: NshView) {
        view.id = View.generateViewId()
        mountingId = view.id
        try {
            view.runRustApp("nsh")
        } finally {
            mountingId = View.NO_ID
        }
    }

    @JvmStatic fun mountingViewId(): Int = mountingId

    @JvmStatic fun onBackAvailabilityChanged(viewId: Int, canConsumeBack: Boolean) {
        main.post {
            workbenches.forEach { it.updateBackRegistration(viewId, canConsumeBack) }
        }
    }

    @JvmStatic fun systemAccentRgb(): Int {
        if (Build.VERSION.SDK_INT < 31) return -1
        val context = appContext ?: return -1
        return runCatching {
            context.getColor(android.R.color.system_accent1_600) and 0x00FFFFFF
        }.getOrDefault(-1)
    }

    @JvmStatic fun setSystemBarAppearance(dark: Boolean) {
        latestDarkBars = dark
        main.post {
            val target = latestDarkBars ?: dark
            workbenches.forEach { it.applySystemBarAppearance(target) }
            val resumedApp = resumedActivity() as? MioCubeAppActivity
            if (resumedApp != null && resumedApp !in workbenches) {
                resumedApp.applySystemBarAppearance(target)
            }
        }
    }

    @JvmStatic fun openBrowserUrl(url: String?): Boolean {
        val trimmed = url?.trim().orEmpty()
        if (trimmed.isEmpty() || trimmed.any { it.isISOControl() }) return false
        if (!trimmed.startsWith("http://", ignoreCase = true) &&
            !trimmed.startsWith("https://", ignoreCase = true)
        ) return false
        val parsed = runCatching { Uri.parse(trimmed) }.getOrNull() ?: return false
        val scheme = parsed.scheme?.lowercase()
        if (scheme != "http" && scheme != "https") return false
        if (parsed.host.isNullOrBlank()) return false
        return onMain(false) {
            val activity = resumedActivity()
            val starter: Context = activity ?: appContext ?: return@onMain false
            val intent = Intent(Intent.ACTION_VIEW, parsed).apply {
                addCategory(Intent.CATEGORY_BROWSABLE)
                if (activity == null) addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            runCatching {
                starter.startActivity(intent)
                true
            }.getOrDefault(false)
        }
    }

    internal fun attachResumed(activity: Activity) {
        resumed = WeakReference(activity)
    }

    internal fun detachResumed(activity: Activity) {
        if (resumed.get() === activity) resumed.clear()
    }

    private fun resumedActivity(): Activity? = resumed.get()?.takeIf {
        !it.isFinishing && !it.isDestroyed
    } ?: focusedActivity()

    internal fun attach(activity: Activity) {
        activeActivity = WeakReference(activity)
    }

    internal fun detach(activity: Activity) {
        if (activeActivity.get() === activity) activeActivity.clear()
    }

    internal fun focusedActivity(): Activity? = activeActivity.get()?.takeIf {
        it.hasWindowFocus() && !it.isFinishing && !it.isDestroyed
    }

    // Init takes the Android files directory. Prepare takes the selected profile (parent of node/).
    @JvmStatic external fun nativeInitAppContext(application: Context, dataDir: String)
    @JvmStatic external fun nativeHostCommand(expected: Long, stop: Boolean): Long
    @JvmStatic external fun nativeHostState(generation: Long): String?
    @JvmStatic external fun nativePrepareHost(generation: Long, dataDir: String): Boolean
    @JvmStatic external fun nativeCommitHost(generation: Long): Boolean
    @JvmStatic external fun nativeStopHost(generation: Long, byUser: Boolean): Boolean
    @JvmStatic external fun nativeHostStoppedByUser(generation: Long)
    @JvmStatic external fun nativeAbortHost(generation: Long, detail: String)
    @JvmStatic external fun nativeIsHostRunning(): Boolean
    @JvmStatic external fun nativeIsHostStopRequested(): Boolean
    @JvmStatic external fun nativeOnNetworkChanged(epoch: Long, sequence: Long, inventoryJson: String?)

    @JvmStatic private external fun nativeNotificationInit()
    @JvmStatic external fun nativeNotificationSession(lease: Long, flags: Int): Long
    @JvmStatic external fun nativeNotificationCurrent(lease: Long, session: Long, capture: Boolean): Boolean
    @JvmStatic external fun nativeNotificationEvent(lease: Long, event: String): Boolean
    @JvmStatic external fun nativeNotificationDetach(lease: Long)

    @JvmStatic fun notificationCommand(lease: Long, session: Long, json: String?) =
        AndroidNotificationBridge.command(lease, session, json)

    @JvmStatic fun notificationPermissionFlags(): Int =
        AndroidNotificationBridge.permissionFlags(checkNotNull(appContext))

    @JvmStatic fun openNotificationListenerSettings(): Boolean = onMain(false) {
        resumedActivity()?.let(AndroidNotificationBridge::openSettings) ?: false
    }

    @JvmStatic fun hostWork(token: Long, id: Long, active: Boolean) =
        HostService.workProgress(token, "send:$id", active)

    @JvmStatic external fun nativeOnWifiChanged(handle: Long, epoch: Long)
    @JvmStatic fun bindLanSocket(fd: Int, handle: Long, generation: Long, lease: Long): Int =
        MioCubeVpnService.bindLanSocket(fd, handle, generation, lease)

    @JvmStatic external fun nativeIsVpnMember(): Boolean
    @JvmStatic external fun nativeOnVpnRevoked(leaseGeneration: Long)
    @JvmStatic external fun nativeOnVpnDestroyed(leaseGeneration: Long)
    @JvmStatic external fun nativeDisableVpn(leaseGeneration: Long)
    @JvmStatic external fun nativeOnVpnConsentResult(granted: Boolean)
    @JvmStatic external fun nativeOnClipboardChanged(sessionGeneration: Long)
    @JvmStatic private external fun nativeIsClipboardSessionCurrent(sessionGeneration: Long): Boolean

    @JvmStatic fun setClipboardSession(generation: Long, active: Boolean) {
        main.post {
            if (generation <= 0 || generation < latestClipboardGeneration) return@post
            if (active && !nativeIsClipboardSessionCurrent(generation)) return@post
            latestClipboardGeneration = generation
            clipboardSessionGeneration = if (active) generation else 0
            (resumed.get() as? MioCubeAppActivity)?.updateClipboardListener()
        }
    }

    internal fun canUseClipboard(generation: Long): Boolean =
        generation > 0 && clipboardSessionGeneration == generation &&
            resumed.get() === focusedActivity() && focusedActivity() != null &&
            nativeIsClipboardSessionCurrent(generation)


    private val consent = Executors.newSingleThreadExecutor { Thread(it, "miocube-vpn-consent") }

    internal fun deliverVpnConsent(granted: Boolean) {
        consent.execute { nativeOnVpnConsentResult(granted) }
    }

    @JvmStatic fun isVpnPrepared(): Boolean =
        appContext?.let(MioCubeVpnService::isPrepared) ?: false

    @JvmStatic fun requestVpnConsent(): Boolean {
        if (appContext == null) return false
        // Check the live node before the Activity can even call prepare(). Never wait on the UI.
        consent.execute {
            if (!nativeIsVpnMember()) {
                nativeOnVpnConsentResult(false)
                return@execute
            }
            val posted = main.post {
                if ((resumedActivity() as? MioCubeAppActivity)?.requestVpnConsent() != true) deliverVpnConsent(false)
            }
            if (!posted) nativeOnVpnConsentResult(false)
        }
        return true
    }

    @JvmStatic fun reconfigureVpn(
        generation: Long, mtu: Int, ipv4: String?, ipv6: String?, routesJson: String,
        pool: String?, sessionName: String,
    ): Int = appContext?.let {
        MioCubeVpnService.reconfigure(it, generation, mtu, ipv4, ipv6, routesJson, pool, sessionName)
    } ?: -1

    @JvmStatic fun closeVpn(generation: Long): Boolean = MioCubeVpnService.close(generation)

    @JvmStatic fun readNetworkInventory(order: LongArray): String? {
        val sample = MioCubeVpnService.readInventory(checkNotNull(appContext))
        order[0] = sample.epoch
        order[1] = sample.sequence
        return sample.body
    }

    @JvmStatic fun writeSecretClipboardText(text: String): Boolean =
        onMain(false) { AndroidClipboardBridge.writeSecretText(text) }

    @JvmStatic fun ensureHostStarted(generation: Long): Boolean =
        appContext?.let { HostService.start(it, generation) } ?: false
    @JvmStatic fun requestHostStop(generation: Long): Boolean =
        appContext?.let { HostService.stop(it, generation) } ?: false

    @JvmStatic external fun nativeProjectionCurrent(id: Long): Boolean
    @JvmStatic external fun nativeProjectionConsent(id: Long, granted: Boolean): Boolean
    @JvmStatic external fun nativeProjectionStopped(id: Long, reason: String)
    @JvmStatic external fun nativeProjectionInputLost(id: Long)
    @JvmStatic external fun nativeProjectionSound(id: Long, generation: Long, active: Boolean)
    @JvmStatic external fun nativeProjectionBudget(
        id: Long, revision: Long, width: Int, height: Int, maxFps: Int, minKbps: Int, maxKbps: Int,
    ): Long
    @JvmStatic external fun nativeProjectionApplied(
        id: Long, revision: Long, codec: Int, width: Int, height: Int, fps: Int, rotation: Int,
        kbps: Int, encoder: String?,
    ): Boolean
    @JvmStatic external fun nativeProjectionVideo(
        id: Long, ptsUs: Long, flags: Int, buffer: ByteBuffer, length: Int,
    ): Int
    @JvmStatic external fun nativeProjectionAudio(
        id: Long, generation: Long, ptsUs: Long, buffer: ByteBuffer?, length: Int,
    ): Boolean

    @JvmStatic fun hostCodecs(): Int = StreamHostService.codecs()
    @JvmStatic fun hostProfile(codec: Int, width: Int, height: Int, fps: Int, bitrate: Int): Boolean =
        StreamHostService.supports(checkNotNull(appContext), HostPlan(codec, width, height, fps, bitrate, false))

    @JvmStatic fun hostOptions() {
        main.post {
            resumedActivity()?.let { it.startActivity(Intent(it, StreamHostActivity::class.java)) }
        }
    }

    @JvmStatic fun startProjection(
        id: Long, codec: Int, width: Int, height: Int, fps: Int, bitrate: Int,
        opus: Boolean, audio: Boolean, constant: Boolean, peer: String,
    ) {
        main.post {
            if (!nativeProjectionCurrent(id)) return@post
            val context = checkNotNull(appContext)
            val plan = HostPlan(codec, width, height, fps, bitrate, audio, constant)
            runCatching {
                StreamHostActivity.request(context, resumedActivity(), HostRequest(id, plan, peer, opus))
            }.onFailure { nativeProjectionStopped(id, it.message ?: "无法请求屏幕共享授权。") }
        }
    }

    @JvmStatic fun updateProjection(
        id: Long, revision: Long, codec: Int, width: Int, height: Int, fps: Int, bitrate: Int, audio: Boolean,
        constant: Boolean,
    ): Boolean = StreamHostService.session(id)?.update(
        revision, HostPlan(codec, width, height, fps, bitrate, audio, constant),
    ) == true

    @JvmStatic fun hostKeyframe(id: Long) { StreamHostService.session(id)?.keyframe() }
    @JvmStatic fun hostControl(id: Long): Boolean = StreamHostService.session(id)?.canControl() == true
    @JvmStatic fun hostInput(id: Long, json: String): Boolean =
        StreamHostService.session(id)?.input(json) == true

    @JvmStatic fun stopProjection(id: Long) {
        StreamHostService.session(id)?.stop("共享已结束。")
        main.post { appContext?.let { StreamHostActivity.cancel(it, id) } }
    }
    @JvmStatic fun autoStartOnBoot(): Boolean = BootReceiver.autoStart(checkNotNull(appContext))
    @JvmStatic fun setAutoStartOnBoot(enabled: Boolean): Boolean =
        BootReceiver.setAutoStart(checkNotNull(appContext), enabled)

    // outMeta: epoch, sequence, captureUs, flags, codec, width, height, payload length.
    @JvmStatic external fun nativeStreamPollEvent(sessionHandle: Long, payloadBuffer: ByteBuffer, outMeta: LongArray): Int
    @JvmStatic external fun nativeStreamReportPresented(sessionHandle: Long, epoch: Long, sequence: Long)
    @JvmStatic external fun nativeStreamRequestKeyframe(sessionHandle: Long, epoch: Long, reason: Int)
    @JvmStatic external fun nativeStreamSendPointer(sessionHandle: Long, normX: Int, normY: Int, reliable: Boolean)
    @JvmStatic external fun nativeStreamSendMouseButton(sessionHandle: Long, button: Int, down: Boolean, normX: Int, normY: Int)
    @JvmStatic external fun nativeStreamSendWheel(sessionHandle: Long, deltaX: Int, deltaY: Int)
    @JvmStatic external fun nativeStreamSendKey(sessionHandle: Long, hidUsage: Int, down: Boolean)
    @JvmStatic external fun nativeStreamReleaseInput(sessionHandle: Long)
    @JvmStatic external fun nativeStreamClose(sessionHandle: Long)
    @JvmStatic external fun nativeStreamLastError(sessionHandle: Long): String?

    @JvmStatic external fun nativeDeliverPickedFile(
        requestId: Long,
        stagingPath: String?,
        displayName: String?,
        error: String?,
    )

    @JvmStatic
    fun openStreamViewer(
        sessionHandle: Long, peerId: String, peerLabel: String, codec: Int, width: Int, height: Int,
    ): Boolean =
        onMain(false) {
            if (StreamHostActivity.busy()) return@onMain false
            val activity = resumedActivity() as? MioCubeAppActivity ?: return@onMain false
            if (sessionHandle == 0L || codec !in 1..2 || width !in 2..3840 || height !in 2..2160) return@onMain false
            try {
                activity.startActivity(
                    Intent(activity, StreamViewerActivity::class.java)
                        .putExtra(StreamViewerActivity.EXTRA_HANDLE, sessionHandle)
                        .putExtra(StreamViewerActivity.EXTRA_PEER_ID, peerId)
                        .putExtra(StreamViewerActivity.EXTRA_PEER, peerLabel)
                        .putExtra(StreamViewerActivity.EXTRA_CODEC, codec)
                        .putExtra(StreamViewerActivity.EXTRA_WIDTH, width)
                        .putExtra(StreamViewerActivity.EXTRA_HEIGHT, height),
                )
                true
            } catch (_: RuntimeException) {
                false
            }
        }

    @JvmStatic fun readClipboardSnapshot(generation: Long): String {
        val unavailable = JSONObject().put("state", "unreadable").put("reason", "unfocused").toString()
        return onMain(unavailable) {
            if (!canUseClipboard(generation)) unavailable
            else AndroidClipboardBridge.readSnapshot(checkNotNull(focusedActivity()), generation)
        }
    }

    @JvmStatic fun writeRemoteClipboard(generation: Long, text: String, expectedItemId: String?): String {
        val deferred = """{"state":"deferred_unfocused"}"""
        return onMain(deferred, finishIfStarted = true) {
            if (!canUseClipboard(generation)) deferred
            else AndroidClipboardBridge.writeRemoteIfUnchanged(
                checkNotNull(focusedActivity()), generation, text, expectedItemId,
            )
        }
    }

    @JvmStatic external fun isExportShutdownRequested(): Boolean

    @JvmStatic fun downloadsExport(operation: String, requestJson: String): String {
        return try {
            val context = checkNotNull(appContext)
            val request = JSONObject(requestJson)
            when (operation) {
                "reserve" -> AndroidFileBridge.reserveDownload(
                    context, request.getString("transfer_id"), request.getString("display_name"),
                    request.getString("mime_type"),
                )
                "copy" -> AndroidFileBridge.copyDownload(
                    context, request.getString("pending_uri"), request.getString("staging_path"),
                    request.getLong("expected_bytes"),
                )
                "publish" -> AndroidFileBridge.publishDownload(context, request.getString("pending_uri"))
                "notify_published" -> {
                    AndroidFileBridge.notifyPublishedDownload(
                        context, request.getString("uri"), request.getString("display_name"),
                        if (request.isNull("mime_type")) null else request.getString("mime_type"),
                    )
                    JSONObject().put("ok", true).toString()
                }
                "cleanup" -> AndroidFileBridge.cleanupPendingDownload(context, request.getString("pending_uri"))
                "reconcile" -> AndroidFileBridge.reconcilePendingDownloads(
                    context, request.getJSONArray("kept_pending_uris"),
                )
                else -> error("Invalid Downloads operation")
            }
        } catch (failure: Exception) {
            JSONObject().put("ok", false).put("error", failure.javaClass.simpleName).toString()
        }
    }

    @JvmStatic
    fun requestPickFileForSend(requestId: Long): Boolean = onMain(false) {
        (resumedActivity() as? MioCubeAppActivity)?.pickFileForSend(requestId) ?: false
    }

    private fun <T> onMain(unavailable: T, finishIfStarted: Boolean = false, action: () -> T): T {
        if (Looper.myLooper() == main.looper) return action()
        val claimed = AtomicBoolean()
        val task = FutureTask {
            if (claimed.compareAndSet(false, true)) action() else unavailable
        }
        if (!main.post(task)) return unavailable
        var interrupted = false
        try {
            try {
                return task.get(2, TimeUnit.SECONDS)
            } catch (_: TimeoutException) {
                // Cancel only before the main operation begins; a running write
                // must report its actual result, not a misleading timeout.
            } catch (_: InterruptedException) {
                interrupted = true
            }
            if (!finishIfStarted || claimed.compareAndSet(false, true)) {
                task.cancel(false)
                return unavailable
            }
            while (true) {
                try {
                    return task.get()
                } catch (_: InterruptedException) {
                    interrupted = true
                }
            }
        } catch (_: ExecutionException) {
            return unavailable
        } finally {
            if (interrupted) Thread.currentThread().interrupt()
        }
    }
}
