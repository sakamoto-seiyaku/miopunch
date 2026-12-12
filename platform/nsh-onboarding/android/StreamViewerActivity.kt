package org.miocube.onboarding

import android.app.Activity
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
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
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import java.nio.ByteBuffer
import kotlin.math.abs
import kotlin.math.roundToInt

@Suppress("DEPRECATION")
class StreamViewerActivity : Activity(), SurfaceHolder.Callback {
    private var handle = 0L
    private var decoder: StreamDecoder? = null
    private val main = Handler(Looper.getMainLooper())
    private lateinit var screen: SurfaceView
    private lateinit var viewport: FrameLayout
    private lateinit var controls: FrameLayout
    private lateinit var hud: TextView
    private lateinit var rotateButton: TextView
    private lateinit var peer: String
    private var videoWidth = 0
    private var videoHeight = 0
    private var videoCodec = 0
    private var displayedEpoch = 0L
    private var renderedFrames = 0
    private var hudSince = 0L
    private var resumed = false

    private enum class Gesture { IDLE, SINGLE, DRAG, TWO, TWO_SCROLL, TWO_LIFT, CANCELLED }

    private var gesture = Gesture.IDLE
    private var contactTime = 0L
    private var contactX = 0f
    private var contactY = 0f
    private var twoX = 0f
    private var twoY = 0f
    private var scrollY = 0f
    private var cursorX = 32768
    private var cursorY = 32768
    private var dragPressed = false
    private var touchSlop = 0
    private val physical = BooleanArray(256)
    private val sticky = BooleanArray(256)
    private val stickyButtons = mutableMapOf<Int, TextView>()

    private val hold = Runnable {
        if (gesture == Gesture.SINGLE && canSendInput()) beginDrag(contactX, contactY)
    }

    private val tickHud = object : Runnable {
        override fun run() {
            if (hud.visibility != View.VISIBLE || !resumed) return
            val now = SystemClock.elapsedRealtime()
            val fps = (renderedFrames * 1000.0 / (now - hudSince).coerceAtLeast(1)).roundToInt()
            renderedFrames = 0
            hudSince = now
            val codec = when (videoCodec) {
                CODEC_H264 -> "H.264"
                CODEC_HEVC -> "HEVC"
                else -> "—"
            }
            hud.text = "${peer.ifBlank { "MioCube" }}\n$fps FPS  ·  $codec  ·  ${videoWidth}×$videoHeight\nEpoch ${java.lang.Long.toUnsignedString(displayedEpoch)}"
            main.postDelayed(this, 1000)
        }
    }

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        handle = intent.getLongExtra(EXTRA_HANDLE, 0)
        peer = intent.getStringExtra(EXTRA_PEER).orEmpty()
        videoCodec = intent.getIntExtra(EXTRA_CODEC, 0)
        videoWidth = intent.getIntExtra(EXTRA_WIDTH, 0)
        videoHeight = intent.getIntExtra(EXTRA_HEIGHT, 0)
        if (handle == 0L) {
            finish()
            return
        }
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        touchSlop = ViewConfiguration.get(this).scaledTouchSlop
        buildScreen()
        enterFullscreen()
        decoder = StreamDecoder(
            handle, main,
            onFormat = { codec, width, height ->
                videoCodec = codec
                videoWidth = width
                videoHeight = height
                fitSurface()
            },
            onPresented = { epoch ->
                displayedEpoch = epoch
                renderedFrames++
            },
            onSyncLost = {
                displayedEpoch = 0
                releaseAllInputs()
            },
            onEnded = { message ->
                if (!isFinishing && !isDestroyed) {
                    if (message != null) Toast.makeText(this, message, Toast.LENGTH_LONG).show()
                    finish()
                }
            },
        ).also { it.start() }
    }

    private fun buildScreen() {
        viewport = FrameLayout(this).apply { setBackgroundColor(Color.BLACK) }
        screen = SurfaceView(this).apply {
            holder.addCallback(this@StreamViewerActivity)
            contentDescription = "远程桌面"
            setOnTouchListener { _, event -> handleTouch(event) }
        }
        viewport.addView(screen, FrameLayout.LayoutParams(1, 1, Gravity.CENTER))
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
            val gestures = if (Build.VERSION.SDK_INT >= 29) insets.mandatorySystemGestureInsets else null
            view.setPadding(
                maxOf(cutout?.safeInsetLeft ?: 0, gestures?.left ?: 0) + dp(12),
                maxOf(cutout?.safeInsetTop ?: 0, gestures?.top ?: 0) + dp(12),
                maxOf(cutout?.safeInsetRight ?: 0, gestures?.right ?: 0) + dp(12),
                maxOf(cutout?.safeInsetBottom ?: 0, gestures?.bottom ?: 0) + dp(12),
            )
            insets
        }
        buildToolbar()
        setContentView(viewport)
    }

    private fun fitSurface() {
        if (videoWidth <= 0 || videoHeight <= 0 || viewport.width <= 0 || viewport.height <= 0) return
        val scale = minOf(viewport.width.toDouble() / videoWidth, viewport.height.toDouble() / videoHeight)
        val width = (videoWidth * scale).roundToInt().coerceIn(1, viewport.width)
        val height = (videoHeight * scale).roundToInt().coerceIn(1, viewport.height)
        val params = screen.layoutParams
        if (params.width != width || params.height != height) {
            params.width = width
            params.height = height
            screen.layoutParams = params
        }
    }

    private fun buildToolbar() {
        hud = TextView(this).apply {
            visibility = View.GONE
            setTextColor(Color.WHITE)
            textSize = 13f
            typeface = Typeface.MONOSPACE
            setPadding(dp(12), dp(8), dp(12), dp(8))
            background = panel(0xe3222830.toInt())
        }
        controls.addView(hud, FrameLayout.LayoutParams(-2, -2, Gravity.TOP or Gravity.START))
        val row = LinearLayout(this).apply {
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(4), 0, dp(4), 0)
        }
        val scroller = HorizontalScrollView(this).apply {
            isHorizontalScrollBarEnabled = false
            visibility = View.GONE
            background = panel(0xef20252e.toInt())
            addView(row)
        }
        val dock = LinearLayout(this).apply { gravity = Gravity.CENTER_VERTICAL or Gravity.END }
        controls.addView(dock, FrameLayout.LayoutParams(-1, -2, Gravity.BOTTOM or Gravity.END))
        dock.addView(scroller, LinearLayout.LayoutParams(0, -2, 1f))
        val toggle = button("⌨", "远程键盘工具栏") {
            val expanded = scroller.visibility != View.VISIBLE
            scroller.visibility = if (expanded) View.VISIBLE else View.GONE
            isSelected = expanded
        }.apply { background = panel(0xef20252e.toInt()) }
        dock.addView(toggle, LinearLayout.LayoutParams(-2, -2).apply { marginStart = dp(6) })

        fun key(label: String, usage: Int) = row.addView(button(label) { tapKey(usage) })
        fun modifier(label: String, usage: Int) {
            val view = button(label) { toggleModifier(usage) }
            stickyButtons[usage] = view
            row.addView(view)
        }
        key("Esc", 0x29)
        key("Tab", 0x2b)
        modifier("Ctrl", 0xe0)
        modifier("Alt", 0xe2)
        modifier("Win", 0xe3)
        key("↑", 0x52)
        key("↓", 0x51)
        key("←", 0x50)
        key("→", 0x4f)
        row.addView(button("Right-Click", "在当前指针位置右击") {
            if (canSendInput()) click(MOUSE_RIGHT)
        })
        rotateButton = button("Rotate", "切换横竖屏") {
            releaseAllInputs()
            requestedOrientation = if (resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE) {
                ActivityInfo.SCREEN_ORIENTATION_PORTRAIT
            } else {
                ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
            }
        }.apply { isSelected = resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE }
        row.addView(rotateButton)
        row.addView(button("HUD", "显示串流统计") {
            isSelected = hud.visibility != View.VISIBLE
            hud.visibility = if (isSelected) View.VISIBLE else View.GONE
            refreshHud()
        })
        row.addView(button("Disconnect", "断开远程桌面") { finish() }.apply {
            setTextColor(0xffffb4a9.toInt())
        })
    }

    private fun button(label: String, description: String = label, action: TextView.() -> Unit): TextView =
        TextView(this).apply {
            text = label
            textSize = 14f
            contentDescription = description
            gravity = Gravity.CENTER
            setTextColor(Color.WHITE)
            minWidth = dp(44)
            minHeight = dp(48)
            setPadding(dp(10), 0, dp(10), 0)
            isFocusable = true
            setOnClickListener { action() }
        }

    private fun panel(color: Int) = GradientDrawable().apply {
        setColor(color)
        cornerRadius = dp(12).toFloat()
    }

    private fun refreshHud() {
        main.removeCallbacks(tickHud)
        renderedFrames = 0
        hudSince = SystemClock.elapsedRealtime()
        if (hud.visibility == View.VISIBLE && resumed) main.postDelayed(tickHud, 500)
    }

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
        if (!::viewport.isInitialized) return
        rotateButton.isSelected = config.orientation == Configuration.ORIENTATION_LANDSCAPE
        fitSurface()
        viewport.post { fitSurface() }
    }

    override fun onResume() {
        super.onResume()
        resumed = true
        NativeAndroidBridge.attach(this)
        if (::hud.isInitialized) refreshHud()
    }

    override fun onPause() {
        resumed = false
        main.removeCallbacks(tickHud)
        releaseAllInputs()
        NativeAndroidBridge.detach(this)
        super.onPause()
    }

    override fun onStop() {
        releaseAllInputs()
        super.onStop()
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
        decoder?.close()
        super.finish()
    }

    override fun onDestroy() {
        releaseAllInputs()
        val active = decoder
        if (active != null) active.close()
        else if (handle != 0L) NativeAndroidBridge.nativeStreamClose(handle)
        decoder = null
        handle = 0
        main.removeCallbacksAndMessages(null)
        NativeAndroidBridge.detach(this)
        super.onDestroy()
    }

    private fun canSendInput(): Boolean =
        handle != 0L && resumed && hasWindowFocus() && decoder?.hasPresentedFrame == true

    private fun handleTouch(event: MotionEvent): Boolean {
        if (!canSendInput()) return false
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                if (event.x !in 0f..screen.width.toFloat() || event.y !in 0f..screen.height.toFloat()) return false
                gesture = Gesture.SINGLE
                contactTime = event.eventTime
                contactX = event.x
                contactY = event.y
                main.postDelayed(hold, ViewConfiguration.getLongPressTimeout().toLong())
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                main.removeCallbacks(hold)
                if (event.pointerCount == 2 && gesture == Gesture.SINGLE) {
                    gesture = Gesture.TWO
                    contactTime = event.eventTime
                    twoX = (event.getX(0) + event.getX(1)) * 0.5f
                    twoY = (event.getY(0) + event.getY(1)) * 0.5f
                    scrollY = twoY
                } else {
                    endDrag()
                    gesture = Gesture.CANCELLED
                }
            }
            MotionEvent.ACTION_MOVE -> when (gesture) {
                Gesture.SINGLE -> if (abs(contactX - event.x) > touchSlop || abs(contactY - event.y) > touchSlop) {
                    main.removeCallbacks(hold)
                    beginDrag(contactX, contactY)
                    movePointer(event.x, event.y, false)
                }
                Gesture.DRAG -> movePointer(event.x, event.y, false)
                Gesture.TWO, Gesture.TWO_SCROLL -> if (event.pointerCount == 2) {
                    val x = (event.getX(0) + event.getX(1)) * 0.5f
                    val y = (event.getY(0) + event.getY(1)) * 0.5f
                    if (abs(y - twoY) > touchSlop) gesture = Gesture.TWO_SCROLL
                    if (gesture == Gesture.TWO_SCROLL) {
                        val step = dp(24).coerceAtLeast(1)
                        val notches = ((y - scrollY) / step).toInt().coerceIn(-16, 16)
                        if (notches != 0) {
                            NativeAndroidBridge.nativeStreamSendWheel(handle, 0, notches * 120)
                            scrollY += notches * step
                        }
                    } else if (abs(x - twoX) > touchSlop) {
                        gesture = Gesture.CANCELLED
                    }
                }
                Gesture.TWO_LIFT -> if (abs(contactX - event.x) > touchSlop || abs(contactY - event.y) > touchSlop) {
                    gesture = Gesture.CANCELLED
                }
                else -> Unit
            }
            MotionEvent.ACTION_POINTER_UP -> {
                if (gesture == Gesture.TWO && event.pointerCount == 2) {
                    val remaining = 1 - event.actionIndex
                    contactX = event.getX(remaining)
                    contactY = event.getY(remaining)
                    gesture = Gesture.TWO_LIFT
                } else {
                    endDrag()
                    gesture = Gesture.CANCELLED
                }
            }
            MotionEvent.ACTION_UP -> {
                main.removeCallbacks(hold)
                when (gesture) {
                    Gesture.SINGLE -> {
                        setCursor(event.x, event.y)
                        click(MOUSE_LEFT)
                    }
                    Gesture.DRAG -> {
                        setCursor(event.x, event.y)
                        endDrag()
                    }
                    Gesture.TWO_LIFT -> if (event.eventTime - contactTime <= ViewConfiguration.getLongPressTimeout()) {
                        setCursor(twoX, twoY)
                        click(MOUSE_RIGHT)
                    }
                    else -> Unit
                }
                gesture = Gesture.IDLE
            }
            MotionEvent.ACTION_CANCEL -> {
                main.removeCallbacks(hold)
                endDrag()
                gesture = Gesture.IDLE
            }
        }
        return true
    }

    private fun beginDrag(x: Float, y: Float) {
        movePointer(x, y, true)
        NativeAndroidBridge.nativeStreamSendMouseButton(handle, MOUSE_LEFT, true, cursorX, cursorY)
        dragPressed = true
        gesture = Gesture.DRAG
    }

    private fun endDrag() {
        if (!dragPressed) return
        dragPressed = false
        NativeAndroidBridge.nativeStreamSendPointer(handle, cursorX, cursorY, true)
        NativeAndroidBridge.nativeStreamSendMouseButton(handle, MOUSE_LEFT, false, cursorX, cursorY)
    }

    private fun click(button: Int) {
        NativeAndroidBridge.nativeStreamSendPointer(handle, cursorX, cursorY, true)
        NativeAndroidBridge.nativeStreamSendMouseButton(handle, button, true, cursorX, cursorY)
        NativeAndroidBridge.nativeStreamSendMouseButton(handle, button, false, cursorX, cursorY)
    }

    private fun setCursor(x: Float, y: Float) {
        cursorX = (x / (screen.width - 1).coerceAtLeast(1) * 65535f).roundToInt().coerceIn(0, 65535)
        cursorY = (y / (screen.height - 1).coerceAtLeast(1) * 65535f).roundToInt().coerceIn(0, 65535)
    }

    private fun movePointer(x: Float, y: Float, reliable: Boolean) {
        setCursor(x, y)
        NativeAndroidBridge.nativeStreamSendPointer(handle, cursorX, cursorY, reliable)
    }

    private fun tapKey(usage: Int) {
        if (!canSendInput() || physical[usage] || sticky[usage]) return
        NativeAndroidBridge.nativeStreamSendKey(handle, usage, true)
        NativeAndroidBridge.nativeStreamSendKey(handle, usage, false)
    }

    private fun toggleModifier(usage: Int) {
        if (!canSendInput()) return
        val hold = !sticky[usage]
        sticky[usage] = hold
        if (!physical[usage]) NativeAndroidBridge.nativeStreamSendKey(handle, usage, hold)
        styleModifier(usage)
    }

    private fun styleModifier(usage: Int) {
        stickyButtons[usage]?.apply {
            isSelected = sticky[usage]
            setTextColor(if (isSelected) 0xff81ddc5.toInt() else Color.WHITE)
            contentDescription = "$text，${if (isSelected) "已锁定" else "未锁定"}"
        }
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean =
        sendHardwareKey(event) || super.dispatchKeyEvent(event)

    override fun dispatchKeyShortcutEvent(event: KeyEvent): Boolean =
        sendHardwareKey(event) || super.dispatchKeyShortcutEvent(event)

    private fun sendHardwareKey(event: KeyEvent): Boolean {
        val usage = hidUsage(event.keyCode)
        if (!canSendInput() || usage == 0) return false
        val down = when (event.action) {
            KeyEvent.ACTION_DOWN -> true
            KeyEvent.ACTION_UP -> false
            else -> return false
        }
        if (physical[usage] != down) {
            physical[usage] = down
            if (!sticky[usage]) NativeAndroidBridge.nativeStreamSendKey(handle, usage, down)
        }
        return true
    }

    private fun releaseAllInputs() {
        main.removeCallbacks(hold)
        gesture = Gesture.IDLE
        dragPressed = false
        physical.fill(false)
        sticky.fill(false)
        for (usage in stickyButtons.keys) styleModifier(usage)
        if (handle != 0L) NativeAndroidBridge.nativeStreamReleaseInput(handle)
    }

    private fun dp(value: Int): Int = (value * resources.displayMetrics.density).roundToInt()

    companion object {
        internal const val EXTRA_HANDLE = "sessionHandle"
        internal const val EXTRA_PEER = "peerLabel"
        internal const val EXTRA_CODEC = "codec"
        internal const val EXTRA_WIDTH = "width"
        internal const val EXTRA_HEIGHT = "height"

        // JNI numeric IDs. The reliable v2 control lane serializes mouse buttons by name.
        private const val MOUSE_LEFT = 0
        private const val MOUSE_RIGHT = 1
    }
}

private fun hidUsage(code: Int): Int = when (code) {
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
    fun onPresented(epoch: Long)
}

/**
 * One worker owns the poll buffer and MediaCodec. JNI poll must return within a short, bounded
 * timeout, and close must wake an outstanding poll. Only the API's surface-render callback
 * can acknowledge a frame; on devices that omit callbacks, missing acknowledgements stay missing.
 */
@Suppress("DEPRECATION")
private class StreamDecoder(
    private val handle: Long,
    private val main: Handler,
    private val onFormat: (Int, Int, Int) -> Unit,
    private val onPresented: FramePresented,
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
    private val payload = ByteBuffer.allocateDirect(MAX_FRAME_BYTES)
    private val meta = LongArray(8)
    private val output = MediaCodec.BufferInfo()
    private val codecs by lazy(LazyThreadSafetyMode.NONE) { MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos }

    // Decoder-thread state. Other threads may only publish a Target or invalidate it.
    private var decodeTarget: Target? = null
    private var codec: MediaCodec? = null
    private var inputBuffers: Array<out ByteBuffer?>? = null
    private var epoch = 0L
    private var formatCodec = 0
    private var width = 0
    private var height = 0
    private var lastPts = -1L
    private var lastRequestAt = -KEYFRAME_INTERVAL_MS
    private var lastRequestedEpoch = 0L
    private var syncLostAt = 0L

    fun start() = worker.start()

    fun setSurface(surface: Surface?, width: Int = 0, height: Int = 0) {
        synchronized(surfaceGate) {
            if (closing) return
            surfaceGeneration++
            target = surface?.let { Target(it, surfaceGeneration, width, height) }
            hasPresentedFrame = false
            surfaceGate.notifyAll()
        }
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
            NativeAndroidBridge.nativeStreamClose(handle)
        } catch (e: LinkageError) {
            Log.e(TAG, "Cannot close native stream", e)
        }
    }

    private fun decode() {
        try {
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
            syncLostAt = SystemClock.elapsedRealtime()
            if (current != null && isCurrent(current)) requestKeyframe(REASON_EXPLICIT)
        }
        return current
    }

    private fun pump() {
        while (!closing) {
            val beforePoll = refreshTarget()
            if (beforePoll != null) {
                try {
                    drain(beforePoll)
                } catch (_: IllegalStateException) {
                    recover(beforePoll)
                } catch (_: IllegalArgumentException) {
                    recover(beforePoll)
                }
            }
            if (closing) return
            payload.clear()
            val event = NativeAndroidBridge.nativeStreamPollEvent(handle, payload, meta)
            if (closing) return
            when (event) {
                EVENT_CLOSED -> { end(null); return }
                EVENT_ERROR -> { end("远程桌面连接中断。"); return }
            }

            val current = refreshTarget()
            try {
                when (event) {
                    EVENT_TIMEOUT -> {
                        if (current != null && isCurrent(current) && codec == null &&
                            SystemClock.elapsedRealtime() - syncLostAt >= KEYFRAME_INTERVAL_MS
                        ) {
                            requestKeyframe(REASON_EXPLICIT)
                        }
                    }
                    // Reuse the one direct buffer. Do not retain deltas or grow a second mailbox.
                    EVENT_VIDEO -> if (current != null && isCurrent(current)) video(current)
                    EVENT_EPOCH_RESET -> {
                        val reset = meta[0]
                        if (reset != 0L && (epoch == 0L || java.lang.Long.compareUnsigned(reset, epoch) > 0)) {
                            epoch = reset
                            resetDecoder()
                        }
                    }
                    EVENT_AUDIO, EVENT_AUDIO_RESET -> Unit // Phase 1A is a video-only viewer.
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

    private fun video(current: Target) {
        val frameEpoch = meta[0]
        if (frameEpoch == 0L || (epoch != 0L && java.lang.Long.compareUnsigned(frameEpoch, epoch) < 0)) return
        val codecId = meta[4].toInt()
        val frameWidth = meta[5]
        val frameHeight = meta[6]
        val length = meta[7]
        if (frameWidth !in 2L..3840L || frameHeight !in 2L..2160L || length !in 1L..MAX_FRAME_BYTES.toLong()) {
            recover(current)
            return
        }
        if (codecId !in CODEC_H264..CODEC_HEVC) throw UnsupportedVideo()
        if (frameEpoch != epoch || codecId != formatCodec || frameWidth.toInt() != width || frameHeight.toInt() != height) {
            val changed = codecId != formatCodec || frameWidth.toInt() != width || frameHeight.toInt() != height
            epoch = frameEpoch
            formatCodec = codecId
            width = frameWidth.toInt()
            height = frameHeight.toInt()
            resetDecoder()
            if (changed) {
                val newWidth = width
                val newHeight = height
                main.post { if (!closing) onFormat(codecId, newWidth, newHeight) }
            }
        }

        val randomAccess = meta[3] and 1L != 0L
        payload.limit(length.toInt())
        payload.position(0)
        if (codec == null) {
            if (!randomAccess || !configure(current)) {
                if (isCurrent(current)) requestKeyframe(REASON_DECODER_ERROR)
                return
            }
        }
        val active = codec ?: return
        if (!isCurrent(current)) return
        val deadline = SystemClock.elapsedRealtime() + INPUT_WAIT_MS
        var input = active.dequeueInputBuffer(0)
        while (input < 0 && isCurrent(current) && SystemClock.elapsedRealtime() < deadline) {
            drain(current)
            if (!isCurrent(current)) return
            input = active.dequeueInputBuffer(2_000)
        }
        if (!isCurrent(current)) return
        if (input < 0) {
            recover(current)
            return
        }
        val buffer = inputBuffers?.getOrNull(input)
        if (buffer == null || buffer.capacity() < length.toInt()) {
            recover(current)
            return
        }
        buffer.clear()
        buffer.put(payload)

        // Preserve the wire capture rhythm while making duplicate capture times unambiguous.
        val pts = maxOf(meta[2], lastPts + 1)
        lastPts = pts
        val now = SystemClock.elapsedRealtime()
        if (!current.surface.isValid) return
        synchronized(surfaceGate) {
            if (!isCurrentLocked(current) || configuredGeneration != current.generation) return
            pending.queued(pts, epoch, meta[1], now)
        }
        active.queueInputBuffer(input, 0, length.toInt(), pts, if (randomAccess) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
    }

    private fun configure(current: Target): Boolean {
        if (!isCurrent(current)) return false
        val mime = when (formatCodec) {
            CODEC_H264 -> MediaFormat.MIMETYPE_VIDEO_AVC
            CODEC_HEVC -> MediaFormat.MIMETYPE_VIDEO_HEVC
            CODEC_AV1 -> throw UnsupportedVideo()
            else -> throw UnsupportedVideo()
        }
        val format = MediaFormat.createVideoFormat(mime, width, height)
        if (!setAnnexBConfig(format, formatCodec, payload)) return false
        format.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, MAX_FRAME_BYTES)
        for (info in codecs) {
            if (!isCurrent(current)) return false
            if (info.isEncoder || info.supportedTypes.none { it.equals(mime, true) }) continue
            if (!isHardware(info)) {
                Log.w(TAG, "Skipping ${info.name}: no hardware decoding for $mime")
                continue
            }
            val caps = info.getCapabilitiesForType(mime)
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
                // Synchronous codec mode gives us stable buffer views for this codec generation.
                val buffers = active.inputBuffers
                synchronized(surfaceGate) {
                    if (!isCurrentLocked(current)) return false
                    renderCodec = active
                    configuredGeneration = current.generation
                }
                inputBuffers = buffers
                codec = active
                installed = true
                Log.i(TAG, "decoder=${info.name} mime=$mime ${width}x$height")
                return true
            } catch (e: IllegalArgumentException) {
                if (!isCurrent(current)) return false
                Log.w(TAG, "Decoder ${info.name} rejected $mime ${width}x$height", e)
            } catch (e: IllegalStateException) {
                if (!isCurrent(current)) return false
                Log.w(TAG, "Cannot start decoder=${info.name} mime=$mime", e)
            } finally {
                if (!installed) releaseCodec(active, current)
            }
        }
        if (!isCurrent(current)) return false
        throw UnsupportedVideo()
    }

    private fun drain(current: Target) {
        val active = codec ?: return
        repeat(16) {
            if (!isCurrent(current)) return
            when (val index = active.dequeueOutputBuffer(output, 0)) {
                MediaCodec.INFO_TRY_AGAIN_LATER -> return
                MediaCodec.INFO_OUTPUT_FORMAT_CHANGED, MediaCodec.INFO_OUTPUT_BUFFERS_CHANGED -> Unit
                else -> if (index >= 0) {
                    // Authorize output after dequeue, which can span surfaceDestroyed. An
                    // already-authorized release can race teardown on its original Surface;
                    // the UI must not wait for that call and the codec is never retargeted.
                    val render = output.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0 &&
                        current.surface.isValid && synchronized(surfaceGate) {
                            val allowed = isCurrentLocked(current) && configuredGeneration == current.generation
                            if (allowed) pending.submitted(output.presentationTimeUs)
                            allowed
                        }
                    active.releaseOutputBuffer(index, render)
                }
            }
        }
    }

    private fun presented(current: Target, source: MediaCodec, pts: Long) {
        val shownEpoch: Long
        val shownSequence: Long
        synchronized(surfaceGate) {
            if (!isCurrentLocked(current) || configuredGeneration != current.generation || renderCodec !== source) return
            // Guard against dropped, duplicate, or stale callbacks, including callbacks after a codec reset.
            val slot = pending.renderedSlot(pts)
            if (slot < 0) return
            shownEpoch = pending.epochs[slot]
            shownSequence = pending.sequences[slot]
            hasPresentedFrame = true
        }
        NativeAndroidBridge.nativeStreamReportPresented(handle, shownEpoch, shownSequence)
        onPresented.onPresented(shownEpoch)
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
        syncLostAt = SystemClock.elapsedRealtime()
        main.post { if (!closing) onSyncLost() }
    }

    private fun disposeCodec() {
        synchronized(surfaceGate) {
            hasPresentedFrame = false
            renderCodec = null
            configuredGeneration = 0L
            pending.clear()
        }
        val old = codec
        codec = null
        inputBuffers = null
        lastPts = -1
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
        val now = SystemClock.elapsedRealtime()
        if (epoch == 0L || closing || (lastRequestedEpoch == epoch && now - lastRequestAt < KEYFRAME_INTERVAL_MS)) return
        lastRequestedEpoch = epoch
        lastRequestAt = now
        NativeAndroidBridge.nativeStreamRequestKeyframe(handle, epoch, reason)
    }

    private fun end(message: String?) {
        if (!markClosed()) return
        if (message != null) Log.w(TAG, message)
        // Notify main before disposing the codec: vendor teardown may still be in flight.
        // Native close cancels input and the transport task releases the host's pressed state.
        main.post { onEnded(message) }
        closeNative()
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
        const val EVENT_AUDIO = 3
        const val EVENT_AUDIO_RESET = 4
        const val EVENT_CLOSED = 5
        const val EVENT_ERROR = 6
        // JNI numeric IDs follow KeyframeReason declaration order; v2 serializes names.
        const val REASON_DECODER_ERROR = 1
        const val REASON_EXPLICIT = 3
        const val KEYFRAME_INTERVAL_MS = 450L
        const val INPUT_WAIT_MS = 32L
    }
}

/** Fixed-size PTS correlation; a slot is reportable only after release for rendering. */
private class PendingFrames {
    private val pts = LongArray(128)
    val epochs = LongArray(pts.size)
    val sequences = LongArray(pts.size)
    private val queuedAt = LongArray(pts.size)
    private val states = ByteArray(pts.size)
    private var next = 0

    fun clear() { states.fill(0) }

    fun queued(time: Long, epoch: Long, sequence: Long, now: Long) {
        pts[next] = time
        epochs[next] = epoch
        sequences[next] = sequence
        queuedAt[next] = now
        states[next] = 1
        next = (next + 1) % pts.size
    }

    fun submitted(time: Long) {
        for (index in pts.indices) {
            if (states[index] == 1.toByte() && pts[index] == time) {
                states[index] = 2
                return
            }
        }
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

/** Extract parameter-set NALs on decoder configuration only. Encoded frames remain in the direct buffer. */
private fun setAnnexBConfig(format: MediaFormat, codec: Int, bytes: ByteBuffer): Boolean {
    val avc = codec == CODEC_H264
    val offsets = IntArray(3)
    val lengths = IntArray(3)
    var randomAccess = false
    var start = nextStartCode(bytes, 0)
    while (start >= 0) {
        val body = start + if (bytes.get(start + 2).toInt() == 1) 3 else 4
        val next = nextStartCode(bytes, body)
        val end = if (next >= 0) next else bytes.limit()
        if (end - body >= 2) {
            val header = bytes.get(body).toInt() and 0xff
            val type = if (avc) header and 0x1f else (header ushr 1) and 0x3f
            val index = if (avc && type in 7..8) type - 7 else if (!avc && type in 32..34) type - 32 else -1
            if (index >= 0 && lengths[index] == 0) {
                offsets[index] = body
                lengths[index] = end - body
            }
            if ((avc && type == 5) || (!avc && type in 16..23)) randomAccess = true
        }
        start = next
    }
    if (!randomAccess || lengths[0] == 0 || lengths[1] == 0 || (!avc && lengths[2] == 0)) return false
    if (avc) {
        format.setByteBuffer("csd-0", ByteBuffer.allocate(4 + lengths[0]).apply {
            putNal(bytes, offsets[0], lengths[0])
            flip()
        })
        format.setByteBuffer("csd-1", ByteBuffer.allocate(4 + lengths[1]).apply {
            putNal(bytes, offsets[1], lengths[1])
            flip()
        })
    } else {
        format.setByteBuffer("csd-0", ByteBuffer.allocate(12 + lengths.sum()).apply {
            for (index in offsets.indices) putNal(bytes, offsets[index], lengths[index])
            flip()
        })
    }
    return true
}

private fun nextStartCode(bytes: ByteBuffer, from: Int): Int {
    val limit = bytes.limit()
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
