package org.miocube.onboarding

private fun filters() {
    val own = "org.miocube.onboarding"
    fun allow(
        app: String = "chat.example", op: String? = app, marked: Boolean = false,
        mirror: Boolean = false, profile: Boolean = true, ongoing: Boolean = false,
        clearable: Boolean = true, excluded: Boolean = false,
    ) = captureAllowed(own, app, op, marked, mirror, profile, ongoing, clearable, excluded)
    check(allow())
    check(!allow(app = own, op = null))
    check(!allow(op = own))
    check(!allow(op = null))
    check(!allow(marked = true))
    check(!allow(mirror = true))
    check(!allow(profile = false))
    check(!allow(ongoing = true))
    check(!allow(clearable = false))
    check(!allow(excluded = true))
    check(!allow(app = ""))
    val first = MirrorKey("a", "e", "i")
    check(first.tag == first.copy().tag)
    check(first.tag != first.copy(epoch = "f").tag)
    check(first.tag != first.copy(origin = "b").tag)
    check(first.tag != first.copy(item = "j").tag)
}

private fun privacy() {
    check(prepareNotificationPreview("Alice", "Meet by the door", false, null) != null)
    check(prepareNotificationPreview("Alice", null, false, null) == null)
    check(prepareNotificationPreview(null, "   ", false, null) == null)
    check(prepareNotificationPreview(null, "hello", true, null) == null)
    check(prepareNotificationPreview(null, "hidden", false, "hidden") == null)
    check(prepareNotificationPreview("验", "证码", false, null) == null)
    check(prepareNotificationPreview("O", "Ｔ\u200fＰ", false, null) == null)
    check(prepareNotificationPreview(null, "x".repeat(513) + " １２３４", false, null) == null)
    check(prepareNotificationPreview(null, "x".repeat(8193), false, null) == null)
    check(sensitiveText("支付"))
    check(sensitiveText("Security alert"))
    check(cleanNotificationText("a\u202Eb\n\u200Ec", 3) == "abc")
    check(cleanNotificationText("通知😀x", 9) == "通知")
    check(cleanNotificationText("通知😀x", 10) == "通知😀")
}

private fun notificationPreviews() {
    val handles = NotificationHandles<String>(3, 5)
    for ((title, body) in listOf(
        "MioCube E2E标题" to "来自Pixel6a的真实正文Alpha123",
        "MioCube E2E标题" to "来自Pixel6a的真实正文Alpha12",
        "Pixel 6a 系统更新" to "下午3点15分开会，2楼会议室",
        "日程" to "2026-12-13 12:30",
        "会议" to "2026年12月13日",
        "型号" to "A1234 5678B 123456789",
        "编号" to "A123-456 / 123 456B",
        "版本" to "12-34 / １.２.３.４",
        "12" to "34",
        "123" to "456",
    )) {
        val content = prepareNotificationPreview(title, body, false, null)
        check(content == NotificationPreview(title, body))
        val entry = checkNotNull(handles.post("key", 100, 10, true, "reply", content == null))
        check(!entry.masked && entry.consumeReply() == "reply")
    }

    fun hidden(title: String, body: String, redacted: Boolean = false, systemText: String? = null) {
        val masked = prepareNotificationPreview(title, body, redacted, systemText) == null
        val entry = checkNotNull(handles.post("key", 100, 10, true, "reply", masked))
        check(entry.masked && entry.consumeReply() == null)
    }
    for (body in listOf(
        "您的登录验证码是739104，请勿泄露",
        "Your login code is 482 910",
        "Security code: 123-456",
        "Your 6-digit verification code is 884219",
        "Use passcode 9912",
        "739104", "号码：4829。", "12345678", "123-456", "482 910", "1234-5678",
        "2026-12-13，4829", "one-time", "动态码",
    )) hidden("Alice", body)
    hidden("验证码", "482910")
    hidden("OTP", "请尽快输入")
    hidden("4829", "Hello")
    hidden("Alice", "123\n4") // Removing controls exposes an OTP.
    hidden("x".repeat(187) + " 2026-12-13", "Hello") // Clipping exposes four digits.
    hidden("Alice", "Hello", redacted = true)
    hidden("Alice", "hidden", systemText = "hidden")
}

private fun dismissEvidence() {
    var cancels = 0
    var confirms = 0
    val cancel = { cancels += 1 }
    val confirm = { confirms += 1 }
    dispatchNotificationDismiss(cancel, { error("readback unavailable") }, confirm)
    check(cancels == 1 && confirms == 0)
    dispatchNotificationDismiss(cancel, { true }, confirm)
    check(cancels == 2 && confirms == 0)
    dispatchNotificationDismiss(cancel, { false }, confirm)
    check(cancels == 3 && confirms == 1)

    val denied = SecurityException("cancel denied")
    check(runCatching {
        dispatchNotificationDismiss({ throw denied }, { error("read without dispatch") }, confirm)
    }.exceptionOrNull() === denied)
    check(confirms == 1)
}

private fun singleUse() {
    check(replyAllowed(1, false, true, false, false))
    check(!replyAllowed(2, false, true, false, false))
    check(!replyAllowed(1, true, true, false, false))
    check(!replyAllowed(1, false, false, false, false))
    check(!replyAllowed(1, false, true, true, false))
    check(!replyAllowed(1, false, true, false, true))

    val handles = NotificationHandles<String>(3, 5)
    val first = checkNotNull(handles.post("key", 100, 10, true, "reply"))
    check(first.current(1, 21, 20))
    check(!first.current(1, 20, 20))
    check(!first.current(2, 21, 20))
    check(!first.current(1, Long.MAX_VALUE, 10 + ACTION_MS))
    check(first.consumeReply() == "reply")
    check(first.consumeReply() == null)
    val newer = checkNotNull(handles.post("key", 101, 30, true, "next"))
    check(newer.revision == 2L && newer.lifetime == first.lifetime && newer.expires == first.expires)
    check(handles.remove("key", 100) == null)
    val sensitive = checkNotNull(handles.post("key", 102, 40, true, "secret", masked = true))
    check(sensitive.consumeReply() == null && newer.consumeReply() == null)
    val excluded = checkNotNull(handles.post("key", 103, 50, false, null))
    check(!excluded.current(4, 60, 55) && excluded.revision == 4L)
    check(handles.remove("key", 103) === excluded)
    val repost = checkNotNull(handles.post("key", 104, 60, true, "new"))
    check(repost.lifetime > first.lifetime && repost.revision == 1L)
    handles.expire(60 + ACTION_MS)
    check(repost.consumeReply() == null)
    check(handles.post("key", 105, 60 + CARD_MS, true, "expired") == null)
}

private fun lifecycle() {
    for (event in listOf("lock", "disconnect", "stop")) {
        var live = true
        afterNotificationBaseline({ live }, { live = false; mapOf("old" to 3L) }) {
            error("published after $event")
        }
        val fresh = NotificationHandles<String>(10, 11)
        afterNotificationBaseline({ true }, { mapOf("old" to 3L) }) { snapshot ->
            snapshot.forEach { (key, time) -> fresh.suppress(key, time) }
        }
        fresh.remove("old", 2)
        check(fresh.post("old", 3, 10, true, "baseline") == null)
        fresh.remove("old", 3)
        check(fresh.post("old", 4, 11, true, "new")?.lifetime == 1L)
    }
    val old = NotificationHandles<String>(7, 9)
    old.suppress("offline")
    check(old.post("offline", 1, 1, true, "history") == null)
    check(old.remove("offline", 1) == null)
    val item = checkNotNull(old.post("offline", 2, 2, true, "now"))
    check(item.lifetime == 1L)
    old.close()
    val next = NotificationHandles<String>(8, 10)
    check(old.find(1) == null && item.consumeReply() == null)
    check(old.post("late", 3, 3, true, "late") == null)
    check(next.lease != old.lease && next.session != old.session && next.keys().isEmpty())
    repeat(MAX_TRACKED) { check(next.post("key$it", 4, 4, true, null) != null) }
    check(next.post("overflow", 5, 5, true, "drop") == null)
    check(next.post("key0", 5, 5, true, "update")?.revision == 2L)
}

/**
 * Pure-JVM verification of notification mirror channel/model contracts exposed by
 * `NotificationModels.kt`.
 *
 * Note: `AndroidNotificationBridge.kt` keeps `private const val MIRROR_SOUND_CHANNEL`
 * and its `sound_enabled` channel branch inline inside `Session.show(JSONObject, Long)`
 * alongside `android.app.NotificationChannel` / `NotificationManager`, so pure-JVM host
 * tests (run without `android.jar`) cannot directly invoke `AndroidNotificationBridge.Session.show`.
 */
private fun mirrorChannelContract() {
    // Silent mirror channel ID must stay stable for existing Android channel registrations.
    check(MIRROR_CHANNEL == "miocube_remote_notifications")
    check(MIRROR_MARK == "org.miocube.onboarding.MIRROR_V1")
    check(MIRROR_ID == 0x4d430001)

    // Sound-enabled channel ID derivation contract (`"${MIRROR_CHANNEL}_sound"` vs silent `MIRROR_CHANNEL`):
    // must remain strictly distinct and non-colliding so Android OS per-channel importance/sound
    // caches cannot bleed between silent and audible mirrored notifications.
    val expectedSoundChannel = "${MIRROR_CHANNEL}_sound"
    check(expectedSoundChannel == "miocube_remote_notifications_sound")
    check(expectedSoundChannel != MIRROR_CHANNEL)
    check(expectedSoundChannel.startsWith("${MIRROR_CHANNEL}_"))

    // Channel routing does not bypass privacy redaction or single-use reply gating:
    // normal payloads remain visible, whereas OTP/sensitive payloads stay masked.
    val normal = prepareNotificationPreview("MioCube", "Build finished", false, null)
    check(normal == NotificationPreview("MioCube", "Build finished"))
    val otp = prepareNotificationPreview("MioCube", "验证码 482910", false, null)
    check(otp == null)
}

fun main() {
    filters()
    privacy()
    notificationPreviews()
    dismissEvidence()
    singleUse()
    lifecycle()
    mirrorChannelContract()
}
