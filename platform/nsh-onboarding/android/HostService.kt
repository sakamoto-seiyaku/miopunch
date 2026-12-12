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
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.util.Log
import java.io.File
import java.util.concurrent.Executors

internal enum class HostCommand { Start, Stop }

// Service lifetime only. NSH reads diagnostics and attachment from the Rust snapshot.
internal fun deliverHostReply(
    reply: String,
    updateResources: (Boolean) -> Unit,
    releaseService: () -> Unit,
    completeStop: () -> Unit,
): HostCommand? {
    val command = when (reply) {
        "starting", "running" -> HostCommand.Start
        "stopping" -> HostCommand.Stop
        "stopped", "missingIdentity" -> null
        else -> {
            check(reply.startsWith("failed:")) { "Invalid host state" }
            null
        }
    }
    try {
        updateResources(reply == "running")
    } finally {
        if (command == null) releaseService()
        // Keep the lease in Stopping until the started lifetime has been released.
        if (reply == "stopped") completeStop()
    }
    return command
}

/** The started service owns the native lease independently of any Activity. */
class HostService : Service() {
    private val main = Handler(Looper.getMainLooper())
    private lateinit var wakeLock: PowerManager.WakeLock
    private lateinit var connectivity: ConnectivityManager
    private var watchingNetwork = false
    private var foreground = false
    private var generation = 0L
    private var startId = 0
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

    override fun onBind(intent: Intent?): IBinder? = null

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
            val command = deliver(id, token) ?: return START_NOT_STICKY
            lease.execute {
                runCommand(token, command)
                main.post { deliver(id, token) }
            }
            return if (command == HostCommand.Start && hasIdentity(this)) START_STICKY else START_NOT_STICKY
        } catch (failure: LinkageError) {
            failStart(id, "Android 节点组件不可用：${failure.javaClass.simpleName}")
        } catch (failure: RuntimeException) {
            failStart(id, "无法启动节点前台服务：${failure.javaClass.simpleName}")
        }
        return START_NOT_STICKY
    }

    private fun deliver(id: Int, token: Long): HostCommand? {
        if (startId != id) return null
        val reply = NativeAndroidBridge.nativeHostState(token) ?: return null
        return deliverHostReply(
            reply,
            updateResources = { if (!destroyed) updateResources(it) },
            releaseService = {
                if (!destroyed) {
                    removeForeground()
                    stopSelfResult(id)
                }
            },
            completeStop = { NativeAndroidBridge.nativeHostStoppedByUser(token) },
        )
    }

    private fun failStart(id: Int, detail: String) {
        reportFailure(generation, detail)
        updateResources(false)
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

    private fun runCommand(token: Long, command: HostCommand) {
        try {
            val completed = if (command == HostCommand.Stop) {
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
        if (watchingNetwork) lease.execute {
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

    private fun updateResources(running: Boolean) {
        if (running) {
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
        updateResources(false)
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
