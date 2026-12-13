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
        internal fun supports(context: Context, plan: HostPlan): Boolean {
            val display = context.getSystemService(DisplayManager::class.java)
                ?.getDisplay(Display.DEFAULT_DISPLAY) ?: return false
            val metrics = DisplayMetrics().also { display.getRealMetrics(it) }
            val screen = Geometry(metrics.widthPixels, metrics.heightPixels, metrics.densityDpi, display.rotation)
            return encoders(plan.codec).any { info ->
                runCatching {
                    val caps = checkNotNull(info.getCapabilitiesForType(mime(plan.codec)).videoCapabilities)
                    val minimum = (caps.bitrateRange.lower.toLong() + 999) / 1000
                    (plan.bitrate == 0 || minimum <= plan.bitrate) && caps.sizes(plan, screen).any { (w, h) ->
                        caps.areSizeAndRateSupported(w, h, plan.fps.toDouble())
                    }
                }.getOrDefault(false)
            }
        }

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
    private var revision = 0L
    @Volatile private var logical = Geometry(0, 0, 0, 0)
    private var content: Pair<Int, Int>? = null
    @Volatile private var started = false
    private val decision = Any()
    private var decided = false
    private var candidate: ShizukuInputInjector? = null
    private val binding = java.util.concurrent.CountDownLatch(if (request.control) 1 else 0)
    private val scope = ProjectionScope(request.defaultDisplayRequested)
    @Volatile private var full = false
    private var audioGeneration = 0L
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
                if (request.control) bindInput()
                rebuild()
                // On Android 14+ wait for the actual captured bounds before
                // opting into display-wide input or playback.
                if (Build.VERSION.SDK_INT < 34) {
                    full = true
                    begin()
                } else worker.postDelayed(scopeTimeout, 350)
            }
        }
    }

    private fun begin() {
        if (started || ended.get()) return
        started = true
        synchronized(decision) {
            if (!full || !request.control) {
                candidate?.close()
                candidate = null
                decided = true
                binding.countDown()
            }
        }
        checkAlive()
        if (ended.get()) return
        updateAudio()
        refresh()
        keyframe()
    }

    private fun bindInput() {
        Thread({
            val helper = runCatching {
                ShizukuInputInjector.open(service, id) { worker.post { disableInput() } }
            }.getOrNull()
            synchronized(decision) {
                if (decided || ended.get() || !Bridge.nativeProjectionCurrent(id)) helper?.close()
                else candidate = helper
                binding.countDown()
            }
        }, "miocube-bind-input").start()
    }

    private fun geometry(): Geometry {
        val screen = checkNotNull(displays.getDisplay(Display.DEFAULT_DISPLAY))
        val metrics = DisplayMetrics().also { screen.getRealMetrics(it) }
        return Geometry(metrics.widthPixels, metrics.heightPixels, metrics.densityDpi, screen.rotation)
    }

    private val scopeTimeout: Runnable = Runnable {
        guarded {
            if (scope.state != ProjectionScope.State.Waiting) return@guarded
            scope.timeout()
            scheduleResize()
            full = false
            disableInput()
            begin()
            updateAudio()
            refresh()
        }
    }

    private val resize = Runnable {
        guarded {
            if (!service.unlocked() || !Bridge.nativeProjectionCurrent(id)) {
                stop("屏幕共享已结束。")
                return@guarded
            }
            val screen = geometry()
            pauseIfChanged(screen)
            val actual = content
            val next = if (actual == null) screen else screen.copy(width = actual.first, height = actual.second)
            if (Build.VERSION.SDK_INT >= 34) {
                scope.observe(screen.width to screen.height, screen.rotation, actual)
                if (scope.state == ProjectionScope.State.Waiting) return@guarded
                worker.removeCallbacks(scopeTimeout)
            }
            val resume = !full
            if (next != logical) rebuild()
            full = Build.VERSION.SDK_INT < 34 || scope.state == ProjectionScope.State.Full
            if (full && resume) injector?.resize(logical.width, logical.height)
            if (!started) begin() else updateAudio()
            refresh()
        }
    }

    private fun pauseIfChanged(screen: Geometry) {
        if (Build.VERSION.SDK_INT >= 34 && full &&
            (content != (screen.width to screen.height) || logical != screen)
        ) {
            // Suspend at the first unpaired callback, not after debounce. The
            // original choices and helper survive only this same-grant window.
            full = false
            injector?.pauseInput()
            updateAudio()
            scope.pause()
            worker.postDelayed(scopeTimeout, 1000)
        }
    }

    private fun scheduleResize(): Unit = guarded {
        pauseIfChanged(geometry())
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
        val next = Encoder.open(id, revision, plan, logical, worker, object : MediaCodec.Callback() {
            override fun onInputBufferAvailable(codec: MediaCodec, index: Int) = Unit

            override fun onOutputFormatChanged(codec: MediaCodec, format: MediaFormat) = guarded {
                val video = encoder?.takeIf { it.codec === codec } ?: return@guarded
                for (i in 0..2) format.getByteBuffer("csd-$i")?.let { video.submit(id, it, true, 0) }
            }

            override fun onError(codec: MediaCodec, error: MediaCodec.CodecException) {
                if (encoder?.codec === codec) stop("屏幕编码器已停止。")
            }

            override fun onOutputBufferAvailable(codec: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
                guarded {
                    val video = encoder?.takeIf { it.codec === codec } ?: return@guarded
                    try {
                        check(info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM == 0)
                        val config = info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0
                        if (info.size > 0 && (config || started)) {
                            check(Bridge.nativeProjectionCurrent(id))
                            val data = checkNotNull(codec.getOutputBuffer(index))
                            video.submit(id, data, config, (info.presentationTimeUs - origin).coerceAtLeast(0))
                        }
                    } finally {
                        codec.releaseOutputBuffer(index, false)
                    }
                }
            }
        })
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
        reportApplied(next, next.codec.name)
        if (full) injector?.resize(logical.width, logical.height)
    }

    private fun reportApplied(video: Encoder, newEncoder: String?) {
        check(Bridge.nativeProjectionApplied(id, revision, plan.codec, video.width, video.height,
            video.fps, logical.rotation, video.kbps, newEncoder))
    }

    fun keyframe() {
        worker.post {
            guarded {
                val current = encoder ?: return@guarded
                current.sync()
                // Some codecs limit the number of static repeats. Reattach
                // the one virtual display if the sync request produced no IDR.
                worker.postDelayed({
                    guarded { if (encoder === current && current.needsKey) rebuild() }
                }, 550)
            }
        }
    }

    fun update(command: Long, next: HostPlan): Boolean = !ended.get() && worker.post {
        guarded {
            if (command <= revision) return@guarded
            revision = command
            val old = plan
            plan = next
            applyHostPlan(old, next,
                applyRate = { checkNotNull(encoder).applyRate(id, command, next) },
                acknowledge = { reportApplied(checkNotNull(encoder), null) },
                rebuild = ::rebuild,
                updateAudio = ::updateAudio,
            )
        }
    }

    private fun updateAudio() {
        if (!started || !full || !plan.audio || !request.opus || !request.playback) {
            systemAudio?.let { playback ->
                systemAudio = null
                Bridge.nativeProjectionSound(id, playback.generation, false)
                playback.close()
            }
            audible = false
            refresh()
        } else if (Build.VERSION.SDK_INT >= 29 && systemAudio == null) {
            audioGeneration = Math.incrementExact(audioGeneration)
            val playback = Playback(checkNotNull(projection), id, origin, audioGeneration) { source, active ->
                worker.post {
                    if (systemAudio === source && !ended.get()) {
                        audible = active
                        refresh()
                    }
                }
            }
            systemAudio = playback
            playback.start()
        }
    }

    private fun refresh() {
        val mode = when {
            scope.state == ProjectionScope.State.Restricted -> "仅观看 · 请重新授权全屏共享以使用控制和声音"
            !full -> "正在确认共享范围"
            injector != null -> "Shizuku 增强控制"
            else -> "仅观看"
        }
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
        val previous = synchronized(decision) {
            candidate?.close()
            candidate = null
            decided = true
            val old = injector ?: return
            injector = null
            old
        }
        previous.close()
        Bridge.nativeProjectionInputLost(id)
        refresh()
    }

    // The handshake may spend at most 120 ms waiting for the optional
    // helper after first capture. A late result can never upgrade watch-only.
    fun canControl(): Boolean {
        val timely = binding.await(120, java.util.concurrent.TimeUnit.MILLISECONDS)
        synchronized(decision) {
            if (decided) return !ended.get() && injector != null
            decided = true
            val helper = candidate ?: return false
            candidate = null
            if (!started || !full || !timely || !helper.live() || ended.get() || !request.control ||
                !service.unlocked() || !Bridge.nativeProjectionCurrent(id)) {
                helper.close()
                return false
            }
            helper.resize(logical.width, logical.height)
            injector = helper
            worker.post { if (!ended.get()) refresh() }
            return true
        }
    }
    fun input(json: String): Boolean {
        if (ended.get()) return false
        if (!full) return true // Paused input is discarded, never buffered for a later geometry.
        if (injector?.send(json) == true) return true
        worker.post { disableInput() }
        return false
    }

    fun stop(reason: String) {
        if (!ended.compareAndSet(false, true)) return
        Bridge.nativeProjectionStopped(id, reason)
        synchronized(decision) {
            decided = true
            candidate?.close()
            candidate = null
            binding.countDown()
            injector?.close()
        }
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

// Only a changed capture source or an encoder that cannot apply the rate
// needs a replacement surface. Audio has its own lifecycle.
private inline fun applyHostPlan(
    old: HostPlan, next: HostPlan, applyRate: () -> Boolean, acknowledge: () -> Unit,
    rebuild: () -> Unit, updateAudio: () -> Unit,
) {
    val sameSource = next.constant == old.constant && next.codec == old.codec && next.width == old.width && next.height == old.height
    if (sameSource && applyRate()) acknowledge() else rebuild()
    if (old.audio != next.audio) updateAudio()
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

private fun MediaCodecInfo.VideoCapabilities.sizes(plan: HostPlan, screen: Geometry): List<Pair<Int, Int>> {
    val portrait = screen.height > screen.width
    val maxW = if (portrait) plan.height else plan.width
    val maxH = if (portrait) plan.width else plan.height
    val scale = min(1.0, min(maxW.toDouble() / screen.width, maxH.toDouble() / screen.height))
    return listOf(1.0, 0.75, 0.5).map { factor ->
        val w = (screen.width * scale * factor).toInt().let { it - it % maxOf(2, widthAlignment) }
        val h = (screen.height * scale * factor).toInt().let { it - it % maxOf(2, heightAlignment) }
        w to h
    }
}

private data class Rate(val fps: Int, val kbps: Int)

private fun MediaCodecInfo.VideoCapabilities.budget(
    id: Long, revision: Long, plan: HostPlan, width: Int, height: Int,
): Rate? {
    val maxFps = listOf(120, 60, 30).firstOrNull {
        it <= plan.fps && areSizeAndRateSupported(width, height, it.toDouble())
    } ?: return null
    val minKbps = ((bitrateRange.lower.toLong() + 999) / 1000).toInt()
    val maxKbps = bitrateRange.upper / 1000
    // HostPlan.bitrate is the negotiated cap in kbps (zero means Auto).
    if (plan.bitrate != 0 && minKbps > plan.bitrate) return null
    val packed = Bridge.nativeProjectionBudget(id, revision, width, height, maxFps, minKbps, maxKbps)
    if (packed == 0L) return null
    val rate = Rate((packed ushr 32).toInt(), packed.toInt())
    return rate.takeIf { areSizeAndRateSupported(width, height, it.fps.toDouble()) }
}

private class Encoder(
    val codec: MediaCodec, val surface: Surface, val width: Int, val height: Int, val fps: Int, private val hevc: Boolean,
    private val caps: MediaCodecInfo.VideoCapabilities, var kbps: Int,
) {
    companion object {
        fun open(id: Long, revision: Long, plan: HostPlan, screen: Geometry,
                 handler: Handler, callback: MediaCodec.Callback): Encoder {
            val mime = mime(plan.codec)
            for (info in encoders(plan.codec)) {
                val caps = info.getCapabilitiesForType(mime).videoCapabilities ?: continue
                for ((w, h) in caps.sizes(plan, screen)) {
                    if (revision == 0L && !caps.areSizeAndRateSupported(w, h, plan.fps.toDouble())) continue
                    val rate = caps.budget(id, revision, plan, w, h) ?: continue
                    val fps = rate.fps
                    var codec: MediaCodec? = null
                    var surface: Surface? = null
                    try {
                        val format = MediaFormat.createVideoFormat(mime, w, h).apply {
                            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                            setInteger(MediaFormat.KEY_BIT_RATE, rate.kbps * 1000)
                            setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
                            // Retain a slow repeat so sync requests work on static content.
                            setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER,
                                if (plan.constant) 1_000_000L / fps else 250_000L)
                            if (Build.VERSION.SDK_INT >= 29) {
                                setFloat(MediaFormat.KEY_MAX_FPS_TO_ENCODER, fps.toFloat())
                                setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                            }
                        }
                        codec = MediaCodec.createByCodecName(info.name)
                        codec.setCallback(callback, handler)
                        codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                        surface = codec.createInputSurface()
                        codec.start()
                        return Encoder(codec, surface, w, h, fps, plan.codec == 2, caps, rate.kbps)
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

    var needsKey = true
        private set

    fun applyRate(id: Long, revision: Long, plan: HostPlan): Boolean {
        val rate = caps.budget(id, revision, plan, width, height) ?: return false
        if (rate.fps != fps) return false
        if (rate.kbps == kbps) return true
        return try {
            codec.setParameters(Bundle().apply {
                putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, rate.kbps * 1000)
            })
            kbps = rate.kbps
            true
        } catch (_: RuntimeException) {
            false // This encoder needs a new surface for the requested rate.
        }
    }

    fun sync() {
        needsKey = true
        codec.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) })
    }

    fun submit(id: Long, bytes: ByteBuffer, config: Boolean, pts: Long) {
        val view = bytes.slice()
        require(view.remaining() in 1..4 * 1024 * 1024)
        val direct = if (view.isDirect) view else ByteBuffer.allocateDirect(view.remaining()).apply {
            put(view)
            flip()
        }
        val flags = (if (config) 1 else 0) or (if (hevc) 2 else 0) or (if (needsKey) 4 else 0)
        when (Bridge.nativeProjectionVideo(id, pts, flags, direct, direct.remaining())) {
            -1 -> sync()
            2 -> needsKey = false
        }
    }

    fun close() {
        runCatching { codec.stop() }
        runCatching { codec.release() }
        runCatching { surface.release() }
    }
}

// Playback only. stop() interrupts a blocking AudioRecord read on shutdown.
private class Playback(
    private val projection: MediaProjection, private val sessionId: Long, private val origin: Long,
    val generation: Long,
    private val report: (Playback, Boolean) -> Unit,
) : Thread("miocube-playback") {
    private val closed = AtomicBoolean()

    @Volatile private var source: AudioRecord? = null

    fun close() {
        closed.set(true)
        runCatching { source?.stop() }
    }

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
            this.source = record
            pump(record, codec)
        } catch (failure: Exception) {
            Log.w(TAG, "System playback unavailable", failure)
        } finally {
            this.source = null
            runCatching { record?.stop() }
            runCatching { record?.release() }
            runCatching { codec?.stop() }
            runCatching { codec?.release() }
            Bridge.nativeProjectionSound(sessionId, generation, false)
            report(this, false)
        }
    }

    private fun pump(record: AudioRecord, codec: MediaCodec) {
        val pcm = ByteArray(3840) // 20 ms, stereo PCM16
        val info = MediaCodec.BufferInfo()
        fun activate() {
            Bridge.nativeProjectionSound(sessionId, generation, true)
            report(this, true)
        }
        var pts = (System.nanoTime() / 1000 - origin).coerceAtLeast(0)
        var silent = 0
        var nextMarker = 0L
        var lastSent = -1L
        fun drain() {
            while (!closed.get()) {
                val index = codec.dequeueOutputBuffer(info, 0)
                if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) continue
                if (index < 0) return
                try {
                    check(info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM == 0)
                    val time = info.presentationTimeUs.coerceAtLeast(0)
                    if (info.size > 0 && info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0 &&
                        time > lastSent && !closed.get()) {
                        val data = checkNotNull(codec.getOutputBuffer(index)).slice()
                        check(data.isDirect && data.remaining() in 1..4096)
                        if (lastSent < 0) activate()
                        Bridge.nativeProjectionAudio(sessionId, generation, time, data, data.remaining())
                        lastSent = time
                    }
                } finally {
                    codec.releaseOutputBuffer(index, false)
                }
            }
        }
        while (!closed.get()) {
            var used = 0
            while (used < pcm.size && !closed.get()) {
                val n = record.read(pcm, used, pcm.size - used, AudioRecord.READ_BLOCKING)
                if (closed.get()) return
                check(n > 0)
                used += n
            }
            if (closed.get()) return
            silent = if (pcm.all { it == 0.toByte() }) min(25, silent + 1) else 0
            if (silent >= 25) {
                if (pts >= nextMarker) {
                    drain()
                    if (!closed.get() && pts > lastSent) {
                        if (lastSent < 0) activate()
                        Bridge.nativeProjectionAudio(sessionId, generation, pts, null, 0)
                        lastSent = pts
                        nextMarker = (if (nextMarker == 0L) pts else nextMarker) + 250_000L
                    }
                }
            } else {
                nextMarker = 0L
                var slot = codec.dequeueInputBuffer(20_000)
                while (slot < 0 && !closed.get()) {
                    drain()
                    slot = codec.dequeueInputBuffer(20_000)
                }
                if (closed.get()) return
                checkNotNull(codec.getInputBuffer(slot)).put(pcm)
                codec.queueInputBuffer(slot, 0, used, pts, 0)
                drain()
            }
            pts += 20_000
        }
    }
}

private object ProjectionUpdateTest {
    @JvmStatic fun main(args: Array<String>) {
        val plan = HostPlan(1, 1920, 1080, 60, 0, true)
        val actions = mutableListOf<String>()
        fun change(next: HostPlan, accepted: Boolean): List<String> {
            actions.clear()
            applyHostPlan(plan, next, { actions.add("rate"); accepted },
                { actions.add("ack") }, { actions.add("surface") }, { actions.add("audio") })
            return actions
        }
        check(change(plan, true) == listOf("rate", "ack"))
        check(change(plan.copy(bitrate = 10_000), true) == listOf("rate", "ack"))
        check(change(plan, false) == listOf("rate", "surface"))
        check(change(plan.copy(width = 1280, height = 720), true) == listOf("surface"))
        check(change(plan.copy(constant = true), true) == listOf("surface"))
        check(change(plan.copy(audio = false), true) == listOf("rate", "ack", "audio"))
    }
}
