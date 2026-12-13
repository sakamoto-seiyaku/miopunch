package org.miocube.onboarding

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.ContentResolver
import android.content.ContentUris
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.database.Cursor
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.provider.BaseColumns
import android.provider.MediaStore
import android.provider.MediaStore.MediaColumns
import android.provider.OpenableColumns
import android.system.Os
import java.io.File
import java.io.IOException
import java.nio.file.Files
import java.nio.file.LinkOption.NOFOLLOW_LINKS
import java.nio.file.attribute.BasicFileAttributes
import java.util.Locale
import org.json.JSONArray
import org.json.JSONObject

// Confined to the process-wide file picker executor. No Rust transfer can own
// a file before the first sweep; after that, only its current owner may delete it.
private class SendStaging(private val singleLink: (File) -> Boolean) {
    private val owned = Regex("""miocube-send-[0-9]{1,20}\.tmp""")
    private var started = false

    private fun attributes(file: File) =
        Files.readAttributes(file.toPath(), BasicFileAttributes::class.java, NOFOLLOW_LINKS)

    private fun directory(root: File): File {
        val dir = File(root, "send-staging")
        dir.mkdir()
        if (!attributes(dir).isDirectory) throw IOException("Invalid send staging directory")
        return dir
    }

    fun reconcile(root: File) {
        if (started) return
        started = true
        val files = directory(root).listFiles() ?: throw IOException("Cannot list send staging directory")
        var failure: IOException? = null
        for (file in files) {
            if (!owned.matches(file.name)) continue
            try {
                if (attributes(file).isRegularFile && singleLink(file)) Files.delete(file.toPath())
            } catch (error: Exception) {
                if (failure == null) failure = IOException("Cannot reclaim abandoned send files")
                failure.addSuppressed(error)
            }
        }
        failure?.let { throw it }
    }

    fun create(root: File): File {
        reconcile(root)
        return File.createTempFile("miocube-send-", ".tmp", directory(root))
    }
}

internal object AndroidFileBridge {
    private val sends = SendStaging { Os.lstat(it.path).st_nlink.toLong() == 1L }

    fun reconcileSendStaging(context: Context) = sends.reconcile(context.filesDir)

    data class PickedFile(val path: String, val displayName: String)

    private val directory = "${Environment.DIRECTORY_DOWNLOADS}/MioCube/"
    private val ownedDownloads = "${MediaColumns.OWNER_PACKAGE_NAME} = ? AND ${MediaColumns.RELATIVE_PATH} IN (?, ?)"
    private val pendingDownloads = "$ownedDownloads AND ${MediaColumns.IS_PENDING} = 1"
    private val downloadLock = Any()
    // Leave room for MediaStore's on-disk pending prefix in a 255-byte name.
    private const val MAX_NAME_BYTES = 230
    private const val COPY_BLOCK_BYTES = 65536
    private val removableVolume = Regex("[0-9a-f]+(?:-[0-9a-f]+)*")

    private data class DownloadId(val volume: String, val id: Long) {
        fun uri(): Uri = ContentUris.withAppendedId(MediaStore.Downloads.getContentUri(volume), id)
    }

    private data class DownloadRow(
        val uri: Uri, val pending: Int, val displayName: String?, val relativePath: String?, val mime: String?,
    )

    private class DownloadFailure(message: String) : IOException(message)

    private fun success(): JSONObject = JSONObject().put("ok", true)

    private fun failure(outcome: String, reason: String): String =
        JSONObject().put("ok", false).put("outcome", outcome).put("error", reason).toString()

    private fun downloadOperation(publication: Boolean = false, copying: Boolean = false, action: () -> String): String = try {
        if (Build.VERSION.SDK_INT < 29) throw DownloadFailure("Downloads requires Android 10")
        // The journal owner holds one reservation per URI until copy completes.
        // Only independent copy streams may overlap the metadata owner.
        if (copying) action() else synchronized(downloadLock, action)
    } catch (error: Exception) {
        // Even an exception from update itself may follow a committed change.
        val outcome = when {
            publication -> "pending_confirmation"
            error is DownloadFailure -> "permanent_error"
            else -> "transient"
        }
        val diagnostic = if (error is DownloadFailure) error.message else error.javaClass.simpleName
        failure(outcome, diagnostic ?: "Downloads operation failed")
    }

    private fun downloadId(value: String): DownloadId {
        val uri = Uri.parse(value)
        val parts = uri.pathSegments
        if (uri.scheme != ContentResolver.SCHEME_CONTENT ||
            uri.encodedAuthority != MediaStore.AUTHORITY_URI.encodedAuthority ||
            parts.size != 3 || parts[1] != "downloads"
        ) throw DownloadFailure("Invalid MediaStore Downloads URI")
        val volume = parts[0]
        val digits = parts[2]
        val id = digits.toLongOrNull()
        if (id == null || id <= 0 || !digits.all { it in '0'..'9' } ||
            (volume != MediaStore.VOLUME_EXTERNAL && volume != MediaStore.VOLUME_EXTERNAL_PRIMARY &&
                !removableVolume.matches(volume))
        ) throw DownloadFailure("Invalid MediaStore Downloads item")
        // Rebuild from this identity instead of forwarding arbitrary URI query parameters.
        return DownloadId(volume, id)
    }

    private fun scopeArgs(context: Context): Array<String> =
        arrayOf(context.packageName, directory, directory.removeSuffix("/"))

    private fun selectionArgs(selection: String, args: Array<String>): Bundle = Bundle().apply {
        putString(ContentResolver.QUERY_ARG_SQL_SELECTION, selection)
        putStringArray(ContentResolver.QUERY_ARG_SQL_SELECTION_ARGS, args)
        putInt(MediaStore.QUERY_ARG_MATCH_PENDING, MediaStore.MATCH_INCLUDE)
    }

    @Suppress("DEPRECATION") // Android 10 uses the URI flag; Android 11+ uses query arguments.
    private fun queryDownloads(
        context: Context, uri: Uri, columns: Array<String>, selection: String = ownedDownloads,
        extra: Array<String> = emptyArray(),
    ): Cursor {
        val resolver = context.contentResolver
        val args = scopeArgs(context) + extra
        val cursor = if (Build.VERSION.SDK_INT >= 30) {
            resolver.query(uri, columns, selectionArgs(selection, args), null)
        } else {
            resolver.query(MediaStore.setIncludePending(uri), columns, selection, args, null)
        }
        return cursor ?: throw IOException("Cannot query MediaStore Downloads")
    }

    private fun readDownload(context: Context, id: DownloadId): DownloadRow? {
        val columns = arrayOf(
            MediaColumns.IS_PENDING, MediaColumns.DISPLAY_NAME, MediaColumns.RELATIVE_PATH,
            MediaColumns.MIME_TYPE, MediaColumns.VOLUME_NAME,
        )
        return queryDownloads(context, id.uri(), columns).use { cursor ->
            if (cursor.count == 0) return@use null
            if (!cursor.moveToFirst()) throw IOException("Cannot read Downloads item")
            val pending = if (cursor.isNull(0)) -1 else cursor.getInt(0)
            val volume = cursor.getString(4) ?: throw IOException("Downloads row has no volume")
            DownloadRow(
                DownloadId(volume, id.id).uri(), pending, cursor.getString(1), cursor.getString(2), cursor.getString(3),
            )
        }
    }

    @Suppress("DEPRECATION")
    private fun deletePending(context: Context, uri: Uri) {
        val resolver = context.contentResolver
        val args = scopeArgs(context)
        if (Build.VERSION.SDK_INT >= 30) {
            resolver.delete(uri, selectionArgs(pendingDownloads, args))
        } else {
            resolver.delete(MediaStore.setIncludePending(uri), pendingDownloads, args)
        }
    }

    @Suppress("DEPRECATION")
    private fun clearPending(context: Context, uri: Uri): Int {
        val resolver = context.contentResolver
        val args = scopeArgs(context)
        val values = ContentValues().apply { put(MediaColumns.IS_PENDING, 0) }
        return if (Build.VERSION.SDK_INT >= 30) {
            resolver.update(uri, values, selectionArgs(pendingDownloads, args))
        } else {
            resolver.update(MediaStore.setIncludePending(uri), values, pendingDownloads, args)
        }
    }

    private fun utf8Prefix(name: String, budget: Int): String {
        var end = 0
        var bytes = 0
        while (end < name.length) {
            val point = name.codePointAt(end)
            val width = when {
                point < 0x80 -> 1
                point < 0x800 -> 2
                point < 0x10000 -> 3
                else -> 4
            }
            if (bytes + width > budget) break
            bytes += width
            end += Character.charCount(point)
        }
        return name.substring(0, end)
    }

    private fun candidateName(requested: String, lookup: (String) -> Set<String>): String {
        val cleaned = requested.map { if (it.isISOControl() || it in "\"*/:<>?\\|") '_' else it }
            .joinToString("").trim().trimEnd('.', ' ').ifBlank { "MioCube-file" }
        val split = cleaned.lastIndexOf('.').takeIf { it > 0 } ?: cleaned.length
        val stem = cleaned.substring(0, split)
        // Only shorten the extension if it is too large to leave a usable stem.
        val extension = utf8Prefix(cleaned.substring(split), MAX_NAME_BYTES - 32).trimEnd('.', ' ')
        val stemBudget = MAX_NAME_BYTES - extension.toByteArray(Charsets.UTF_8).size
        // Every possible suffix, including a positive Long, fits 22 bytes.
        // Query the family once rather than enumerating all owned Downloads.
        val family = utf8Prefix(stem, stemBudget - 22).trimEnd('.', ' ')
        val names = lookup(family)
        var suffix = ""
        var number = 2L
        while (true) {
            val budget = stemBudget - suffix.length
            val prefix = utf8Prefix(stem, budget).trimEnd('.', ' ')
                .ifBlank { utf8Prefix("MioCube-file", budget) }
            val name = "$prefix$suffix$extension"
            if (name.lowercase(Locale.ROOT) !in names) return name
            suffix = " (${number++})"
        }
    }

    fun reserveDownload(context: Context, transferId: String, displayName: String, mimeType: String): String =
        downloadOperation {
            if (transferId.isBlank()) throw DownloadFailure("Missing transfer ID")
            val collection = MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)
            val name = candidateName(displayName) { family ->
                // LIKE is ASCII case-insensitive. Broaden cased Unicode and K
                // (Kelvin sign) to wildcards; compare exact names in Kotlin.
                val pattern = buildString {
                    for (ch in family) {
                        if (ch.isSurrogate() || ch == 'k' || ch == 'K' ||
                            (ch.code >= 128 && ch.uppercaseChar() != ch.lowercaseChar())) {
                            if (lastOrNull() != '%') append('%')
                        } else append(ch)
                    }
                    append('%')
                }
                queryDownloads(context, collection, arrayOf(MediaColumns.DISPLAY_NAME),
                    "$ownedDownloads AND ${MediaColumns.DISPLAY_NAME} LIKE ?", arrayOf(pattern)).use { cursor ->
                    buildSet {
                        while (cursor.moveToNext()) cursor.getString(0)?.let { add(it.lowercase(Locale.ROOT)) }
                    }
                }
            }
            val values = ContentValues().apply {
                put(MediaColumns.DISPLAY_NAME, name)
                put(MediaColumns.MIME_TYPE, mimeType.ifBlank { "application/octet-stream" })
                put(MediaColumns.RELATIVE_PATH, directory)
                put(MediaColumns.IS_PENDING, 1)
            }
            val row = context.contentResolver.insert(collection, values)
                ?: throw IOException("Cannot reserve Downloads item")
            // If the provider doesn't return an item URI, only startup reconciliation can identify the orphan.
            val uri = downloadId(row.toString()).uri()
            try {
                success().put("pending_uri", uri.toString()).put("candidate_name", name).toString()
            } catch (failure: Exception) {
                // If compensation fails, the startup keep-set reconciliation owns this orphan.
                runCatching { deletePending(context, uri) }
                throw failure
            }
        }

    private fun checkExportRunning() {
        if (NativeAndroidBridge.isExportShutdownRequested()) throw DownloadFailure("Downloads export is stopping")
    }

    fun copyDownload(context: Context, pendingUri: String, stagingPath: String, expectedBytes: Long): String =
        downloadOperation(copying = true) {
            checkExportRunning()
            val row = readDownload(context, downloadId(pendingUri))
            if (row == null || row.pending != 1) throw DownloadFailure("Downloads item is not an owned pending row")
            if (expectedBytes < 0) throw DownloadFailure("Invalid expected byte count")
            val staging = File(stagingPath)
            val source = staging.canonicalFile
            val privateRoots = listOf(context.filesDir, context.cacheDir)
            if (!staging.isAbsolute || !source.exists() || !source.isFile ||
                privateRoots.none { source.toPath().startsWith(it.canonicalFile.toPath()) }
            ) throw DownloadFailure("Invalid private receipt file")
            // Replaying Reserved must not truncate the same pending row if
            // the private source has already changed length since handoff.
            if (source.length() != expectedBytes) throw DownloadFailure("Private receipt length changed")

            var bytes = 0L
            val token = HostService.workToken()
            try {
                HostService.workProgress(token, pendingUri, true)
                source.inputStream().use { input ->
                    checkExportRunning()
                    val descriptor = context.contentResolver.openFileDescriptor(row.uri, "wt")
                        ?: throw IOException("Cannot open pending Downloads item")
                    ParcelFileDescriptor.AutoCloseOutputStream(descriptor).use { output ->
                        val buffer = ByteArray(COPY_BLOCK_BYTES)
                        while (true) {
                            checkExportRunning()
                            val count = input.read(buffer)
                            if (count < 0) break
                            if (count.toLong() > expectedBytes - bytes) {
                                throw DownloadFailure("Private receipt exceeds expected byte count")
                            }
                            output.write(buffer, 0, count)
                            bytes += count
                            HostService.workProgress(token, pendingUri, true)
                        }
                        if (bytes != expectedBytes) throw DownloadFailure("Private receipt is shorter than expected")
                        checkExportRunning()
                        output.flush()
                        descriptor.fileDescriptor.sync()
                    }
                }
            } finally {
                HostService.workProgress(token, pendingUri, false)
            }
            checkExportRunning()
            success().put("bytes", bytes).toString()
        }

    fun publishDownload(context: Context, pendingUri: String): String = downloadOperation(publication = true) {
        val id = downloadId(pendingUri)
        fun missing() = failure("confirmed_missing", "Downloads item not found in export directory")

        val before = readDownload(context, id) ?: return@downloadOperation missing()
        val published = when (before.pending) {
            0 -> before // A previous update committed but its reply or readback was lost.
            1 -> {
                checkExportRunning()
                clearPending(context, before.uri)
                readDownload(context, id) ?: return@downloadOperation missing()
            }
            else -> throw DownloadFailure("Invalid Downloads pending state")
        }
        val name = published.displayName
        val path = published.relativePath
        if (published.pending != 0 || name.isNullOrBlank() || path.isNullOrBlank()) {
            throw DownloadFailure("Cannot confirm published Downloads item")
        }
        runCatching {
            notifySaved(context, published.uri, name, published.mime ?: "application/octet-stream")
        }
        success().put("outcome", "published").put("uri", id.uri().toString())
            .put("display_name", name).put("relative_path", path).toString()
    }

    fun cleanupPendingDownload(context: Context, pendingUri: String): String = downloadOperation {
        val row = readDownload(context, downloadId(pendingUri))
        if (row != null && row.pending == 1) deletePending(context, row.uri)
        success().toString()
    }

    fun reconcilePendingDownloads(context: Context, keptPendingUris: JSONArray): String = downloadOperation {
        val kept = buildSet {
            for (index in 0 until keptPendingUris.length()) {
                val uri = keptPendingUris.get(index) as? String
                    ?: throw DownloadFailure("Invalid kept Downloads URI")
                add(downloadId(uri))
            }
        }
        val aggregateIds = kept.filter { it.volume == MediaStore.VOLUME_EXTERNAL }.map { it.id }.toSet()
        val orphans = queryDownloads(
            context, MediaStore.Downloads.EXTERNAL_CONTENT_URI,
            arrayOf(BaseColumns._ID, MediaColumns.VOLUME_NAME), pendingDownloads,
        ).use { cursor ->
            buildList {
                while (cursor.moveToNext()) {
                    val volume = cursor.getString(1) ?: throw DownloadFailure("Pending Downloads row has no volume")
                    val id = DownloadId(volume, cursor.getLong(0))
                    // Legacy external item URIs address rows by ID in the merged collection.
                    if (id !in kept && id.id !in aggregateIds) add(id.uri())
                }
            }
        }
        for (uri in orphans) deletePending(context, uri)
        success().toString()
    }

    private fun notifySaved(context: Context, uri: Uri, name: String, mime: String) {
        if (Build.VERSION.SDK_INT >= 33 &&
            context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) return
        val manager = context.getSystemService(NotificationManager::class.java) ?: return
        val channel = "miocube-files"
        manager.createNotificationChannel(NotificationChannel(channel, "文件接收", NotificationManager.IMPORTANCE_DEFAULT))
        val view = Intent(Intent.ACTION_VIEW).setDataAndType(uri, mime).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        val open = PendingIntent.getActivity(context, 0, view, PendingIntent.FLAG_IMMUTABLE)
        manager.notify(uri.toString(), 1, Notification.Builder(context, channel)
            .setOnlyAlertOnce(true).setSmallIcon(android.R.drawable.stat_sys_download_done).setContentTitle("已接收文件")
            .setContentText(name).setContentIntent(open).setAutoCancel(true).build())
    }

    /** Copies only the granted content URI. A provider-supplied name never becomes a staging path. */
    @Throws(IOException::class)
    fun copyContentUriToStaging(context: Context, uri: Uri): PickedFile {
        if (uri.scheme != ContentResolver.SCHEME_CONTENT) throw IOException("Expected a content URI")
        val resolver = context.contentResolver
        val name = resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use {
            if (it.moveToFirst()) it.getString(0) else null
        }
        val file = sends.create(context.filesDir)
        val token = HostService.workToken()
        var copied = false
        try {
            HostService.workProgress(token, file.name, true)
            val input = resolver.openInputStream(uri) ?: throw IOException("Cannot open selected document")
            input.use { from ->
                file.outputStream().use { to ->
                    // Providers can report an unknown or incorrect length. Bound the copied bytes.
                    val buffer = ByteArray(64 * 1024)
                    var remaining = file.usableSpace
                    while (true) {
                        val count = from.read(buffer)
                        if (count < 0) break
                        if (count > remaining) throw IOException("Insufficient space to stage the document")
                        to.write(buffer, 0, count)
                        remaining -= count
                        HostService.workProgress(token, file.name, true)
                    }
                }
            }
            copied = true
            return PickedFile(file.absolutePath, safeName(name.orEmpty()))
        } finally {
            HostService.workProgress(token, file.name, false)
            if (!copied) Files.deleteIfExists(file.toPath())
        }
    }

    private fun safeName(name: String): String =
        name.map { if (it == '/' || it == '\\' || it.isISOControl()) '_' else it }
            .joinToString("").trim().trim('.').take(240).ifBlank { "MioCube-file" }
}

// Standalone JVM regression: a new instance models a cold process, not a new Activity.
private object SendStagingTest {
    @JvmStatic fun main(args: Array<String>) {
        val root = Files.createTempDirectory("send-test").toFile()
        fun process() = SendStaging { Files.getAttribute(it.toPath(), "unix:nlink", NOFOLLOW_LINKS) == 1 }
        try {
            val first = process()
            val abandoned = List(3) { first.create(root).apply { writeText("bytes") } }
            val dir = abandoned.first().parentFile!!
            val receipt = File(root, "receipt").apply { writeText("received") }
            val unrelated = File(dir, "miocube-send-not-mine.tmp").apply { writeText("keep") }
            val link = Files.createSymbolicLink(File(dir, "miocube-send-1.tmp").toPath(), receipt.toPath())
            val hard = Files.createLink(File(dir, "miocube-send-2.tmp").toPath(), receipt.toPath())
            val cold = process()
            cold.reconcile(root)
            check(abandoned.none { it.exists() })
            check(Files.isSymbolicLink(link) && Files.exists(hard) && receipt.readText() == "received")
            check(unrelated.readText() == "keep")
            val live = cold.create(root).apply { writeText("live") }
            cold.reconcile(root)
            cold.create(root)
            check(live.readText() == "live")
            process().create(root)
            check(!live.exists())
            Files.delete(link)
            Files.delete(hard)
            val redirected = File(root, "redirected").apply { mkdir() }
            val alias = Files.createSymbolicLink(File(redirected, "send-staging").toPath(), dir.toPath())
            check(runCatching { process().create(redirected) }.isFailure)
            Files.delete(alias)
        } finally {
            root.deleteRecursively()
        }
    }
}
