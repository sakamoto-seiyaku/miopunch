package org.miocube.onboarding

import android.os.Build
import android.provider.Settings
import android.view.InputDevice
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import kotlin.math.abs

internal fun MotionEvent.cancelled() = actionMasked == MotionEvent.ACTION_CANCEL ||
    (Build.VERSION.SDK_INT >= 33 && flags and MotionEvent.FLAG_CANCELED != 0)

internal fun MotionEvent.hardware() = isFromSource(InputDevice.SOURCE_MOUSE) ||
    isFromSource(InputDevice.SOURCE_MOUSE_RELATIVE) || isFromSource(InputDevice.SOURCE_TOUCHPAD)

internal fun MotionEvent.samples(consume: (List<Finger>, Long) -> Unit) {
    for (h in 0..historySize) {
        val current = h == historySize
        val points = List(pointerCount) { i ->
            Finger(getPointerId(i), if (current) getX(i) else getHistoricalX(i, h),
                if (current) getY(i) else getHistoricalY(i, h))
        }
        consume(points, if (current) eventTime else getHistoricalEventTime(h))
    }
}

internal fun StreamTouchTrackpad.route(e: MotionEvent) {
    if (e.cancelled()) return cancel()
    e.samples { points, time ->
        val pressed = e.buttonState != 0
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> down(points, time, pressed)
            MotionEvent.ACTION_MOVE -> move(points, time, pressed)
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> up(points, e.getPointerId(e.actionIndex), time, pressed)
        }
    }
}

internal class StreamHardwarePointer(
    private val view: View,
    private val sink: StreamSink,
    private val keys: StreamKeys,
    private val tuning: PadTuning,
    private val allowed: () -> Boolean,
    private val absolute: (Float, Float, Boolean) -> Boolean,
    private val notice: (String) -> Unit
) {
    private val config = ViewConfiguration.get(view.context)
    val speed = runCatching { Settings.System.getInt(view.context.contentResolver, "pointer_speed", 0) }.getOrDefault(0)
    private val horizontal = config.scaledHorizontalScrollFactor.toDouble().coerceAtLeast(1.0)
    private val vertical = config.scaledVerticalScrollFactor.toDouble().coerceAtLeast(1.0)
    private val rawMethod = if (Build.VERSION.SDK_INT >= 37) runCatching {
        View::class.java.getMethod("requestPointerCapture", Integer.TYPE)
    }.getOrNull() else null
    val supportsRaw get() = rawMethod != null
    var capture = false
    var three = false
    var four = false
    private enum class State { Off, Requested, Active, Releasing, Fault }
    private var state = State.Off
    private var raw = false
    private val rawWanted get() = supportsRaw && (three || four)
    private var buttons = 0
    private var device = -1
    private var pad: StreamTouchTrackpad? = null
    private var relative: PadMotion? = null
    private var previousTime = 0L
    private val timeout = Runnable {
        if (state == State.Requested || state == State.Releasing) fault()
    }

    private fun fault() {
        state = State.Fault
        cancel()
        if (view.isAttachedToWindow) runCatching { view.releasePointerCapture() }
        notice("鼠标捕获已停止，请在菜单中重新开启")
        capture = false
        three = false
        four = false
    }

    fun resume() {
        if (state == State.Fault && (capture || rawWanted)) state = State.Off
        if (state != State.Off || (!capture && !rawWanted) || !allowed() || !view.isAttachedToWindow ||
            !view.hasWindowFocus() || !view.requestFocus()) return
        raw = rawWanted
        state = State.Requested
        view.postDelayed(timeout, 3000)
        try {
            if (raw && Build.VERSION.SDK_INT >= 37) checkNotNull(rawMethod).invoke(view, 1)
            else view.requestPointerCapture()
        } catch (_: Exception) {
            view.removeCallbacks(timeout)
            fault()
        }
    }

    fun pause() {
        cancel()
        if (state != State.Active && state != State.Requested) return
        view.removeCallbacks(timeout)
        val acknowledged = state == State.Active || view.hasPointerCapture()
        state = if (acknowledged) State.Releasing else State.Off
        if (acknowledged) view.postDelayed(timeout, 3000)
        runCatching { view.releasePointerCapture() }
    }

    fun changed(has: Boolean) {
        view.removeCallbacks(timeout)
        if (has) {
            if (state == State.Requested && view.hasPointerCapture() && allowed()) state = State.Active
            else view.releasePointerCapture()
        } else if (state == State.Active || state == State.Requested) {
            fault()
        } else if (state == State.Releasing) {
            state = State.Off
            view.post { resume() }
        }
    }

    fun remove(id: Int) {
        if (device == id) cancel()
    }

    fun cancel() {
        pad?.cancel()
        pad = null
        relative = null
        device = -1
        updateButtons(0)
        endSwipe(false)
    }

    private fun updateButtons(next: Int) {
        val masks = intArrayOf(MotionEvent.BUTTON_PRIMARY, MotionEvent.BUTTON_SECONDARY,
            MotionEvent.BUTTON_TERTIARY, MotionEvent.BUTTON_BACK, MotionEvent.BUTTON_FORWARD)
        for ((i, mask) in masks.withIndex()) {
            if ((buttons xor next) and mask != 0) sink.button(StreamButton.entries[i], next and mask != 0)
        }
        buttons = next
    }

    fun event(e: MotionEvent, captured: Boolean): Boolean {
        if (!captured && !e.hardware()) return false
        if (e.cancelled()) {
            cancel()
            return true
        }
        if (!allowed() || captured != (state == State.Active) || (captured && !view.hasPointerCapture())) return true
        if (device != e.deviceId) {
            cancel()
            device = e.deviceId
        }
        val touchpad = e.isFromSource(InputDevice.SOURCE_TOUCHPAD)
        val action = e.actionMasked
        val next = when (action) {
            MotionEvent.ACTION_BUTTON_PRESS -> e.buttonState or e.actionButton
            MotionEvent.ACTION_BUTTON_RELEASE -> e.buttonState and e.actionButton.inv()
            else -> e.buttonState
        }
        val classification = if (Build.VERSION.SDK_INT >= 34) e.classification else 0
        if (!captured && classification == 3 && e.pointerCount == 1 && next == 0) {
            // CLASSIFICATION_TWO_FINGER_SWIPE: gesture scroll distance, not AXIS_{H,V}SCROLL.
            for (h in 0..e.historySize) {
                fun axis(id: Int) = if (h == e.historySize) e.getAxisValue(id) else e.getHistoricalAxisValue(id, h)
                sink.wheel(axis(50) / horizontal, -axis(51) / vertical)
            }
            return true
        }
        if (!captured && classification == 4 && next == 0) {
            val count = e.getAxisValue(53).toInt()
            if (count in 3..4) swipe(count, e.getAxisValue(48) / view.width.coerceAtLeast(1),
                e.getAxisValue(49) / view.height.coerceAtLeast(1))
            if (action == MotionEvent.ACTION_UP) endSwipe(true)
            return true
        }
        if (action == MotionEvent.ACTION_SCROLL) {
            val factor = if (touchpad) tuning.scrollScale else 1.0
            sink.wheel(e.getAxisValue(MotionEvent.AXIS_HSCROLL) * factor,
                e.getAxisValue(MotionEvent.AXIS_VSCROLL) * factor)
            return true
        }
        if (captured && raw && touchpad) {
            rawPad(e)
            if (device != e.deviceId) return true
        } else if (!captured) {
            if (!absolute(e.x, e.y, buttons != 0 || next != buttons)) return true
        } else if (action == MotionEvent.ACTION_MOVE || action == MotionEvent.ACTION_HOVER_MOVE) {
            for (h in 0..e.historySize) {
                val now = if (h == e.historySize) e.eventTime else e.getHistoricalEventTime(h)
                fun axis(id: Int) = if (h == e.historySize) e.getAxisValue(id) else e.getHistoricalAxisValue(id, h)
                if (touchpad) {
                    val motion = relative ?: motion(e, 50.0).also { relative = it }
                    motion.move(axis(MotionEvent.AXIS_RELATIVE_X), axis(MotionEvent.AXIS_RELATIVE_Y),
                        now - previousTime, false)
                    previousTime = now
                } else sink.relative(axis(MotionEvent.AXIS_X).toDouble(), axis(MotionEvent.AXIS_Y).toDouble())
            }
        }
        updateButtons(next)
        return true
    }

    private fun motion(e: MotionEvent, fallback: Double): PadMotion {
        fun resolution(axis: Int) = e.device?.getMotionRange(axis, e.source)?.resolution?.toDouble()
            ?.takeIf { it > 0 && it.isFinite() } ?: fallback
        return PadMotion(sink, resolution(MotionEvent.AXIS_X), resolution(MotionEvent.AXIS_Y),
            horizontal, vertical, speed, tuning)
    }

    private var cx = 0f
    private var cy = 0f
    private var lifting = false
    private var fingers = 0
    private var dx = 0f
    private var dy = 0f
    private var alt = false
    private var rejected = false
    private val altOwner = Any()
    private val shiftOwner = Any()

    private fun rawPad(e: MotionEvent) {
        val d = e.device ?: return
        val xr = d.getMotionRange(MotionEvent.AXIS_X, e.source) ?: d.getMotionRange(MotionEvent.AXIS_X) ?: return cancel()
        val yr = d.getMotionRange(MotionEvent.AXIS_Y, e.source) ?: d.getMotionRange(MotionEvent.AXIS_Y) ?: return cancel()
        if (e.actionMasked == MotionEvent.ACTION_DOWN) {
            endSwipe(false)
            if (pad == null) pad = StreamTouchTrackpad(motion(e, 32.0), config.scaledTouchSlop.toFloat(),
                true, ViewConfiguration.getTapTimeout().toLong(), ViewConfiguration.getDoubleTapTimeout().toLong())
        }
        if (pad == null) return
        var valid = !d.isVirtual && (Build.VERSION.SDK_INT < 29 || d.isExternal) &&
            xr.range > 0 && yr.range > 0 && e.pointerCount in 1..5 && e.historySize <= 256
        var time = -1L
        if (valid) e.samples { points, stamp ->
            valid = valid && stamp >= time && points.map { it.id }.distinct().size == points.size &&
                points.withIndex().all { (i, p) ->
                    p.id in 0..31 && e.getToolType(i) == MotionEvent.TOOL_TYPE_FINGER &&
                        p.x in xr.min..xr.max && p.y in yr.min..yr.max
                }
            time = stamp
        }
        if (!valid) return cancel()
        if (e.pointerCount < 3 && fingers == 0) {
            pad?.route(e)
            return
        }
        pad?.cancel()
        if (e.buttonState != 0 || (lifting && e.actionMasked == MotionEvent.ACTION_POINTER_DOWN)) rejected = true
        if (e.actionMasked == MotionEvent.ACTION_POINTER_UP) lifting = true
        if (!lifting) e.samples { points, _ ->
            val x = points.sumOf { it.x.toDouble() }.toFloat() / points.size / xr.range
            val y = points.sumOf { it.y.toDouble() }.toFloat() / points.size / yr.range
            if (fingers != points.size) swipe(points.size, 0f, 0f)
            else swipe(points.size, x - cx, y - cy)
            cx = x
            cy = y
        }
        if (e.actionMasked == MotionEvent.ACTION_UP) endSwipe(true)
    }

    private fun swipe(count: Int, x: Float, y: Float) {
        if (!x.isFinite() || !y.isFinite() || abs(x) > 1 || abs(y) > 1) return
        if (count != fingers) {
            if (alt || count < fingers) rejected = true
            fingers = count
            dx = 0f
            dy = 0f
        }
        if (!alt && keys.busy) rejected = true
        if (rejected) return
        dx += x
        dy += y
        if (three && count == 3 && (alt || abs(dx) >= 1.5f * abs(dy))) {
            while (abs(dx) >= 0.08f) {
                keys.press(altOwner, 0xe2)
                alt = true
                if (dx < 0) keys.press(shiftOwner, 0xe1)
                keys.tap(0x2b)
                keys.lift(shiftOwner)
                dx += if (dx < 0) 0.08f else -0.08f
            }
        }
    }

    fun endSwipe(commit: Boolean) {
        if (alt) {
            if (!commit && allowed()) keys.tap(0x29)
            keys.lift(altOwner)
        } else if (commit && !rejected && !keys.busy && allowed()) {
            val horizontal = abs(dx) >= 0.08f && abs(dx) >= abs(dy) * 1.5f
            val vertical = abs(dy) >= 0.08f && abs(dy) >= abs(dx) * 1.5f
            if (three && fingers == 3 && vertical) {
                keys.press(this, 0xe3)
                keys.tap(if (dy < 0) 0x2b else 0x07)
                keys.lift(this)
            } else if (four && fingers == 4 && horizontal) {
                keys.press(this, 0xe3)
                keys.press(shiftOwner, 0xe0)
                keys.tap(if (dx < 0) 0x4f else 0x50)
                keys.lift(shiftOwner)
                keys.lift(this)
            }
        }
        alt = false
        lifting = false
        fingers = 0
        rejected = false
        dx = 0f
        dy = 0f
    }
}
