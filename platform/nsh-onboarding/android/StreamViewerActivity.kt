package org.miocube.onboarding

import android.app.Activity
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.graphics.Color
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.view.Gravity
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewConfiguration
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.TextView
import android.widget.Toast
import org.json.JSONArray
import java.nio.ByteBuffer
import java.util.Locale
import kotlin.math.roundToInt

@Suppress("DEPRECATION")
class StreamViewerActivity : Activity(), SurfaceHolder.Callback, android.hardware.input.InputManager.InputDeviceListener {
    private var handle = 0L
    private var decoder: StreamDecoder? = null
    private val main = Handler(Looper.getMainLooper())
    private lateinit var screen: SurfaceView
    private lateinit var viewport: FrameLayout
    private lateinit var controls: FrameLayout
    private lateinit var hud: StreamHudOverlay
    private lateinit var editor: StreamImeInput
    private lateinit var hardware: StreamHardwarePointer
    private lateinit var pad: StreamOnScreenTouchpad
    private lateinit var trackpad: StreamTouchTrackpad
    private lateinit var cursor: TextView
    private lateinit var adjustment: View
    private var toolbar: View? = null
    private data class HostDisplay(
        val id: Int,
        val name: String,
        val width: Int,
        val height: Int,
        val hz: Int,
        val primary: Boolean,
        val active: Boolean
    ) {
        val shortName: String get() = name.ifBlank { "显示器 $id" }
        val metaText: String get() = buildString {
            append("${width}×${height}")
            if (hz > 0) append(" · ${hz}Hz")
        }
    }

    private var player: StreamAudioPlayer? = null
    private var audioFailed = false
    private var fps = 60
    private var selectedCodec = 0
    private var maxBitrateId = 3
    private var hostDisplayMode = HOST_MODE_KEEP
    private var customMaxFps = 0
    private var customMaxBitrateMbps = 0
    private var streamWidth = 0
    private var streamHeight = 0
    private var modeNotice = ""
    private var cfrEnabled = false
    private var osdEnabled = false
    private var autoRotateEnabled = false
    private var viewportZoom = 1f
    private var supportedCodecsMask = 7
    private var liveKbps = 0L
    private var liveRttMs = -1L
    private var livePathKind = 0
    private var liveEncodeUs = -1L
    private var activeDisplayId = 0
    private var displays: List<HostDisplay> = emptyList()
    private var lastDisplaysJson = ""
    private var lastRenderedFps = 0
    private var lastDecodePresentUs = -1L
    private var peer = ""
    private lateinit var peerId: String
    // Fixed by the Rust session, not by a display label or changing media capabilities.
    private var viewOnly = true
    private var negotiatedOnce = false
    private var videoWidth = 0
    private var videoHeight = 0
    private var videoCodec = 0
    private var rotation = 0
    private var displayedEpoch = 0L
    private var renderedFrames = 0
    private var hudSince = 0L
    private var resumed = false
    private var imeVisible = false
    private var caps = StreamCaps(0)
    private var mode = StreamMode.DirectTouch
    private var touching = false
    private var cursorVisible = true
    private var predicting = false
    private var rawCursorBitmap: android.graphics.Bitmap? = null
    private var rawCursorWidth = 0
    private var rawCursorHeight = 0
    private var rawHotspotX = 0
    private var rawHotspotY = 0
    private var scaledCursorWidth = -2
    private var scaledCursorHeight = -2
    private var hotspotX = 0
    private var hotspotY = 0
    private var cursorX = 0.5
    private var cursorY = 0.5
    private val preferences by lazy { getSharedPreferences("stream", MODE_PRIVATE) }
    // Keep ID-keyed modes separate from the old label-keyed settings.
    private val peerModes by lazy { getSharedPreferences("stream-peer-modes", MODE_PRIVATE) }
    private val tuning by lazy {
        PadTuning(preferences.getInt("pointerPercent", 100), preferences.getInt("scrollPercent", 100))
    }
    private val devices by lazy { getSystemService(INPUT_SERVICE) as android.hardware.input.InputManager }
    private val physical = mutableSetOf<Triple<Int, Int, Int>>()
    private val keys = StreamKeys { usage, down -> control(KEY, usage, if (down) 1 else 0) }
    private val native = StreamNativeMultiTouch { gesture, sample, contacts ->
        if (!viewOnly) nativeTouch(handle, gesture, sample, contacts)
    }
    private var flushPending = false
    private val flush = Runnable {
        flushPending = false
        native.flush(SystemClock.uptimeMillis())
    }
    private val buttons = IntArray(5)
    private val sink: StreamSink = object : StreamSink {
        override fun relative(dx: Double, dy: Double) {
            if (!caps.relative) return
            control(RELATIVE, fixed(dx), fixed(dy))
            cursorX = (cursorX + dx / videoWidth.coerceAtLeast(1)).coerceIn(0.0, 1.0)
            cursorY = (cursorY + dy / videoHeight.coerceAtLeast(1)).coerceIn(0.0, 1.0)
            showCursor()
        }
        override fun wheel(horizontal: Double, vertical: Double) {
            control(WHEEL, if (caps.horizontal) fixed(horizontal) else 0, fixed(vertical))
        }
        override fun button(button: StreamButton, down: Boolean) {
            val i = button.ordinal
            if (i >= 3 && !caps.extended) return
            if (down) {
                if (buttons[i]++ == 0) control(BUTTON, i, 1)
            } else if (buttons[i] > 0 && --buttons[i] == 0) control(BUTTON, i, 0)
        }
        override fun keyboard() = toggleIme()
    }
    private val direct = ClassicPointer(main, sink, ::point)

    external fun nativePresented(handle: Long, epoch: Long, sequence: Long)
    external fun nativeKeyframe(handle: Long, epoch: Long, reason: Int)
    external fun nativeClose(handle: Long)
    external fun nativeError(handle: Long): String?
    external fun nativeVideo(handle: Long, bytes: ByteBuffer?, meta: LongArray, waitMs: Long): Int
    external fun nativeCursor(handle: Long, bytes: ByteBuffer, meta: LongArray): Int
    private external fun nativeOffer(handle: Long, mask: Int)
    private external fun nativeCaps(handle: Long): Int
    private external fun nativeViewOnly(handle: Long): Boolean
    external fun nativeControl(handle: Long, kind: Int, a: Int, b: Int)
    private external fun nativeText(handle: Long, chunks: Array<String>, taps: IntArray): Boolean
    private external fun nativeTouch(handle: Long, gesture: Long, sample: Long, contacts: IntArray)
    private external fun nativeAudio(handle: Long, bytes: ByteBuffer, meta: LongArray): Int
    private external fun nativeSupportedCodecs(handle: Long): Int
    private external fun nativeTelemetry(handle: Long): LongArray?
    private external fun nativeDisplaysJson(handle: Long): String?
    private external fun nativeModeNotice(handle: Long): String?
    private external fun nativeSelectDisplay(handle: Long, displayId: Int)
    private external fun nativePatchPrefs(
        handle: Long,
        codec: Int,
        resCap: Int,
        fps: Int,
        maxBitrate: Int,
        hostDisplayMode: Int,
        vsync: Int,
        cfr: Int
    )

    private fun control(kind: Int, a: Int = 0, b: Int = 0) {
        if (handle != 0L && (!viewOnly || kind == QUALITY || kind == AUDIO || kind == AUDIO_RESET)) {
            nativeControl(handle, kind, a, b)
        }
    }

    private fun fixed(value: Double) = if (value.isFinite()) (value * 65536).roundToInt() else 0

    private fun codecLabel(id: Int): String = when (id) {
        CODEC_H264 -> "H.264"
        CODEC_HEVC -> "HEVC"
        CODEC_AV1 -> "AV1"
        else -> "—"
    }

    private fun bitrateLabel(id: Int): String = when {
        id == 0 -> "自动"
        id == 1 -> "3M"
        id == 2 -> "5M"
        id == 3 -> "10M"
        id == 4 -> "20M"
        id == 5 -> "30M"
        id == 6 -> "50M"
        id in MIN_CUSTOM_MAX_BITRATE_MBPS..MAX_CUSTOM_MAX_BITRATE_MBPS -> "${id}M"
        else -> "10M"
    }

    private fun activeCodecId(): Int = when {
        selectedCodec in CODEC_H264..CODEC_AV1 -> selectedCodec
        videoCodec in CODEC_H264..CODEC_AV1 -> videoCodec
        else -> 0
    }

    private fun activeDisplay(): HostDisplay? =
        displays.find { it.id == activeDisplayId }
            ?: displays.find { it.active }
            ?: displays.find { it.primary }
            ?: displays.firstOrNull()

    private fun parseDisplays(json: String): List<HostDisplay> = runCatching {
        val arr = JSONArray(json)
        List(arr.length()) { i ->
            val obj = arr.getJSONObject(i)
            HostDisplay(
                id = obj.optInt("id", i + 1),
                name = obj.optString("name", ""),
                width = obj.optInt("width", obj.optInt("w", 0)),
                height = obj.optInt("height", obj.optInt("h", 0)),
                hz = obj.optInt("hz", 0),
                primary = obj.optBoolean("primary", false),
                active = obj.optBoolean("active", false)
            )
        }
    }.getOrDefault(emptyList())

    private fun pushOsd() {
        val osdWidth = if (streamWidth > 0 && streamHeight > 0) streamWidth else videoWidth
        val osdHeight = if (streamWidth > 0 && streamHeight > 0) streamHeight else videoHeight
        hud.updateOsd(
            enabled = osdEnabled,
            codec = codecLabel(activeCodecId()),
            streamWidth = osdWidth,
            streamHeight = osdHeight,
            fps = lastRenderedFps,
            kbps = liveKbps,
            encodeUs = liveEncodeUs,
            decodePresentUs = lastDecodePresentUs,
            rtt = liveRttMs,
            path = livePathKind
        )
    }

    private fun syncTelemetry(forceRefresh: Boolean = false) {
        if (handle == 0L) return
        val newMask = nativeSupportedCodecs(handle)
        val maskChanged = newMask != supportedCodecsMask
        supportedCodecsMask = newMask

        var prefsChanged = false
        var activeDisplayChanged = false
        val tel = nativeTelemetry(handle)
        if (tel != null && tel.size >= 12) {
            liveKbps = tel[0]
            liveRttMs = tel[1]
            livePathKind = tel[2].toInt()
            val nextDisp = tel[3].toInt()
            if (nextDisp != activeDisplayId) {
                activeDisplayId = nextDisp
                activeDisplayChanged = true
                prefsChanged = true
            }
            val nextCodec = tel[5].toInt()
            if (nextCodec in CODEC_H264..CODEC_AV1 && nextCodec != selectedCodec) {
                selectedCodec = nextCodec
                prefsChanged = true
            }
            val nextFps = tel[6].toInt()
            val validFps = nextFps == 30 || nextFps == 60 || nextFps == 120 ||
                nextFps in MIN_CUSTOM_MAX_FPS..MAX_CUSTOM_MAX_FPS
            if (validFps && nextFps != fps) {
                fps = nextFps
                prefsChanged = true
            }
            val nextBr = tel[8].toInt()
            val validBr = nextBr in 0..6 ||
                nextBr in MIN_CUSTOM_MAX_BITRATE_MBPS..MAX_CUSTOM_MAX_BITRATE_MBPS
            if (validBr && nextBr != maxBitrateId) {
                maxBitrateId = nextBr
                prefsChanged = true
            }
            val nextHostMode = tel[9].toInt()
            if (nextHostMode in HOST_MODE_KEEP..HOST_MODE_720P && nextHostMode != hostDisplayMode) {
                hostDisplayMode = nextHostMode
                prefsChanged = true
            }
            val nextCfr = tel[11] != 0L
            if (nextCfr != cfrEnabled) {
                cfrEnabled = nextCfr
                prefsChanged = true
            }
            liveEncodeUs = if (tel.size >= 13) tel[12] else -1L
            if (tel.size >= 15) {
                streamWidth = tel[13].toInt().coerceAtLeast(0)
                streamHeight = tel[14].toInt().coerceAtLeast(0)
            }
            if (tel.size >= 16) {
                val rawCustomFps = tel[15].toInt()
                val nextCustomFps = if (rawCustomFps in MIN_CUSTOM_MAX_FPS..MAX_CUSTOM_MAX_FPS) rawCustomFps else 0
                if (nextCustomFps != customMaxFps) {
                    customMaxFps = nextCustomFps
                    prefsChanged = true
                }
            }
            if (tel.size >= 17) {
                val rawCustomBr = tel[16].toInt()
                val nextCustomBr = if (rawCustomBr in MIN_CUSTOM_MAX_BITRATE_MBPS..MAX_CUSTOM_MAX_BITRATE_MBPS) rawCustomBr else 0
                if (nextCustomBr != customMaxBitrateMbps) {
                    customMaxBitrateMbps = nextCustomBr
                    prefsChanged = true
                }
            }
        }

        val nextModeNotice = nativeModeNotice(handle)?.trim().orEmpty()
        if (nextModeNotice != modeNotice) {
            modeNotice = nextModeNotice
            prefsChanged = true
            if (nextModeNotice.isNotEmpty()) {
                hud.showModeNotice(nextModeNotice)
            }
        }

        val json = nativeDisplaysJson(handle)
        var displaysChanged = false
        if (json != null && json != lastDisplaysJson) {
            displaysChanged = true
            lastDisplaysJson = json
            displays = parseDisplays(json)
            if (displays.size <= 1 && hud.page == StreamMenuPage.Displays) {
                hud.goBack()
            }
        }

        if (displaysChanged || activeDisplayChanged) {
            applyCursorScale()
            if (predicting && cursorVisible && cursor.visibility == View.VISIBLE) {
                showCursor()
            }
        }

        hud.updateHeader(peer.ifBlank { "MioCube" }, liveRttMs, livePathKind)
        pushOsd()
        if (forceRefresh || maskChanged || displaysChanged || prefsChanged) {
            hud.refresh()
        }
    }

    private val tick = object : Runnable {
        override fun run() {
            if (!resumed || isFinishing) return
            val now = SystemClock.elapsedRealtime()
            lastRenderedFps = (renderedFrames * 1000.0 / (now - hudSince).coerceAtLeast(1)).roundToInt()
            renderedFrames = 0
            hudSince = now
            val flags = nativeCaps(handle)
            val live = StreamCaps(flags and 0x3fff)
            var capsChanged = false
            if (toolbar != null && live != caps) {
                releaseAllInputs()
                caps = live
                toolbar?.let { controls.removeView(it) }
                toolbar = editor.toolbar(controls, caps, { sink.click(StreamButton.Right) }, { control(SAS) })
                mode = caps.resolveMode(preferredMode())
                pad.visibility = if (mode == StreamMode.OnScreenTouchpad) View.VISIBLE else View.GONE
                capsChanged = true
            }
            syncTelemetry(forceRefresh = capsChanged)
            resumeControl()
            if (canPoint()) hardware.resume()
            main.postDelayed(this, 1000)
        }
    }

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        handle = intent.getLongExtra(EXTRA_HANDLE, 0)
        peer = intent.getStringExtra(EXTRA_PEER).orEmpty()
        val openingPeer = intent.getStringExtra(EXTRA_PEER_ID)
        if (handle == 0L || openingPeer.isNullOrEmpty()) {
            finish()
            return
        }
        peerId = openingPeer
        viewOnly = nativeViewOnly(handle)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        buildScreen()
        enterFullscreen()
        devices.registerInputDeviceListener(this, main)
        if (Build.VERSION.SDK_INT >= 33) {
            onBackInvokedDispatcher.registerOnBackInvokedCallback(
                android.window.OnBackInvokedDispatcher.PRIORITY_DEFAULT
            ) { back() }
        }
        val id = handle
        decoder = StreamDecoder(
            this, id, main, offer = { mask -> nativeOffer(id, mask) },
            onFormat = { codec, width, height, degrees ->
                videoCodec = codec
                selectedCodec = codec
                videoWidth = width
                videoHeight = height
                rotation = degrees
                fitSurface()
                if (!negotiatedOnce) negotiated(id)
                else syncTelemetry(forceRefresh = true)
            },
            onCursor = ::updateCursor,
            onPresented = { epoch, decodePresentUs ->
                val first = displayedEpoch != epoch
                displayedEpoch = epoch
                lastDecodePresentUs = decodePresentUs
                if (first) resumeControl()
                renderedFrames++
            },
            onSyncLost = {
                displayedEpoch = 0
                renderedFrames = 0
                lastDecodePresentUs = -1L
                releaseAllInputs()
            },
            onEnded = { message ->
                if (!isFinishing && !isDestroyed) {
                    if (message != null) notice(message)
                    finish()
                }
            },
        ).also { it.start() }
    }

    private fun preferredMode(): StreamMode {
        val saved = peerModes.getString(peerId, null)
        return StreamMode.entries.find { it.name == saved }
            ?: if (caps.android && caps.contacts > 0) StreamMode.NativeMultiTouch else StreamMode.DirectTouch
    }

    private fun negotiated(id: Long) {
        val flags = nativeCaps(id)
        fps = if (flags and 131072 != 0) 30 else 60
        caps = StreamCaps(flags and 0x3fff)
        negotiatedOnce = true
        val preferred = preferredMode()
        if (!viewOnly) {
            mode = caps.resolveMode(preferred)
            if (!caps.supports(mode)) notice("对方未提供触屏或鼠标控制")
            else if (preferred != mode) notice("对方不支持${preferred.title}，已切换为${mode.title}")
            if (caps.windows && caps.keyboard && caps.relative && Build.VERSION.SDK_INT >= 34) {
                hardware.three = preferences.getBoolean("three", false)
                hardware.four = preferences.getBoolean("four", false)
            }
            pad.visibility = if (mode == StreamMode.OnScreenTouchpad) View.VISIBLE else View.GONE
            toolbar = editor.toolbar(controls, caps, { sink.click(StreamButton.Right) }, { control(SAS) })
        }
        if (caps.audio) {
            player = StreamAudioPlayer(this, { bytes, meta -> nativeAudio(id, bytes, meta) },
                { control(AUDIO, if (it) 1 else 0) }, { control(AUDIO_RESET) }, {
                    audioFailed = true
                    notice("无法播放串流音频")
                    hud.refresh()
                }).also { it.start() }
            listen()
        }
        syncTelemetry(forceRefresh = true)
    }

    private fun buildScreen() {
        viewport = FrameLayout(this).apply { setBackgroundColor(Color.BLACK) }
        val config = ViewConfiguration.get(this)
        val metrics = resources.displayMetrics
        fun density(dpi: Float) = (dpi.takeIf { it.isFinite() && it > 0 } ?: (metrics.density * 160)) / 25.4
        screen = object : SurfaceView(this) {
            override fun onPointerCaptureChange(hasCapture: Boolean) {
                super.onPointerCaptureChange(hasCapture)
                hardware.changed(hasCapture)
            }
        }.apply {
            isFocusableInTouchMode = true
            holder.addCallback(this@StreamViewerActivity)
            contentDescription = "远程桌面"
            setOnTouchListener { _, e -> !viewOnly && (hardware.event(e, false) || touch(e)) }
            setOnGenericMotionListener { _, e ->
                if (viewOnly) return@setOnGenericMotionListener false
                if (e.actionMasked == MotionEvent.ACTION_SCROLL && e.hardware() && !hasPointerCapture() &&
                    canPoint() && caps.absolute && !point(e.x, e.y, false)
                ) true else hardware.event(e, false)
            }
            setOnHoverListener { _, e -> !viewOnly && hardware.event(e, false) }
            setOnCapturedPointerListener { _, e -> !viewOnly && hardware.event(e, true) }
        }
        hardware = StreamHardwarePointer(screen, sink, keys, tuning, ::canPoint, ::point, ::notice)
        trackpad = StreamTouchTrackpad(PadMotion(sink, density(metrics.xdpi), density(metrics.ydpi),
            config.scaledHorizontalScrollFactor.toDouble().coerceAtLeast(1.0),
            config.scaledVerticalScrollFactor.toDouble().coerceAtLeast(1.0),
            hardware.speed, tuning), config.scaledTouchSlop.toFloat())
        viewport.addView(screen, FrameLayout.LayoutParams(1, 1, Gravity.CENTER))
        cursor = TextView(this).apply {
            text = "↖"
            setTextColor(Color.WHITE)
            textSize = 21f
            setShadowLayer(4f, 1f, 1f, Color.BLACK)
            visibility = View.GONE
        }
        viewport.addView(cursor, FrameLayout.LayoutParams(-2, -2))
        adjustment = buildAdjustment().apply { if (viewOnly) visibility = View.VISIBLE }
        viewport.addView(adjustment, FrameLayout.LayoutParams(-1, -1))
        viewport.addOnLayoutChangeListener { _, l, t, r, b, oldL, oldT, oldR, oldB ->
            if (r - l != oldR - oldL || b - t != oldB - oldT) {
                releaseAllInputs()
                fitSurface()
            }
        }

        controls = FrameLayout(this)
        viewport.addView(controls, FrameLayout.LayoutParams(-1, -1))
        controls.setOnApplyWindowInsetsListener { view, insets ->
            val cutout = if (Build.VERSION.SDK_INT >= 28) insets.displayCutout else null
            val gestures = if (Build.VERSION.SDK_INT >= 29) insets.systemGestureInsets else null
            val ime = if (Build.VERSION.SDK_INT >= 30) insets.getInsets(WindowInsets.Type.ime()).bottom else 0
            if (Build.VERSION.SDK_INT >= 30) {
                val visible = insets.isVisible(WindowInsets.Type.ime())
                if (imeVisible && !visible && editor.editing) {
                    editor.hide()
                    screen.requestFocus()
                }
                imeVisible = visible
            }
            view.setPadding(
                maxOf(cutout?.safeInsetLeft ?: 0, gestures?.left ?: 0) + streamDp(8),
                maxOf(cutout?.safeInsetTop ?: 0, gestures?.top ?: 0) + streamDp(8),
                maxOf(cutout?.safeInsetRight ?: 0, gestures?.right ?: 0) + streamDp(8),
                maxOf(cutout?.safeInsetBottom ?: 0, gestures?.bottom ?: 0, ime) + streamDp(8)
            )
            insets
        }
        editor = StreamImeInput(this, keys, ::canType) {
            !viewOnly && nativeText(handle, it.chunks.toTypedArray(), it.taps.toIntArray())
        }
        controls.addView(editor, FrameLayout.LayoutParams(1, 1))
        pad = StreamOnScreenTouchpad(controls, sink, ::canPoint) { trackpad.route(it) }
        osdEnabled = preferences.getBoolean("osdEnabled", false)
        hud = StreamHudOverlay(
            parent = controls,
            onMenu = { opened ->
                if (opened) {
                    releaseAllInputs()
                    toolbar?.visibility = View.GONE
                    syncTelemetry(forceRefresh = false)
                } else screen.post {
                    resumeControl()
                    if (canPoint()) hardware.resume()
                }
            },
            onOrbLongPress = {
                if (!viewOnly && (caps.keyboard || caps.sas)) {
                    shortcuts()
                } else if (viewOnly) {
                    notice("此会话仅观看。")
                }
            }
        ) { page -> menu(page) }
        hud.updateHeader(peer.ifBlank { "MioCube" }, liveRttMs, livePathKind)
        pushOsd()
        setContentView(viewport)
        screen.requestFocus()
    }

    private fun StreamHudOverlay.menu(page: StreamMenuPage) {
        when (page) {
            StreamMenuPage.Root -> {
                if (displays.size > 1) {
                    val active = activeDisplay()
                    val idx = (displays.indexOfFirst { it.id == active?.id }.takeIf { it >= 0 } ?: 0) + 1
                    val dispLabel = "${active?.shortName ?: "显示器 $idx"} / ${displays.size}"
                    navRow("显示器", dispLabel) { navigate(StreamMenuPage.Displays) }
                }
                val qualitySummary = "${codecLabel(activeCodecId())} · $fps · ${bitrateLabel(maxBitrateId)}"
                navRow("画质与编码", qualitySummary, mono = true) { navigate(StreamMenuPage.Quality) }
                switchRow("性能 OSD", osdEnabled) {
                    osdEnabled = !osdEnabled
                    preferences.edit().putBoolean("osdEnabled", osdEnabled).apply()
                    pushOsd()
                    refresh()
                }
                separator()
                if (!viewOnly) {
                    navRow("输入与指针", mode.title) { navigate(StreamMenuPage.Input) }
                    val toolbarShown = toolbar?.visibility == View.VISIBLE
                    inlineButtonsRow(
                        "键盘",
                        listOf(
                            InlineButtonSpec("输入法", active = editor.editing, enabled = caps.text) {
                                close()
                                toggleIme()
                            },
                            InlineButtonSpec("快捷条", active = toolbarShown, enabled = caps.keyboard || caps.sas) {
                                val opening = toolbar?.visibility != View.VISIBLE
                                if (opening) close()
                                shortcuts()
                                if (!opening) refresh()
                            }
                        )
                    )
                }
                val landscape = resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE
                val orientSummary = buildString {
                    append(if (landscape) "横屏" else "竖屏")
                    if (viewportZoom > 1.05f) append(" · ${String.format(Locale.US, "%.1f×", viewportZoom)}")
                }
                navRow("画面与方向", orientSummary) { navigate(StreamMenuPage.Screen) }
                separator()
                actionRow("断开连接", danger = true) { finish() }
            }

            StreamMenuPage.Displays -> {
                for (d in displays) {
                    val title = if (d.primary && !d.name.contains("主屏")) "${d.shortName}（主屏）" else d.shortName
                    val selected = if (activeDisplayId > 0) d.id == activeDisplayId else d.active
                    radioRow(title, d.metaText, selected = selected) {
                        activeDisplayId = d.id
                        displays = displays.map { it.copy(active = it.id == d.id) }
                        nativeSelectDisplay(handle, d.id)
                        applyCursorScale()
                        refresh()
                        notice("已切至 ${d.shortName}")
                    }
                }
            }

            StreamMenuPage.Quality -> {
                section("视频编码")
                val curCodec = activeCodecId()
                segmented(
                    listOf(
                        Triple("AV1", CODEC_AV1, 4),
                        Triple("HEVC", CODEC_HEVC, 2),
                        Triple("H.264", CODEC_H264, 1)
                    ).map { (label, id, bit) ->
                        val supportedByHost = (supportedCodecsMask and bit) != 0
                        SegmentSpec(label, selected = curCodec == id, enabled = supportedByHost) {
                            if (decoder?.supportsCodec(id) == false) {
                                notice("此设备不支持 $label 硬件解码")
                            } else {
                                selectedCodec = id
                                nativePatchPrefs(handle, id, -1, -1, -1, -1, -1, -1)
                                pushOsd()
                                refresh()
                            }
                        }
                    }
                )
                section("分辨率")
                segmented(
                    listOf("保持主机" to HOST_MODE_KEEP, "匹配本机" to HOST_MODE_CLIENT).map { (label, m) ->
                        SegmentSpec(label, selected = hostDisplayMode == m) {
                            hostDisplayMode = m
                            nativePatchPrefs(handle, -1, -1, -1, -1, m, -1, -1)
                            refresh()
                        }
                    }
                )
                segmented(
                    listOf("2K" to HOST_MODE_1440P, "1080p" to HOST_MODE_1080P, "720p" to HOST_MODE_720P).map { (label, m) ->
                        SegmentSpec(label, selected = hostDisplayMode == m) {
                            hostDisplayMode = m
                            nativePatchPrefs(handle, -1, -1, -1, -1, m, -1, -1)
                            refresh()
                        }
                    }
                )
                if (modeNotice.isNotEmpty()) {
                    noticeText(modeNotice)
                }
                section("目标帧率")
                val customFps = customMaxFps.takeIf { it in MIN_CUSTOM_MAX_FPS..MAX_CUSTOM_MAX_FPS }
                val fpsChoices = if (customFps != null) {
                    listOf(30 to "30", 60 to "60", 120 to "120", customFps to "$customFps")
                } else {
                    listOf(30 to "30 FPS", 60 to "60 FPS", 120 to "120 FPS")
                }
                segmented(
                    fpsChoices.map { (rate, label) ->
                        SegmentSpec(label, selected = fps == rate) {
                            fps = rate
                            nativePatchPrefs(handle, -1, -1, rate, -1, -1, -1, -1)
                            refresh()
                        }
                    }
                )
                section("码率上限")
                val customBr = customMaxBitrateMbps.takeIf { it in MIN_CUSTOM_MAX_BITRATE_MBPS..MAX_CUSTOM_MAX_BITRATE_MBPS }
                val secondBitrateRow = if (customBr != null) {
                    listOf(4 to "20M", 5 to "30M", 6 to "50M", customBr to "${customBr}M")
                } else {
                    listOf(4 to "20M", 5 to "30M", 6 to "50M")
                }
                chips(
                    listOf(
                        listOf(0 to "自动", 1 to "3M", 2 to "5M", 3 to "10M"),
                        secondBitrateRow
                    ).map { row ->
                        row.map { (id, label) ->
                            SegmentSpec(label, selected = maxBitrateId == id) {
                                maxBitrateId = id
                                nativePatchPrefs(handle, -1, -1, -1, id, -1, -1, -1)
                                refresh()
                            }
                        }
                    }
                )
                separator()
                switchRow("恒定帧率 (CFR)", cfrEnabled) {
                    cfrEnabled = !cfrEnabled
                    nativePatchPrefs(handle, -1, -1, -1, -1, -1, -1, if (cfrEnabled) 1 else 0)
                    refresh()
                }
            }

            StreamMenuPage.Input -> {
                section("触控模式")
                for (choice in StreamMode.entries) {
                    val ok = caps.supports(choice)
                    val desc = when {
                        !ok -> "对方未提供"
                        choice == StreamMode.DirectTouch -> "手指点哪鼠标点哪"
                        choice == StreamMode.TouchTrackpad -> "整屏作为笔记本触控板"
                        choice == StreamMode.OnScreenTouchpad -> "弹出可拖动虚拟触控板"
                        else -> "透传多指触控 · ${caps.contacts} 指"
                    }
                    radioRow(choice.title, desc, selected = ok && mode == choice, enabled = ok) {
                        mode = choice
                        peerModes.edit().putString(peerId, mode.name).apply()
                        pad.visibility = if (mode == StreamMode.OnScreenTouchpad) View.VISIBLE else View.GONE
                        adjustment.visibility = View.GONE
                        refresh()
                    }
                }
                separator()
                section("指针与外接键鼠")
                switchRow("捕获外接鼠标", hardware.capture, enabled = caps.relative) {
                    hardware.capture = !hardware.capture
                    refresh()
                }
                if (caps.relative) {
                    slider("指针速度", tuning.pointerPercent, 200) {
                        tuning.pointerPercent = it
                        preferences.edit().putInt("pointerPercent", it).apply()
                    }
                    slider("滚动速度", tuning.scrollPercent, 400) {
                        tuning.scrollPercent = it
                        preferences.edit().putInt("scrollPercent", it).apply()
                    }
                }
                if (caps.windows && caps.keyboard && caps.relative) {
                    val available = Build.VERSION.SDK_INT >= 34
                    val suffix = if (hardware.supportsRaw) "原始触点" else "仅系统转交"
                    switchRow("三指切窗 · $suffix", hardware.three, enabled = available) {
                        hardware.three = !hardware.three
                        preferences.edit().putBoolean("three", hardware.three).apply()
                        refresh()
                    }
                    switchRow("四指桌面 · $suffix", hardware.four, enabled = available) {
                        hardware.four = !hardware.four
                        preferences.edit().putBoolean("four", hardware.four).apply()
                        refresh()
                    }
                }
            }

            StreamMenuPage.Screen -> {
                val landscape = resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE
                actionRow("切换横竖屏", if (landscape) "当前横屏" else "当前竖屏") {
                    autoRotateEnabled = false
                    requestedOrientation = if (landscape) {
                        ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT
                    } else {
                        ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
                    }
                    refresh()
                }
                switchRow("跟随重力自动旋转", autoRotateEnabled) {
                    autoRotateEnabled = !autoRotateEnabled
                    requestedOrientation = when {
                        autoRotateEnabled -> ActivityInfo.SCREEN_ORIENTATION_FULL_USER
                        landscape -> ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
                        else -> ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT
                    }
                    refresh()
                }
                val adjusting = adjustment.visibility == View.VISIBLE
                actionRow(
                    if (adjusting) "结束画面缩放" else "双指缩放画面",
                    String.format(Locale.US, "%.1f×", viewportZoom),
                    mono = true
                ) {
                    val entering = adjustment.visibility != View.VISIBLE
                    adjustment.visibility = if (entering) View.VISIBLE else View.GONE
                    if (entering) close() else refresh()
                }
            }
        }
    }

    private fun buildAdjustment(): View {
        var zoom = 1f
        fun transform(x: Float, y: Float) {
            viewportZoom = zoom
            val mx = ((screen.width * zoom - viewport.width) / 2).coerceAtLeast(0f)
            val my = ((screen.height * zoom - viewport.height) / 2).coerceAtLeast(0f)
            screen.scaleX = zoom
            screen.scaleY = zoom
            screen.translationX = x.coerceIn(-mx, mx)
            screen.translationY = y.coerceIn(-my, my)
            applyCursorScale()
            if (predicting && cursorVisible && cursor.visibility == View.VISIBLE) {
                showCursor()
            }
        }
        val scale = android.view.ScaleGestureDetector(this, object : android.view.ScaleGestureDetector.SimpleOnScaleGestureListener() {
            override fun onScale(detector: android.view.ScaleGestureDetector): Boolean {
                zoom = (zoom * detector.scaleFactor).coerceIn(1f, 4f)
                transform(screen.translationX, screen.translationY)
                return true
            }
        })
        val pan = android.view.GestureDetector(this, object : android.view.GestureDetector.SimpleOnGestureListener() {
            override fun onDown(e: MotionEvent) = true
            override fun onDoubleTap(e: MotionEvent): Boolean {
                zoom = 1f
                transform(0f, 0f)
                return true
            }
            override fun onScroll(e1: MotionEvent?, e2: MotionEvent, dx: Float, dy: Float): Boolean {
                if (!scale.isInProgress && e2.pointerCount == 1) transform(screen.translationX - dx, screen.translationY - dy)
                return true
            }
        })
        return View(this).apply {
            visibility = View.GONE
            setOnTouchListener { _, event ->
                scale.onTouchEvent(event)
                pan.onTouchEvent(event)
                true
            }
        }
    }

    private fun fitSurface() {
        val rect = StreamViewport.fit(viewport.width, viewport.height, videoWidth, videoHeight, rotation)
        if (rect.width == 0) return
        val params = screen.layoutParams
        if (params.width != rect.width || params.height != rect.height) {
            params.width = rect.width
            params.height = rect.height
            screen.layoutParams = params
        }
        applyCursorScale(rect.width, rect.height)
        if (predicting && cursorVisible && cursor.visibility == View.VISIBLE) {
            screen.post { if (predicting && cursorVisible) showCursor() }
        }
    }

    private fun ownsFrame() = handle != 0L && resumed && hasWindowFocus() && !isFinishing &&
        !hud.expanded && decoder?.hasPresentedFrame == true && displayedEpoch != 0L

    private fun resumeControl() {
        if (ownsFrame()) control(RESUME)
    }

    private fun canType() = !viewOnly && ownsFrame() && nativeCaps(handle) and 32768 != 0

    private fun canPoint() = canType() && !editor.editing && adjustment.visibility != View.VISIBLE

    private fun map(x: Float, y: Float, held: Boolean) =
        StreamViewport(0, 0, screen.width, screen.height, rotation).map(x, y, held)

    private fun point(x: Float, y: Float, reliable: Boolean): Boolean {
        if (!caps.absolute) return false
        val p = map(x, y, touching || buttons.any { it != 0 }) ?: return false
        cursorX = p.x / 65535.0
        cursorY = p.y / 65535.0
        control(if (reliable) POSITION else MOTION, p.x, p.y)
        if (touching) showCursor() else {
            predicting = false
            cursor.visibility = View.GONE
        }
        return true
    }

    private var pendingCursor: (() -> Unit)? = null

    private fun updateCursor(visible: Boolean, change: Boolean, bitmap: android.graphics.Bitmap?, x: Int, y: Int) {
        cursorVisible = visible
        if (change) {
            pendingCursor = { installCursor(bitmap, x, y) }
        }
        if (!visible) cursor.visibility = View.GONE else if (predicting) showCursor()
    }

    private fun hostCursorReferenceSize(): Pair<Int, Int> {
        val disp = activeDisplay()
        if (disp != null && disp.width > 0 && disp.height > 0) {
            return disp.width to disp.height
        }
        return videoWidth to videoHeight
    }

    private fun applyCursorScale(
        surfaceW: Int = screen.width.takeIf { it > 1 } ?: screen.layoutParams?.width?.takeIf { it > 1 } ?: 0,
        surfaceH: Int = screen.height.takeIf { it > 1 } ?: screen.layoutParams?.height?.takeIf { it > 1 } ?: 0
    ) {
        if (rawCursorBitmap == null || rawCursorWidth <= 0 || rawCursorHeight <= 0) {
            if (scaledCursorWidth != -2 || scaledCursorHeight != -2) {
                scaledCursorWidth = -2
                scaledCursorHeight = -2
                cursor.layoutParams = cursor.layoutParams.apply {
                    width = -2
                    height = -2
                }
            }
            hotspotX = 0
            hotspotY = 0
            return
        }

        val (hostW, hostH) = hostCursorReferenceSize()
        val renderedW = surfaceW * screen.scaleX
        val renderedH = surfaceH * screen.scaleY
        val sideways = rotation == 90 || rotation == 270
        val videoAlongHostW = if (sideways) renderedH else renderedW
        val videoAlongHostH = if (sideways) renderedW else renderedH

        val maxSrc = maxOf(rawCursorWidth, rawCursorHeight)
        val effectiveScale = if (hostW > 0 && hostH > 0 && videoAlongHostW > 0f && videoAlongHostH > 0f) {
            val rawScale = minOf(videoAlongHostW / hostW.toFloat(), videoAlongHostH / hostH.toFloat())
            if (kotlin.math.abs(rawScale - 1f) < 0.03f) {
                1f
            } else {
                val minScale = minOf(maxSrc, 16).toFloat() / maxSrc.toFloat()
                val maxScale = 256f / maxSrc.toFloat()
                rawScale.coerceIn(minScale, maxScale)
            }
        } else {
            1f
        }

        val dstW = (rawCursorWidth * effectiveScale).roundToInt().coerceIn(1, 256)
        val dstH = (rawCursorHeight * effectiveScale).roundToInt().coerceIn(1, 256)
        if (dstW != scaledCursorWidth || dstH != scaledCursorHeight) {
            scaledCursorWidth = dstW
            scaledCursorHeight = dstH
            cursor.layoutParams = cursor.layoutParams.apply {
                width = dstW
                height = dstH
            }
        }
        hotspotX = (rawHotspotX * (dstW.toFloat() / rawCursorWidth.toFloat()))
            .roundToInt()
            .coerceIn(0, dstW - 1)
        hotspotY = (rawHotspotY * (dstH.toFloat() / rawCursorHeight.toFloat()))
            .roundToInt()
            .coerceIn(0, dstH - 1)
    }

    private fun installCursor(bitmap: android.graphics.Bitmap?, x: Int, y: Int) {
        rawCursorBitmap = bitmap
        rawCursorWidth = bitmap?.width ?: 0
        rawCursorHeight = bitmap?.height ?: 0
        rawHotspotX = if (bitmap == null) 0 else x
        rawHotspotY = if (bitmap == null) 0 else y
        cursor.text = if (bitmap == null) "↖" else ""
        cursor.background = bitmap?.let {
            android.graphics.drawable.BitmapDrawable(resources, it).apply {
                setFilterBitmap(true)
            }
        }
        applyCursorScale()
    }

    private fun showCursor() {
        if (mode == StreamMode.NativeMultiTouch || !caps.windows || !canPoint()) return
        predicting = true
        if (!cursorVisible) return
        pendingCursor?.invoke()
        pendingCursor = null
        applyCursorScale()
        val u = when (rotation) { 90 -> 1 - cursorY; 180 -> 1 - cursorX; 270 -> cursorY; else -> cursorX }
        val v = when (rotation) { 90 -> cursorX; 180 -> 1 - cursorY; 270 -> 1 - cursorX; else -> cursorY }
        cursor.x = screen.x + ((u - 0.5) * screen.scaleX + 0.5).toFloat() * screen.width - hotspotX
        cursor.y = screen.y + ((v - 0.5) * screen.scaleY + 0.5).toFloat() * screen.height - hotspotY
        cursor.visibility = View.VISIBLE
    }

    private fun touch(e: MotionEvent): Boolean {
        if (e.cancelled()) {
            cancelFingers()
            return true
        }
        if (e.actionMasked == MotionEvent.ACTION_DOWN) {
            touching = canPoint() && caps.supports(mode) && map(e.x, e.y, false) != null
        }
        if (!touching) return true
        if (!canPoint()) {
            cancelFingers()
            return true
        }
        when (mode) {
            StreamMode.DirectTouch -> direct.event(e)
            StreamMode.TouchTrackpad -> trackpad.route(e)
            StreamMode.OnScreenTouchpad -> Unit
            StreamMode.NativeMultiTouch -> {
                val index = e.actionIndex
                val id = e.getPointerId(index)
                for (i in 0 until e.pointerCount) {
                    map(e.getX(i), e.getY(i), true)?.let { native.position(e.getPointerId(i), it) }
                }
                when (e.actionMasked) {
                    MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN ->
                        map(e.getX(index), e.getY(index), false)?.let { native.down(id, it, e.eventTime, caps.contacts) }
                    MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> native.up(id, e.eventTime)
                    MotionEvent.ACTION_MOVE -> if (!flushPending) {
                        flushPending = true
                        screen.postOnAnimation(flush)
                    }
                }
            }
        }
        if (e.actionMasked == MotionEvent.ACTION_UP) touching = false
        return true
    }

    private fun cancelFingers() {
        touching = false
        screen.removeCallbacks(flush)
        flushPending = false
        native.cancel(SystemClock.uptimeMillis())
        trackpad.cancel()
        pad.cancel()
        direct.cancel()
    }

    private fun toggleIme() {
        if (viewOnly) {
            notice("此会话仅观看。")
            return
        }
        if (editor.editing) {
            editor.hide()
            screen.requestFocus()
            return
        }
        if (!caps.text) {
            notice("对方不支持文本提交，请使用实体键盘或快捷键")
            shortcuts()
            return
        }
        releaseAllInputs()
        editor.show()
    }

    private fun shortcuts() {
        toolbar?.let { it.visibility = if (it.visibility == View.VISIBLE) View.GONE else View.VISIBLE }
    }

    private fun listen() { player?.listen(resumed && hasWindowFocus() && !isFinishing) }

    private fun notice(text: String) = Toast.makeText(this, text, Toast.LENGTH_SHORT).show()

    private fun back() {
        when {
            hud.expanded && !hud.isRoot -> hud.goBack()
            hud.expanded -> hud.close()
            editor.editing -> toggleIme()
            toolbar?.visibility == View.VISIBLE -> shortcuts()
            adjustment.visibility == View.VISIBLE -> adjustment.visibility = View.GONE
            else -> finish()
        }
    }

    override fun onBackPressed() = back()

    private fun enterFullscreen() {
        if (Build.VERSION.SDK_INT >= 30) {
            window.setDecorFitsSystemWindows(false)
            (window.decorView.windowInsetsController ?: window.insetsController)?.apply {
                systemBarsBehavior = WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
                hide(WindowInsets.Type.systemBars())
            }
        } else {
            window.decorView.systemUiVisibility = View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or
                View.SYSTEM_UI_FLAG_FULLSCREEN or View.SYSTEM_UI_FLAG_HIDE_NAVIGATION or
                View.SYSTEM_UI_FLAG_LAYOUT_STABLE or View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN or
                View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
        }
    }

    override fun onConfigurationChanged(config: Configuration) {
        super.onConfigurationChanged(config)
        releaseAllInputs()
        enterFullscreen()
        if (::viewport.isInitialized) viewport.post { fitSurface() }
        if (::hud.isInitialized && hud.expanded) hud.refresh()
    }

    override fun onResume() {
        super.onResume()
        resumed = true
        NativeAndroidBridge.attach(this)
        if (::hud.isInitialized) {
            hudSince = SystemClock.elapsedRealtime()
            main.post(tick)
            listen()
        }
    }

    override fun onPause() {
        resumed = false
        main.removeCallbacks(tick)
        releaseAllInputs()
        listen()
        NativeAndroidBridge.detach(this)
        super.onPause()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) {
            NativeAndroidBridge.attach(this)
            enterFullscreen()
        } else {
            NativeAndroidBridge.detach(this)
            releaseAllInputs()
        }
        listen()
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        val frame = holder.surfaceFrame
        decoder?.setSurface(holder.surface, frame.width(), frame.height())
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        decoder?.setSurface(holder.surface, width, height)
        displayedEpoch = 0
        releaseAllInputs()
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        decoder?.setSurface(null)
        displayedEpoch = 0
        releaseAllInputs()
    }

    override fun finish() {
        releaseAllInputs()
        player?.close()
        decoder?.close()
        super.finish()
    }

    override fun onDestroy() {
        releaseAllInputs()
        if (::hud.isInitialized) hud.destroy()
        player?.close()
        if (::screen.isInitialized) devices.unregisterInputDeviceListener(this)
        val active = decoder
        if (active != null) active.close()
        else if (handle != 0L) nativeClose(handle)
        decoder = null
        handle = 0
        main.removeCallbacksAndMessages(null)
        NativeAndroidBridge.detach(this)
        super.onDestroy()
    }

    override fun onInputDeviceAdded(deviceId: Int) {}
    override fun onInputDeviceChanged(deviceId: Int) {}
    override fun onInputDeviceRemoved(deviceId: Int) {
        hardware.remove(deviceId)
        physical.filter { it.first == deviceId }.forEach {
            keys.lift(it)
            physical.remove(it)
        }
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean =
        sendHardwareKey(event) || super.dispatchKeyEvent(event)

    override fun dispatchKeyShortcutEvent(event: KeyEvent): Boolean =
        sendHardwareKey(event) || super.dispatchKeyShortcutEvent(event)

    private var escape = false
    private fun sendHardwareKey(e: KeyEvent): Boolean {
        if (viewOnly) return false
        if (e.keyCode == KeyEvent.KEYCODE_Z && escape) {
            if (e.action == KeyEvent.ACTION_UP) escape = false
            return true
        }
        if (!::hud.isInitialized || e.device?.isVirtual != false ||
            e.device?.keyboardType != android.view.InputDevice.KEYBOARD_TYPE_ALPHABETIC ||
            !e.isFromSource(android.view.InputDevice.SOURCE_KEYBOARD) ||
            e.action == KeyEvent.ACTION_MULTIPLE) return false
        if (e.keyCode == KeyEvent.KEYCODE_Z && e.isCtrlPressed && e.isShiftPressed && e.isAltPressed &&
            e.action == KeyEvent.ACTION_DOWN && (hardware.capture || hardware.three || hardware.four)) {
            escape = true
            hardware.capture = false
            hardware.three = false
            hardware.four = false
            preferences.edit().putBoolean("three", false).putBoolean("four", false).apply()
            releaseAllInputs()
            notice("已退出鼠标捕获和触控板手势")
            return true
        }
        if (!caps.keyboard || !canType() || editor.editing) return false
        val owner = Triple(e.deviceId, e.scanCode, e.keyCode)
        if (e.action == KeyEvent.ACTION_UP) {
            if (!physical.remove(owner)) return false
            keys.lift(owner)
            return true
        }
        val usage = physicalUsage(e.scanCode, e.keyCode)
        if (usage == 0) return false
        if (e.repeatCount == 0 && physical.add(owner)) {
            hardware.endSwipe(false)
            keys.press(owner, usage)
        }
        return true
    }

    private fun releaseAllInputs() {
        if (!::hud.isInitialized) return
        cancelFingers()
        hardware.pause()
        editor.hide()
        physical.clear()
        keys.reset()
        buttons.fill(0)
        predicting = false
        cursor.visibility = View.GONE
        control(RELEASE)
        screen.post { resumeControl() }
    }

    companion object {
        internal const val EXTRA_HANDLE = "sessionHandle"
        internal const val EXTRA_PEER = "peerLabel"
        internal const val EXTRA_PEER_ID = "peerId"
        internal const val EXTRA_CODEC = "codec"
        internal const val EXTRA_WIDTH = "width"
        internal const val EXTRA_HEIGHT = "height"

        private const val RELATIVE = 1
        private const val WHEEL = 2
        private const val BUTTON = 3
        private const val SAS = 4
        private const val QUALITY = 5
        private const val AUDIO = 6
        private const val MOTION = 7
        private const val POSITION = 8
        private const val KEY = 9
        private const val RELEASE = 10
        private const val RESUME = 11
        private const val AUDIO_RESET = 14

        private const val HOST_MODE_KEEP = 0
        private const val HOST_MODE_CLIENT = 1
        private const val HOST_MODE_1440P = 2
        private const val HOST_MODE_1080P = 3
        private const val HOST_MODE_720P = 4

        private const val MIN_CUSTOM_MAX_FPS = 121
        private const val MAX_CUSTOM_MAX_FPS = 240
        private const val MIN_CUSTOM_MAX_BITRATE_MBPS = 51
        private const val MAX_CUSTOM_MAX_BITRATE_MBPS = 200
    }
}

/** A2 absolute mouse: the second finger scrolls at the first finger's anchor. */
private class ClassicPointer(
    private val main: Handler,
    private val sink: StreamSink,
    private val point: (Float, Float, Boolean) -> Boolean
) {
    private var first = Finger(-1, 0f, 0f)
    private var last: Finger? = null
    private var lifted = 0L
    private var repeat = false
    private var second = -1
    private var y = 0f
    private var count = 0
    private var thirdAt = 0L
    private var held: StreamButton? = null
    private val confirm = Runnable { press() }
    private val release = Runnable { lift() }
    private val right = Runnable {
        lift()
        held = StreamButton.Right
        sink.button(StreamButton.Right, true)
    }

    private fun press() {
        if (held != null) return
        if (!repeat) point(first.x, first.y, true)
        sink.button(StreamButton.Left, true)
        held = StreamButton.Left
    }

    private fun lift() {
        held?.let { sink.button(it, false) }
        held = null
    }

    private fun stop() {
        main.removeCallbacks(confirm)
        main.removeCallbacks(right)
        main.removeCallbacks(release)
        lift()
    }

    fun cancel() {
        stop()
        last = null
        count = 0
        second = -1
    }

    fun event(e: MotionEvent) {
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                stop()
                first = Finger(e.getPointerId(0), e.x, e.y)
                repeat = e.eventTime - lifted in 0..250L && (last?.distance(first) ?: Float.MAX_VALUE) <= 60
                last = null
                count = 1
                main.postAtTime(confirm, e.eventTime + 100)
                main.postAtTime(right, e.eventTime + 650)
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                stop()
                count = maxOf(count, e.pointerCount)
                if (count == 2) {
                    val i = e.findPointerIndex(first.id)
                    if (i < 0) return cancel()
                    point(e.getX(i), e.getY(i), true)
                    second = e.getPointerId(e.actionIndex)
                    y = e.getY(e.actionIndex)
                } else if (count == 3) thirdAt = e.eventTime
            }
            MotionEvent.ACTION_MOVE -> e.samples { points, _ ->
                if (count == 1) {
                    val p = points.first()
                    val distance = p.distance(first)
                    if (distance > 30) main.removeCallbacks(right)
                    if (distance > 20 || held != null) {
                        press()
                        point(p.x, p.y, false)
                    }
                } else if (count == 2 && points.size == 2) {
                    points.find { it.id == second }?.let {
                        if (it.y != y) sink.wheel(0.0, (it.y - y) * 3.0 / 120)
                        y = it.y
                    }
                }
            }
            MotionEvent.ACTION_UP -> {
                main.removeCallbacks(confirm)
                main.removeCallbacks(right)
                if (count == 1) {
                    if (held == null) {
                        press()
                        main.postDelayed(release, 100)
                    } else lift()
                    last = Finger(first.id, e.x, e.y)
                    lifted = e.eventTime
                } else if (count == 3 && e.eventTime - thirdAt in 0 until 300L) sink.keyboard()
                count = 0
            }
        }
    }
}

// Linux evdev positions on external alphabetic keyboards; preserve layout-independent HID.
private fun physicalUsage(scan: Int, code: Int): Int {
    val positions = when (scan) {
        in 16..25 -> "qwertyuiop"[scan - 16]
        in 30..38 -> "asdfghjkl"[scan - 30]
        in 44..50 -> "zxcvbnm"[scan - 44]
        else -> null
    }
    return if (positions != null && code in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z)
        4 + (positions - 'a') else hidUsage(code)
}

internal fun hidUsage(code: Int): Int = when (code) {
    in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z -> 0x04 + code - KeyEvent.KEYCODE_A
    in KeyEvent.KEYCODE_1..KeyEvent.KEYCODE_9 -> 0x1e + code - KeyEvent.KEYCODE_1
    in KeyEvent.KEYCODE_F1..KeyEvent.KEYCODE_F12 -> 0x3a + code - KeyEvent.KEYCODE_F1
    in KeyEvent.KEYCODE_NUMPAD_1..KeyEvent.KEYCODE_NUMPAD_9 -> 0x59 + code - KeyEvent.KEYCODE_NUMPAD_1
    KeyEvent.KEYCODE_0 -> 0x27
    KeyEvent.KEYCODE_ENTER -> 0x28
    KeyEvent.KEYCODE_ESCAPE -> 0x29
    KeyEvent.KEYCODE_DEL -> 0x2a
    KeyEvent.KEYCODE_TAB -> 0x2b
    KeyEvent.KEYCODE_SPACE -> 0x2c
    KeyEvent.KEYCODE_MINUS -> 0x2d
    KeyEvent.KEYCODE_EQUALS -> 0x2e
    KeyEvent.KEYCODE_LEFT_BRACKET -> 0x2f
    KeyEvent.KEYCODE_RIGHT_BRACKET -> 0x30
    KeyEvent.KEYCODE_BACKSLASH -> 0x31
    KeyEvent.KEYCODE_SEMICOLON -> 0x33
    KeyEvent.KEYCODE_APOSTROPHE -> 0x34
    KeyEvent.KEYCODE_GRAVE -> 0x35
    KeyEvent.KEYCODE_COMMA -> 0x36
    KeyEvent.KEYCODE_PERIOD -> 0x37
    KeyEvent.KEYCODE_SLASH -> 0x38
    KeyEvent.KEYCODE_CAPS_LOCK -> 0x39
    KeyEvent.KEYCODE_SYSRQ -> 0x46
    KeyEvent.KEYCODE_SCROLL_LOCK -> 0x47
    KeyEvent.KEYCODE_BREAK -> 0x48
    KeyEvent.KEYCODE_INSERT -> 0x49
    KeyEvent.KEYCODE_MOVE_HOME -> 0x4a
    KeyEvent.KEYCODE_PAGE_UP -> 0x4b
    KeyEvent.KEYCODE_FORWARD_DEL -> 0x4c
    KeyEvent.KEYCODE_MOVE_END -> 0x4d
    KeyEvent.KEYCODE_PAGE_DOWN -> 0x4e
    KeyEvent.KEYCODE_DPAD_RIGHT -> 0x4f
    KeyEvent.KEYCODE_DPAD_LEFT -> 0x50
    KeyEvent.KEYCODE_DPAD_DOWN -> 0x51
    KeyEvent.KEYCODE_DPAD_UP -> 0x52
    KeyEvent.KEYCODE_NUM_LOCK -> 0x53
    KeyEvent.KEYCODE_NUMPAD_DIVIDE -> 0x54
    KeyEvent.KEYCODE_NUMPAD_MULTIPLY -> 0x55
    KeyEvent.KEYCODE_NUMPAD_SUBTRACT -> 0x56
    KeyEvent.KEYCODE_NUMPAD_ADD -> 0x57
    KeyEvent.KEYCODE_NUMPAD_ENTER -> 0x58
    KeyEvent.KEYCODE_NUMPAD_0 -> 0x62
    KeyEvent.KEYCODE_NUMPAD_DOT -> 0x63
    KeyEvent.KEYCODE_MENU -> 0x65
    KeyEvent.KEYCODE_NUMPAD_EQUALS -> 0x67
    KeyEvent.KEYCODE_CTRL_LEFT -> 0xe0
    KeyEvent.KEYCODE_SHIFT_LEFT -> 0xe1
    KeyEvent.KEYCODE_ALT_LEFT -> 0xe2
    KeyEvent.KEYCODE_META_LEFT -> 0xe3
    KeyEvent.KEYCODE_CTRL_RIGHT -> 0xe4
    KeyEvent.KEYCODE_SHIFT_RIGHT -> 0xe5
    KeyEvent.KEYCODE_ALT_RIGHT -> 0xe6
    KeyEvent.KEYCODE_META_RIGHT -> 0xe7
    else -> 0
}

private const val CODEC_H264 = 1
private const val CODEC_HEVC = 2
private const val CODEC_AV1 = 3
private const val MAX_FRAME_BYTES = 4 * 1024 * 1024

private fun interface FramePresented {
    fun onPresented(epoch: Long, decodePresentUs: Long)
}

/**
 * The input owner fences its output reader before flush or release. Surface changes, errors
 * and close interrupt the native wait. Only the API's surface-render callback
 * can acknowledge a frame; on devices that omit callbacks, missing acknowledgements stay missing.
 */
@Suppress("DEPRECATION")
private class StreamDecoder(
    private val viewer: StreamViewerActivity,
    private val handle: Long,
    private val main: Handler,
    private val offer: (Int) -> Unit,
    private val onFormat: (Int, Int, Int, Int) -> Unit,
    private val onPresented: FramePresented,
    private val onCursor: (Boolean, Boolean, android.graphics.Bitmap?, Int, Int) -> Unit,
    private val onSyncLost: () -> Unit,
    private val onEnded: (String?) -> Unit,
) {
    private class Target(val surface: Surface, val generation: Long, val width: Int, val height: Int)

    // Shared only for Surface publication and frame correlation; never call Android/JNI under it.
    private val surfaceGate = Object()
    private var target: Target? = null
    private var surfaceGeneration = 0L
    @Volatile private var closing = false
    @Volatile var hasPresentedFrame = false
        private set
    private var renderCodec: MediaCodec? = null
    private var configuredGeneration = 0L
    private val pending = PendingFrames()

    private val worker = Thread(null, ::decode, "miocube-stream-decode", 4L * 1024 * 1024)
    private var outputReader: Thread? = null
    @Volatile private var reading = false
    @Volatile private var outputFailed = false
    private var headers: List<ByteBuffer>? = null
    private var scratchBuffer: ByteBuffer? = null
    private var needsRandomAccess = true
    private var leasedInput = -1
    private val meta = LongArray(8)
    private val output = MediaCodec.BufferInfo()
    private val codecs by lazy(LazyThreadSafetyMode.NONE) { MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos }

    // Decoder-thread state. Other threads may only publish a Target or invalidate it.
    private var decodeTarget: Target? = null
    private var codec: MediaCodec? = null
    private var epoch = 0L
    private var formatCodec = 0
    private var rotation = 0
    private var width = 0
    private var height = 0
    private var lastPts = -1L

    fun start() {
        worker.start()
        Thread(::cursorLoop, "miocube-cursor").start()
    }

    fun setSurface(surface: Surface?, width: Int = 0, height: Int = 0) {
        synchronized(surfaceGate) {
            if (closing) return
            surfaceGeneration++
            target = surface?.let { Target(it, surfaceGeneration, width, height) }
            hasPresentedFrame = false
            surfaceGate.notifyAll()
        }
        viewer.nativeControl(handle, 12, if (surface?.isValid == true && width > 0 && height > 0) 1 else 0, 0)
    }

    fun close() {
        if (markClosed()) closeNative()
    }

    private fun markClosed(): Boolean =
        synchronized(surfaceGate) {
            if (closing) return@synchronized false
            closing = true
            surfaceGeneration++
            target = null
            hasPresentedFrame = false
            surfaceGate.notifyAll()
            true
        }

    private fun closeNative() {
        // Rust removes the handle and wakes poll; it does not join the transport or decoder.
        try {
            viewer.nativeClose(handle)
        } catch (e: LinkageError) {
            Log.e(TAG, "Cannot close native stream", e)
        }
    }

    private fun decode() {
        try {
            offer(codecOffer(startup = true))
            Thread({
                runCatching { codecOffer(startup = false) }
            }, "miocube-video-profiles").start()
            pump()
        } catch (e: UnsupportedVideo) {
            Log.w(TAG, "Unsupported video format", e)
            end("此设备无法使用硬件解码当前视频格式。")
        } catch (e: LinkageError) {
            Log.e(TAG, "Stream component unavailable", e)
            end("Android 串流组件不可用。")
        } catch (e: RuntimeException) {
            Log.e(TAG, "Stream decoding failed", e)
            end("无法播放远程桌面。")
        } finally {
            disposeCodec()
        }
    }

    private fun isCurrentLocked(current: Target): Boolean =
        !closing && surfaceGeneration == current.generation

    private fun isCurrent(current: Target): Boolean =
        current.surface.isValid && synchronized(surfaceGate) { isCurrentLocked(current) }

    private fun refreshTarget(): Target? {
        val current = synchronized(surfaceGate) { target }
            ?.takeIf { it.width > 0 && it.height > 0 && it.surface.isValid }
        if (current !== decodeTarget) {
            disposeCodec()
            decodeTarget = current
        }
        return current
    }

    private fun pump() {
        while (!closing) {
            val before = refreshTarget()
            if (outputFailed) recover(before)
            val wait = synchronized(surfaceGate) {
                pending.waitMillis(SystemClock.elapsedRealtime(), hasPresentedFrame)
            }
            val event = viewer.nativeVideo(handle, null, meta, wait)
            if (closing) return
            when (event) {
                EVENT_CLOSED -> { end(null); return }
                EVENT_ERROR -> {
                    end(viewer.nativeError(handle) ?: "远程桌面连接中断。")
                    return
                }
            }

            val current = refreshTarget()
            try {
                when (event) {
                    // No speculative PLI: the native track owns bootstrap progress and timeout.
                    EVENT_TIMEOUT -> Unit
                    EVENT_VIDEO -> if (current != null && isCurrent(current)) video(current)
                        else viewer.nativeVideo(handle, null, meta, -1) // discard only this peek
                    EVENT_EPOCH_RESET -> beginEpoch()
                    else -> { end("远程桌面发出了无法识别的事件。"); return }
                }
                if (current != null && isCurrent(current)) checkOutputProgress(current)
            } catch (e: UnsupportedVideo) {
                if (current == null || isCurrent(current)) throw e
                disposeCodec()
            } catch (_: IllegalStateException) {
                recover(current)
            } catch (_: IllegalArgumentException) {
                recover(current)
            } catch (_: java.io.IOException) {
                recover(current)
            }
        }
    }

    // Rust validated shape bounds, pitch and hotspot before publishing this latest-value slot.
    private class CursorImage(val bitmap: android.graphics.Bitmap?, val x: Int, val y: Int)
    private val cursorGate = Any()
    private var cursorPosted = false
    private var latestVisible = false
    private var latestImage: CursorImage? = null

    private fun cursorLoop() {
        val payload = ByteBuffer.allocateDirect(262144)
        val meta = LongArray(8)
        while (!closing && viewer.nativeCursor(handle, payload, meta) == EVENT_CURSOR) {
            cursor(meta, payload)
        }
    }

    private fun cursor(meta: LongArray, payload: ByteBuffer) {
        val visible = meta[0] != 0L
        val kind = meta[1].toInt()
        val x = meta[5].toInt()
        val y = meta[6].toInt()
        val bitmap = if (kind > 0) {
            val w = meta[2].toInt()
            val h = meta[3].toInt()
            val pitch = meta[4].toInt()
            fun byte(i: Int) = payload.get(i).toInt() and 255
            val pixels = IntArray(w * h) { i ->
                val row = i / w * pitch
                val col = i % w
                if (kind == 3) {
                    val mask = 128 ushr (col % 8)
                    val andBit = byte(row + col / 8) and mask != 0
                    val xorBit = byte(row + h * pitch + col / 8) and mask != 0
                    // Surface pixels aren't CPU-readable. Represent inverted bits with white.
                    if (xorBit) Color.WHITE else if (andBit) Color.TRANSPARENT else Color.BLACK
                } else {
                    val at = row + col * 4
                    val alpha = byte(at + 3)
                    val rgb = Color.rgb(byte(at + 2), byte(at + 1), byte(at))
                    when {
                        kind == 1 -> (alpha shl 24) or (rgb and 0xffffff)
                        alpha != 0 && rgb == Color.BLACK -> Color.TRANSPARENT
                        else -> rgb
                    }
                }
            }
            android.graphics.Bitmap.createBitmap(pixels, w, h, android.graphics.Bitmap.Config.ARGB_8888)
        } else null
        synchronized(cursorGate) {
            latestVisible = visible
            if (kind != 0) latestImage = CursorImage(bitmap, x, y)
            if (cursorPosted) return
            cursorPosted = true
        }
        main.post {
            val (show, image) = synchronized(cursorGate) {
                cursorPosted = false
                (latestVisible to latestImage).also { latestImage = null }
            }
            if (!closing) onCursor(show, image != null, image?.bitmap, image?.x ?: 0, image?.y ?: 0)
        }
    }

    // The Rust mailbox publishes the initial format and every replacement before its frames.
    private fun beginEpoch() {
        val next = meta[0]
        if (next == 0L || java.lang.Long.compareUnsigned(next, epoch) <= 0) return
        val codecId = meta[4].toInt()
        val frameWidth = meta[5]
        val frameHeight = meta[6]
        if (codecId !in CODEC_H264..CODEC_AV1 ||
            minOf(frameWidth, frameHeight) !in 2L..2160L ||
            maxOf(frameWidth, frameHeight) > 3840L ||
            frameWidth % 2L != 0L || frameHeight % 2L != 0L
        ) {
            throw UnsupportedVideo()
        }
        val newWidth = frameWidth.toInt()
        val newHeight = frameHeight.toInt()
        val degrees = meta[1].toInt()
        if (degrees !in listOf(0, 90, 180, 270)) throw UnsupportedVideo()
        val changed = codecId != formatCodec || newWidth != width || newHeight != height || degrees != rotation
        rotation = degrees
        epoch = next
        formatCodec = codecId
        width = newWidth
        height = newHeight
        val reusable = !changed && headers != null && hasPresentedFrame && !outputFailed
        if (reusable) {
            stopOutput()
            synchronized(surfaceGate) {
                pending.clear()
                hasPresentedFrame = false
                renderCodec = null
            }
            leasedInput = -1
            needsRandomAccess = true
            main.post { if (!closing) onSyncLost() }
        } else resetDecoder()
        if (changed) main.post { if (!closing) onFormat(codecId, newWidth, newHeight, degrees) }
    }

    private fun video(current: Target) {
        if (epoch == 0L || meta[0] != epoch) throw UnsupportedVideo()
        if (meta[4].toInt() != formatCodec || meta[5].toInt() != width || meta[6].toInt() != height) {
            throw UnsupportedVideo()
        }
        val length = meta[7]
        if (length !in 1L..MAX_FRAME_BYTES.toLong()) {
            recover(current)
            return
        }
        val randomAccess = meta[3] and 1L != 0L
        if (needsRandomAccess && !randomAccess) {
            requestKeyframe(REASON_DECODER_ERROR)
            return
        }
        // Bootstrap IDRs configure the codec; mid-epoch H.264/HEVC IDRs also check for
        // in-band CSD changes (e.g. seamless host encoder bitrate reopen) without flushing
        // when headers are unchanged.
        val bootstrap = if (needsRandomAccess) {
            val bytes = borrowScratch(length.toInt())
            if (viewer.nativeVideo(handle, bytes, meta, 0) != EVENT_VIDEO) return
            if (!configure(current, bytes)) {
                recover(current)
                return
            }
            bytes
        } else if (randomAccess && formatCodec != CODEC_AV1 && headers != null) {
            val bytes = borrowScratch(length.toInt())
            if (viewer.nativeVideo(handle, bytes, meta, 0) != EVENT_VIDEO) return
            val nextConfig = extractAnnexBConfig(formatCodec, bytes)
            if (nextConfig != null && nextConfig != headers) {
                if (!configure(current, bytes, precomputedCsd = nextConfig)) {
                    recover(current)
                    return
                }
            }
            bytes
        } else null
        val active = codec ?: return
        if (!isCurrent(current)) return
        if (leasedInput < 0) leasedInput = active.dequeueInputBuffer(INPUT_WAIT_MS * 1000)
        val input = leasedInput
        if (input < 0) {
            recover(current)
            return
        }
        val buffer = checkNotNull(active.getInputBuffer(input))
        buffer.clear()
        if (!buffer.isDirect || buffer.remaining() < length.toInt()) {
            recover(current)
            return
        }
        if (bootstrap != null) buffer.put(bootstrap)
        else if (viewer.nativeVideo(handle, buffer, meta, 0) != EVENT_VIDEO) return
        leasedInput = -1
        needsRandomAccess = false

        // Preserve the wire capture rhythm while making duplicate capture times unambiguous.
        val pts = maxOf(meta[2], lastPts + 1)
        lastPts = pts
        val now = SystemClock.elapsedRealtime()
        val nowNs = SystemClock.elapsedRealtimeNanos()
        if (!current.surface.isValid) return
        synchronized(surfaceGate) {
            if (!isCurrentLocked(current) || configuredGeneration != current.generation) return
            pending.queued(pts, epoch, meta[1], now, nowNs)
        }
        active.queueInputBuffer(input, 0, length.toInt(), pts, if (randomAccess) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
        synchronized(surfaceGate) { surfaceGate.notifyAll() }
    }

    private fun borrowScratch(size: Int): ByteBuffer {
        var buf = scratchBuffer
        if (buf == null || buf.capacity() < size) {
            buf = ByteBuffer.allocateDirect(size)
            scratchBuffer = buf
        }
        buf.clear()
        buf.limit(size)
        return buf
    }

    private fun configure(
        current: Target,
        payload: ByteBuffer,
        precomputedCsd: List<ByteBuffer>? = null,
    ): Boolean {
        if (!isCurrent(current)) return false
        val mime = when (formatCodec) {
            CODEC_H264 -> MediaFormat.MIMETYPE_VIDEO_AVC
            CODEC_HEVC -> MediaFormat.MIMETYPE_VIDEO_HEVC
            CODEC_AV1 -> "video/av01"
            else -> throw UnsupportedVideo()
        }
        val format = MediaFormat.createVideoFormat(mime, width, height)
        // AV1 random access frames already contain the in-band sequence header OBU.
        val config = if (formatCodec == CODEC_AV1) {
            null
        } else {
            val csd = precomputedCsd ?: extractAnnexBConfig(formatCodec, payload) ?: return false
            format.setByteBuffer("csd-0", csd[0].duplicate())
            if (csd.size > 1) format.setByteBuffer("csd-1", csd[1].duplicate())
            csd.map { it.asReadOnlyBuffer() }
        }
        val existing = codec
        if (existing != null && config != null && config == headers && !outputFailed) {
            try {
                existing.flush()
                synchronized(surfaceGate) {
                    if (!isCurrentLocked(current)) return false
                    renderCodec = existing
                }
                startOutput(existing, current)
                return true
            } catch (_: IllegalStateException) {
                // A vendor flush failure must not poison the replacement.
            }
        }
        disposeCodec()
        format.setInteger(MediaFormat.KEY_ROTATION, rotation)
        format.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, MAX_FRAME_BYTES)
        var sawTransientFailure = false
        for (info in codecs) {
            if (!isCurrent(current)) return false
            if (info.isEncoder || info.supportedTypes.none { it.equals(mime, true) }) continue
            if (!isHardware(info)) {
                Log.w(TAG, "Skipping ${info.name}: no hardware decoding for $mime")
                continue
            }
            val caps = runCatching { info.getCapabilitiesForType(mime) }.getOrNull() ?: continue
            if (caps.videoCapabilities?.isSizeSupported(width, height) != true) {
                Log.w(TAG, "Skipping ${info.name}: unsupported $mime ${width}x$height")
                continue
            }
            if (Build.VERSION.SDK_INT >= 30) {
                val lowLatency = caps.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)
                format.setInteger(MediaFormat.KEY_LOW_LATENCY, if (lowLatency) 1 else 0)
            }
            if (!isCurrent(current)) return false
            val active = try {
                MediaCodec.createByCodecName(info.name)
            } catch (e: java.io.IOException) {
                if (!isCurrent(current)) return false
                sawTransientFailure = true
                Log.w(TAG, "Cannot create decoder=${info.name} mime=$mime", e)
                continue
            }
            var installed = false
            try {
                if (!isCurrent(current)) return false
                active.configure(format, current.surface, null, 0)
                if (!isCurrent(current)) return false
                active.setOnFrameRenderedListener({ source, pts, _ -> presented(current, source, pts) }, main)
                if (!isCurrent(current)) return false
                active.start()
                if (!isCurrent(current)) return false
                synchronized(surfaceGate) {
                    if (!isCurrentLocked(current)) return false
                    renderCodec = active
                    configuredGeneration = current.generation
                }
                headers = config
                codec = active
                startOutput(active, current)
                installed = true
                Log.i(TAG, "decoder=${info.name} mime=$mime ${width}x$height")
                return true
            } catch (e: IllegalArgumentException) {
                if (!isCurrent(current)) return false
                Log.w(TAG, "Decoder ${info.name} rejected $mime ${width}x$height", e)
            } catch (e: IllegalStateException) {
                if (!isCurrent(current)) return false
                sawTransientFailure = true
                Log.w(TAG, "Cannot start decoder=${info.name} mime=$mime", e)
            } finally {
                if (!installed) releaseCodec(active, current)
            }
        }
        if (!isCurrent(current) || sawTransientFailure) return false
        throw UnsupportedVideo()
    }

    // Block on codec output independently of network input. When there are no
    // submitted AUs, sleep until the producer queues one or retires this reader.
    private fun startOutput(active: MediaCodec, current: Target) {
        reading = true
        outputFailed = false
        outputReader = Thread({
            try {
                while (reading && isCurrent(current)) {
                    synchronized(surfaceGate) {
                        while (reading && isCurrentLocked(current) && !pending.hasQueued()) surfaceGate.wait()
                    }
                    if (!reading || !isCurrent(current)) break
                    val index = active.dequeueOutputBuffer(output, 20_000)
                    if (index < 0) continue
                    val render = output.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0 &&
                        current.surface.isValid && synchronized(surfaceGate) {
                            reading && isCurrentLocked(current) && renderCodec === active &&
                                pending.submitted(output.presentationTimeUs)
                        }
                    active.releaseOutputBuffer(index, render)
                }
            } catch (_: RuntimeException) {
                if (reading && isCurrent(current)) {
                    outputFailed = true
                    viewer.nativeControl(handle, 13, 0, 0)
                }
            }
        }, "miocube-video-output").also { it.start() }
    }

    private fun stopOutput() {
        reading = false
        synchronized(surfaceGate) { surfaceGate.notifyAll() }
        outputReader?.join()
        outputReader = null
    }

    private fun presented(current: Target, source: MediaCodec, pts: Long) {
        val shownEpoch: Long
        val shownSequence: Long
        val decodePresentUs: Long
        val nowNs = SystemClock.elapsedRealtimeNanos()
        synchronized(surfaceGate) {
            if (!isCurrentLocked(current) || configuredGeneration != current.generation || renderCodec !== source) return
            // Guard against dropped, duplicate, or stale callbacks, including callbacks after a codec reset.
            val slot = pending.renderedSlot(pts)
            if (slot < 0) return
            shownEpoch = pending.epochs[slot]
            shownSequence = pending.sequences[slot]
            decodePresentUs = ((nowNs - pending.queuedAtNs[slot]) / 1000L).coerceAtLeast(0L)
            hasPresentedFrame = true
        }
        viewer.nativePresented(handle, shownEpoch, shownSequence)
        onPresented.onPresented(shownEpoch, decodePresentUs)
    }

    private fun checkOutputProgress(current: Target) {
        val now = SystemClock.elapsedRealtime()
        val stalled = synchronized(surfaceGate) {
            pending.stalled(now, hasPresentedFrame)
        }
        if (stalled) recover(current)
    }

    private fun resetDecoder() {
        disposeCodec()
        main.post { if (!closing) onSyncLost() }
    }

    private fun disposeCodec() {
        stopOutput()
        outputFailed = false
        needsRandomAccess = true
        headers = null
        leasedInput = -1
        synchronized(surfaceGate) {
            hasPresentedFrame = false
            renderCodec = null
            configuredGeneration = 0L
            pending.clear()
        }
        val old = codec
        codec = null
        if (old != null) releaseCodec(old, decodeTarget)
    }

    private fun releaseCodec(old: MediaCodec, current: Target?) {
        try {
            // release() also stops a running codec and works after a failed configure/start.
            old.release()
        } catch (e: RuntimeException) {
            if (current != null && isCurrent(current)) Log.w(TAG, "Cannot release decoder", e)
        }
    }

    private fun recover(current: Target?) {
        if (current == null || !isCurrent(current)) {
            // A vendor codec can throw after Android invalidates its output Surface.
            // Only the decode thread cleans it up; this is not a session failure.
            disposeCodec()
            return
        }
        resetDecoder()
        if (isCurrent(current)) requestKeyframe(REASON_DECODER_ERROR)
    }

    private fun requestKeyframe(reason: Int) {
        if (epoch == 0L || closing) return
        viewer.nativeKeyframe(handle, epoch, reason)
    }

    private fun end(message: String?) {
        if (!markClosed()) return
        if (message != null) Log.w(TAG, message)
        // Notify main before disposing the codec: vendor teardown may still be in flight.
        // Native close cancels input and the transport task releases the host's pressed state.
        main.post { onEnded(message) }
        closeNative()
    }

    // Published before the offer; the main thread only reads the immutable result.
    @Volatile private var profiles = emptySet<Triple<Int, Int, Int>>()

    fun supports(codec: Int, height: Int, fps: Int) = Triple(codec, height, fps) in profiles
    fun supportsCodec(codec: Int) = profiles.isEmpty() || profiles.any { it.first == codec }

    private fun codecOffer(startup: Boolean): Int {
        val supported = profiles.toMutableSet()
        var audio = 0
        for (info in codecs) {
            if (closing) return 0
            if (info.isEncoder) continue
            for (mime in info.supportedTypes) {
                if (mime.equals(MediaFormat.MIMETYPE_AUDIO_OPUS, true)) {
                    if (!startup || audio != 0) continue
                    val caps = runCatching { info.getCapabilitiesForType(mime) }.getOrNull() ?: continue
                    if (caps.audioCapabilities?.let {
                            it.maxInputChannelCount >= 2 && it.isSampleRateSupported(48000)
                        } == true) audio = 8
                    continue
                }
                val id = when (mime.lowercase()) {
                    MediaFormat.MIMETYPE_VIDEO_AVC -> CODEC_H264
                    MediaFormat.MIMETYPE_VIDEO_HEVC -> CODEC_HEVC
                    "video/av01" -> CODEC_AV1
                    else -> continue
                }
                if (!isHardware(info)) continue
                val caps = runCatching { info.getCapabilitiesForType(mime) }.getOrNull() ?: continue
                val video = caps.videoCapabilities ?: continue
                for (h in listOf(720, 1080, 1440, 2160)) for (rate in listOf(30, 60, 120)) {
                    if (startup != (h <= 1080 && rate <= 60) || Triple(id, h, rate) in supported) continue
                    if (runCatching { video.areSizeAndRateSupported(h * 16 / 9, h, rate.toDouble()) }.getOrDefault(false)) {
                        supported.add(Triple(id, h, rate))
                    }
                }
            }
        }
        profiles = supported
        return startupOffer(supported, audio != 0)
    }

    private fun isHardware(info: MediaCodecInfo): Boolean =
        if (Build.VERSION.SDK_INT >= 29) !info.isSoftwareOnly && info.isHardwareAccelerated
        else {
            // Vendor component naming on releases before the platform exposed hardware qualifiers.
            val name = info.name.lowercase()
            (name.startsWith("omx.") || name.startsWith("c2.")) &&
                !name.startsWith("omx.google.") && !name.startsWith("c2.android.") && !name.startsWith("c2.google.")
        }

    private class UnsupportedVideo : Exception()

    private companion object {
        const val TAG = "MioCubeStream"
        const val EVENT_TIMEOUT = 0
        const val EVENT_VIDEO = 1
        const val EVENT_EPOCH_RESET = 2
        const val EVENT_CURSOR = 7
        const val EVENT_CLOSED = 5
        const val EVENT_ERROR = 6
        // JNI numeric IDs follow KeyframeReason declaration order; v3 serializes names.
        const val REASON_DECODER_ERROR = 1
        const val INPUT_WAIT_MS = 32L
    }
}

/** Fixed-size PTS correlation; a slot is reportable only after release for rendering. */
private class PendingFrames {
    private val pts = LongArray(128)
    val epochs = LongArray(pts.size)
    val sequences = LongArray(pts.size)
    val queuedAt = LongArray(pts.size)
    val queuedAtNs = LongArray(pts.size)
    private val states = ByteArray(pts.size)
    private var next = 0

    fun clear() { states.fill(0) }

    fun queued(time: Long, epoch: Long, sequence: Long, now: Long, nowNs: Long) {
        pts[next] = time
        epochs[next] = epoch
        sequences[next] = sequence
        queuedAt[next] = now
        queuedAtNs[next] = nowNs
        states[next] = 1
        next = (next + 1) % pts.size
    }

    fun hasQueued() = states.any { it == 1.toByte() }

    fun waitMillis(now: Long, presented: Boolean): Long {
        var wait = 86_400_000L
        for (index in states.indices) {
            val limit = when {
                states[index] == 1.toByte() -> 351L
                states[index] == 2.toByte() && !presented -> 901L
                else -> continue
            }
            wait = minOf(wait, queuedAt[index] + limit - now)
        }
        return wait.coerceAtLeast(0)
    }

    fun submitted(time: Long): Boolean {
        for (index in pts.indices) {
            if (states[index] == 1.toByte() && pts[index] == time) {
                states[index] = 2
                return true
            }
        }
        return false
    }

    fun renderedSlot(time: Long): Int {
        for (index in pts.indices) {
            if (states[index] == 2.toByte() && pts[index] == time) {
                states[index] = 0
                return index
            }
        }
        return -1
    }

    fun stalled(now: Long, presented: Boolean): Boolean {
        for (index in states.indices) {
            val age = now - queuedAt[index]
            if (states[index] == 1.toByte() && age > 350L) return true
            // Recover a stalled first presentation without guessing that a frame was rendered.
            if (!presented && states[index] == 2.toByte() && age > 900L) return true
        }
        return false
    }
}

/**
 * Extract Annex-B parameter-set buffers without mutating the source position.
 * Stops at the first VCL/IDR NAL or after 64 KiB so periodic IDRs never scan
 * megabytes of coded slice payload.
 */
private fun extractAnnexBConfig(codec: Int, bytes: ByteBuffer): List<ByteBuffer>? {
    if (codec != CODEC_H264 && codec != CODEC_HEVC) return null
    val avc = codec == CODEC_H264
    val base = bytes.position()
    val scanLimit = minOf(bytes.limit(), base + 64 * 1024)
    val offsets = IntArray(3)
    val lengths = IntArray(3)
    var randomAccess = false
    var start = nextStartCode(bytes, base, scanLimit)
    while (start >= 0) {
        val body = start + if (bytes.get(start + 2).toInt() == 1) 3 else 4
        val next = nextStartCode(bytes, body, scanLimit)
        val end = if (next >= 0) next else bytes.limit()
        if (end - body >= 2) {
            val header = bytes.get(body).toInt() and 0xff
            val type = if (avc) header and 0x1f else (header ushr 1) and 0x3f
            val index = if (avc && type in 7..8) type - 7 else if (!avc && type in 32..34) type - 32 else -1
            if (index >= 0 && lengths[index] == 0) {
                offsets[index] = body
                lengths[index] = end - body
            }
            if ((avc && type == 5) || (!avc && type in 19..20)) {
                randomAccess = true
                break
            }
            if ((avc && type in 1..4) || (!avc && type < 32)) {
                break
            }
        }
        start = next
    }
    if (!randomAccess || lengths[0] == 0 || lengths[1] == 0 || (!avc && lengths[2] == 0)) return null
    return if (avc) {
        val csd0 = ByteBuffer.allocate(4 + lengths[0]).apply {
            putNal(bytes, offsets[0], lengths[0])
            flip()
        }
        val csd1 = ByteBuffer.allocate(4 + lengths[1]).apply {
            putNal(bytes, offsets[1], lengths[1])
            flip()
        }
        listOf(csd0, csd1)
    } else {
        val csd0 = ByteBuffer.allocate(12 + lengths.sum()).apply {
            for (index in offsets.indices) putNal(bytes, offsets[index], lengths[index])
            flip()
        }
        listOf(csd0)
    }
}

private fun nextStartCode(bytes: ByteBuffer, from: Int, limit: Int = bytes.limit()): Int {
    for (index in from until limit - 2) {
        if (bytes.get(index).toInt() != 0 || bytes.get(index + 1).toInt() != 0) continue
        val third = bytes.get(index + 2).toInt()
        if (third == 1 || (third == 0 && index + 3 < limit && bytes.get(index + 3).toInt() == 1)) return index
    }
    return -1
}

private fun ByteBuffer.putNal(source: ByteBuffer, offset: Int, length: Int) {
    putInt(1)
    for (index in offset until offset + length) put(source.get(index))
}
