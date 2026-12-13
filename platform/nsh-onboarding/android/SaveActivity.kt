package org.miocube.onboarding

import android.app.Activity
import android.app.AlertDialog
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.provider.DocumentsContract
import android.widget.Toast
import org.json.JSONObject
import java.io.DataInputStream
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.security.MessageDigest
import java.util.UUID
import java.util.concurrent.Executors

private const val MAX_CARD_BYTES = 1024 * 1024

private sealed interface PickerAction {
    data object Ready : PickerAction
    data class Warn(val message: String, val warnings: Map<String, String> = emptyMap()) : PickerAction
    data class Failed(val message: String) : PickerAction
}

// Only the serialized export worker reads these bytes. Neither a saved path
// nor a prior successful check is evidence that the origin is still live.
private class ClaimedCard(private val path: String?, private val validate: (ByteArray) -> Boolean) {
    fun read(): ByteArray {
        val source = File(path ?: throw IOException("导出请求已失效，请重新导出恢复卡。"))
        val size = source.length()
        if (size !in 1L..MAX_CARD_BYTES.toLong()) throw IOException("暂存恢复卡缺失或长度无效。")
        val ciphertext = ByteArray(size.toInt())
        DataInputStream(source.inputStream().buffered()).use { input ->
            input.readFully(ciphertext)
            if (input.read() != -1) throw IOException("暂存恢复卡长度已变化。")
        }
        if (!validate(ciphertext)) throw IOException("暂存恢复卡已改变或原节点已停止，请重新导出。")
        return ciphertext
    }

    fun prepare(warning: String, fail: (String) -> Unit): PickerAction = try {
        read()
        if (warning.isEmpty()) PickerAction.Ready else PickerAction.Warn(warning)
    } catch (error: Exception) {
        val message = listOf(warning, error.message ?: "无法准备恢复卡导出。")
            .filter { it.isNotEmpty() }.joinToString("\n\n")
        fail(message)
        PickerAction.Failed(message)
    }
}

private fun warningDue(phase: String, acknowledged: Boolean) =
    phase == "CORRUPT_UNDELETED" && !acknowledged

private fun compensationMessage(reason: String, uri: String?, deleted: Boolean): String =
    if (deleted) reason else "$reason 文档为空、损坏或不完整，不可用作恢复卡备份；请手动删除：$uri"

private fun verifyDocument(stream: InputStream, ciphertext: ByteArray) {
    val verified = ByteArray(ciphertext.size)
    DataInputStream(stream.buffered()).use { input ->
        input.readFully(verified)
        if (input.read() != -1 || !verified.contentEquals(ciphertext)) {
            throw IOException("保存文档与原恢复卡内容不一致。")
        }
    }
}

@Suppress("DEPRECATION")
class SaveActivity : Activity() {
    private var key: String? = null
    private var owner = ""
    private var pickerLaunched = false
    private var submitted = false
    private var warning: AlertDialog? = null

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        NativeAndroidBridge.loadLibrary()
        val transaction = intent.data?.lastPathSegment
        if (transaction == null) {
            finish()
            return
        }
        key = transaction
        owner = state?.getString("owner") ?: UUID.randomUUID().toString()
        pickerLaunched = state?.getBoolean("pickerLaunched") ?: false
        submitted = state?.getBoolean("submitted") ?: false
        if (owners.putIfAbsent(transaction, owner)?.let { it != owner } == true) {
            key = null
            finish()
            return
        }

        val app = applicationContext
        val restoredPicker = pickerLaunched
        val restoredSubmission = submitted
        worker.execute {
            val matching = readJournal(app, transaction)
            val attached = matching?.takeIf { it.process == process }
            when {
                matching?.terminal == true -> showResult(matching)
                // A re-created Activity may still get the picker result even after process
                // death. Let that result enter export(), which won't trust the old source.
                restoredPicker && !restoredSubmission &&
                    matching?.uri == null -> Unit
                restoredSubmission || restoredPicker || matching?.uri != null -> {
                    val recovered = matching?.let { recoverInterrupted(app, it) }
                    val message = recovered?.result ?: "导出未完成，请重新导出恢复卡。"
                    failed(transaction, message)
                    if (recovered == null) showAndFinish(message) else showResult(recovered)
                }
                else -> renderPicker(preparePicker(app, transaction, attached))
            }
        }
    }

    private fun renderPicker(action: PickerAction): Unit = runOnUiThread {
        if (isDestroyed || isFinishing || pickerLaunched || submitted) return@runOnUiThread
        when (action) {
            PickerAction.Ready -> launchPicker()
            is PickerAction.Failed -> {
                submitted = true
                showAndFinish(action.message)
            }
            is PickerAction.Warn -> {
                warning = AlertDialog.Builder(this).setTitle("上次恢复卡导出未完成")
                    .setMessage(action.message)
                    .setPositiveButton("继续导出") { _, _ ->
                        val transaction = key ?: return@setPositiveButton
                        val app = applicationContext
                        worker.execute {
                            renderPicker(preparePicker(app, transaction, readJournal(app, transaction), action.warnings))
                        }
                    }
                    .setOnCancelListener { finishExport() }
                    .show()
            }
        }
    }

    private fun launchPicker() {
        pickerLaunched = true
        val picker = Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "text/plain"
            putExtra(Intent.EXTRA_TITLE, "MioCube-恢复卡.txt")
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION or
                Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION)
        }
        try {
            startActivityForResult(picker, CREATE_DOCUMENT)
        } catch (_: RuntimeException) {
            onActivityResult(CREATE_DOCUMENT, RESULT_CANCELED, null)
        }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putString("owner", owner)
        outState.putBoolean("pickerLaunched", pickerLaunched)
        outState.putBoolean("submitted", submitted)
        super.onSaveInstanceState(outState)
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != CREATE_DOCUMENT || submitted) return
        val transaction = key ?: return
        submitted = true
        val destination = if (resultCode == RESULT_OK) data?.data else null
        val flags = data?.flags ?: 0
        val app = applicationContext
        worker.execute {
            val previous = readJournal(app, transaction)
            val message = if (previous?.terminal == true) {
                if (destination != null && destination.toString() != previous.uri) {
                    // A replay must not overwrite the original receipt or touch its target.
                    showResult(compensate(app, Export(UUID.randomUUID().toString(), process, uri = destination.toString()),
                        "已处理本次导出。"))
                } else showResult(previous)
                return@execute
            } else if (previous?.uri != null && (destination == null || destination.toString() == previous.uri)) {
                val recovered = recoverInterrupted(app, previous)
                failed(transaction, recovered.result)
                showResult(recovered)
                return@execute
            } else if (destination == null) {
                val canceled = (previous ?: Export(transaction, process)).copy(
                    phase = "FAILED", result = "恢复卡尚未保存。",
                )
                store(app, canceled)
                if (completed(transaction, false)) "" else "导出请求已失效，请重新导出恢复卡。"
            } else {
                showResult(export(app, transaction, previous, destination, flags))
                return@execute
            }
            showAndFinish(message)
        }
    }

    override fun onDestroy() {
        val transaction = key
        if (transaction != null && !isChangingConfigurations && !submitted && isFinishing) {
            owners.remove(transaction, owner)
            val app = applicationContext
            worker.execute {
                val entry = readJournal(app, transaction)
                if (entry?.terminal == true) return@execute
                if (entry != null) compensate(app, entry, "恢复卡尚未保存。")
                completed(transaction, false)
            }
        }
        warning?.dismiss()
        super.onDestroy()
    }

    private fun finishExport() {
        key?.let { owners.remove(it, owner) }
        finish()
    }

    private fun showResult(export: Export) {
        if (export.warningPending) {
            showAndFinish(export.result, mapOf(export.key to checkNotNull(export.uri)))
        } else {
            showAndFinish(if (export.phase == "CORRUPT_UNDELETED") "" else export.result)
        }
    }

    private fun showAndFinish(message: String, warnings: Map<String, String> = emptyMap()) {
        runOnUiThread {
            if (!isDestroyed && !isFinishing) {
                if (warnings.isNotEmpty()) {
                    if (warning?.isShowing != true) {
                        warning = AlertDialog.Builder(this).setTitle("恢复卡导出失败")
                            .setMessage(message)
                            .setPositiveButton("知道了") { _, _ ->
                                val app = applicationContext
                                worker.execute {
                                    val saved = runCatching { acknowledge(app, warnings) }.isSuccess
                                    showAndFinish(if (saved) "" else "确认未保存，下次导出时将再次提示。")
                                }
                            }
                            .setOnCancelListener { finishExport() }
                            .show()
                    }
                } else {
                    if (message.isNotEmpty()) Toast.makeText(this, message, Toast.LENGTH_LONG).show()
                    finishExport()
                }
            }
        }
    }

    private data class Export(
        val key: String,
        val process: String,
        val source: String? = null,
        val uri: String? = null,
        val phase: String = "CLAIMED",
        val bytes: Int = 0,
        val sha256: String = "",
        val result: String = "",
        val grant: Int = 0,
        val verified: Boolean = false,
        val acknowledged: Boolean = false,
    ) {
        val warningPending get() = warningDue(phase, acknowledged)
        val terminal: Boolean get() = phase in setOf("COMPLETED", "FAILED", "CORRUPT_UNDELETED")

        fun json() = JSONObject().apply {
            put("key", key)
            put("process", process)
            put("source", source)
            put("uri", uri)
            put("phase", phase)
            put("bytes", bytes)
            put("sha256", sha256)
            put("result", result)
            put("grant", grant)
            put("verified", verified)
            put("acknowledged", acknowledged)
        }
    }

    private companion object {
        const val CREATE_DOCUMENT = 1
        const val PREFS = "miocube_recovery_export"
        val READ_WRITE = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
        val worker = Executors.newSingleThreadExecutor { work -> Thread(work, "MioCube-recovery-export") }
        val owners = mutableMapOf<String, String>() // Activity main thread only.
        val process = UUID.randomUUID().toString()

        @JvmStatic external fun requestedFile(key: String): String?
        @JvmStatic external fun validateSource(key: String, source: ByteArray): Boolean
        @JvmStatic external fun completed(key: String, saved: Boolean): Boolean
        @JvmStatic external fun failed(key: String, message: String): Boolean

        fun source(key: String, claimed: Export?): ClaimedCard =
            ClaimedCard(claimed?.takeIf { it.process == process && it.phase == "CLAIMED" && it.uri == null }?.source) {
                validateSource(key, it)
            }

        fun acknowledge(context: Context, warnings: Map<String, String>) {
            for ((key, uri) in warnings) {
                val old = readJournal(context, key) ?: continue
                if (old.warningPending && old.uri == uri) checkpoint(context, old.copy(acknowledged = true))
            }
        }

        fun preparePicker(
            context: Context, key: String, attached: Export?, confirmed: Map<String, String>? = null,
        ): PickerAction {
            if (attached?.terminal == true) return PickerAction.Failed(attached.result)
            val claimed: Export
            val warnings: List<Export>
            try {
                val path = attached?.source ?: requestedFile(key)
                    ?: throw IOException("导出请求已失效，请重新导出恢复卡。")
                if (confirmed != null) acknowledge(context, confirmed)
                val recovered = unfinishedExports(context, key).map {
                    if (it.terminal) it else recoverInterrupted(context, it)
                }
                warnings = recovered.filter { it.warningPending }
                val notice = recovered.filterNot { it.warningPending }.joinToString("\n\n") { it.result }
                claimed = Export(key, process, path, result = if (confirmed == null && attached != null) {
                    attached.result
                } else notice)
                checkpoint(context, claimed)
            } catch (error: Exception) {
                val message = error.message ?: "无法准备恢复卡导出。"
                failed(key, message)
                return PickerAction.Failed(message)
            }
            val notice = (listOf(claimed.result) + warnings.map { it.result })
                .filter(String::isNotEmpty).joinToString("\n\n")
            val result = source(key, claimed).prepare(notice) { message ->
                failed(key, message)
                store(context, claimed.copy(phase = "FAILED", result = message))
            }
            return if (result is PickerAction.Warn) {
                result.copy(warnings = warnings.associate { it.key to checkNotNull(it.uri) })
            } else result
        }

        fun decodeRecord(value: String): Export? = runCatching {
            val json = JSONObject(value)
            Export(json.getString("key"), json.getString("process"),
                json.optString("source").takeIf { it.isNotEmpty() },
                json.optString("uri").takeIf { it.isNotEmpty() },
                json.getString("phase"), json.getInt("bytes"), json.getString("sha256"),
                json.getString("result"), json.optInt("grant"), json.optBoolean("verified"),
                json.optBoolean("acknowledged"))
        }.getOrNull()

        fun readJournal(context: Context, key: String): Export? =
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
                .getString(key, null)?.let(::decodeRecord)?.takeIf { it.key == key }

        fun unfinishedExports(context: Context, current: String): List<Export> =
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).all.mapNotNull { (key, value) ->
                if (key == current || value !is String) null
                else decodeRecord(value)?.takeIf { it.key == key && (!it.terminal || it.warningPending) }
            }

        fun store(context: Context, export: Export): Boolean = runCatching {
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
                .edit().putString(export.key, export.json().toString()).commit()
        }.getOrDefault(false)

        fun checkpoint(context: Context, export: Export) {
            if (!store(context, export)) throw IOException("无法记录恢复卡导出事务。")
        }

        fun releaseGrant(context: Context, export: Export) {
            if (export.grant != 0 && export.uri != null) {
                runCatching {
                    context.contentResolver.releasePersistableUriPermission(Uri.parse(export.uri), export.grant)
                }
            }
        }

        fun recoverInterrupted(context: Context, export: Export): Export {
            if (!export.verified) {
                return compensate(context, export, "上次导出未完成，请重新导出恢复卡。")
            }
            // Readback completed, but a crash can fall on either side of Rust's receipt.
            // Retain the intact document and ask the user to export again; do not claim delivery.
            val interrupted = export.copy(
                phase = "FAILED",
                result = "上次导出未确认原节点回执，请重新导出恢复卡。",
            )
            store(context, interrupted)
            releaseGrant(context, export)
            return interrupted
        }

        fun compensate(context: Context, export: Export, reason: String): Export {
            val uri = export.uri
            val deleted = uri == null || runCatching {
                val target = Uri.parse(uri)
                val resolver = context.contentResolver
                DocumentsContract.deleteDocument(resolver, target)
            }.getOrDefault(false)
            val message = compensationMessage(reason, uri, deleted)
            val final = export.copy(phase = if (deleted) "FAILED" else "CORRUPT_UNDELETED", result = message)
            store(context, final)
            releaseGrant(context, export)
            return final
        }

        fun export(context: Context, key: String, previous: Export?, uri: Uri, flags: Int): Export {
            val resolver = context.contentResolver
            val modes = if (flags and Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION != 0) flags and READ_WRITE else 0
            var transaction = Export(key, process, previous?.source, uri.toString(), grant = modes)
            // Persist the target before performing any work on it. If the provider allows
            // persistent grants, keep one through verification or compensating deletion.
            try {
                checkpoint(context, transaction)
                if (modes != 0) runCatching { resolver.takePersistableUriPermission(uri, modes) }
                val ciphertext = source(key, previous).read()
                val digest = MessageDigest.getInstance("SHA-256").digest(ciphertext)
                    .joinToString("") { "%02x".format(it.toInt() and 0xff) }
                transaction = transaction.copy(phase = "WRITING", bytes = ciphertext.size, sha256 = digest)
                checkpoint(context, transaction)
                (resolver.openOutputStream(uri, "wt") ?: throw IOException("无法打开保存文档。")).use {
                    it.write(ciphertext)
                    it.flush()
                }
                transaction = transaction.copy(phase = "VERIFYING")
                checkpoint(context, transaction)
                verifyDocument(resolver.openInputStream(uri) ?: throw IOException("无法重新打开保存文档。"), ciphertext)
                transaction = transaction.copy(verified = true)
                checkpoint(context, transaction)
                if (!completed(key, true)) throw IOException("原节点无法登记此次导出，请重新导出恢复卡。")
                val recorded = store(context, transaction.copy(phase = "COMPLETED", result = "恢复卡已保存并验证。"))
                releaseGrant(context, transaction)
                return transaction.copy(phase = "COMPLETED",
                    result = if (recorded) "" else "恢复卡已验证并登记，但未能更新本地导出记录。")
            } catch (error: Exception) {
                val result = compensate(context, transaction, error.message ?: "恢复卡导出失败。")
                failed(key, result.result)
                return result
            }
        }
    }
}

// Standalone JVM regression for the worker transition, without a document provider.
private object RecoveryPickerTest {
    @JvmStatic fun main(args: Array<String>) {
        val file = File.createTempFile("recovery-test", ".card")
        val expected = byteArrayOf(1, 2, 3)
        var live = true
        fun claim() = ClaimedCard(file.path) { live && it.contentEquals(expected) }
        try {
            for (warning in listOf("", "previous failure")) {
                for (damage in 0..4) {
                    file.writeBytes(expected)
                    live = true
                    val original = claim()
                    if (warning.isNotEmpty()) check(original.prepare(warning) { error(it) } is PickerAction.Warn)
                    when (damage) {
                        0 -> check(file.delete())
                        1 -> file.writeBytes(expected.copyOf(2))
                        2 -> file.writeBytes(byteArrayOf(1, 2, 4))
                        3 -> live = false
                        4 -> file.writeBytes(ByteArray(MAX_CARD_BYTES + 1))
                    }
                    var failures = 0
                    val restored = if (warning.isEmpty()) original else claim()
                    check(restored.prepare("") { failures++ } is PickerAction.Failed)
                    check(failures == 1)
                }
            }
            file.writeBytes(expected)
            live = true
            val card = claim()
            check(card.prepare("") { error(it) } == PickerAction.Ready)
            live = false
            check(runCatching { card.read() }.isFailure)
            val uri = "content://provider/incomplete"
            val error = compensationMessage("failed", uri, false)
            check(warningDue("CORRUPT_UNDELETED", false))
            check(!warningDue("CORRUPT_UNDELETED", true))
            check(!warningDue("FAILED", false) && !warningDue("COMPLETED", false))
            check(uri in error && "不可用作恢复卡备份" in error)
            check(compensationMessage("failed", uri, true) == "failed")
            live = true
            val bytes = card.read()
            for (bad in listOf(bytes.copyOf(2), bytes + 0.toByte(), byteArrayOf(1, 2, 4))) {
                check(runCatching { verifyDocument(bad.inputStream(), bytes) }.isFailure)
            }
            verifyDocument(expected.inputStream(), bytes)
        } finally {
            file.delete()
        }
    }
}
