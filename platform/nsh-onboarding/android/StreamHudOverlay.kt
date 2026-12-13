package org.miocube.onboarding

import android.content.Context
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.SeekBar
import android.widget.TextView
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

internal class StreamHudOverlay(
    private val parent: FrameLayout,
    private val onMenu: (Boolean) -> Unit,
    keyboard: () -> Unit,
    shortcuts: () -> Unit,
    private val populate: StreamHudOverlay.() -> Unit
) {
    private val context = parent.context
    private val status = TextView(context).apply {
        setTextColor(0xff9fddd8.toInt())
        textSize = 14f
        val pad = context.streamDp(12)
        setPadding(pad, pad, pad, pad)
    }
    private val items = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL }
    private val shade = FrameLayout(context).apply {
        visibility = View.GONE
        setBackgroundColor(0x44000000)
        setOnClickListener { close() }
    }
    private val ball = LinearLayout(context)
    val expanded get() = shade.visibility == View.VISIBLE

    init {
        val grip = streamButton(context, "☰") { open() }.apply {
            contentDescription = "串流控制，拖动停靠"
            textSize = 20f
            background = streamPanel(context, 0xb5223447.toInt())
        }
        val ime = streamButton(context, "⌨") { keyboard() }.apply {
            contentDescription = "输入法，长按展开快捷键"
            textSize = 21f
            background = streamPanel(context, 0xa6223447.toInt())
            setOnLongClickListener { shortcuts(); true }
        }
        ball.addView(ime)
        ball.addView(grip, LinearLayout.LayoutParams(-2, -2).apply { marginStart = context.streamDp(7) })
        parent.addView(ball, FrameLayout.LayoutParams(-2, -2))
        movable(parent, ball, grip, "ball.v1", true)

        val menu = ScrollView(context).apply {
            background = streamPanel(context)
            isClickable = true
            addView(items)
        }
        shade.addView(menu, FrameLayout.LayoutParams(context.streamDp(312), -2, Gravity.END or Gravity.CENTER_VERTICAL))
        shade.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ ->
            val width = minOf(context.streamDp(312), (shade.width * 0.88f).roundToInt())
            if (menu.layoutParams.width != width) menu.layoutParams = menu.layoutParams.apply { this.width = width }
        }
        parent.addView(shade, FrameLayout.LayoutParams(-1, -1))
    }

    fun status(text: String) { status.text = text }

    fun option(title: String, enabled: Boolean = true, selected: Boolean = false, action: () -> Unit) {
        items.addView(streamButton(context, if (selected) "✓  $title" else title) {
            close()
            action()
        }.apply {
            gravity = Gravity.CENTER_VERTICAL or Gravity.START
            isEnabled = enabled
            setTextColor(when {
                !enabled -> 0xff96a2ae.toInt()
                selected -> 0xff83e5cd.toInt()
                else -> Color.WHITE
            })
        }, LinearLayout.LayoutParams(-1, -2))
    }

    fun slider(label: String, value: Int, limit: Int, step: Int = 25, start: Int = 25, change: (Int) -> Unit) {
        val title = TextView(context).apply {
            text = "$label · $value%"
            setTextColor(Color.WHITE)
            setPadding(context.streamDp(10), context.streamDp(8), 0, 0)
        }
        items.addView(title)
        items.addView(SeekBar(context).apply {
            contentDescription = label
            max = (limit - start) / step
            progress = (value - start) / step
            setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
                override fun onProgressChanged(view: SeekBar, progress: Int, user: Boolean) {
                    if (user) {
                        val percent = start + progress * step
                        title.text = "$label · $percent%"
                        change(percent)
                    }
                }
                override fun onStartTrackingTouch(view: SeekBar) {}
                override fun onStopTrackingTouch(view: SeekBar) {}
            })
        }, LinearLayout.LayoutParams(-1, context.streamDp(48)))
    }

    fun refresh() {
        if (!expanded) return
        items.removeAllViews()
        items.addView(status)
        populate()
        option("收起") {}
    }

    fun open() {
        ball.visibility = View.GONE
        shade.visibility = View.VISIBLE
        onMenu(true)
        refresh()
    }

    fun close() {
        if (!expanded) return
        shade.visibility = View.GONE
        ball.visibility = View.VISIBLE
        onMenu(false)
    }
}
