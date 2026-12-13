package org.miocube.onboarding

import android.app.Activity
import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.res.Configuration
import android.os.Build
import android.os.Looper
import android.os.PersistableBundle
import android.util.Log
import java.security.MessageDigest
import java.util.UUID
import org.json.JSONObject

/** Clipboard access and listener ownership are confined to the main looper. */
internal object AndroidClipboardBridge {
    private const val TAG = "MioCubeClipboard"
    private const val STREAM_PASTE = "org.miocube.onboarding.STREAM_PASTE"
    private const val REMOTE_CLIP = "org.miocube.onboarding.REMOTE_CLIP"
    private const val LOCAL_ONLY_SECRET = "org.miocube.onboarding.LOCAL_ONLY_SECRET"
    private const val WRITE_ID = "org.miocube.onboarding.CLIP_WRITE_ID"
    private const val SENSITIVE = "android.content.extra.IS_SENSITIVE"
    private const val MAX_TEXT_BYTES = 1024 * 1024

    private class Registration(
        val activity: Activity,
        val generation: Long,
        val clipboard: ClipboardManager,
    ) : ClipboardManager.OnPrimaryClipChangedListener {
        var observedClip = false
        var pending: JSONObject? = null

        override fun onPrimaryClipChanged() {
            requireMain()
            if (registration !== this || NativeAndroidBridge.focusedActivity() !== activity ||
                !NativeAndroidBridge.canUseClipboard(generation)
            ) return
            // Account for changes before waking Rust. Reads and conditional writes
            // then use the same observation, even if several wakeups are merged.
            pending = snapshot(this, fromListener = true).takeIf { it.optString("state") == "relayable_text" }
            NativeAndroidBridge.nativeOnClipboardChanged(generation)
        }
    }

    private data class Fingerprint(
        val timestamp: Long,
        val mimeTypes: List<String>,
        val localSecret: Boolean,
        val sensitive: Boolean,
        val remote: Boolean,
        val streamPaste: Boolean,
        val writeId: String?,
        val items: List<Int>,
        val textDigest: List<Byte>?,
    )

    private data class Observed(
        val fingerprint: Fingerprint,
        val itemId: String,
        val classification: Int?,
        val awaitingCallback: Boolean,
    )

    private var registration: Registration? = null
    // Keep the last observation through ordinary focus loss. Timestamp, metadata
    // and digest can still detect copies made while the listener was detached.
    private var observed: Observed? = null
    private var unobservedRemoteWrite: String? = null
    private var nextItem = 0L

    private fun requireMain() = check(Looper.myLooper() === Looper.getMainLooper()) {
        "Android clipboard access must run on the main looper"
    }

    fun attach(activity: Activity, generation: Long) {
        requireMain()
        val previous = registration
        if (previous != null && previous.activity === activity && previous.generation == generation) return
        if (NativeAndroidBridge.focusedActivity() !== activity || !NativeAndroidBridge.canUseClipboard(generation)) return
        if (previous != null) detach(previous.activity, previous.generation)
        // ClipboardManager dispatches queued binder events to its current
        // listener list on main. Give each registration its own manager so an
        // event posted to an old manager cannot reach the replacement listener.
        val clipboard = activity.createConfigurationContext(Configuration())
            .getSystemService(ClipboardManager::class.java) ?: return
        val next = Registration(activity, generation, clipboard)
        try {
            clipboard.addPrimaryClipChangedListener(next)
            registration = next
        } catch (_: SecurityException) {
            Log.w(TAG, "Clipboard listener registration denied")
        }
    }

    fun detach(activity: Activity, generation: Long) {
        requireMain()
        val current = registration ?: return
        if (current.activity !== activity || current.generation != generation) return
        current.pending = null
        registration = null
        observed = observed?.copy(awaitingCallback = false)
        current.clipboard.removePrimaryClipChangedListener(current)
    }

    fun readSnapshot(activity: Activity, generation: Long): String {
        requireMain()
        if (NativeAndroidBridge.clipboardSessionGeneration != generation || generation <= 0L) {
            return unreadable("inactive_session").toString()
        }
        if (NativeAndroidBridge.focusedActivity() !== activity) return unreadable("unfocused").toString()
        if (!NativeAndroidBridge.canUseClipboard(generation)) return unreadable("inactive_session").toString()
        val current = registration?.takeIf { it.activity === activity && it.generation == generation }
            ?: return unreadable("listener_unavailable").toString()
        return snapshot(current).toString()
    }

    fun writeRemoteIfUnchanged(
        activity: Activity,
        generation: Long,
        text: String,
        expectedItemId: String?,
    ): String {
        requireMain()
        if (NativeAndroidBridge.clipboardSessionGeneration != generation || generation <= 0L) {
            return failed("inactive_session")
        }
        if (NativeAndroidBridge.focusedActivity() !== activity) return deferred()
        if (!NativeAndroidBridge.canUseClipboard(generation)) return failed("inactive_session")
        val current = registration?.takeIf { it.activity === activity && it.generation == generation }
            ?: return failed("listener_unavailable")
        current.pending = null
        val local = snapshot(current)
        if (NativeAndroidBridge.focusedActivity() !== activity) return deferred()
        if (!NativeAndroidBridge.canUseClipboard(generation)) return failed("inactive_session")
        if (local.getString("state") == "unreadable") return deferred()
        val matches = if (expectedItemId == null) {
            local.getString("state") == "empty"
        } else {
            local.has("item_id") && local.getString("item_id") == expectedItemId
        }
        if (!matches) return state("skipped_local_changed").put("current", local).toString()
        val itemId = "mio:${UUID.randomUUID()}"
        return try {
            current.clipboard.setPrimaryClip(markedClip(text, itemId, Origin.Relay))
            unobservedRemoteWrite = itemId
            state("written").put("item_id", itemId).toString()
        } catch (_: RuntimeException) {
            failed("system_write_failed")
        }
    }

    fun writeSecretText(text: String): Boolean {
        requireMain()
        // Explicit secret copies remain available when relay is disabled.
        val activity = NativeAndroidBridge.focusedActivity() ?: return false
        val clipboard = activity.getSystemService(ClipboardManager::class.java) ?: return false
        return try {
            registration?.pending = null
            clipboard.setPrimaryClip(markedClip(text, UUID.randomUUID().toString(), Origin.Secret))
            unobservedRemoteWrite = null
            true
        } catch (_: SecurityException) {
            Log.w(TAG, "Local secret clipboard write denied")
            false
        }
    }

    private enum class Origin { Relay, Secret, Stream }

    // Called on the injector worker. Only the immutable system clip crosses
    // threads; registration and observation stay on the main looper.
    fun writeStreamPaste(clipboard: ClipboardManager, text: String) {
        clipboard.setPrimaryClip(markedClip(text, UUID.randomUUID().toString(), Origin.Stream))
    }

    private fun markedClip(text: String, itemId: String, origin: Origin): ClipData =
        ClipData.newPlainText("MioCube", text).apply {
            description.extras = PersistableBundle().apply {
                putString(WRITE_ID, itemId)
                if (origin == Origin.Secret) {
                    putBoolean(SENSITIVE, true)
                    if (Build.VERSION.SDK_INT >= 33) putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true)
                    putBoolean(LOCAL_ONLY_SECRET, true)
                } else if (origin == Origin.Stream) {
                    putBoolean(STREAM_PASTE, true)
                    putBoolean(SENSITIVE, true)
                } else {
                    putBoolean(REMOTE_CLIP, true)
                }
            }
        }

    private fun ClipDescription.sensitive(): Boolean =
        extras?.getBoolean(SENSITIVE) == true ||
            (Build.VERSION.SDK_INT >= 33 && extras?.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE) == true)

    private fun snapshot(current: Registration, fromListener: Boolean = false): JSONObject {
        val pending = current.pending
        current.pending = null
        val metadata: ClipDescription?
        val clip: ClipData?
        try {
            metadata = current.clipboard.primaryClipDescription
            // Metadata is sufficient to reject marked clips. Do not fetch their
            // contents just to observe an ID or confirm a remote write.
            val flags = metadata?.extras
            val metadataOnly = metadata?.sensitive() == true || flags?.getBoolean(LOCAL_ONLY_SECRET) == true ||
                flags?.getBoolean(REMOTE_CLIP) == true || flags?.getBoolean(STREAM_PASTE) == true
            clip = if (metadataOnly) null else current.clipboard.primaryClip
            if (!metadataOnly && metadata != null && clip == null) return unreadable("clip_data_unavailable")
        } catch (_: SecurityException) {
            return unreadable("security_exception")
        }
        if (NativeAndroidBridge.focusedActivity() !== current.activity) return unreadable("unfocused")
        if (!NativeAndroidBridge.canUseClipboard(current.generation)) return unreadable("inactive_session")
        val description = clip?.description ?: metadata
        if (description == null) {
            current.observedClip = true
            observed = null
            unobservedRemoteWrite = null
            return state("empty")
        }
        val extras = description.extras
        val localSecret = extras?.getBoolean(LOCAL_ONLY_SECRET) == true
        val sensitive = description.sensitive()
        val streamPaste = extras?.getBoolean(STREAM_PASTE) == true
        val remote = extras?.getBoolean(REMOTE_CLIP) == true
        val mimeTypes = List(description.mimeTypeCount) { description.getMimeType(it) }
        val items = if (clip != null && !localSecret && !sensitive && !remote && !streamPaste) {
            List(clip.itemCount) {
                val item = clip.getItemAt(it)
                (if (item.uri != null) 1 else 0) or (if (item.intent != null) 2 else 0) or
                    (if (item.htmlText != null) 4 else 0) or (if (item.text != null) 8 else 0)
            }
        } else emptyList()
        val plainText = if (clip != null && items.singleOrNull() == 8 &&
            mimeTypes == listOf(ClipDescription.MIMETYPE_TEXT_PLAIN)
        ) clip.getItemAt(0).text.toString() else null
        // A callback can be queued behind a replacement. Re-read the live
        // text and metadata; reuse the hash only for the exact observed item.
        val last = observed
        val classification = if (Build.VERSION.SDK_INT >= 31) description.classificationStatus else null
        if (!fromListener && pending != null && last != null && plainText != null &&
            last.itemId == pending.getString("item_id") && last.classification == classification &&
            last.fingerprint.timestamp == description.timestamp &&
            last.fingerprint.writeId == extras?.getString(WRITE_ID) &&
            pending.getString("text") == plainText
        ) return pending
        val oversized = plainText != null && plainText.length > MAX_TEXT_BYTES
        val bytes = plainText?.takeUnless { oversized }?.toByteArray(Charsets.UTF_8)
        val fingerprint = Fingerprint(
            description.timestamp, mimeTypes, localSecret, sensitive, remote, streamPaste,
            extras?.getString(WRITE_ID), items,
            bytes?.let { MessageDigest.getInstance("SHA-256").digest(it).toList() },
        )
        // Never allow an un-hashed oversized value to match a conditional write.
        if (oversized) observed = null
        val itemId = observe(fingerprint, classification, fromListener, current.observedClip)
        current.observedClip = true
        return when {
            streamPaste -> nonRelayable(itemId, "sensitive")
            localSecret -> nonRelayable(itemId, "local_secret")
            sensitive -> nonRelayable(itemId, "sensitive")
            remote -> state("mio_cube_owned").put("item_id", itemId)
            plainText == null || bytes == null || bytes.size > MAX_TEXT_BYTES || '\u0000' in plainText ->
                nonRelayable(itemId, "non_plain_text")
            else -> state("relayable_text").put("item_id", itemId).put("text", plainText)
        }
    }

    private fun observe(
        fingerprint: Fingerprint,
        classification: Int?,
        fromListener: Boolean,
        observedInRegistration: Boolean,
    ): String {
        val last = observed
        val newRemoteId = unobservedRemoteWrite?.takeIf { fingerprint.remote && it == fingerprint.writeId }
        unobservedRemoteWrite = null
        val same = last?.fingerprint == fingerprint
        // Android also calls the listener when it finishes classifying the same clip.
        val classified = last?.classification == ClipDescription.CLASSIFICATION_NOT_COMPLETE &&
            classification == ClipDescription.CLASSIFICATION_COMPLETE
        val callbackAccountedFor = last?.awaitingCallback == true || classified ||
            (fingerprint.remote && last?.itemId == fingerprint.writeId)
        val itemId = when {
            newRemoteId != null -> newRemoteId
            last != null && same && (!fromListener || callbackAccountedFor) -> last.itemId
            else -> "local:${++nextItem}"
        }
        observed = Observed(
            fingerprint, itemId, classification,
            awaitingCallback = !fromListener && newRemoteId == null && observedInRegistration &&
                (!same || last?.awaitingCallback == true || classified),
        )
        return itemId
    }

    private fun state(name: String) = JSONObject().put("state", name)

    private fun nonRelayable(itemId: String, reason: String) =
        state("changed_non_relayable").put("item_id", itemId).put("reason", reason)

    private fun unreadable(reason: String): JSONObject {
        Log.d(TAG, "Clipboard unreadable: $reason")
        return state("unreadable").put("reason", reason)
    }

    private fun failed(reason: String): String {
        Log.w(TAG, "Remote clipboard write failed: $reason")
        return state("failed").put("reason", reason).toString()
    }

    private fun deferred(): String {
        Log.d(TAG, "Remote clipboard write deferred: unfocused")
        return state("deferred_unfocused").toString()
    }
}
