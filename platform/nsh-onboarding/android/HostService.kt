package org.miocube.onboarding

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkRequest
import android.net.NetworkCapabilities
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.util.Log
import java.io.File
import java.util.concurrent.Executor
import java.util.concurrent.Executors

// Keep the service entry point independent of Android classes. Each successful
// acquisition returns the release operation for that exact platform object.
internal interface HostPlatform {
    fun command(expected: Long, stop: Boolean): Long
    fun state(token: Long): String?
    fun showForeground(token: Long)
    fun hasIdentity(): Boolean
    fun prepare(token: Long): Boolean
    fun trackWork(token: Long): () -> Unit
    fun registerDefaultNetwork(): () -> Unit
    fun registerNetwork(): () -> Unit
    fun acquireMulticastLock(): () -> Unit = {}
    fun scheduleNetworkRefresh()
    fun commit(token: Long): Boolean
    fun abort(token: Long, detail: String)
    fun stop(token: Long, byUser: Boolean): Boolean
    fun completeStop(token: Long)
    fun releaseService(id: Int)
    fun log(failure: Throwable)
}

// A null result leaves the OS timeout alone. A zero result releases it.
// Each progress source can extend only its own deadline.
internal class WorkDeadlines {
    private val deadlines = mutableMapOf<String, Long>()
    val active: Boolean get() = deadlines.isNotEmpty()

    fun change(key: String, active: Boolean, now: Long): Long? {
        deadlines.entries.removeAll { it.value <= now }
        if (active) {
            if ((deadlines[key] ?: 0L) > now + 10_000L) return null
            deadlines[key] = now + 15_000L
        } else if (deadlines.remove(key) == null) return null
        return (deadlines.values.maxOrNull() ?: now) - now
    }

    fun clear() = deadlines.clear()
}

// Rust owns the lease. Only the main looper touches the delivery and release stack.
internal class HostLifecycle(
    private val platform: HostPlatform,
    private val worker: Executor,
    private val main: Executor,
) {
    private class Delivery(val token: Long, var id: Int) {
        var sticky = false
        var pending = true
    }

    private var current: Delivery? = null
    private val releases = ArrayDeque<() -> Unit>()
    val watchingNetwork: Boolean get() = releases.isNotEmpty()

    fun command(id: Int, expected: Long, stop: Boolean): Boolean {
        val token = try {
            platform.command(expected, stop)
        } catch (failure: Throwable) {
            platform.log(failure)
            if (current == null) cleanup { platform.releaseService(id) }
            else current?.id = id
            return false
        }
        val previous = current
        val staleIntent = expected != 0L && expected != token
        if (previous != null && previous.token == token && (previous.pending || staleIntent)) {
            // A stale intent can update the Android start ID, not the current lease.
            previous.id = id
            return previous.sticky
        }
        if (previous?.token != token) unwind()
        val delivery = Delivery(token, id)
        current = delivery
        try {
            if (!stop && previous?.token != token) platform.showForeground(token)
            val state = platform.state(token) ?: return false
            when (state) {
                "starting", "prepared", "running" -> delivery.sticky = platform.hasIdentity()
                "stopping" -> unwind()
                else -> {
                    finish(delivery, state)
                    return false
                }
            }
            worker.execute {
                val failure = runCatching {
                    val ok = if (state == "stopping") {
                        platform.stop(token, byUser = true)
                    } else {
                        platform.prepare(token)
                    }
                    check(ok) { "Host command failed" }
                }.exceptionOrNull()
                main.execute { deliver(delivery, failure) }
            }
            return delivery.sticky
        } catch (failure: Throwable) {
            abort(delivery, failure)
            return false
        }
    }

    private fun deliver(delivery: Delivery, failure: Throwable?) {
        if (current !== delivery) return
        val token = delivery.token
        try {
            if (failure != null) throw failure
            when (val state = platform.state(token) ?: return) {
                "prepared", "running" -> {
                    if (releases.isEmpty()) {
                        releases.addLast(platform.trackWork(token))
                        releases.addLast(platform.registerDefaultNetwork())
                        releases.addLast(platform.registerNetwork())
                        releases.addLast(platform.acquireMulticastLock())
                        platform.scheduleNetworkRefresh()
                    }
                    if (state == "prepared") {
                        check(platform.commit(token)) { "Host commit rejected" }
                    }
                    delivery.pending = false
                }
                else -> finish(delivery, state)
            }
        } catch (error: Throwable) {
            abort(delivery, error)
        }
    }

    private fun finish(delivery: Delivery, state: String) {
        check(state == "stopped" || state == "missingIdentity" || state.startsWith("failed:"))
        unwind()
        cleanup { platform.releaseService(delivery.id) }
        // NSH must see Stopping until the started service lifetime has ended.
        if (state == "stopped") cleanup { platform.completeStop(delivery.token) }
        current = null
    }

    private fun abort(delivery: Delivery, failure: Throwable) {
        platform.log(failure)
        unwind()
        delivery.sticky = false
        val detail = "MioCube 节点服务失败：${failure.javaClass.simpleName}"
        worker.execute {
            cleanup { platform.abort(delivery.token, detail) }
            main.execute {
                if (current === delivery) {
                    current = null
                    cleanup { platform.releaseService(delivery.id) }
                }
            }
        }
    }

    private fun cleanup(action: () -> Unit) {
        runCatching(action).onFailure(platform::log)
    }

    private fun unwind() {
        while (releases.isNotEmpty()) cleanup(releases.removeLast())
    }

    fun destroy() {
        val token = current?.token ?: return
        current = null
        unwind()
        worker.execute {
            cleanup { platform.stop(token, byUser = false) }
            // Destruction may precede delivery of a completed user stop.
            cleanup { platform.completeStop(token) }
        }
    }
}

/** The started service owns the native lease independently of any Activity. */
class HostService : Service() {
    private val main = Handler(Looper.getMainLooper())
    @Volatile private var destroyed = false

    private val lifecycle: HostLifecycle = HostLifecycle(object : HostPlatform {
        override fun command(expected: Long, stop: Boolean): Long {
            NativeAndroidBridge.initAppContext(this@HostService)
            return NativeAndroidBridge.nativeHostCommand(expected, stop)
        }

        override fun state(token: Long) = NativeAndroidBridge.nativeHostState(token)
        override fun showForeground(token: Long) = this@HostService.showForeground(token)
        override fun hasIdentity() = HostService.hasIdentity(this@HostService)
        override fun prepare(token: Long) =
            NativeAndroidBridge.nativePrepareHost(token, profileDirectory(this@HostService).absolutePath)
        override fun commit(token: Long) = NativeAndroidBridge.nativeCommitHost(token).also {
            if (it) AndroidNotificationBridge.refresh()
        }
        override fun abort(token: Long, detail: String) = NativeAndroidBridge.nativeAbortHost(token, detail)
        override fun stop(token: Long, byUser: Boolean) = NativeAndroidBridge.nativeStopHost(token, byUser)
        override fun completeStop(token: Long) = NativeAndroidBridge.nativeHostStoppedByUser(token)
        override fun scheduleNetworkRefresh() = networkChanged()

        override fun trackWork(token: Long): () -> Unit {
            val owner = WorkLease(token, this@HostService)
            work = owner
            AndroidNotificationBridge.start(applicationContext, token)
            return {
                AndroidNotificationBridge.stop(token)
                if (work === owner) work = null
                owner.close()
            }
        }

        override fun registerDefaultNetwork(): () -> Unit {
            val connectivity = getSystemService(ConnectivityManager::class.java)!!
            val callback = object : ConnectivityManager.NetworkCallback() {
                override fun onAvailable(network: Network) = networkChanged()
                override fun onLost(network: Network) = networkChanged()
            }
            connectivity.registerDefaultNetworkCallback(callback, main)
            return { connectivity.unregisterNetworkCallback(callback) }
        }

        override fun registerNetwork(): () -> Unit {
            val connectivity = getSystemService(ConnectivityManager::class.java)!!
            val callback = object : ConnectivityManager.NetworkCallback() {
                override fun onAvailable(network: Network) = networkChanged()
                override fun onLost(network: Network) = networkChanged()
                override fun onCapabilitiesChanged(network: Network, capabilities: NetworkCapabilities) = networkChanged()
                override fun onLinkPropertiesChanged(network: Network, properties: LinkProperties) = networkChanged()
            }
            connectivity.registerNetworkCallback(NetworkRequest.Builder().clearCapabilities().build(), callback, main)
            return { connectivity.unregisterNetworkCallback(callback) }
        }

        override fun acquireMulticastLock(): () -> Unit {
            val lock = runCatching {
                val wifiManager = applicationContext.getSystemService(WifiManager::class.java)
                wifiManager?.createMulticastLock("miocube-mdns")?.apply {
                    setReferenceCounted(false)
                    acquire()
                }
            }.onFailure {
                Log.w(TAG, "Wi-Fi multicast lock unavailable", it)
            }.getOrNull() ?: return {}
            return {
                runCatching {
                    if (lock.isHeld) lock.release()
                }.onFailure {
                    Log.w(TAG, "Failed to release Wi-Fi multicast lock", it)
                }
            }
        }

        override fun releaseService(id: Int) {
            try {
                removeForeground()
            } finally {
                stopSelfResult(id)
            }
        }

        override fun log(failure: Throwable) {
            Log.e(TAG, "Android host lifecycle failed", failure)
        }
    }, lease, Executor { main.post(it) })

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, id: Int): Int {
        val stop = intent?.action == ACTION_STOP_HOST
        val expected = intent?.getLongExtra(EXTRA_GENERATION, 0L) ?: 0L
        return if (lifecycle.command(id, expected, stop)) START_STICKY else START_NOT_STICKY
    }

    private var refreshing = false
    private var dirty = false

    private fun networkChanged() {
        if (destroyed) return
        MioCubeVpnService.invalidateInventory()
        if (refreshing) {
            dirty = true
            return
        }
        // Collapse callbacks for one network transition without capturing a stale Network.
        main.removeCallbacks(deliverNetworkChange)
        main.post(deliverNetworkChange)
    }

    private val deliverNetworkChange = Runnable {
        if (!lifecycle.watchingNetwork || destroyed || refreshing) return@Runnable
        refreshing = true
        lease.execute {
            if (!destroyed) {
                try {
                    if (!NativeAndroidBridge.nativeIsHostRunning()) return@execute
                    val inventory = MioCubeVpnService.readInventory(this)
                    NativeAndroidBridge.nativeOnNetworkChanged(inventory.epoch, inventory.sequence, inventory.body)
                } catch (failure: LinkageError) {
                    Log.e(TAG, "Android connectivity JNI unavailable", failure)
                } catch (failure: RuntimeException) {
                    Log.e(TAG, "Network change failed: ${failure.javaClass.simpleName}")
                } finally {
                    main.post {
                        refreshing = false
                        if (dirty && !destroyed) {
                            dirty = false
                            networkChanged()
                        }
                    }
                }
            }
        }
    }

    private fun showForeground(token: Long) {
        getSystemService(NotificationManager::class.java)!!
            .createNotificationChannel(NotificationChannel(CHANNEL, "设备连接", NotificationManager.IMPORTANCE_LOW))
        val flags = PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        val open = PendingIntent.getActivity(this, 1, Intent(this, MioCubeAppActivity::class.java), flags)
        val stop = PendingIntent.getService(
            this, 2, Intent(this, HostService::class.java).setAction(ACTION_STOP_HOST)
                .putExtra(EXTRA_GENERATION, token), flags,
        )
        val notification = Notification.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_notify_sync)
            .setContentTitle("MioCube")
            .setContentText("设备连接")
            .setContentIntent(open)
            .setOngoing(true)
            .addAction(Notification.Action.Builder(null, "停止节点", stop).build())
            .build()
        if (Build.VERSION.SDK_INT >= 29) {
            startForeground(NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }
    }

    private fun removeForeground() {
        stopForeground(STOP_FOREGROUND_REMOVE)
    }

    override fun onDestroy() {
        destroyed = true
        main.removeCallbacks(deliverNetworkChange)
        lifecycle.destroy()
        runCatching { removeForeground() }.onFailure { Log.e(TAG, "Cannot remove foreground", it) }
        super.onDestroy()
    }

    // Registration itself holds nothing. Progress renews a short OS timeout;
    // a wedged producer cannot keep the CPU awake by forgetting to cancel.
    private class WorkLease(val token: Long, context: Context) {
        private val lock by lazy {
            checkNotNull(context.getSystemService(PowerManager::class.java))
                .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "MioCube:work")
                .apply { setReferenceCounted(false) }
        }
        private val deadlines = WorkDeadlines()
        private var closed = false

        @Synchronized fun update(key: String, active: Boolean) {
            if (closed) return
            val remaining = deadlines.change(key, active, android.os.SystemClock.elapsedRealtime()) ?: return
            if (remaining > 0) lock.acquire(remaining)
            else if (lock.isHeld) lock.release()
        }

        @Synchronized fun close() {
            closed = true
            if (deadlines.active && lock.isHeld) lock.release()
            deadlines.clear()
        }
    }

    companion object {
        @Volatile private var work: WorkLease? = null

        internal fun workProgress(token: Long, key: String, active: Boolean) {
            val owner = work ?: return
            if (token != owner.token) return
            runCatching { owner.update(key, active) }
                .onFailure { Log.w(TAG, "Work wake lock unavailable", it) }
        }

        internal fun workToken() = work?.token ?: 0L

        const val ACTION_START_HOST = "org.miocube.onboarding.START_HOST"
        const val ACTION_STOP_HOST = "org.miocube.onboarding.STOP_HOST"
        private const val EXTRA_GENERATION = "host_generation"
        private const val CHANNEL = "miocube-node"
        private const val NOTIFICATION_ID = 121
        private const val TAG = "MioCubeHost"
        private val lease = Executors.newSingleThreadExecutor {
            Thread(null, it, "miocube-host-lease", 8L * 1024 * 1024)
        }

        fun start(context: Context, generation: Long = 0L): Boolean = try {
            val service = Intent(context, HostService::class.java).setAction(ACTION_START_HOST)
                .putExtra(EXTRA_GENERATION, generation)
            val started = context.startForegroundService(service) != null
            if (!started) Log.e(TAG, "Foreground host service not found")
            started
        } catch (failure: RuntimeException) {
            Log.e(TAG, "Cannot start foreground host service", failure)
            false
        }

        internal fun stop(context: Context, generation: Long): Boolean = try {
            val service = Intent(context, HostService::class.java).setAction(ACTION_STOP_HOST)
                .putExtra(EXTRA_GENERATION, generation)
            context.startService(service) != null
        } catch (failure: RuntimeException) {
            Log.e(TAG, "Cannot request host stop", failure)
            false
        }

        internal fun hasIdentity(context: Context): Boolean = File(profileDirectory(context), "node/node.key").isFile

        private fun profileDirectory(context: Context): File {
            // NshView's support directory is filesDir/nsh; NSH adds the app ID.
            val app = File(context.filesDir, "nsh/${context.packageName}")
            if (File(app, "node/node.key").isFile) return app
            // The previous Rust shell also supported filesDir directly when NSH supplied no data directory.
            return if (File(context.filesDir, "node/node.key").isFile) context.filesDir else app
        }
    }
}
