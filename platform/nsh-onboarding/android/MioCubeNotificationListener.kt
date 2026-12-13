package org.miocube.onboarding

import android.app.Notification
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.RemoteInput
import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.os.Process
import android.os.SystemClock
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import org.json.JSONObject

class MioCubeNotificationListener : NotificationListenerService() {
    override fun onListenerConnected() = AndroidNotificationBridge.connected(this)
    override fun onListenerDisconnected() = AndroidNotificationBridge.disconnected(this)

    override fun onDestroy() {
        AndroidNotificationBridge.disconnected(this)
        super.onDestroy()
    }

    override fun onNotificationPosted(sbn: StatusBarNotification) {
        if (!AndroidNotificationBridge.listening(this)) return
        val key = sbn.key.takeIf { it.length <= 1024 } ?: return
        val time = sbn.postTime
        // Never enqueue the SBN, extras, action or RankingMap. Even an excluded
        // update needs to invalidate a formerly eligible revision.
        val eligible = runCatching { eligible(sbn) }.getOrDefault(false)
        AndroidNotificationBridge.capture(this) { it.post(key, time, eligible) }
    }

    override fun onNotificationRemoved(sbn: StatusBarNotification) {
        val key = sbn.key.takeIf { it.length <= 1024 } ?: return
        val time = sbn.postTime
        AndroidNotificationBridge.capture(this) { it.removed(key, time) }
    }

    override fun onNotificationRankingUpdate(rankingMap: RankingMap) {
        AndroidNotificationBridge.rankingChanged(this)
    }

    internal fun eligible(sbn: StatusBarNotification): Boolean {
        if (Build.VERSION.SDK_INT < 33 || sbn.packageName == packageName || sbn.opPkg == packageName ||
            sbn.user != Process.myUserHandle() || sbn.uid % 100000 < 10000
        ) return false
        val n = sbn.notification
        return captureAllowed(
            packageName, sbn.packageName, sbn.opPkg, n.extras.containsKey(MIRROR_MARK),
            sbn.id == MIRROR_ID && sbn.tag?.startsWith("miocube:remote:") == true,
            sbn.user == Process.myUserHandle(), sbn.isOngoing, sbn.isClearable,
            n.flags and (Notification.FLAG_FOREGROUND_SERVICE or Notification.FLAG_GROUP_SUMMARY) != 0 ||
                n.visibility != Notification.VISIBILITY_PUBLIC || n.category.isNullOrBlank() || n.category in excluded ||
                sbn.packageName == "android" || sbn.packageName == "com.android.systemui",
        )
    }

    internal fun visible(sbn: StatusBarNotification): Boolean {
        if (!eligible(sbn)) return false
        val ranking = Ranking()
        if (currentRanking?.getRanking(sbn.key, ranking) != true) return false
        return !ranking.isSuspended && ranking.importance != NotificationManager.IMPORTANCE_NONE &&
            ranking.lockscreenVisibilityOverride != Notification.VISIBILITY_SECRET &&
            ranking.lockscreenVisibilityOverride != Notification.VISIBILITY_PRIVATE
    }

    internal fun baseline(): Map<String, Long> {
        val result = mutableMapOf<String, Long>()
        for (sbn in checkNotNull(activeNotifications)) {
            if (sbn.key.length <= 1024 && sbn.user == Process.myUserHandle()) {
                check(result.size < MAX_TRACKED)
                result[sbn.key] = sbn.postTime
            }
        }
        return result
    }

    private companion object {
        val excluded = setOf(
            Notification.CATEGORY_CALL, Notification.CATEGORY_ALARM, Notification.CATEGORY_NAVIGATION,
            Notification.CATEGORY_TRANSPORT, Notification.CATEGORY_PROGRESS, Notification.CATEGORY_SYSTEM,
        )
    }
}

private class Reply(val intent: PendingIntent, val input: RemoteInput)

private fun singleReply(sbn: StatusBarNotification): Reply? {
    val actions = sbn.notification.actions ?: return null
    if (actions.size > 16 || actions.any { !it.dataOnlyRemoteInputs.isNullOrEmpty() }) return null
    val action = actions.filter { !it.remoteInputs.isNullOrEmpty() }.singleOrNull() ?: return null
    val inputs = action.remoteInputs ?: return null
    val input = inputs.singleOrNull() ?: return null
    val intent = action.actionIntent ?: return null
    if (intent.creatorPackage != sbn.packageName || intent.creatorUid != sbn.uid || intent.isActivity ||
        input.resultKey.isNullOrBlank() || input.resultKey.length > 256 ||
        (action.semanticAction != Notification.Action.SEMANTIC_ACTION_NONE &&
            action.semanticAction != Notification.Action.SEMANTIC_ACTION_REPLY) ||
        !replyAllowed(inputs.size, input.isDataOnly, input.allowFreeFormInput,
            intent.isImmutable, action.isAuthenticationRequired)
    ) return null
    return Reply(intent, input)
}

// All Binder queries and OS actions run on the notification worker.
internal class NotificationCapture(
    private val listener: MioCubeNotificationListener,
    lease: Long,
    session: Long,
    baseline: Map<String, Long>,
    private val permitted: () -> Boolean,
    private val emit: (String, JSONObject) -> Unit,
) {
    private val handles = NotificationHandles<Reply>(lease, session)
    private val redactedText by lazy {
        if (Build.VERSION.SDK_INT < 35) null else runCatching {
            val resources = listener.resources
            val id = resources.getIdentifier("redacted_notification_message", "string", "android")
            if (id == 0) null else resources.getString(id)
        }.getOrNull()
    }

    init {
        baseline.forEach { (key, posted) -> handles.suppress(key, posted) }
    }

    fun close() = handles.close()
    fun expire() = handles.expire(if (permitted()) SystemClock.elapsedRealtime() else Long.MAX_VALUE)

    private fun active(key: String) = checkNotNull(listener.getActiveNotifications(arrayOf(key)))
        .singleOrNull { it.key == key }

    fun removed(key: String, posted: Long) {
        val old = handles.remove(key, posted) ?: return
        // LocalRemove also confirms any still-pending Dismiss for this lifetime.
        emit("remove", JSONObject().put("lifetime", old.lifetime.toString()))
    }

    fun reconcile() {
        val keys = handles.keys()
        if (keys.isEmpty() || !permitted()) return
        val live = checkNotNull(listener.getActiveNotifications(keys)).associateBy { it.key }
        for (key in keys) {
            val old = handles.known(key) ?: continue
            val sbn = live[key]
            if (sbn == null) removed(key, old.posted)
            else if (old.clearable && !listener.visible(sbn)) post(key, sbn.postTime, false)
            else if (old.clearable && !old.masked && masked(sbn.notification)) post(key, sbn.postTime, true)
        }
    }

    private fun masked(n: Notification): Boolean {
        val extras = n.extras
        return maskedPreview(
            extras.getCharSequence(Notification.EXTRA_TITLE), extras.getCharSequence(Notification.EXTRA_TEXT),
            extras.getBoolean("android.redacted") || extras.getBoolean("android.isSensitive") ||
                extras.getBoolean("android.content.extra.IS_SENSITIVE") ||
                (Build.VERSION.SDK_INT >= 35 && extras.getBoolean("android.sensitiveContent")),
            redactedText,
        )
    }

    fun post(key: String, posted: Long, eligible: Boolean) {
        if (!eligible && handles.known(key) == null) return
        if (!permitted()) return
        val sbn = if (eligible) active(key) else null
        if (sbn != null && sbn.postTime != posted) return
        val source = sbn?.takeIf { listener.visible(it) }
        val app = source?.packageName.orEmpty()
        val label = if (source == null) "" else runCatching {
            val pm = listener.packageManager
            pm.getApplicationLabel(pm.getApplicationInfo(app, 0)).toString()
        }.getOrDefault("App")
        val unsafeLabel = sensitiveText(label)
        val name = if (unsafeLabel || label == app) "App" else cleanNotificationText(label, 96).ifBlank { "App" }
        val n = source?.notification
        val hidden = n == null || unsafeLabel || masked(n)
        val title = if (hidden) "" else cleanNotificationText(n?.extras?.getCharSequence(Notification.EXTRA_TITLE), 192)
        val preview = if (hidden) "" else cleanNotificationText(n?.extras?.getCharSequence(Notification.EXTRA_TEXT), 512)
        val sensitive = hidden || preview.isBlank() || sensitiveText(title + preview)
        val reply = if (!sensitive && source != null) singleReply(source) else null
        val entry = handles.post(key, posted, SystemClock.elapsedRealtime(), source != null, reply, sensitive) ?: return
        val dto = JSONObject()
            .put("lifetime", entry.lifetime.toString()).put("revision", entry.revision.toString())
            .put("app_id", app).put("app_name", name)
            .put("source", if (source == null) "unknown" else "ordinary")
            .put("ongoing", false).put("foreground_service", false).put("clearable", entry.clearable)
            .put("private_or_hidden", source == null).put("sensitive", sensitive)
            .put("single_remote_input", reply != null)
        if (!sensitive) dto.put("title", title).put("preview", preview)
        if (permitted()) emit("post", JSONObject().put("post", dto))
    }

    fun invoke(request: JSONObject, deadline: Long): String? {
        val entry = handles.find(request.getLong("lifetime")) ?: return "stale"
        val revision = request.getLong("revision")
        fun valid() = entry.current(revision, deadline, SystemClock.elapsedRealtime())
        if (!valid()) return "stale"
        fun authorize(reply: Reply? = null): String? {
            if (!permitted()) return "denied"
            val start = SystemClock.elapsedRealtime()
            val remaining = AndroidNotificationBridge.checkInvocation(
                handles.lease, handles.session, request.getJSONObject("check").toString(),
            )
            if (remaining <= 0) return if (remaining < 0) "stale" else "denied"
            val latest = active(entry.key) ?: return "stale"
            if (latest.postTime != entry.posted) return "stale"
            if (!listener.visible(latest) || !latest.isClearable) return "denied"
            if (reply != null) {
                if (masked(latest.notification)) return "denied"
                val current = singleReply(latest) ?: return "stale"
                if (current.intent != reply.intent || current.input.resultKey != reply.input.resultKey) return "stale"
            }
            if (!permitted()) return "denied"
            if (!entry.current(revision, minOf(deadline, start + remaining), SystemClock.elapsedRealtime())) {
                return "stale"
            }
            return null
        }
        if (!permitted()) return "denied"
        val sbn = active(entry.key) ?: return "stale"
        if (sbn.postTime != entry.posted) return "stale"
        if (!listener.visible(sbn) || !sbn.isClearable) return "denied"
        if (request.optString("action") == "dismiss") {
            authorize()?.let { return it }
            listener.cancelNotification(entry.key)
            // Do not infer success from cancelNotification returning. A delayed
            // removal is confirmed by onNotificationRemoved, or times out in core.
            if (active(entry.key) == null) removed(entry.key, entry.posted)
            return null
        }
        val text = request.getJSONObject("action").getJSONObject("reply").getString("text")
        if (text.isBlank() || text.toByteArray().size > 1024 || sensitiveText(text)) return "denied"
        if (masked(sbn.notification)) return "denied"
        val action = singleReply(sbn) ?: return "unsupported"
        val original = entry.reply ?: return "stale"
        if (action.intent != original.intent || action.input.resultKey != original.input.resultKey) return "stale"
        val fill = Intent()
        val results = Bundle().apply { putCharSequence(action.input.resultKey, text) }
        RemoteInput.addResultsToIntent(arrayOf(action.input), fill, results)
        authorize(original)?.let { return it }
        if (entry.consumeReply() !== original) return "stale"
        original.intent.send(listener, 0, fill)
        return "dispatched"
    }
}
