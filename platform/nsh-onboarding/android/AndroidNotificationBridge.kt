package org.miocube.onboarding

import android.Manifest
import android.app.Activity
import android.app.KeyguardManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.PowerManager
import android.os.SystemClock
import android.os.UserManager
import android.provider.Settings
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import org.json.JSONObject

class MirrorDismissReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        AndroidNotificationBridge.mirrorIntent(intent, hide = true)
    }
}

internal object AndroidNotificationBridge {
    // Shared with android_bridge::notifications::NotificationPermissionState.
    @JvmStatic external fun checkInvocation(lease: Long, session: Long, key: String): Long

    private const val GRANTED = 1
    private const val CONNECTED = 2
    private const val POST = 4
    private const val LOCKED = 8
    private const val UNSUPPORTED = 16
    private const val CHANNEL_BLOCKED = 32
    private const val MIRROR_SOUND_CHANNEL = "${MIRROR_CHANNEL}_sound"
    private const val OPEN = "org.miocube.onboarding.OPEN_MIRROR"
    private const val DELETE = "org.miocube.onboarding.HIDE_MIRROR"

    private val worker by lazy {
        Handler(HandlerThread("miocube-notifications").apply { start() }.looper)
    }

    private class Owner(val app: Context, val lease: Long) {
        val fence = AtomicLong()
        val pending = AtomicInteger()
        @Volatile var screenOff = false
        val receiver = object : BroadcastReceiver() {
            override fun onReceive(context: Context, intent: Intent) {
                if (owner !== this@Owner) return
                screenOff = intent.action == Intent.ACTION_SCREEN_OFF
                if (screenOff) invalidate(this@Owner) else refresh()
            }
        }
    }

    @Volatile private var owner: Owner? = null
    @Volatile private var listener: MioCubeNotificationListener? = null
    @Volatile private var active: Session? = null

    fun permissionFlags(context: Context): Int {
        if (Build.VERSION.SDK_INT < 33 || context.getSystemService(UserManager::class.java)?.isManagedProfile != false) {
            return UNSUPPORTED
        }
        val manager = checkNotNull(context.getSystemService(NotificationManager::class.java))
        val component = ComponentName(context, MioCubeNotificationListener::class.java)
        var flags = 0
        if (manager.isNotificationListenerAccessGranted(component)) flags = flags or GRANTED
        if (listener != null) flags = flags or CONNECTED
        if (context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED &&
            manager.areNotificationsEnabled()
        ) flags = flags or POST
        val silentBlocked = manager.getNotificationChannel(MIRROR_CHANNEL)?.importance == NotificationManager.IMPORTANCE_NONE
        val soundBlocked = manager.getNotificationChannel(MIRROR_SOUND_CHANNEL)?.importance == NotificationManager.IMPORTANCE_NONE
        if (silentBlocked || soundBlocked) {
            flags = flags or CHANNEL_BLOCKED
        }
        if (owner?.screenOff == true || context.getSystemService(KeyguardManager::class.java)?.isDeviceLocked != false ||
            context.getSystemService(PowerManager::class.java)?.isInteractive != true
        ) flags = flags or LOCKED
        return flags
    }

    fun openSettings(activity: Activity): Boolean = runCatching {
        activity.startActivity(Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS))
        true
    }.getOrDefault(false)

    fun start(app: Context, lease: Long) {
        if (Build.VERSION.SDK_INT < 33 || owner?.lease == lease) return
        owner?.let { stop(it.lease) }
        val next = Owner(app, lease)
        val filter = IntentFilter().apply {
            addAction(Intent.ACTION_SCREEN_OFF)
            addAction(Intent.ACTION_USER_PRESENT)
            addAction(Intent.ACTION_SCREEN_ON)
            addAction(Intent.ACTION_USER_UNLOCKED)
        }
        runCatching { app.registerReceiver(next.receiver, filter, Context.RECEIVER_NOT_EXPORTED) }
            .getOrElse { return }
        owner = next
        worker.post {
            if (owner === next) {
                // A process death may have left generic system hints behind.
                runCatching {
                    val manager = checkNotNull(app.getSystemService(NotificationManager::class.java))
                    manager.activeNotifications.filter {
                        it.id == MIRROR_ID && it.notification.extras.containsKey(MIRROR_MARK)
                    }.forEach { manager.cancel(it.tag, it.id) }
                }
                sync(next)
            }
        }
    }

    fun stop(lease: Long) {
        val previous = owner?.takeIf { it.lease == lease } ?: return
        owner = null
        previous.fence.incrementAndGet()
        runCatching { previous.app.unregisterReceiver(previous.receiver) }
        worker.postAtFrontOfQueue {
            active?.takeIf { it.host === previous }?.close()
            NativeAndroidBridge.nativeNotificationDetach(lease)
        }
    }

    fun connected(service: MioCubeNotificationListener) {
        listener = service
        owner?.let(::invalidate)
    }

    fun disconnected(service: MioCubeNotificationListener) {
        if (listener !== service) return
        listener = null
        owner?.let(::invalidate)
    }

    fun refresh() {
        val current = owner ?: return
        worker.post { sync(current) }
    }

    private fun invalidate(current: Owner) {
        if (owner !== current) return
        current.fence.incrementAndGet()
        worker.postAtFrontOfQueue { sync(current) }
    }

    // Only the worker touches a session's state. The volatile owner and fence
    // close admission immediately, even during a slow framework Binder call.
    private fun sync(current: Owner) {
        if (owner !== current) return
        val fence = current.fence.get()
        val flags = runCatching { permissionFlags(current.app) }.getOrDefault(LOCKED)
        val previous = active
        if (previous != null && previous.valid() && previous.flags == flags &&
            NativeAndroidBridge.nativeNotificationCurrent(current.lease, previous.session, false)
        ) return
        previous?.close()
        NativeAndroidBridge.nativeNotificationDetach(current.lease)
        val source = listener?.takeIf {
            flags and (GRANTED or CONNECTED or LOCKED or UNSUPPORTED) == (GRANTED or CONNECTED)
        }
        fun live() = owner === current && current.fence.get() == fence &&
            NativeAndroidBridge.nativeHostState(current.lease) == "running" &&
            (source == null || listener === source) && permissionFlags(current.app) == flags &&
            owner === current && current.fence.get() == fence
        try {
            afterNotificationBaseline(::live, { source?.baseline().orEmpty() }) { baseline ->
                val session = NativeAndroidBridge.nativeNotificationSession(current.lease, flags)
                if (session <= 0) return@afterNotificationBaseline
                if (!live() || !NativeAndroidBridge.nativeNotificationCurrent(current.lease, session, false)) {
                    NativeAndroidBridge.nativeNotificationDetach(current.lease)
                    return@afterNotificationBaseline
                }
                val next = Session(current, fence, session, flags, source, baseline)
                active = next
                worker.postDelayed(next.checkpoint, 1000)
            }
        } catch (_: Exception) {
            NativeAndroidBridge.nativeNotificationDetach(current.lease)
            if (owner === current && current.fence.get() == fence) {
                worker.postDelayed({ if (current.fence.get() == fence) sync(current) }, 1000)
            }
        }
    }

    fun listening(service: MioCubeNotificationListener): Boolean =
        active?.let { it.valid() && it.source === service } == true

    fun capture(service: MioCubeNotificationListener, block: (NotificationCapture) -> Unit) {
        val session = active ?: return
        if (session.source !== service) return
        session.offer { session.capture?.let(block) }
    }

    fun rankingChanged(service: MioCubeNotificationListener) {
        val session = active ?: return
        if (session.source !== service || !session.ranking.compareAndSet(false, true)) return
        session.offer {
            session.ranking.set(false)
            session.capture?.reconcile()
        }
    }

    fun command(lease: Long, session: Long, json: String?) {
        val received = SystemClock.elapsedRealtime()
        val current = owner?.takeIf { it.lease == lease } ?: return
        // A newly attached native session may post before sync returns.
        if (current.pending.incrementAndGet() > 256) {
            current.pending.decrementAndGet()
            invalidate(current)
            return
        }
        worker.post {
            current.pending.decrementAndGet()
            val live = active?.takeIf { it.host === current && it.session == session && it.valid() }
                ?: return@post
            if (json == null) invalidate(current)
            else live.runChecked { live.command(JSONObject(json), received) }
        }
    }

    fun isMirror(intent: Intent) = intent.action == OPEN

    fun mirrorIntent(intent: Intent, hide: Boolean) {
        if (intent.action != (if (hide) DELETE else OPEN)) return
        val current = active ?: return
        val token = intent.identifier ?: return
        current.offer { current.intent(token, hide) }
    }

    private class Session(
        val host: Owner, val fence: Long, val session: Long, val flags: Int,
        val source: MioCubeNotificationListener?, baseline: Map<String, Long>,
    ) {
        private val app = host.app
        private val manager = checkNotNull(app.getSystemService(NotificationManager::class.java))
        private val mirrors = mutableMapOf<MirrorKey, Mirror>()
        val ranking = AtomicBoolean()
        val capture = source?.let {
            NotificationCapture(it, host.lease, session, baseline, { current(capturing = true) }, ::emit)
        }

        fun valid() = owner === host && host.fence.get() == fence && active === this

        fun current(capturing: Boolean = false): Boolean {
            if (!valid()) return false
            if (permissionFlags(app) != flags) {
                invalidate(host)
                return false
            }
            return NativeAndroidBridge.nativeNotificationCurrent(host.lease, session, capturing) && valid()
        }

        val checkpoint = object : Runnable {
            override fun run() {
                if (!valid()) return
                runChecked {
                    if (!current()) {
                        invalidate(host)
                        return@runChecked
                    }
                    capture?.expire()
                    worker.postDelayed(this, 1000)
                }
            }
        }

        fun offer(block: () -> Unit) {
            if (!valid()) return
            if (host.pending.incrementAndGet() > 256) {
                host.pending.decrementAndGet()
                invalidate(host)
                return
            }
            worker.post {
                host.pending.decrementAndGet()
                if (valid()) runChecked(block)
            }
        }

        fun runChecked(block: () -> Unit) {
            try {
                block()
            } catch (_: Exception) {
                if (valid()) invalidate(host)
            }
        }

        fun close() {
            if (active === this) active = null
            worker.removeCallbacks(checkpoint)
            capture?.close()
            mirrors.keys.forEach { runCatching { manager.cancel(it.tag, MIRROR_ID) } }
            mirrors.clear()
        }

        private fun emit(kind: String, data: JSONObject) {
            if (!valid()) return
            data.put("user_session", session.toString())
            if (!NativeAndroidBridge.nativeNotificationEvent(host.lease, JSONObject().put(kind, data).toString())) {
                invalidate(host)
            }
        }

        fun command(message: JSONObject, received: Long) {
            if (!current()) return
            when {
                message.has("show") -> show(message.getJSONObject("show"), received)
                message.has("hide") -> hide(key(message.getJSONObject("hide")))
                message.has("clear_scope") -> {
                    val scope = message.getJSONObject("clear_scope")
                    mirrors.keys.filter {
                        it.origin == scope.getString("origin_device_id") && it.epoch == scope.getString("epoch")
                    }.forEach(::hide)
                }
                message.has("invoke") -> {
                    val request = message.getJSONObject("invoke")
                    val deadline = received + request.getLong("remaining_ms").coerceIn(0, ACTION_MS)
                    val outcome = try {
                        if (capture == null) "denied" else capture.invoke(request, deadline)
                    } catch (_: SecurityException) {
                        "denied"
                    } catch (_: Exception) {
                        "failed"
                    }
                    if (outcome != null) emit("outcome", JSONObject()
                        .put("epoch", request.getString("epoch"))
                        .put("request_id", request.getString("request_id")).put("outcome", outcome))
                }
            }
        }

        private fun key(data: JSONObject) = MirrorKey(
            data.getString("origin_device_id"), data.getString("epoch"), data.getString("item_id"),
        )

        private class Mirror(val token: String, var revision: String, var hidden: Boolean = false)

        private fun show(data: JSONObject, received: Long) {
            if (flags and POST == 0 || flags and CHANNEL_BLOCKED != 0) return
            val key = key(data)
            val remaining = received + data.getLong("remaining_ms") - SystemClock.elapsedRealtime()
            if (remaining <= 0) return hide(key)
            // A rate-limited or revalidated card still belongs in the feed,
            // but must not create another system notification.
            if (!data.getBoolean("popup") && key !in mirrors) return
            val revision = data.getString("revision")
            val mirror = mirrors.getOrPut(key) {
                check(mirrors.size < MAX_TRACKED)
                Mirror(UUID.randomUUID().toString(), revision)
            }
            if (mirror.hidden) return
            mirror.revision = revision
            val soundEnabled = data.optBoolean("sound_enabled", false)
            val channelId = if (soundEnabled) MIRROR_SOUND_CHANNEL else MIRROR_CHANNEL
            val channel = if (soundEnabled) {
                NotificationChannel(channelId, "其他设备的通知（提醒）", NotificationManager.IMPORTANCE_DEFAULT).apply {
                    setSound(
                        Settings.System.DEFAULT_NOTIFICATION_URI,
                        Notification.AUDIO_ATTRIBUTES_DEFAULT,
                    )
                    enableVibration(true)
                    setShowBadge(false)
                }
            } else {
                NotificationChannel(channelId, "其他设备的通知", NotificationManager.IMPORTANCE_LOW).apply {
                    setSound(null, null)
                    enableVibration(false)
                    setShowBadge(false)
                }
            }
            manager.createNotificationChannel(channel)
            val open = Intent(app, MioCubeAppActivity::class.java).setAction(OPEN)
                .setIdentifier(mirror.token).putExtra("origin_device_id", key.origin)
                .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP)
            val delete = Intent(app, MirrorDismissReceiver::class.java).setAction(DELETE).setIdentifier(mirror.token)
            val immutable = PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
            // Android can retain notification history. Only the in-app feed
            // receives the preview selected by both endpoints, never SystemUI.
            val notification = Notification.Builder(app, channelId)
                .setSmallIcon(android.R.drawable.stat_notify_chat)
                .setContentTitle("MioCube").setContentText("其他设备收到一条通知")
                .setLocalOnly(true).setOnlyAlertOnce(true)
                .setGroup(MIRROR_CHANNEL).setGroupAlertBehavior(Notification.GROUP_ALERT_CHILDREN)
                .setVisibility(Notification.VISIBILITY_SECRET).setTimeoutAfter(remaining)
                .addExtras(Bundle().apply { putBoolean(MIRROR_MARK, true) })
                .setContentIntent(PendingIntent.getActivity(app, 0, open, immutable))
                .setDeleteIntent(PendingIntent.getBroadcast(app, 0, delete, immutable))
                .build()
            if (current()) manager.notify(key.tag, MIRROR_ID, notification)
        }

        fun intent(token: String, hide: Boolean) {
            if (!current()) return
            val (key, mirror) = mirrors.entries.firstOrNull { it.value.token == token } ?: return
            if (mirror.hidden) return
            mirror.hidden = hide
            emit("intent", JSONObject().put("origin_device_id", key.origin).put("epoch", key.epoch)
                .put("item_id", key.item).put("revision", mirror.revision)
                .put("intent", if (hide) "hide_local" else "click"))
        }

        private fun hide(key: MirrorKey) {
            if (mirrors.remove(key) != null) manager.cancel(key.tag, MIRROR_ID)
        }
    }
}
