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
import android.os.Binder
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.util.Log
import java.io.File
import java.util.concurrent.Executors

/** The started service owns the native lease; an Activity binding only observes it. */
class HostService : Service() {
    internal sealed interface State {
        data object Starting : State
        data object Running : State
        data object NeedsIdentity : State
        data class Failed(val detail: String? = null) : State
        data object Stopping : State
        data object Stopped : State
    }

    internal inner class LocalBinder : Binder() {
        fun observe(observer: (State) -> Unit) {
            observers.add(observer)
            observer(state)
        }

        fun remove(observer: (State) -> Unit) {
            observers.remove(observer)
        }
    }

    private val binder = LocalBinder()
    private val main = Handler(Looper.getMainLooper())
    private val observers = mutableSetOf<(State) -> Unit>()
    private lateinit var wakeLock: PowerManager.WakeLock
    private lateinit var connectivity: ConnectivityManager
    private var watchingNetwork = false
    private var foreground = false
    private var generation = 0L
    private var startId = 0
    private var state: State = State.Starting
    @Volatile private var destroyed = false

    private val networkCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = networkChanged()
        override fun onLost(network: Network) = networkChanged()
        override fun onCapabilitiesChanged(network: Network, capabilities: NetworkCapabilities) = networkChanged()
        override fun onLinkPropertiesChanged(network: Network, properties: LinkProperties) = networkChanged()
    }

    private val defaultNetworkCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = networkChanged()
        override fun onLost(network: Network) = networkChanged()
    }

    override fun onCreate() {
        super.onCreate()
        connectivity = getSystemService(ConnectivityManager::class.java)!!
        wakeLock = getSystemService(PowerManager::class.java)!!
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "MioCube:host").apply { setReferenceCounted(false) }
        getSystemService(NotificationManager::class.java)!!
            .createNotificationChannel(NotificationChannel(CHANNEL, "设备连接", NotificationManager.IMPORTANCE_LOW))
    }

    override fun onBind(intent: Intent?): Binder = binder

    override fun onStartCommand(intent: Intent?, flags: Int, id: Int): Int {
        startId = id
        val stop = intent?.action == ACTION_STOP_HOST
        val expected = intent?.getLongExtra(EXTRA_GENERATION, 0L) ?: 0L
        try {
            NativeAndroidBridge.initAppContext(this)
            val token = NativeAndroidBridge.nativeHostCommand(expected, stop)
            val needsForeground = !stop && (!foreground || generation != token)
            generation = token
            if (needsForeground) showForeground(token)
            val retiring = when (deliver(id, token)) {
                State.Starting, State.Running -> false
                State.Stopping -> true
                else -> return START_NOT_STICKY
            }
            lease.execute {
                runCommand(token, retiring)
                main.post { deliver(id, token) }
            }
            return if (!retiring && hasIdentity(this)) START_STICKY else START_NOT_STICKY
        } catch (failure: LinkageError) {
            failStart(id, "Android 节点组件不可用：${failure.javaClass.simpleName}")
        } catch (failure: RuntimeException) {
            failStart(id, "无法启动节点前台服务：${failure.javaClass.simpleName}")
        }
        return START_NOT_STICKY
    }

    private fun deliver(id: Int, token: Long): State? {
        if (startId != id) return null
        val next = NativeAndroidBridge.hostState(token) ?: return null
        try {
            // Stopped observers unbind before the started lifetime is released.
            if (!destroyed) update(next)
        } finally {
            if (next == State.Stopped || next == State.NeedsIdentity || next is State.Failed) {
                if (!destroyed) {
                    removeForeground()
                    stopSelfResult(id)
                }
                if (next == State.Stopped) NativeAndroidBridge.nativeHostStoppedByUser(token)
            }
        }
        return next
    }

    private fun failStart(id: Int, detail: String) {
        reportFailure(generation, detail)
        update(State.Failed(detail))
        stopSelfResult(id)
    }

    private fun reportFailure(token: Long, detail: String) {
        Log.e(TAG, detail)
        try {
            NativeAndroidBridge.nativeFailHostCommand(token, detail)
        } catch (failure: LinkageError) {
            Log.e(TAG, "Cannot report host failure", failure)
        }
    }

    private fun runCommand(token: Long, retiring: Boolean) {
        try {
            val completed = if (retiring) {
                NativeAndroidBridge.nativeStopHost(token, byUser = true)
            } else {
                NativeAndroidBridge.nativeStartHost(token, profileDirectory(this).absolutePath)
            }
            if (!completed) reportFailure(token, "MioCube 节点服务失败。")
        } catch (failure: LinkageError) {
            reportFailure(token, "Android 节点组件不可用：${failure.javaClass.simpleName}")
        } catch (failure: RuntimeException) {
            reportFailure(token, "MioCube 节点服务失败：${failure.javaClass.simpleName}")
        }
    }

    private fun networkChanged() {
        // Collapse callbacks for one network transition without capturing a stale Network.
        main.removeCallbacks(deliverNetworkChange)
        main.post(deliverNetworkChange)
    }

    private val deliverNetworkChange = Runnable {
        if (state == State.Running) lease.execute {
            if (!destroyed) {
                try {
                    if (!NativeAndroidBridge.nativeIsHostRunning()) return@execute
                    val inventory = try {
                        MioCubeVpnService.readNetworkInventoryJson(this)
                    } catch (_: RuntimeException) {
                        null // Invalidate the previous snapshot rather than reusing stale routes.
                    }
                    NativeAndroidBridge.nativeOnNetworkChanged(inventory)
                } catch (failure: LinkageError) {
                    Log.e(TAG, "Android connectivity JNI unavailable", failure)
                } catch (failure: RuntimeException) {
                    Log.e(TAG, "Network change failed: ${failure.javaClass.simpleName}")
                }
            }
        }
    }

    private fun update(next: State) {
        if (next == State.Running) {
            if (!wakeLock.isHeld) wakeLock.acquire()
            if (!watchingNetwork) {
                connectivity.registerDefaultNetworkCallback(defaultNetworkCallback, main)
                connectivity.registerNetworkCallback(NetworkRequest.Builder().clearCapabilities().build(), networkCallback, main)
                watchingNetwork = true
                networkChanged()
            }
        } else {
            if (watchingNetwork) {
                connectivity.unregisterNetworkCallback(defaultNetworkCallback)
                connectivity.unregisterNetworkCallback(networkCallback)
                watchingNetwork = false
            }
            if (wakeLock.isHeld) wakeLock.release()
        }
        state = next
        observers.toList().forEach { it(next) }
    }

    private fun showForeground(token: Long) {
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
        foreground = true
    }

    private fun removeForeground() {
        if (foreground) stopForeground(STOP_FOREGROUND_REMOVE)
        foreground = false
    }

    override fun onDestroy() {
        destroyed = true
        main.removeCallbacks(deliverNetworkChange)
        observers.clear()
        update(State.Stopped)
        removeForeground()
        val token = generation
        if (token != 0L) lease.execute {
            try {
                NativeAndroidBridge.nativeStopHost(token, byUser = false)
            } catch (failure: LinkageError) {
                Log.e(TAG, "Cannot release Android host", failure)
            }
        }
        super.onDestroy()
    }

    companion object {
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
