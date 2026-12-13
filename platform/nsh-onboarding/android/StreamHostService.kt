package org.miocube.onboarding

import android.app.*
import android.content.*
import android.content.pm.ServiceInfo
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.*
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.*
import android.util.DisplayMetrics
import android.util.Log
import android.view.Display
import android.view.Surface
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.min
import moe.shizuku.api.ShizukuInputInjector
import org.miocube.onboarding.NativeAndroidBridge as Bridge

private const val TAG = "MioCubeStream"
private const val NOTICE = 4722
private const val CHANNEL = "miocube.projection"
private const val STOP = "org.miocube.onboarding.STOP_PROJECTION"

class StreamHostService : Service() {
    companion object {
        @Volatile internal var active: Capture? = null
            private set
        internal fun session(id: Long) = active?.takeIf { it.request.id == id }
        internal fun codecs(): Int = listOf(1, 2).filter { encoders(it).isNotEmpty() }.sum()
    }

    private val main = Handler(Looper.getMainLooper())
    private val screen = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            active?.stop("本机已锁屏。")
        }
    }

    override fun onCreate() {
        super.onCreate()
        Bridge.initAppContext(this)
        val filter = IntentFilter(Intent.ACTION_SCREEN_OFF)
        if (Build.VERSION.SDK_INT >= 33) registerReceiver(screen, filter, RECEIVER_NOT_EXPORTED)
        else registerReceiver(screen, filter)
        checkNotNull(getSystemService(NotificationManager::class.java)).createNotificationChannel(
            NotificationChannel(CHANNEL, "正在共享屏幕", NotificationManager.IMPORTANCE_LOW))
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val id = intent?.getLongExtra("id", 0) ?: 0L
        if (intent?.action == STOP) {
            session(id)?.stop("本机已停止共享。")
            if (active == null) stopSelf(startId)
            return START_NOT_STICKY
        }
        val request = StreamHostActivity.take(id)
        val data = intent?.getParcelableExtra<Intent>("data")
        if (request == null || data == null || !Bridge.nativeProjectionCurrent(id) || !unlocked()) {
            if (request != null) Bridge.nativeProjectionStopped(id, "本次屏幕共享授权已失效。")
            if (active == null) stopSelf(startId)
            return START_NOT_STICKY
        }
        active?.stop("屏幕共享已切换。")
        val capture = Capture(this, request)
        active = capture
        try {
            val notice = notification(request, "正在准备共享")
            if (Build.VERSION.SDK_INT >= 29) {
                startForeground(NOTICE, notice, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)
            } else startForeground(NOTICE, notice)
            capture.start(checkNotNull(intent).getIntExtra("code", Activity.RESULT_CANCELED), data)
        } catch (failure: Exception) {
            Log.w(TAG, "Cannot start projection service", failure)
            capture.stop("无法启动屏幕共享前台服务。")
        }
        return START_NOT_STICKY
    }

    private fun notification(request: HostRequest, mode: String): Notification {
        val stop = Intent(this, StreamHostService::class.java).setAction(STOP).putExtra("id", request.id)
        val action = PendingIntent.getService(this, request.id.toInt(), stop, PendingIntent.FLAG_IMMUTABLE)
        return Notification.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.ic_menu_view)
            .setContentTitle("MioCube · 向 ${request.peer.take(12)}… 共享屏幕")
            .setContentText(mode).setOngoing(true).setOnlyAlertOnce(true)
            .addAction(android.R.drawable.ic_menu_close_clear_cancel, "立即停止", action).build()
    }

    internal fun refresh(capture: Capture, mode: String) {
        main.post {
            if (active === capture) {
                getSystemService(NotificationManager::class.java)?.notify(NOTICE, notification(capture.request, mode))
            }
        }
    }

    internal fun retired(capture: Capture) {
        main.post {
            if (active === capture) {
                active = null
                stopForeground(STOP_FOREGROUND_REMOVE)
                stopSelf()
            }
        }
    }

    override fun onDestroy() {
        unregisterReceiver(screen)
        active?.stop("屏幕共享服务已停止。")
        active = null
        super.onDestroy()
    }
}

// One handler owns the projection, its single virtual display and all encoder
// callbacks. A new surface never spends a second projection grant.
internal class Capture(private val service: StreamHostService, val request: HostRequest) :
    DisplayManager.DisplayListener {
    private val id = request.id
    private val origin = System.nanoTime() / 1000
    private val thread = HandlerThread("miocube-projection").apply { start() }
    private val worker = Handler(thread.looper)
    private val ended = AtomicBoolean()
    private val displays = checkNotNull(service.getSystemService(DisplayManager::class.java))
    private var projection: MediaProjection? = null
    private var display: VirtualDisplay? = null
    private var encoder: Encoder? = null
    private var plan = request.plan
    private var logical = Geometry(0, 0, 0, 0)
    private var content: Pair<Int, Int>? = null
    private var started = false
    private var systemAudio: Playback? = null
    private var audible = false
    @Volatile private var injector: ShizukuInputInjector? = null
    private val callback = object : MediaProjection.Callback() {
        override fun onStop() = stop("系统已停止屏幕共享。")
        override fun onCapturedContentResize(width: Int, height: Int) {
            if (width > 0 && height > 0) {
                content = width to height
                scheduleResize()
            }
        }
    }

    private fun guarded(action: () -> Unit) {
        if (ended.get()) return
        try {
            action()
        } catch (failure: Exception) {
            Log.w(TAG, "Capture failed", failure)
            stop("无法继续采集屏幕，请检查设备的硬件编码支持。")
        }
    }

    fun start(code: Int, data: Intent) {
        worker.post {
            guarded {
                check(Bridge.nativeProjectionCurrent(id) && service.unlocked())
                val manager = checkNotNull(service.getSystemService(MediaProjectionManager::class.java))
                val source = checkNotNull(manager.getMediaProjection(code, data))
                projection = source
                source.registerCallback(callback, worker)
                displays.registerDisplayListener(this, worker)
                rebuild()
                // On Android 14+ wait for the actual captured bounds before
                // opting into display-wide input or playback.
                if (Build.VERSION.SDK_INT < 34) begin(false)
                else worker.postDelayed({ guarded { begin(true) } }, 350)
            }
        }
    }

    private fun begin(videoOnly: Boolean) {
        if (started || ended.get()) return
        started = true
        if (videoOnly) {
            request.playback = false
            request.control = false
        }
        if (request.control) {
            injector = ShizukuInputInjector.open(service, id) { worker.post { disableInput() } }
            injector?.resize(logical.width, logical.height)
        }
        checkAlive()
        if (ended.get()) return
        updateAudio()
        refresh()
        drain()
    }

    private fun geometry(): Geometry {
        val screen = checkNotNull(displays.getDisplay(Display.DEFAULT_DISPLAY))
        val metrics = DisplayMetrics().also { screen.getRealMetrics(it) }
        return Geometry(metrics.widthPixels, metrics.heightPixels, metrics.densityDpi, screen.rotation)
    }

    private val resize = Runnable {
        guarded {
            val screen = geometry()
            val actual = content
            if (actual != null && actual != (screen.width to screen.height)) {
                // An OEM can still offer an app-only projection. Never send
                // global input or playback audio into a partial sharing grant.
                disableInput()
                request.control = false
                request.playback = false
                updateAudio()
            }
            val next = if (actual == null) screen else screen.copy(width = actual.first, height = actual.second)
            if (next != logical) rebuild()
            if (actual != null) begin(false)
        }
    }

    private fun scheduleResize() {
        worker.removeCallbacks(resize)
        worker.postDelayed(resize, 60)
    }

    override fun onDisplayAdded(displayId: Int) = Unit
    override fun onDisplayRemoved(displayId: Int) {
        if (displayId == Display.DEFAULT_DISPLAY) stop("显示器已断开。")
    }
    override fun onDisplayChanged(displayId: Int) {
        if (displayId == Display.DEFAULT_DISPLAY) scheduleResize()
    }

    private fun rebuild() {
        injector?.pauseInput()
        val screen = geometry()
        logical = content?.let { screen.copy(width = it.first, height = it.second) } ?: screen
        display?.surface = null
        encoder?.close()
        encoder = null
        val next = Encoder.open(plan, logical)
        encoder = next
        val old = display
        if (old == null) {
            display = checkNotNull(checkNotNull(projection).createVirtualDisplay(
                "MioCube", next.width, next.height, logical.dpi, DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                next.surface, null, worker))
        } else {
            old.resize(next.width, next.height, logical.dpi)
            old.surface = next.surface
        }
        check(Bridge.nativeProjectionGeometry(id, plan.codec, next.width, next.height, next.fps,
            logical.rotation, next.codec.name))
        injector?.resize(logical.width, logical.height)
    }

    private fun drain() {
        guarded {
            val video = checkNotNull(encoder)
            val busy = video.drain { buffer, key, time ->
                if (!ended.get()) {
                    val ok = Bridge.nativeProjectionVideo(id, (time - origin).coerceAtLeast(0), key,
                        buffer, buffer.remaining())
                    if (!ok) video.sync()
                }
            }
            worker.postDelayed({ drain() }, if (busy) 0L else 4L)
        }
    }

    fun keyframe() {
        worker.post { guarded { encoder?.sync() } }
    }

    fun update(next: HostPlan) {
        worker.post {
            guarded {
                val old = plan
                plan = next
                if (next.copy(bitrate = old.bitrate, audio = old.audio) != old) rebuild()
                else if (old.bitrate != next.bitrate) {
                    runCatching { encoder?.bitrate(next.bitrate) }.onFailure { rebuild() }
                }
                if (old.audio != next.audio) updateAudio()
            }
        }
    }

    private fun updateAudio() {
        if (!plan.audio || !request.playback) {
            systemAudio?.close()
            systemAudio = null
            sound(false)
        } else if (Build.VERSION.SDK_INT >= 29 && systemAudio == null) {
            val playback = Playback(checkNotNull(projection), id, origin) { source, active ->
                worker.post { if (systemAudio === source && !ended.get()) sound(active) }
            }
            systemAudio = playback
            playback.start()
        }
    }

    private fun sound(on: Boolean) {
        audible = on
        Bridge.nativeProjectionSound(id, on)
        refresh()
    }

    private fun refresh() {
        val mode = if (injector != null) "Shizuku 增强控制" else "仅观看"
        service.refresh(this, mode + if (audible) " · 系统声音" else " · 无声音")
    }

    private fun checkAlive() {
        if (ended.get()) return
        if (!service.unlocked() || !Bridge.nativeProjectionCurrent(id)) {
            stop("屏幕共享已结束。")
            return
        }
        injector?.let { if (!it.heartbeat()) disableInput() }
        worker.postDelayed({ checkAlive() }, 350)
    }

    private fun disableInput() {
        val previous = injector ?: return
        injector = null
        previous.close()
        Bridge.nativeProjectionInputLost(id)
        refresh()
    }

    fun canControl() = !ended.get() && injector?.authorizedNow() == true
    fun input(json: String) = !ended.get() && injector?.send(json) == true

    fun stop(reason: String) {
        if (!ended.compareAndSet(false, true)) return
        Bridge.nativeProjectionStopped(id, reason)
        injector?.close()
        worker.postAtFrontOfQueue {
            worker.removeCallbacksAndMessages(null)
            runCatching { displays.unregisterDisplayListener(this) }
            runCatching { display?.surface = null }
            runCatching { display?.release() }
            systemAudio?.close()
            encoder?.close()
            runCatching { projection?.unregisterCallback(callback) }
            runCatching { projection?.stop() }
            injector?.close()
            thread.quitSafely()
            service.retired(this)
        }
    }
}

private data class Geometry(val width: Int, val height: Int, val dpi: Int, val rotation: Int)

private fun mime(codec: Int) = if (codec == 2) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC

private fun encoders(codec: Int): List<MediaCodecInfo> = MediaCodecList(MediaCodecList.REGULAR_CODECS)
    .codecInfos.filter { info ->
        val hardware = if (Build.VERSION.SDK_INT >= 29) info.isHardwareAccelerated && !info.isSoftwareOnly
        else listOf("OMX.qcom.", "OMX.Exynos.", "OMX.MTK.", "OMX.hisi.", "OMX.Nvidia.")
            .any { info.name.startsWith(it, true) }
        info.isEncoder && hardware && info.supportedTypes.any { it.equals(mime(codec), true) } &&
            runCatching { MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface in
                info.getCapabilitiesForType(mime(codec)).colorFormats }.getOrDefault(false)
    }.sortedBy { if (it.name.startsWith("c2.qti.") || it.name.startsWith("c2.exynos.")) 0 else 1 }

private class Encoder(
    val codec: MediaCodec, val surface: Surface, val width: Int, val height: Int, val fps: Int, hevc: Boolean,
) {
    companion object {
        fun open(plan: HostPlan, screen: Geometry): Encoder {
            val portrait = screen.height > screen.width
            val maxW = if (portrait) plan.height else plan.width
            val maxH = if (portrait) plan.width else plan.height
            val scale = min(1.0, min(maxW.toDouble() / screen.width, maxH.toDouble() / screen.height))
            val mime = mime(plan.codec)
            for (info in encoders(plan.codec)) {
                val caps = info.getCapabilitiesForType(mime).videoCapabilities ?: continue
                for (factor in listOf(1.0, 0.75, 0.5)) {
                    val w = (screen.width * scale * factor).toInt().let { it - it % maxOf(2, caps.widthAlignment) }
                    val h = (screen.height * scale * factor).toInt().let { it - it % maxOf(2, caps.heightAlignment) }
                    val fps = listOf(120, 60, 30).firstOrNull {
                        it <= plan.fps && caps.areSizeAndRateSupported(w, h, it.toDouble())
                    } ?: continue
                    var codec: MediaCodec? = null
                    var surface: Surface? = null
                    try {
                        val format = MediaFormat.createVideoFormat(mime, w, h).apply {
                            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                            setInteger(MediaFormat.KEY_BIT_RATE, caps.bitrateRange.clamp(plan.bitrate))
                            setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
                            setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 1_000_000L / fps)
                            if (Build.VERSION.SDK_INT >= 29) {
                                setFloat(MediaFormat.KEY_MAX_FPS_TO_ENCODER, fps.toFloat())
                                setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                            }
                        }
                        codec = MediaCodec.createByCodecName(info.name)
                        codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                        surface = codec.createInputSurface()
                        codec.start()
                        return Encoder(codec, surface, w, h, fps, plan.codec == 2)
                    } catch (e: Exception) {
                        runCatching { surface?.release() }
                        runCatching { codec?.release() }
                        Log.w(TAG, "Cannot configure ${info.name} at ${w}x$h", e)
                    }
                }
            }
            error("没有可用的硬件编码器。")
        }
    }

    private val info = MediaCodec.BufferInfo()
    private val units = AnnexB(hevc)
    private var needsKey = true

    fun bitrate(value: Int) = codec.setParameters(Bundle().apply {
        putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, value)
    })

    fun sync() {
        needsKey = true
        codec.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) })
    }

    fun drain(send: (ByteBuffer, Boolean, Long) -> Unit): Boolean {
        val index = codec.dequeueOutputBuffer(info, 0)
        if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
            val format = codec.outputFormat
            for (i in 0..2) format.getByteBuffer("csd-$i")?.let { units.read(it, true) }
        }
        if (index < 0) return false
        try {
            check((info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM) == 0)
            if (info.size > 0) {
                val data = checkNotNull(codec.getOutputBuffer(index))
                val config = info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0
                val buffer = units.read(data, config)
                if (buffer != null && (!needsKey || units.idr)) {
                    needsKey = false
                    send(buffer, units.idr, info.presentationTimeUs)
                }
            }
        } finally {
            codec.releaseOutputBuffer(index, false)
        }
        return true
    }

    fun close() {
        runCatching { codec.stop() }
        runCatching { codec.release() }
        runCatching { surface.release() }
    }
}

// Preserve complete access units. Normalize 3/4-byte start codes and 4-byte
// length fields, and retain parameter sets separately across output buffers.
private class AnnexB(private val hevc: Boolean) {
    private val types = if (hevc) listOf(32, 33, 34) else listOf(7, 8)
    private val headers = mutableMapOf<Int, ByteArray>()
    private var output = ByteBuffer.allocateDirect(65536)
    var idr = false
        private set

    private fun prefix(data: ByteBuffer, i: Int): Int {
        if (i + 2 >= data.limit() || data[i].toInt() != 0 || data[i + 1].toInt() != 0) return 0
        if (data[i + 2].toInt() == 1) return 3
        return if (i + 3 < data.limit() && data[i + 2].toInt() == 0 && data[i + 3].toInt() == 1) 4 else 0
    }

    fun read(buffer: ByteBuffer, config: Boolean): ByteBuffer? {
        val data = buffer.slice()
        val limit = data.remaining()
        require(limit in 1..4 * 1024 * 1024)
        val startCodes = prefix(data, 0) != 0
        val body = mutableListOf<ByteBuffer>()
        var i = 0
        idr = false
        while (i < limit) {
            val start: Int
            val end: Int
            if (startCodes) {
                start = i + prefix(data, i)
                i = start
                while (i < limit && prefix(data, i) == 0) i++
                end = i
            } else {
                val n = if (limit - i >= 4) data.getInt(i) else -1
                if (config && i == 0 && n !in 1..(limit - 4)) {
                    start = 0
                    end = limit
                } else {
                    require(n in 1..(limit - i - 4))
                    start = i + 4
                    end = start + n
                }
                i = end
            }
            if (start >= end) continue
            val nal = data.duplicate().apply { position(start); limit(end) }
            val type = if (hevc) (data[start].toInt() ushr 1) and 63 else data[start].toInt() and 31
            if (type in types) headers[type] = ByteArray(end - start).also { nal.get(it) }
            else {
                if (if (hevc) type == 19 || type == 20 else type == 5) idr = true
                body.add(nal)
            }
        }
        if (body.isEmpty() || (config && !idr) || (idr && headers.size != types.size)) return null
        val size = body.sumOf { 4 + it.remaining() } + if (idr) headers.values.sumOf { 4 + it.size } else 0
        require(size <= 4 * 1024 * 1024)
        if (output.capacity() < size) output = ByteBuffer.allocateDirect(size)
        output.clear()
        if (idr) types.forEach { output.putInt(1).put(headers.getValue(it)) }
        body.forEach { output.putInt(1).put(it) }
        output.flip()
        return output
    }
}

// API 29+: playback capture only, no microphone fallback. The audio thread owns
// both devices; non-blocking reads keep shutdown independent of playback.
private class Playback(
    private val projection: MediaProjection, private val sessionId: Long, private val origin: Long,
    private val report: (Playback, Boolean) -> Unit,
) : Thread("miocube-playback") {
    private val closed = AtomicBoolean()

    fun close() { closed.set(true) }

    override fun run() {
        var record: AudioRecord? = null
        var codec: MediaCodec? = null
        try {
            val source = AudioPlaybackCaptureConfiguration.Builder(projection)
                .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                .addMatchingUsage(AudioAttributes.USAGE_GAME)
                .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                .excludeUid(android.os.Process.myUid()).build()
            val format = AudioFormat.Builder().setSampleRate(48000)
                .setChannelMask(AudioFormat.CHANNEL_IN_STEREO).setEncoding(AudioFormat.ENCODING_PCM_16BIT).build()
            val minimum = AudioRecord.getMinBufferSize(48000, format.channelMask, format.encoding)
            check(minimum > 0)
            record = AudioRecord.Builder().setAudioPlaybackCaptureConfig(source).setAudioFormat(format)
                .setBufferSizeInBytes(maxOf(15360, minimum)).build()
            check(record.state == AudioRecord.STATE_INITIALIZED)
            val opus = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, 48000, 2).apply {
                setInteger(MediaFormat.KEY_BIT_RATE, 128000)
                setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, 3840)
            }
            codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
            codec.configure(opus, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            codec.start()
            record.startRecording()
            check(record.recordingState == AudioRecord.RECORDSTATE_RECORDING)
            pump(record, codec)
        } catch (failure: Exception) {
            Log.w(TAG, "System playback unavailable", failure)
        } finally {
            runCatching { record?.stop() }
            runCatching { record?.release() }
            runCatching { codec?.stop() }
            runCatching { codec?.release() }
            report(this, false)
        }
    }

    private fun pump(record: AudioRecord, codec: MediaCodec) {
        val pcm = ByteArray(3840) // 20 ms, stereo PCM16
        val info = MediaCodec.BufferInfo()
        var used = 0
        var sequence = 0
        var pts = (System.nanoTime() / 1000 - origin).coerceAtLeast(0)
        while (!closed.get()) {
            if (used < pcm.size) {
                val n = record.read(pcm, used, pcm.size - used, AudioRecord.READ_NON_BLOCKING)
                check(n >= 0)
                used += n
            }
            if (used == pcm.size) {
                val slot = codec.dequeueInputBuffer(1000)
                if (slot >= 0) {
                    checkNotNull(codec.getInputBuffer(slot)).put(pcm)
                    codec.queueInputBuffer(slot, 0, used, pts, 0)
                    pts += 20_000
                    used = 0
                }
            }
            val index = codec.dequeueOutputBuffer(info, 2000)
            if (index < 0) continue
            try {
                check(info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM == 0)
                if (info.size > 0 && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0 && !closed.get()) {
                    val data = checkNotNull(codec.getOutputBuffer(index)).slice()
                    check(data.isDirect && data.remaining() in 1..4096)
                    if (sequence == 0) report(this, true)
                    Bridge.nativeProjectionAudio(sessionId, sequence++, info.presentationTimeUs.coerceAtLeast(0),
                        data, data.remaining())
                }
            } finally {
                codec.releaseOutputBuffer(index, false)
            }
        }
    }
}
