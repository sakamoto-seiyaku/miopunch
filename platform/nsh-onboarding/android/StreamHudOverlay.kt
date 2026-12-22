package org.miocube.onboarding

import android.content.Context
import android.content.res.ColorStateList
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.LinearGradient
import android.graphics.Outline
import android.graphics.Paint
import android.graphics.Path
import android.graphics.RectF
import android.graphics.Shader
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.StateListDrawable
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.text.SpannableStringBuilder
import android.text.Spanned
import android.text.TextUtils
import android.text.style.ForegroundColorSpan
import android.text.style.StyleSpan
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.view.ViewOutlineProvider
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.SeekBar
import android.widget.TextView
import java.util.Locale
import kotlin.math.hypot
import kotlin.math.roundToInt

internal fun Context.streamDp(value: Int) = (value * resources.displayMetrics.density).roundToInt()

internal fun streamPanel(context: Context, color: Int = 0xed18222e.toInt()) = GradientDrawable().apply {
    setColor(color)
    cornerRadius = context.streamDp(18).toFloat()
}

internal fun streamButton(context: Context, label: String, action: TextView.() -> Unit) =
    TextView(context).apply {
        text = label
        textSize = 14f
        gravity = Gravity.CENTER
        setTextColor(Color.WHITE)
        minHeight = context.streamDp(48)
        minWidth = context.streamDp(48)
        setPadding(context.streamDp(10), 0, context.streamDp(10), 0)
        setOnClickListener { action() }
    }

/** Drag inside the safe area. Save only completed drags, never transient inset clamps. */
internal fun movable(parent: FrameLayout, group: View, grip: View, name: String, edge: Boolean) {
    val context = parent.context
    val prefs = context.getSharedPreferences("stream", Context.MODE_PRIVATE)
    val slop = ViewConfiguration.get(context).scaledTouchSlop
    var x = 0f
    var y = 0f
    var ox = 0f
    var oy = 0f
    var dragging = false
    var active = false
    fun w() = (parent.width - parent.paddingLeft - parent.paddingRight - group.width).coerceAtLeast(0)
    fun h() = (parent.height - parent.paddingTop - parent.paddingBottom - group.height).coerceAtLeast(0)
    fun restore() {
        active = false
        group.x = parent.paddingLeft + w() * prefs.getFloat("$name.x", if (edge) 1f else 0.9f)
        group.y = parent.paddingTop + h() * prefs.getFloat("$name.y", if (edge) 0.2f else 0.9f)
    }
    parent.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> restore() }
    group.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> restore() }
    grip.setOnTouchListener { _, e ->
        if (e.pointerCount > 1 || e.actionMasked == MotionEvent.ACTION_CANCEL) {
            restore()
            return@setOnTouchListener true
        }
        if (e.actionMasked == MotionEvent.ACTION_DOWN) {
            active = true
            dragging = false
            x = e.rawX
            y = e.rawY
            ox = group.x
            oy = group.y
        } else if (active) {
            val dx = e.rawX - x
            val dy = e.rawY - y
            if (hypot(dx, dy) > slop || (0 until e.historySize).any {
                    hypot(dx + e.getHistoricalX(it) - e.x, dy + e.getHistoricalY(it) - e.y) > slop
                }) dragging = true
            if (dragging) {
                group.x = parent.paddingLeft + (ox + dx - parent.paddingLeft).coerceIn(0f, w().toFloat())
                group.y = parent.paddingTop + (oy + dy - parent.paddingTop).coerceIn(0f, h().toFloat())
            }
            if (e.actionMasked == MotionEvent.ACTION_UP) {
                active = false
                if (!dragging) grip.performClick()
                else {
                    val edit = prefs.edit()
                    if (w() > 0) edit.putFloat("$name.x", (group.x - parent.paddingLeft) / w())
                    if (h() > 0) edit.putFloat("$name.y", (group.y - parent.paddingTop) / h())
                    edit.apply()
                }
            }
        }
        true
    }
}

internal enum class StreamMenuPage {
    Root, Displays, Quality, Input, Screen
}

internal data class SegmentSpec(
    val label: String,
    val selected: Boolean,
    val enabled: Boolean = true,
    val onClick: () -> Unit
)

internal data class InlineButtonSpec(
    val label: String,
    val active: Boolean = false,
    val enabled: Boolean = true,
    val onClick: () -> Unit
)

private object HudPalette {
    val panelBg = 0xF218181B.toInt()
    val panelBorder = 0x1CFFFFFF
    val panelSep = 0x14FFFFFF
    val text1 = 0xFFF4F4F6.toInt()
    val text2 = 0xFF98989F.toInt()
    val text3 = 0xFF63636A.toInt()
    val accent = 0xFF0A84FF.toInt()
    val green = 0xFF30D158.toInt()
    val amber = 0xFFFF9F0A.toInt()
    val red = 0xFFFF453A.toInt()
    val osdBg = 0x9012141A.toInt()
    val osdBorder = 0x44FFFFFF
    val osdText = 0xFFF8F9FC.toInt()
    val osdCodec = 0xFF8ECEFF.toInt()
    val osdSep = 0x55FFFFFF
    val osdShadow = 0x91000000.toInt()
    val rowPress = 0x1AFFFFFF
    val dangerPress = 0x22FF453A
    val segTrack = 0x0FFFFFFF
    val chipBg = 0x0DFFFFFF
    val chipBorder = 0x17FFFFFF
    val miniBg = 0x0FFFFFFF
    val miniBorder = 0x1CFFFFFF
    val miniOnBg = 0x400A84FF
    val miniOnBorder = 0x8C0A84FF.toInt()
    val miniOnText = 0xFF84C5FF.toInt()
    val switchOff = 0x33FFFFFF
}

/**
 * Circular 38dp floating orb rendering the exact dual-cube vector mark from
 * `assets/icons/mono/mark-24.svg` with Canvas Path (zero external icon assets).
 */
private class MioOrbView(context: Context) : View(context) {
    private val bgPaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val borderPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply { style = Paint.Style.STROKE }
    private val backCubePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        color = 0xF2FFFFFF.toInt()
    }
    private val frontCubePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.FILL
        color = 0xF2FFFFFF.toInt()
    }
    private val backPath = Path()
    private val frontPath = Path()
    private val rect = RectF()
    private var shaderOpen: Boolean? = null
    private var shaderW = 0
    private var shaderH = 0

    var open: Boolean = false
        set(value) {
            if (field != value) {
                field = value
                invalidate()
            }
        }

    var dragging: Boolean = false
        set(value) {
            if (field != value) {
                field = value
                invalidate()
            }
        }

    init {
        elevation = context.streamDp(6).toFloat()
        outlineProvider = object : ViewOutlineProvider() {
            override fun getOutline(view: View, outline: Outline) {
                outline.setOval(0, 0, view.width, view.height)
            }
        }
        contentDescription = "MioCube 串流菜单，点击展开，拖动移动位置，长按切换快捷条"
    }

    private fun ensureShader(w: Int, h: Int) {
        if (shaderOpen == open && shaderW == w && shaderH == h) return
        shaderOpen = open
        shaderW = w
        shaderH = h
        val c0 = if (open) 0xFF2194FF.toInt() else 0xE024262E.toInt()
        val c1 = if (open) 0xFF0070E0.toInt() else 0xEB121318.toInt()
        bgPaint.shader = LinearGradient(0f, 0f, w.toFloat(), h.toFloat(), c0, c1, Shader.TileMode.CLAMP)
    }

    override fun onDraw(canvas: Canvas) {
        val w = width
        val h = height
        if (w <= 0 || h <= 0) return
        ensureShader(w, h)

        val borderW = (resources.displayMetrics.density * 1f).coerceAtLeast(1f)
        val cx = w / 2f
        val cy = h / 2f
        val r = minOf(w, h) / 2f - borderW * 0.5f

        canvas.drawCircle(cx, cy, r, bgPaint)

        borderPaint.strokeWidth = borderW
        borderPaint.color = when {
            open -> 0xB88CCCFF.toInt()
            dragging -> 0x57FFFFFF
            else -> 0x2EFFFFFF
        }
        canvas.drawCircle(cx, cy, r, borderPaint)

        // Exact mark-24.svg geometry inside 24x24 viewBox:
        // <rect x="10.2" y="3" width="10.6" height="10.6" rx="3" stroke-width="2.2"/>
        // <rect x="3.2" y="9.4" width="11.6" height="11.6" rx="3.2" fill="currentColor"/>
        val iconSize = minOf(w, h) * 0.47f
        val s = iconSize / 24f
        val ox = (w - iconSize) / 2f
        val oy = (h - iconSize) / 2f

        backCubePaint.strokeWidth = 2.2f * s
        backPath.reset()
        rect.set(ox + 10.2f * s, oy + 3.0f * s, ox + 20.8f * s, oy + 13.6f * s)
        backPath.addRoundRect(rect, 3.0f * s, 3.0f * s, Path.Direction.CW)
        canvas.drawPath(backPath, backCubePaint)

        frontPath.reset()
        rect.set(ox + 3.2f * s, oy + 9.4f * s, ox + 14.8f * s, oy + 21.0f * s)
        frontPath.addRoundRect(rect, 3.2f * s, 3.2f * s, Path.Direction.CW)
        canvas.drawPath(frontPath, frontCubePaint)
    }
}

/** Compact 32x18dp pill switch identical to `.m-sw` in stream-redesign.html. */
private class MioSwitchView(context: Context, private val checked: Boolean) : View(context) {
    private val trackPaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val thumbPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.WHITE }
    private val rect = RectF()

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        setMeasuredDimension(context.streamDp(32), context.streamDp(18))
    }

    override fun onDraw(canvas: Canvas) {
        val w = width.toFloat()
        val h = height.toFloat()
        val r = h / 2f
        trackPaint.color = if (checked) HudPalette.accent else HudPalette.switchOff
        rect.set(0f, 0f, w, h)
        canvas.drawRoundRect(rect, r, r, trackPaint)
        val inset = context.streamDp(2).toFloat()
        val thumbR = (h - inset * 2f) / 2f
        val thumbCx = if (checked) w - inset - thumbR else inset + thumbR
        canvas.drawCircle(thumbCx, h / 2f, thumbR, thumbPaint)
    }
}

/** ScrollView capped to a maximum pixel height so anchored popups stay within the viewport. */
private class BoundedScrollView(context: Context) : ScrollView(context) {
    var maxHeightPx: Int = Int.MAX_VALUE
        set(value) {
            if (field != value) {
                field = value
                requestLayout()
            }
        }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val capped = if (maxHeightPx < Int.MAX_VALUE) {
            MeasureSpec.makeMeasureSpec(maxHeightPx, MeasureSpec.AT_MOST)
        } else {
            heightMeasureSpec
        }
        super.onMeasure(widthMeasureSpec, capped)
    }
}

internal class StreamHudOverlay(
    private val parent: FrameLayout,
    private val onMenu: (Boolean) -> Unit,
    private val onOrbLongPress: () -> Unit,
    private val populate: StreamHudOverlay.(StreamMenuPage) -> Unit
) {
    private val context = parent.context
    private val prefs = context.getSharedPreferences("stream", Context.MODE_PRIVATE)
    private val main = Handler(Looper.getMainLooper())
    private val orbSize = context.streamDp(38)
    private val edgeMargin = context.streamDp(4)

    // Free-floating orb position state (normalized 0..1 inside safe area; defaults to top-left)
    private var orbXRatio = prefs.getFloat(PREF_ORB_X, 0f).let { if (it.isFinite()) it.coerceIn(0f, 1f) else 0f }
    private var orbYRatio = prefs.getFloat(PREF_ORB_Y, 0f).let { if (it.isFinite()) it.coerceIn(0f, 1f) else 0f }
    private var draggingOrb = false

    // Live header telemetry state (updated in-place without tearing down menu views)
    private var hostName = "MioCube"
    private var rttMs = -1L
    private var pathKind = 0
    private var rootDotView: View? = null
    private var rootTitleView: TextView? = null
    private var rootMetaView: TextView? = null

    var page: StreamMenuPage = StreamMenuPage.Root
        private set
    val isRoot get() = page == StreamMenuPage.Root

    // Independent click-through performance OSD strip (top-right, auto-avoids overlapping orb)
    private val osdView = TextView(context).apply {
        visibility = View.GONE
        isClickable = false
        isFocusable = false
        isFocusableInTouchMode = false
        isLongClickable = false
        typeface = Typeface.MONOSPACE
        textSize = 10.5f
        maxLines = 1
        ellipsize = TextUtils.TruncateAt.END
        setTextColor(HudPalette.osdText)
        val shadowPx = maxOf(1f, resources.displayMetrics.density)
        setShadowLayer(shadowPx, 0f, shadowPx, HudPalette.osdShadow)
        setPadding(context.streamDp(8), context.streamDp(3), context.streamDp(8), context.streamDp(3))
        background = GradientDrawable().apply {
            setColor(HudPalette.osdBg)
            setStroke(maxOf(1, context.streamDp(1)), HudPalette.osdBorder)
            cornerRadius = context.streamDp(6).toFloat()
        }
    }
    private var osdAvoidLeft = false

    private val noticeToast = TextView(context).apply {
        visibility = View.GONE
        isClickable = false
        isFocusable = false
        isFocusableInTouchMode = false
        isLongClickable = false
        textSize = 11.5f
        maxLines = 2
        ellipsize = TextUtils.TruncateAt.END
        gravity = Gravity.CENTER
        setTextColor(HudPalette.osdText)
        val shadowPx = maxOf(1f, resources.displayMetrics.density)
        setShadowLayer(shadowPx, 0f, shadowPx, HudPalette.osdShadow)
        setPadding(context.streamDp(12), context.streamDp(6), context.streamDp(12), context.streamDp(6))
        background = GradientDrawable().apply {
            setColor(HudPalette.osdBg)
            setStroke(maxOf(1, context.streamDp(1)), HudPalette.osdBorder)
            cornerRadius = context.streamDp(8).toFloat()
        }
    }
    private val hideNoticeRunnable = Runnable {
        noticeToast.animate()
            .alpha(0f)
            .setDuration(180L)
            .withEndAction {
                noticeToast.visibility = View.GONE
                noticeToast.alpha = 1f
            }
            .start()
    }

    // Transparent full-screen scrim; tapping outside closes the dropdown menu
    private val shade = FrameLayout(context).apply {
        visibility = View.GONE
        setBackgroundColor(Color.TRANSPARENT)
        setOnClickListener { close() }
    }

    private val headerHost = FrameLayout(context)
    private val items = LinearLayout(context).apply {
        orientation = LinearLayout.VERTICAL
        val pad = context.streamDp(6)
        setPadding(pad, pad, pad, pad)
    }
    private val bodyScroll = BoundedScrollView(context).apply {
        isVerticalScrollBarEnabled = true
        overScrollMode = View.OVER_SCROLL_IF_CONTENT_SCROLLS
        addView(items, FrameLayout.LayoutParams(-1, -2))
    }
    private val menuCard = LinearLayout(context).apply {
        orientation = LinearLayout.VERTICAL
        isClickable = true
        isFocusable = true
        elevation = context.streamDp(14).toFloat()
        background = GradientDrawable().apply {
            setColor(HudPalette.panelBg)
            setStroke(maxOf(1, context.streamDp(1)), HudPalette.panelBorder)
            cornerRadius = context.streamDp(12).toFloat()
        }
        clipToOutline = true
        addView(headerHost, LinearLayout.LayoutParams(-1, context.streamDp(38)))
        addView(View(context).apply { setBackgroundColor(HudPalette.panelSep) }, LinearLayout.LayoutParams(-1, maxOf(1, context.streamDp(1))))
        addView(bodyScroll, LinearLayout.LayoutParams(-1, -2))
    }

    private val orb = MioOrbView(context).apply {
        alpha = ORB_IDLE_ALPHA
    }

    val expanded get() = shade.visibility == View.VISIBLE

    init {
        // 1. Click-through OSD layer (lowest HUD layer)
        parent.addView(
            osdView,
            FrameLayout.LayoutParams(-2, -2, Gravity.TOP or Gravity.END).apply {
                topMargin = edgeMargin
                marginEnd = edgeMargin
            }
        )
        parent.addView(
            noticeToast,
            FrameLayout.LayoutParams(-2, -2, Gravity.TOP or Gravity.CENTER_HORIZONTAL).apply {
                topMargin = edgeMargin + context.streamDp(34)
                marginStart = context.streamDp(16)
                marginEnd = context.streamDp(16)
            }
        )

        // 2. Scrim + anchored 248dp dropdown menu
        shade.addView(menuCard, FrameLayout.LayoutParams(context.streamDp(248), -2))
        parent.addView(shade, FrameLayout.LayoutParams(-1, -1))

        // 3. Mio floating orb above scrim & menu so tapping it toggles open/close
        parent.addView(orb, FrameLayout.LayoutParams(orbSize, orbSize))

        setupOrbGestures()
        parent.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ ->
            if (!draggingOrb) applyOrbPosition(animate = false)
            updateOsdPlacement()
            if (expanded) positionMenu()
        }
        menuCard.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ ->
            if (expanded) positionMenu()
        }
        osdView.addOnLayoutChangeListener { _, l, t, r, b, oldL, oldT, oldR, oldB ->
            if (r - l != oldR - oldL || b - t != oldB - oldT) {
                osdView.post { updateOsdPlacement() }
            }
        }
    }

    private fun setupOrbGestures() {
        val slop = ViewConfiguration.get(context).scaledTouchSlop
        val longPressTimeout = ViewConfiguration.getLongPressTimeout().toLong()
        var downRawX = 0f
        var downRawY = 0f
        var startX = 0f
        var startY = 0f
        var active = false
        var longPressFired = false
        val longPress = Runnable {
            if (!active || draggingOrb) return@Runnable
            longPressFired = true
            orb.performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
            if (expanded) close()
            onOrbLongPress()
        }

        orb.setOnTouchListener { _, e ->
            if (e.pointerCount > 1 || e.actionMasked == MotionEvent.ACTION_CANCEL) {
                main.removeCallbacks(longPress)
                active = false
                draggingOrb = false
                orb.dragging = false
                orb.scaleX = 1f
                orb.scaleY = 1f
                orb.alpha = if (expanded) 1f else ORB_IDLE_ALPHA
                applyOrbPosition(animate = false)
                updateOsdPlacement()
                return@setOnTouchListener true
            }
            when (e.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    orb.animate().cancel()
                    active = true
                    draggingOrb = false
                    longPressFired = false
                    downRawX = e.rawX
                    downRawY = e.rawY
                    startX = orb.x
                    startY = orb.y
                    main.removeCallbacks(longPress)
                    main.postDelayed(longPress, longPressTimeout)
                }
                MotionEvent.ACTION_MOVE -> if (active && !longPressFired) {
                    val dx = e.rawX - downRawX
                    val dy = e.rawY - downRawY
                    if (!draggingOrb && hypot(dx, dy) > slop) {
                        main.removeCallbacks(longPress)
                        draggingOrb = true
                        orb.dragging = true
                        orb.alpha = 1f
                        orb.scaleX = 1.06f
                        orb.scaleY = 1.06f
                    }
                    if (draggingOrb) {
                        val minX = (parent.paddingLeft + edgeMargin).toFloat()
                        val maxX = (parent.width - parent.paddingRight - orbSize - edgeMargin).coerceAtLeast(parent.paddingLeft + edgeMargin).toFloat()
                        val minY = (parent.paddingTop + edgeMargin).toFloat()
                        val maxY = (parent.height - parent.paddingBottom - orbSize - edgeMargin).coerceAtLeast(parent.paddingTop + edgeMargin).toFloat()
                        orb.x = (startX + dx).coerceIn(minX, maxX)
                        orb.y = (startY + dy).coerceIn(minY, maxY)
                        updateOsdPlacement(previewOrbX = orb.x, previewOrbY = orb.y)
                        if (expanded) positionMenu()
                    }
                }
                MotionEvent.ACTION_UP -> {
                    main.removeCallbacks(longPress)
                    if (active && !longPressFired) {
                        active = false
                        if (draggingOrb) {
                            draggingOrb = false
                            orb.dragging = false
                            val minX = (parent.paddingLeft + edgeMargin).toFloat()
                            val maxX = (parent.width - parent.paddingRight - orbSize - edgeMargin).coerceAtLeast(parent.paddingLeft + edgeMargin).toFloat()
                            val minY = (parent.paddingTop + edgeMargin).toFloat()
                            val maxY = (parent.height - parent.paddingBottom - orbSize - edgeMargin).coerceAtLeast(parent.paddingTop + edgeMargin).toFloat()
                            val clampedX = orb.x.coerceIn(minX, maxX)
                            val clampedY = orb.y.coerceIn(minY, maxY)
                            val spanX = (maxX - minX).coerceAtLeast(0f)
                            val spanY = (maxY - minY).coerceAtLeast(0f)
                            orbXRatio = if (spanX > 0f) ((clampedX - minX) / spanX).coerceIn(0f, 1f) else 0f
                            orbYRatio = if (spanY > 0f) ((clampedY - minY) / spanY).coerceIn(0f, 1f) else 0f
                            prefs.edit()
                                .putFloat(PREF_ORB_X, orbXRatio)
                                .putFloat(PREF_ORB_Y, orbYRatio)
                                .apply()
                            applyOrbPosition(animate = true)
                            updateOsdPlacement()
                            if (expanded) positionMenu()
                        } else {
                            if (expanded) close() else open()
                        }
                    } else {
                        active = false
                    }
                }
            }
            true
        }
    }

    private fun targetOrbXY(): Pair<Float, Float> {
        val minX = (parent.paddingLeft + edgeMargin).toFloat()
        val maxX = (parent.width - parent.paddingRight - orbSize - edgeMargin).coerceAtLeast(parent.paddingLeft + edgeMargin).toFloat()
        val minY = (parent.paddingTop + edgeMargin).toFloat()
        val maxY = (parent.height - parent.paddingBottom - orbSize - edgeMargin).coerceAtLeast(parent.paddingTop + edgeMargin).toFloat()
        val x = minX + (maxX - minX) * orbXRatio
        val y = minY + (maxY - minY) * orbYRatio
        return x to y
    }

    private fun applyOrbPosition(animate: Boolean) {
        if (parent.width <= 0 || parent.height <= 0) return
        val (tx, ty) = targetOrbXY()
        val targetAlpha = if (expanded) 1f else ORB_IDLE_ALPHA
        if (animate) {
            orb.animate()
                .x(tx)
                .y(ty)
                .scaleX(1f)
                .scaleY(1f)
                .alpha(targetAlpha)
                .setDuration(140)
                .start()
        } else {
            orb.animate().cancel()
            orb.x = tx
            orb.y = ty
            orb.scaleX = 1f
            orb.scaleY = 1f
            orb.alpha = targetAlpha
        }
    }

    private fun updateOsdPlacement(
        previewOrbX: Float? = null,
        previewOrbY: Float? = null
    ) {
        val sw = (parent.width - parent.paddingLeft - parent.paddingRight).coerceAtLeast(0)
        val sh = (parent.height - parent.paddingTop - parent.paddingBottom).coerceAtLeast(0)
        if (sw <= 0 || sh <= 0) return
        val (orbX, orbY) = if (previewOrbX != null && previewOrbY != null) {
            previewOrbX to previewOrbY
        } else {
            targetOrbXY()
        }
        val relOrbLeft = orbX - parent.paddingLeft
        val relOrbTop = orbY - parent.paddingTop
        val relOrbRight = relOrbLeft + orbSize
        val relOrbBottom = relOrbTop + orbSize

        val gap = context.streamDp(12).toFloat()
        val osdW = osdView.width.takeIf { it > 0 }?.toFloat()
            ?: osdView.measuredWidth.takeIf { it > 0 }?.toFloat()
            ?: context.streamDp(220).toFloat()
        val osdH = osdView.height.takeIf { it > 0 }?.toFloat()
            ?: osdView.measuredHeight.takeIf { it > 0 }?.toFloat()
            ?: context.streamDp(24).toFloat()
        val osdRight = (sw - edgeMargin).toFloat()
        val osdLeft = (osdRight - osdW).coerceAtLeast(edgeMargin.toFloat())
        val osdTop = edgeMargin.toFloat()
        val osdBottom = osdTop + osdH

        val shouldAvoidLeft = relOrbRight + gap > osdLeft &&
            relOrbLeft - gap < osdRight &&
            relOrbBottom + gap > osdTop &&
            relOrbTop - gap < osdBottom

        if (shouldAvoidLeft == osdAvoidLeft) return
        osdAvoidLeft = shouldAvoidLeft
        val lp = osdView.layoutParams as FrameLayout.LayoutParams
        if (shouldAvoidLeft) {
            lp.gravity = Gravity.TOP or Gravity.START
            lp.marginStart = edgeMargin
            lp.marginEnd = 0
        } else {
            lp.gravity = Gravity.TOP or Gravity.END
            lp.marginEnd = edgeMargin
            lp.marginStart = 0
        }
        osdView.layoutParams = lp
    }

    private fun positionMenu() {
        val sw = shade.width
        val sh = shade.height
        if (sw <= 0 || sh <= 0) return
        val margin = edgeMargin
        val desiredW = minOf(context.streamDp(248), (sw - margin * 2).coerceAtLeast(context.streamDp(180)))
        if (menuCard.layoutParams.width != desiredW) {
            menuCard.layoutParams = menuCard.layoutParams.apply { width = desiredW }
        }
        val headerH = context.streamDp(39)
        val maxBodyH = (sh - margin * 2 - headerH - orbSize - context.streamDp(8))
            .coerceAtLeast((sh - margin * 2 - headerH).coerceAtLeast(context.streamDp(120)))
        // Always cap total menu height so it never overflows the safe viewport
        bodyScroll.maxHeightPx = (sh - margin * 2 - headerH).coerceAtLeast(context.streamDp(100))

        val (orbX, orbY) = if (draggingOrb) (orb.x to orb.y) else targetOrbXY()
        val relOrbX = orbX - parent.paddingLeft
        val relOrbY = orbY - parent.paddingTop
        val inRightHalf = (relOrbX + orbSize / 2f) >= sw / 2f
        val maxMenuX = (sw - desiredW - margin).coerceAtLeast(margin).toFloat()
        val rightExpandX = relOrbX
        val leftExpandX = relOrbX + orbSize - desiredW

        val x = when {
            inRightHalf && leftExpandX >= margin -> leftExpandX.coerceIn(margin.toFloat(), maxMenuX)
            !inRightHalf && rightExpandX + desiredW <= sw - margin -> rightExpandX.coerceIn(margin.toFloat(), maxMenuX)
            rightExpandX + desiredW <= sw - margin -> rightExpandX.coerceIn(margin.toFloat(), maxMenuX)
            leftExpandX >= margin -> leftExpandX.coerceIn(margin.toFloat(), maxMenuX)
            else -> (if (inRightHalf) leftExpandX else rightExpandX).coerceIn(margin.toFloat(), maxMenuX)
        }

        val cardH = menuCard.measuredHeight.takeIf { it > 0 } ?: minOf(maxBodyH + headerH, sh - margin * 2)
        val gap = context.streamDp(8)
        val belowY = relOrbY + orbSize + gap
        val aboveY = relOrbY - gap - cardH
        val maxMenuY = (sh - cardH - margin).coerceAtLeast(margin).toFloat()
        val y = when {
            belowY + cardH <= sh - margin -> belowY
            aboveY >= margin -> aboveY
            else -> {
                val spaceBelow = (sh - margin) - belowY
                val spaceAbove = relOrbY - gap - margin
                if (spaceAbove > spaceBelow) aboveY.coerceIn(margin.toFloat(), maxMenuY)
                else belowY.coerceIn(margin.toFloat(), maxMenuY)
            }
        }
        menuCard.x = x
        menuCard.y = y
    }

    fun updateHeader(name: String, rtt: Long, path: Int) {
        hostName = name.ifBlank { "MioCube" }
        rttMs = rtt
        pathKind = path
        if (expanded && isRoot) {
            applyRootHeaderText()
        }
    }

    private fun applyRootHeaderText() {
        rootTitleView?.text = hostName
        val dotColor = when (pathKind) {
            1 -> HudPalette.green
            2 -> HudPalette.amber
            else -> HudPalette.text2
        }
        (rootDotView?.background as? GradientDrawable)?.setColor(dotColor)
        val pathLabel = when (pathKind) {
            1 -> "直连"
            2 -> "中继"
            else -> ""
        }
        rootMetaView?.text = when {
            rttMs >= 0 && pathLabel.isNotEmpty() -> "${rttMs}ms · $pathLabel"
            rttMs >= 0 -> "${rttMs}ms"
            pathLabel.isNotEmpty() -> pathLabel
            else -> "--"
        }
    }

    fun updateOsd(
        enabled: Boolean,
        codec: String,
        streamWidth: Int,
        streamHeight: Int,
        fps: Int,
        kbps: Long,
        encodeUs: Long,
        decodePresentUs: Long,
        rtt: Long,
        path: Int
    ) {
        if (!enabled) {
            if (osdView.visibility != View.GONE) osdView.visibility = View.GONE
            return
        }
        val becameVisible = osdView.visibility != View.VISIBLE
        if (becameVisible) osdView.visibility = View.VISIBLE
        val dotColor = when (path) {
            1 -> HudPalette.green
            2 -> HudPalette.amber
            else -> HudPalette.text2
        }
        val bwText = when {
            kbps >= 1000 -> String.format(Locale.US, "%.1fM", kbps / 1000.0)
            kbps > 0 -> "${kbps}k"
            else -> "0.0M"
        }
        val decodePart = if (decodePresentUs >= 0) {
            String.format(Locale.US, "解%.1fms", decodePresentUs / 1000.0)
        } else {
            "解--ms"
        }
        val timingText = if (encodeUs >= 0) {
            String.format(Locale.US, "编%.1f/%s", encodeUs / 1000.0, decodePart)
        } else {
            decodePart
        }
        val rttText = if (rtt >= 0) "${rtt}ms" else "--"
        val pathText = when (path) {
            1 -> "直连"
            2 -> "中继"
            else -> ""
        }
        val sb = SpannableStringBuilder()
        fun appendColored(text: String, color: Int, bold: Boolean = false) {
            val start = sb.length
            sb.append(text)
            sb.setSpan(ForegroundColorSpan(color), start, sb.length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
            if (bold) {
                sb.setSpan(StyleSpan(Typeface.BOLD), start, sb.length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
            }
        }
        appendColored("● ", dotColor)
        appendColored(codec.ifBlank { "—" }, HudPalette.osdCodec, bold = true)
        if (streamWidth > 0 && streamHeight > 0) {
            appendColored(" ${streamWidth}×${streamHeight}", HudPalette.osdText)
        }
        appendColored(" ${fps}fps", HudPalette.osdText)
        appendColored(" · ", HudPalette.osdSep)
        appendColored(bwText, HudPalette.osdText)
        appendColored(" · ", HudPalette.osdSep)
        appendColored(timingText, HudPalette.osdText)
        appendColored(" · ", HudPalette.osdSep)
        appendColored("RTT ", HudPalette.text2)
        appendColored(rttText, HudPalette.osdText)
        if (pathText.isNotEmpty()) {
            appendColored(" · ", HudPalette.osdSep)
            appendColored(pathText, HudPalette.osdText)
        }
        osdView.text = sb
        if (becameVisible) {
            osdView.post { updateOsdPlacement() }
        }
    }

    fun navigate(target: StreamMenuPage) {
        page = target
        refresh()
    }

    fun goBack() {
        if (page != StreamMenuPage.Root) {
            page = StreamMenuPage.Root
            refresh()
        }
    }

    fun refresh() {
        if (!expanded) return
        buildHeader()
        items.removeAllViews()
        populate(page)
        bodyScroll.scrollTo(0, 0)
        menuCard.post { if (expanded) positionMenu() }
    }

    fun open() {
        if (expanded) return
        page = StreamMenuPage.Root
        shade.visibility = View.VISIBLE
        orb.open = true
        orb.alpha = 1f
        onMenu(true)
        refresh()
        menuCard.post { if (expanded) positionMenu() }
    }

    fun close() {
        if (!expanded) return
        shade.visibility = View.GONE
        page = StreamMenuPage.Root
        orb.open = false
        orb.alpha = ORB_IDLE_ALPHA
        onMenu(false)
    }

    fun showModeNotice(text: String) {
        val trimmed = text.trim()
        if (trimmed.isEmpty()) return
        main.removeCallbacks(hideNoticeRunnable)
        noticeToast.animate().cancel()
        noticeToast.text = trimmed
        noticeToast.alpha = 1f
        noticeToast.visibility = View.VISIBLE
        main.postDelayed(hideNoticeRunnable, 4000L)
    }

    fun destroy() {
        main.removeCallbacksAndMessages(null)
        orb.animate().cancel()
        noticeToast.animate().cancel()
    }

    private fun buildHeader() {
        headerHost.removeAllViews()
        rootDotView = null
        rootTitleView = null
        rootMetaView = null

        val row = LinearLayout(context).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(context.streamDp(12), 0, context.streamDp(12), 0)
        }
        if (page == StreamMenuPage.Root) {
            val dotSize = context.streamDp(6)
            val dot = View(context).apply {
                background = GradientDrawable().apply {
                    shape = GradientDrawable.OVAL
                    setColor(HudPalette.text2)
                }
            }
            val title = TextView(context).apply {
                textSize = 12.5f
                typeface = Typeface.DEFAULT_BOLD
                setTextColor(HudPalette.text1)
                maxLines = 1
                ellipsize = TextUtils.TruncateAt.END
            }
            val meta = TextView(context).apply {
                textSize = 10.5f
                typeface = Typeface.MONOSPACE
                setTextColor(HudPalette.text2)
                maxLines = 1
            }
            rootDotView = dot
            rootTitleView = title
            rootMetaView = meta
            row.addView(dot, LinearLayout.LayoutParams(dotSize, dotSize).apply { marginEnd = context.streamDp(7) })
            row.addView(title, LinearLayout.LayoutParams(0, -2, 1f).apply { marginEnd = context.streamDp(8) })
            row.addView(meta, LinearLayout.LayoutParams(-2, -2))
            applyRootHeaderText()
        } else {
            val back = TextView(context).apply {
                text = "‹ 返回"
                textSize = 12.5f
                setTextColor(HudPalette.accent)
                gravity = Gravity.CENTER_VERTICAL
                setPadding(context.streamDp(2), context.streamDp(4), context.streamDp(8), context.streamDp(4))
                background = pressableBg(6, 0x260A84FF)
                setOnClickListener { goBack() }
            }
            val title = TextView(context).apply {
                text = when (page) {
                    StreamMenuPage.Displays -> "切换显示器"
                    StreamMenuPage.Quality -> "画质与编码"
                    StreamMenuPage.Input -> "输入与指针"
                    StreamMenuPage.Screen -> "画面与方向"
                    StreamMenuPage.Root -> hostName
                }
                textSize = 12.5f
                typeface = Typeface.DEFAULT_BOLD
                setTextColor(HudPalette.text1)
                maxLines = 1
                ellipsize = TextUtils.TruncateAt.END
            }
            row.addView(back, LinearLayout.LayoutParams(-2, -2).apply { marginEnd = context.streamDp(4) })
            row.addView(title, LinearLayout.LayoutParams(0, -2, 1f))
        }
        headerHost.addView(row, FrameLayout.LayoutParams(-1, -1))
    }

    // ==================== MENU BUILDING BLOCKS ====================

    fun section(title: String) {
        items.addView(TextView(context).apply {
            text = title
            textSize = 10.5f
            typeface = Typeface.DEFAULT_BOLD
            setTextColor(HudPalette.text3)
            setPadding(context.streamDp(8), context.streamDp(6), context.streamDp(8), context.streamDp(3))
        }, LinearLayout.LayoutParams(-1, -2))
    }

    fun noticeText(message: String) {
        if (message.isBlank()) return
        items.addView(TextView(context).apply {
            text = message
            textSize = 10.5f
            setTextColor(HudPalette.amber)
            setPadding(context.streamDp(8), context.streamDp(2), context.streamDp(8), context.streamDp(4))
            setLineSpacing(context.streamDp(1).toFloat(), 1f)
        }, LinearLayout.LayoutParams(-1, -2))
    }

    fun separator() {
        items.addView(View(context).apply {
            setBackgroundColor(HudPalette.panelSep)
        }, LinearLayout.LayoutParams(-1, maxOf(1, context.streamDp(1))).apply {
            marginStart = context.streamDp(6)
            marginEnd = context.streamDp(6)
            topMargin = context.streamDp(4)
            bottomMargin = context.streamDp(4)
        })
    }

    fun navRow(title: String, value: String, mono: Boolean = false, enabled: Boolean = true, action: () -> Unit) {
        val row = baseRow(enabled, danger = false, onClick = action)
        row.addView(rowTitleText(title, enabled), LinearLayout.LayoutParams(0, -2, 1f).apply {
            marginEnd = context.streamDp(8)
        })
        val right = TextView(context).apply {
            text = if (value.isNotEmpty()) "$value  ›" else "›"
            textSize = if (mono) 11f else 11.5f
            if (mono) typeface = Typeface.MONOSPACE
            setTextColor(if (enabled) HudPalette.text2 else HudPalette.text3)
            maxLines = 1
            ellipsize = TextUtils.TruncateAt.END
        }
        row.addView(right, LinearLayout.LayoutParams(-2, -2))
        items.addView(row, rowLayoutParams())
    }

    fun radioRow(title: String, subtitle: String? = null, selected: Boolean, enabled: Boolean = true, action: () -> Unit) {
        val row = baseRow(enabled, danger = false, onClick = action)
        val col = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL }
        col.addView(rowTitleText(title, enabled), LinearLayout.LayoutParams(-1, -2))
        if (!subtitle.isNullOrBlank()) {
            col.addView(TextView(context).apply {
                text = subtitle
                textSize = 10.5f
                typeface = Typeface.MONOSPACE
                setTextColor(if (enabled) HudPalette.text2 else HudPalette.text3)
                maxLines = 1
                ellipsize = TextUtils.TruncateAt.END
            }, LinearLayout.LayoutParams(-1, -2).apply { topMargin = context.streamDp(1) })
        }
        row.addView(col, LinearLayout.LayoutParams(0, -2, 1f).apply { marginEnd = context.streamDp(8) })
        val check = TextView(context).apply {
            text = if (selected) "✓" else ""
            textSize = 13f
            typeface = Typeface.DEFAULT_BOLD
            setTextColor(HudPalette.accent)
            gravity = Gravity.CENTER
            minWidth = context.streamDp(16)
        }
        row.addView(check, LinearLayout.LayoutParams(-2, -2))
        items.addView(row, rowLayoutParams())
    }

    fun switchRow(title: String, checked: Boolean, enabled: Boolean = true, action: () -> Unit) {
        val row = baseRow(enabled, danger = false, onClick = action)
        row.addView(rowTitleText(title, enabled), LinearLayout.LayoutParams(0, -2, 1f).apply {
            marginEnd = context.streamDp(8)
        })
        val sw = MioSwitchView(context, checked).apply {
            alpha = if (enabled) 1f else 0.4f
        }
        row.addView(sw, LinearLayout.LayoutParams(-2, -2))
        items.addView(row, rowLayoutParams())
    }

    fun actionRow(
        title: String,
        value: String? = null,
        mono: Boolean = false,
        danger: Boolean = false,
        enabled: Boolean = true,
        action: () -> Unit
    ) {
        val row = baseRow(enabled, danger = danger, onClick = action)
        if (danger) {
            row.gravity = Gravity.CENTER
            row.addView(TextView(context).apply {
                text = title
                textSize = 12.5f
                typeface = Typeface.DEFAULT_BOLD
                setTextColor(if (enabled) HudPalette.red else HudPalette.text3)
                gravity = Gravity.CENTER
            }, LinearLayout.LayoutParams(-2, -2))
        } else {
            row.addView(rowTitleText(title, enabled), LinearLayout.LayoutParams(0, -2, 1f).apply {
                marginEnd = context.streamDp(8)
            })
            if (!value.isNullOrEmpty()) {
                row.addView(TextView(context).apply {
                    text = value
                    textSize = if (mono) 11f else 11.5f
                    if (mono) typeface = Typeface.MONOSPACE
                    setTextColor(if (enabled) HudPalette.text2 else HudPalette.text3)
                    maxLines = 1
                }, LinearLayout.LayoutParams(-2, -2))
            }
        }
        items.addView(row, rowLayoutParams())
    }

    fun inlineButtonsRow(title: String, buttons: List<InlineButtonSpec>) {
        val row = LinearLayout(context).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            minimumHeight = context.streamDp(34)
            setPadding(context.streamDp(8), context.streamDp(4), context.streamDp(8), context.streamDp(4))
        }
        row.addView(rowTitleText(title, enabled = true), LinearLayout.LayoutParams(0, -2, 1f).apply {
            marginEnd = context.streamDp(6)
        })
        val group = LinearLayout(context).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        buttons.forEachIndexed { idx, spec ->
            val btn = TextView(context).apply {
                text = spec.label
                textSize = 11f
                gravity = Gravity.CENTER
                isEnabled = spec.enabled
                isClickable = spec.enabled
                setPadding(context.streamDp(8), context.streamDp(4), context.streamDp(8), context.streamDp(4))
                setTextColor(when {
                    !spec.enabled -> HudPalette.text3
                    spec.active -> HudPalette.miniOnText
                    else -> HudPalette.text1
                })
                alpha = if (spec.enabled) 1f else 0.42f
                background = GradientDrawable().apply {
                    setColor(if (spec.active && spec.enabled) HudPalette.miniOnBg else HudPalette.miniBg)
                    setStroke(maxOf(1, context.streamDp(1)), if (spec.active && spec.enabled) HudPalette.miniOnBorder else HudPalette.miniBorder)
                    cornerRadius = context.streamDp(6).toFloat()
                }
                if (spec.enabled) setOnClickListener { spec.onClick() }
            }
            group.addView(btn, LinearLayout.LayoutParams(-2, -2).apply {
                if (idx > 0) marginStart = context.streamDp(5)
            })
        }
        row.addView(group, LinearLayout.LayoutParams(-2, -2))
        items.addView(row, rowLayoutParams())
    }

    fun segmented(options: List<SegmentSpec>) {
        val track = LinearLayout(context).apply {
            orientation = LinearLayout.HORIZONTAL
            val pad = context.streamDp(2)
            setPadding(pad, pad, pad, pad)
            background = GradientDrawable().apply {
                setColor(HudPalette.segTrack)
                cornerRadius = context.streamDp(7).toFloat()
            }
        }
        options.forEachIndexed { idx, spec ->
            val btn = TextView(context).apply {
                text = spec.label
                textSize = 11.5f
                gravity = Gravity.CENTER
                maxLines = 1
                isEnabled = spec.enabled
                isClickable = spec.enabled
                if (spec.selected && spec.enabled) typeface = Typeface.DEFAULT_BOLD
                setTextColor(when {
                    !spec.enabled -> HudPalette.text3
                    spec.selected -> Color.WHITE
                    else -> HudPalette.text2
                })
                alpha = if (spec.enabled) 1f else 0.36f
                background = if (spec.selected && spec.enabled) {
                    GradientDrawable().apply {
                        setColor(HudPalette.accent)
                        cornerRadius = context.streamDp(5).toFloat()
                    }
                } else {
                    if (spec.enabled) pressableBg(5, HudPalette.rowPress) else null
                }
                if (spec.enabled) setOnClickListener { spec.onClick() }
            }
            track.addView(btn, LinearLayout.LayoutParams(0, context.streamDp(28), 1f).apply {
                if (idx > 0) marginStart = context.streamDp(2)
            })
        }
        items.addView(track, LinearLayout.LayoutParams(-1, -2).apply {
            marginStart = context.streamDp(6)
            marginEnd = context.streamDp(6)
            topMargin = context.streamDp(2)
            bottomMargin = context.streamDp(4)
        })
    }

    fun chips(rows: List<List<SegmentSpec>>) {
        val col = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL }
        rows.forEachIndexed { rIdx, rowSpecs ->
            val row = LinearLayout(context).apply { orientation = LinearLayout.HORIZONTAL }
            rowSpecs.forEachIndexed { cIdx, spec ->
                val chip = TextView(context).apply {
                    text = spec.label
                    textSize = 11f
                    typeface = Typeface.MONOSPACE
                    gravity = Gravity.CENTER
                    maxLines = 1
                    isEnabled = spec.enabled
                    isClickable = spec.enabled
                    setPadding(context.streamDp(6), context.streamDp(4), context.streamDp(6), context.streamDp(4))
                    setTextColor(when {
                        !spec.enabled -> HudPalette.text3
                        spec.selected -> Color.WHITE
                        else -> HudPalette.text2
                    })
                    alpha = if (spec.enabled) 1f else 0.36f
                    background = GradientDrawable().apply {
                        setColor(if (spec.selected && spec.enabled) HudPalette.accent else HudPalette.chipBg)
                        setStroke(
                            maxOf(1, context.streamDp(1)),
                            if (spec.selected && spec.enabled) 0x8C82C4FF.toInt() else HudPalette.chipBorder
                        )
                        cornerRadius = context.streamDp(5).toFloat()
                    }
                    if (spec.enabled) setOnClickListener { spec.onClick() }
                }
                row.addView(chip, LinearLayout.LayoutParams(0, -2, 1f).apply {
                    if (cIdx > 0) marginStart = context.streamDp(4)
                })
            }
            col.addView(row, LinearLayout.LayoutParams(-1, -2).apply {
                if (rIdx > 0) topMargin = context.streamDp(4)
            })
        }
        items.addView(col, LinearLayout.LayoutParams(-1, -2).apply {
            marginStart = context.streamDp(6)
            marginEnd = context.streamDp(6)
            topMargin = context.streamDp(2)
            bottomMargin = context.streamDp(4)
        })
    }

    fun slider(label: String, value: Int, limit: Int, step: Int = 25, start: Int = 25, change: (Int) -> Unit) {
        val block = LinearLayout(context).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(context.streamDp(8), context.streamDp(4), context.streamDp(8), context.streamDp(4))
        }
        val head = LinearLayout(context).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        val nameView = TextView(context).apply {
            text = label
            textSize = 12f
            setTextColor(HudPalette.text1)
        }
        val valueView = TextView(context).apply {
            text = "$value%"
            textSize = 11f
            typeface = Typeface.MONOSPACE
            setTextColor(HudPalette.text2)
        }
        head.addView(nameView, LinearLayout.LayoutParams(0, -2, 1f))
        head.addView(valueView, LinearLayout.LayoutParams(-2, -2))
        block.addView(head, LinearLayout.LayoutParams(-1, -2))

        val bar = SeekBar(context).apply {
            contentDescription = label
            max = ((limit - start) / step).coerceAtLeast(1)
            progress = ((value - start) / step).coerceIn(0, max)
            if (Build.VERSION.SDK_INT >= 21) {
                progressTintList = ColorStateList.valueOf(HudPalette.accent)
                thumbTintList = ColorStateList.valueOf(HudPalette.accent)
                progressBackgroundTintList = ColorStateList.valueOf(0x33FFFFFF)
            }
            setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
                override fun onProgressChanged(view: SeekBar, progress: Int, user: Boolean) {
                    if (user) {
                        val percent = start + progress * step
                        valueView.text = "$percent%"
                        change(percent)
                    }
                }
                override fun onStartTrackingTouch(view: SeekBar) {}
                override fun onStopTrackingTouch(view: SeekBar) {}
            })
        }
        block.addView(bar, LinearLayout.LayoutParams(-1, context.streamDp(32)))
        items.addView(block, LinearLayout.LayoutParams(-1, -2))
    }

    private fun baseRow(enabled: Boolean, danger: Boolean, onClick: () -> Unit): LinearLayout =
        LinearLayout(context).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            minimumHeight = context.streamDp(34)
            setPadding(context.streamDp(8), context.streamDp(6), context.streamDp(8), context.streamDp(6))
            isEnabled = enabled
            isClickable = enabled
            background = if (enabled) {
                pressableBg(7, if (danger) HudPalette.dangerPress else HudPalette.rowPress)
            } else null
            if (enabled) setOnClickListener { onClick() }
        }

    private fun rowTitleText(title: String, enabled: Boolean) = TextView(context).apply {
        text = title
        textSize = 12.5f
        setTextColor(if (enabled) HudPalette.text1 else HudPalette.text3)
        maxLines = 1
        ellipsize = TextUtils.TruncateAt.END
    }

    private fun rowLayoutParams() = LinearLayout.LayoutParams(-1, -2).apply {
        topMargin = context.streamDp(1)
        bottomMargin = context.streamDp(1)
    }

    private fun pressableBg(radiusDp: Int, pressedColor: Int): StateListDrawable {
        val r = context.streamDp(radiusDp).toFloat()
        val pressed = GradientDrawable().apply {
            setColor(pressedColor)
            cornerRadius = r
        }
        val idle = GradientDrawable().apply {
            setColor(Color.TRANSPARENT)
            cornerRadius = r
        }
        return StateListDrawable().apply {
            addState(intArrayOf(android.R.attr.state_pressed), pressed)
            addState(intArrayOf(), idle)
        }
    }

    private companion object {
        const val PREF_ORB_X = "orb.v3.xRatio"
        const val PREF_ORB_Y = "orb.v3.yRatio"
        const val ORB_IDLE_ALPHA = 0.52f
    }
}
