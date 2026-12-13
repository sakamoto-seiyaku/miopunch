package org.miocube.onboarding

import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView

internal class StreamOnScreenTouchpad(
    parent: FrameLayout,
    private val sink: StreamSink,
    private val allowed: () -> Boolean,
    touch: (MotionEvent) -> Unit
) : LinearLayout(parent.context) {
    private val pressed = mutableSetOf<StreamButton>()
    private var lastY: Float? = null

    init {
        orientation = VERTICAL
        background = streamPanel(context, 0x992d4154.toInt())
        isClickable = true
        visibility = GONE
        val grip = streamButton(context, "━━━━") {}.apply {
            contentDescription = "拖动屏上触控板"
            minHeight = context.streamDp(32)
        }
        addView(grip, LayoutParams(-1, -2))
        val area = LinearLayout(context)
        area.addView(View(context).apply {
            contentDescription = "指针"
            setBackgroundColor(0x22ffffff)
            setOnTouchListener { _, e ->
                if (allowed()) touch(e)
                true
            }
        }, LayoutParams(0, -1, 1f))
        area.addView(TextView(context).apply {
            text = "↕"
            gravity = Gravity.CENTER
            setTextColor(0xffffffff.toInt())
            contentDescription = "滚动"
            setOnTouchListener { _, e ->
                when (e.actionMasked) {
                    MotionEvent.ACTION_DOWN -> if (allowed()) lastY = e.y
                    MotionEvent.ACTION_MOVE -> lastY?.let {
                        if (allowed()) sink.wheel(0.0, (it - e.y).toDouble() / context.streamDp(36))
                        lastY = e.y
                    }
                    else -> lastY = null
                }
                true
            }
        }, LayoutParams(context.streamDp(48), -1))
        addView(area, LayoutParams(-1, 0, 1f))
        val row = LinearLayout(context)
        fun key(label: String, button: StreamButton) {
            row.addView(streamButton(context, label) {}.apply {
                setOnTouchListener { _, e ->
                    when (e.actionMasked) {
                        MotionEvent.ACTION_DOWN -> if (allowed() && pressed.add(button)) sink.button(button, true)
                        MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL ->
                            if (pressed.remove(button)) sink.button(button, false)
                    }
                    true
                }
            }, LayoutParams(0, -2, 1f))
        }
        key("左键", StreamButton.Left)
        key("右键", StreamButton.Right)
        addView(row, LayoutParams(-1, -2))
        parent.addView(this, FrameLayout.LayoutParams(context.streamDp(264), context.streamDp(212)))
        movable(parent, this, grip, "pad.v1", false)
    }

    fun cancel() {
        for (button in pressed) sink.button(button, false)
        pressed.clear()
        lastY = null
    }
}
