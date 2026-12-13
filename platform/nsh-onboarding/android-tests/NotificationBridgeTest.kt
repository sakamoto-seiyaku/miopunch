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
    check(!maskedPreview("Alice", "Meet by the door", false, null))
    check(maskedPreview("Alice", null, false, null))
    check(maskedPreview(null, "   ", false, null))
    check(maskedPreview(null, "hello", true, null))
    check(maskedPreview(null, "hidden", false, "hidden"))
    check(maskedPreview("验", "证码", false, null))
    check(maskedPreview("O", "Ｔ\u200fＰ", false, null))
    check(maskedPreview(null, "x".repeat(513) + " １.２.３.４", false, null))
    check(maskedPreview(null, "x".repeat(8193), false, null))
    check(sensitiveText("支付"))
    check(sensitiveText("Security alert"))
    check(cleanNotificationText("a\u202Eb\n\u200Ec", 3) == "abc")
    check(cleanNotificationText("通知😀x", 9) == "通知")
    check(cleanNotificationText("通知😀x", 10) == "通知😀")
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

fun main() {
    filters()
    privacy()
    singleUse()
    lifecycle()
}
