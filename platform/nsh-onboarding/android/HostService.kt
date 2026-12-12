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
    private var stopping = false
    private var startId = 0
    private var state: State = State.Starting
    @Volatile private var destroyed = false

    // Lease executor only; gate network delivery and release on service destruction.
    private var ownsLease = false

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
        if (intent?.action == ACTION_STOP_HOST) return finishUserStop(id)

        try {
            NativeAndroidBridge.initAppContext(this)
            showForeground()
            // A previously queued foreground start must not undo a newer user stop.
            if (NativeAndroidBridge.nativeIsHostStopRequested()) return finishUserStop(id)
        } catch (failure: LinkageError) {
            update(State.Failed("Android 节点组件不可用：${failure.javaClass.simpleName}"))
            stopSelfResult(id)
            return START_NOT_STICKY
        } catch (failure: RuntimeException) {
            update(State.Failed("无法启动节点前台服务：${failure.javaClass.simpleName}"))
            stopSelfResult(id)
            return START_NOT_STICKY
        }
        val hasIdentity = hasIdentity(this)
        if (state != State.Running || stopping) update(State.Starting)
        stopping = false
        lease.execute {
            if (destroyed) return@execute
            val result = startLease()
            main.post {
                if (destroyed || stopping || startId != id) return@post
                update(result)
                if (result != State.Running) {
                    removeForeground()
                    stopSelfResult(id)
                }
            }
        }
        return if (hasIdentity) START_STICKY else START_NOT_STICKY
    }

    private fun finishUserStop(id: Int): Int {
        stopping = true
        try {
            NativeAndroidBridge.initAppContext(this)
            NativeAndroidBridge.nativeHostStopping()
        } catch (failure: LinkageError) {
            Log.e(TAG, "Cannot report host stop request", failure)
        } catch (failure: RuntimeException) {
            Log.e(TAG, "Cannot report host stop request", failure)
        }
        update(State.Stopping)
        lease.execute {
            val result = stopLease(byUser = true)
            main.post {
                if (startId != id) return@post
                stopping = false
                try {
                    if (!destroyed) {
                        // Observers drop their bindings before the started service is released.
                        update(result)
                    }
                } finally {
                    if (!destroyed) {
                        removeForeground()
                        stopSelfResult(id)
                    }
                    if (result == State.Stopped) NativeAndroidBridge.nativeHostStoppedByUser()
                }
            }
        }
        return START_NOT_STICKY
    }

    private fun startLease(): State {
        return try {
            NativeAndroidBridge.initAppContext(this)
            when (val start = NativeAndroidBridge.startHost(profileDirectory(this).absolutePath)) {
                HostStart.Started, HostStart.AlreadyRunning -> {
                    ownsLease = true
                    Log.i(TAG, "Host start: $start")
                    State.Running
                }
                HostStart.MissingIdentity -> {
                    ownsLease = false
                    State.NeedsIdentity
                }
                is HostStart.Failed -> {
                    Log.e(TAG, "Host start failed: ${start.detail}")
                    State.Failed(start.detail)
                }
            }
        } catch (failure: LinkageError) {
            Log.e(TAG, "Android host JNI unavailable", failure)
            State.Failed()
        } catch (failure: RuntimeException) {
            Log.e(TAG, "Host start failed: ${failure.javaClass.simpleName}")
            State.Failed()
        }
    }

    private fun stopLease(byUser: Boolean): State {
        return try {
            NativeAndroidBridge.initAppContext(this)
            val stop = NativeAndroidBridge.stopHost(byUser)
            ownsLease = false
            when (stop) {
                HostStop.AlreadyStopped, HostStop.Released -> State.Stopped
                is HostStop.Failed -> State.Failed(stop.detail)
            }
        } catch (failure: RuntimeException) {
            State.Failed("无法停止 MioCube 节点：${failure.javaClass.simpleName}")
        } catch (failure: LinkageError) {
            State.Failed("无法停止 MioCube 节点：${failure.javaClass.simpleName}")
        }
    }

    private fun networkChanged() {
        // Collapse callbacks for one network transition without capturing a stale Network.
        main.removeCallbacks(deliverNetworkChange)
        main.post(deliverNetworkChange)
    }

    private val deliverNetworkChange = Runnable {
        if (state == State.Running && !stopping) lease.execute {
            if (ownsLease && !destroyed) {
                try {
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
        if (next is State.Failed) {
            try {
                NativeAndroidBridge.nativeReportHostFailure(next.detail ?: "MioCube 节点服务失败。")
            } catch (failure: LinkageError) {
                Log.e(TAG, "Cannot report host failure", failure)
            }
        }
        observers.toList().forEach { it(next) }
    }

    private fun showForeground() {
        if (foreground) return
        val flags = PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        val open = PendingIntent.getActivity(this, 1, Intent(this, MioCubeAppActivity::class.java), flags)
        val stop = PendingIntent.getService(
            this, 2, Intent(this, HostService::class.java).setAction(ACTION_STOP_HOST), flags,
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
        lease.execute { if (ownsLease) stopLease(byUser = false) }
        super.onDestroy()
    }

    companion object {
        const val ACTION_START_HOST = "org.miocube.onboarding.START_HOST"
        const val ACTION_STOP_HOST = "org.miocube.onboarding.STOP_HOST"
        private const val CHANNEL = "miocube-node"
        private const val NOTIFICATION_ID = 121
        private const val TAG = "MioCubeHost"
        private val lease = Executors.newSingleThreadExecutor {
            Thread(null, it, "miocube-host-lease", 8L * 1024 * 1024)
        }

        fun start(context: Context): Boolean = try {
            val service = Intent(context, HostService::class.java).setAction(ACTION_START_HOST)
            val started = context.startForegroundService(service) != null
            if (!started) Log.e(TAG, "Foreground host service not found")
            started
        } catch (failure: RuntimeException) {
            Log.e(TAG, "Cannot start foreground host service", failure)
            false
        }

        internal fun stop(context: Context): Boolean = try {
            context.startService(Intent(context, HostService::class.java).setAction(ACTION_STOP_HOST)) != null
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
