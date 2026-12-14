package org.miocube.onboarding

internal const val MIRROR_MARK = "org.miocube.onboarding.MIRROR_V1"
internal const val MIRROR_CHANNEL = "miocube_remote_notifications"
internal const val MIRROR_ID = 0x4d430001
internal const val MAX_TRACKED = 1024
internal const val CARD_MS = 300_000L
internal const val ACTION_MS = 60_000L

// Binder may block while the listener, screen or node changes. Never attach a
// native user until this snapshot is complete and its original owner is live.
internal fun <T> afterNotificationBaseline(
    current: () -> Boolean, baseline: () -> T, publish: (T) -> Unit,
) {
    if (!current()) return
    val snapshot = baseline()
    if (current()) publish(snapshot)
}

internal fun captureAllowed(
    own: String, source: String, op: String?, marked: Boolean, mirrorId: Boolean,
    sameProfile: Boolean, ongoing: Boolean, clearable: Boolean, excluded: Boolean,
): Boolean = source.isNotBlank() && source != own && !op.isNullOrBlank() && op != own && !marked && !mirrorId &&
    sameProfile && !ongoing && clearable && !excluded

internal data class NotificationPreview(val title: String, val body: String)

internal fun prepareNotificationPreview(
    title: CharSequence?, body: CharSequence?, redacted: Boolean, systemText: String?,
): NotificationPreview? {
    // Check both complete fields before applying byte limits.
    if (redacted || body == null || body.length > 8192 || (title?.length ?: 0) > 8192 ||
        body.isBlank() || (systemText != null && systemText.contentEquals(body))
    ) return null
    val rawTitle = title?.toString().orEmpty()
    val rawBody = body.toString()
    if (sensitivePair(rawTitle, rawBody)) return null
    val cleanTitle = cleanNotificationText(rawTitle, 192)
    val cleanBody = cleanNotificationText(rawBody, 512)
    if (cleanBody.isBlank() || sensitivePair(cleanTitle, cleanBody)) return null
    return NotificationPreview(cleanTitle, cleanBody)
}

// Only the cancellation call can fail the dispatch. An unavailable readback
// is not evidence of absence; the removal callback may still confirm it.
internal fun dispatchNotificationDismiss(
    cancel: () -> Unit, stillActive: () -> Boolean, confirmRemoved: () -> Unit,
) {
    cancel()
    val active = try {
        stillActive()
    } catch (_: Exception) {
        return
    }
    if (!active) confirmRemoved()
}

private val sensitiveTerms = listOf(
    "otp", "code", "pin", "passphrase", "secret", "confirm", "cvv", "cvc", "recoverykey",
    "password", "passkey", "onetime", "verif", "auth", "login", "signin", "security",
    "pay", "paid", "bank", "transaction", "transfer", "cardnumber", "fraud", "2fa", "mfa",
    "验证", "驗證", "驗証", "校验", "校驗", "校正码", "动态码", "動態碼", "取件码", "取件碼",
    "通行码", "通行碼", "密钥", "金鑰", "口令", "密码", "密碼", "安全", "登录", "登入",
    "支付", "付款", "扣款", "收款", "银行", "銀行", "交易", "转账", "轉帳", "转帐",
    "轉賬", "信用卡", "認證", "认证", "授权", "授權", "一次性", "取款", "消费", "消費",
    "風險", "风险", "sensitivecontenthidden", "敏感内容", "敏感內容",
)

internal fun sensitiveText(text: String): Boolean = sensitivePair("", text)

private val digitRuns = Regex("[0-9]+")
private val monthDay = Regex("""([-/.年])([0-9]{1,2})([-/.月])([0-9]{1,2})(?![0-9])""")

private fun followedByMonthDay(text: String, end: Int): Boolean {
    val date = monthDay.matchAt(text, end) ?: return false
    val (first, month, second, day) = date.destructured
    val middle = if (first == "年") "月" else first
    return second == middle && month.toInt() in 1..12 && day.toInt() in 1..31
}

private fun Char.isAsciiAlphanumeric() = this in '0'..'9' || this in 'a'..'z' || this in 'A'..'Z'

private fun hasOtpNumber(text: String): Boolean {
    var groupEnd: Int? = null
    for (run in digitRuns.findAll(text)) {
        val start = run.range.first
        val end = run.range.last + 1
        if (text.getOrNull(start - 1)?.isAsciiAlphanumeric() == true ||
            text.getOrNull(end)?.isAsciiAlphanumeric() == true
        ) continue
        val length = end - start
        if (length == 4 && followedByMonthDay(text, end)) continue
        if (length in 4..8) return true
        // A 4-digit group already qualifies alone; only 3+3 needs a pair.
        if (length == 3) {
            if (groupEnd != null && start == groupEnd + 1 && text[groupEnd] in "- ") return true
            groupEnd = end
        }
    }
    return false
}

private fun normalizeField(text: String) = buildString {
    for (ch in text) {
        when {
            ch in '！'..'～' -> append(ch - 0xfee0)
            ch.isISOControl() && ch !in '\t'..'\r' && ch != '\u0085' -> continue
            ch.isWhitespace() || ch == '\u0085' -> append(' ')
            ch == '\u00ad' || ch == '\u061c' || ch in '\u200b'..'\u200f' ||
                ch in '\u202a'..'\u202e' || ch in '\u2060'..'\u206f' || ch == '\ufeff' -> continue
            else -> append(ch)
        }
    }
}

private fun sensitivePair(title: String, body: String): Boolean {
    if (title.length > 8192 || body.length > 8192 ||
        title.toByteArray().size + body.toByteArray().size > 8192
    ) return true
    // Keywords can span fields; numeric runs and groups must not.
    val normalizedTitle = normalizeField(title)
    val normalizedBody = normalizeField(body)
    if (hasOtpNumber(normalizedTitle) || hasOtpNumber(normalizedBody)) return true
    val folded = (normalizedTitle + normalizedBody).filter(Char::isLetterOrDigit).lowercase()
    return sensitiveTerms.any(folded::contains)
}

internal fun cleanNotificationText(raw: CharSequence?, limit: Int): String {
    val text = raw?.toString() ?: return ""
    val out = StringBuilder()
    var bytes = 0
    var offset = 0
    while (offset < text.length) {
        val cp = text.codePointAt(offset)
        offset += Character.charCount(cp)
        if (Character.isISOControl(cp) || Character.getType(cp) == Character.FORMAT.toInt() ||
            cp in 0xd800..0xdfff || cp in 0x2028..0x2029
        ) continue
        bytes += when {
            cp < 0x80 -> 1
            cp < 0x800 -> 2
            cp < 0x10000 -> 3
            else -> 4
        }
        if (bytes > limit) break
        out.appendCodePoint(cp)
    }
    return out.toString().trim()
}

internal fun replyAllowed(
    inputs: Int, dataOnly: Boolean, freeForm: Boolean, immutable: Boolean, needsUnlock: Boolean,
): Boolean = inputs == 1 && !dataOnly && freeForm && !immutable && !needsUnlock

internal data class MirrorKey(val origin: String, val epoch: String, val item: String) {
    val tag get() = "miocube:remote:$origin:$epoch:$item"
}

// Worker-confined. Baseline keys have no lifetime and cannot be promoted by
// ranking updates, rebind callbacks or a new subscription.
internal class NotificationHandles<R : Any>(val lease: Long, val session: Long) {
    class Entry<R : Any>(
        val key: String, val lifetime: Long, val revision: Long, val posted: Long,
        val expires: Long, val actionExpires: Long, val clearable: Boolean,
        val masked: Boolean, var reply: R?,
    ) {
        fun current(revision: Long, deadline: Long, now: Long) =
            this.revision == revision && clearable && now < minOf(deadline, expires, actionExpires)

        fun consumeReply(): R? = reply.also { reply = null }
    }

    private val suppressed = mutableMapOf<String, Long>()
    private val entries = mutableMapOf<String, Entry<R>>()
    private var next = 0L
    private var closed = false

    fun suppress(key: String, posted: Long = 0) {
        check(!closed && suppressed.size < MAX_TRACKED)
        suppressed[key] = posted
    }

    fun keys() = entries.keys.toTypedArray()
    fun known(key: String) = entries[key]
    fun find(lifetime: Long) = entries.values.firstOrNull { it.lifetime == lifetime }

    fun post(key: String, posted: Long, now: Long, clearable: Boolean, reply: R?, masked: Boolean = false): Entry<R>? {
        val old = entries[key]
        if (closed || key in suppressed || (old == null && (!clearable || entries.size >= MAX_TRACKED))) return null
        if (old != null && (now >= old.expires || !old.clearable || posted < old.posted)) return null
        old?.reply = null
        val updated = Entry<R>(
            key, old?.lifetime ?: ++next, (old?.revision ?: 0L) + 1, posted,
            old?.expires ?: (now + CARD_MS), now + ACTION_MS, clearable, masked,
            if (clearable && !masked) reply else null,
        )
        entries[key] = updated
        return updated
    }

    fun remove(key: String, posted: Long): Entry<R>? {
        if (posted < (suppressed[key] ?: 0L)) return null
        suppressed.remove(key)
        val current = entries[key] ?: return null
        if (posted < current.posted) return null
        current.reply = null
        return entries.remove(key)
    }

    fun expire(now: Long) {
        entries.values.forEach { if (now >= minOf(it.expires, it.actionExpires)) it.reply = null }
    }

    fun close() {
        closed = true
        entries.values.forEach { it.reply = null }
        entries.clear()
        suppressed.clear()
    }
}
