package org.miocube.onboarding

internal const val MIRROR_MARK = "org.miocube.onboarding.MIRROR_V1"
internal const val MIRROR_CHANNEL = "miocube_remote_notifications"
internal const val MIRROR_ID = 0x4d430001
internal const val MAX_TRACKED = 1024
internal const val CARD_MS = 300_000L
internal const val ACTION_MS = 60_000L

internal fun captureAllowed(
    own: String, source: String, op: String?, marked: Boolean, mirrorId: Boolean,
    sameProfile: Boolean, ongoing: Boolean, clearable: Boolean, excluded: Boolean,
): Boolean = source.isNotBlank() && source != own && op != own && !marked && !mirrorId &&
    sameProfile && !ongoing && clearable && !excluded

// Check the complete, adjacent fields before applying byte limits.
internal fun maskedPreview(
    title: CharSequence?, body: CharSequence?, redacted: Boolean, systemText: String?,
): Boolean {
    if (redacted || body == null || body.length > 8192 || (title?.length ?: 0) > 8192 ||
        body.isBlank() || (systemText != null && systemText.contentEquals(body))
    ) return true
    return sensitiveText(title?.toString().orEmpty() + body)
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

internal fun sensitiveText(text: String): Boolean {
    if (text.length > 8192 || text.toByteArray().size > 8192) return true
    val normalized = java.text.Normalizer.normalize(text, java.text.Normalizer.Form.NFKC)
    if (normalized.codePoints().filter {
            Character.getType(it) in Character.DECIMAL_DIGIT_NUMBER.toInt()..Character.OTHER_NUMBER.toInt()
        }.limit(4).count() >= 4
    ) return true
    val folded = normalized.filter(Char::isLetterOrDigit).lowercase()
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

    private val suppressed = mutableSetOf<String>()
    private val entries = mutableMapOf<String, Entry<R>>()
    private var next = 0L
    private var closed = false

    fun suppress(key: String) {
        check(!closed && suppressed.size < MAX_TRACKED)
        suppressed.add(key)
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
