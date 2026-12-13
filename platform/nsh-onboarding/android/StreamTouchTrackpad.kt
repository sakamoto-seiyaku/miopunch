package org.miocube.onboarding

import kotlin.math.abs
import kotlin.math.hypot

/** One sequence owns the pad until the last lift. No synthetic tap after a swipe or pinch. */
internal class StreamTouchTrackpad(
    private val motion: PadMotion,
    private val slop: Float,
    private val raw: Boolean = false,
    private val tapMs: Long = 200,
    private val doubleMs: Long = 160
) {
    private val sink = motion.sink
    private var initial = emptyMap<Int, Finger>()
    private var previous = emptyMap<Int, Finger>()
    private var started = 0L
    private var sample = 0L
    private var thirdAt = 0L
    private var maxCount = 0
    private var moved = false
    private var dragging = false
    private var secondTap = false
    private var physical = false
    private var lastTap: Finger? = null
    private var liftedAt = 0L
    private var quietUntil = 0L

    fun down(points: List<Finger>, time: Long, pressed: Boolean = false) {
        if (points.size == 1) {
            val tap = lastTap
            cancel()
            started = time
            secondTap = tap != null && time - liftedAt in 0..doubleMs && tap.distance(points.first()) <= slop
            if (secondTap && !raw && !pressed) drag(true)
        } else {
            if (previous.isEmpty()) return
            drag(false)
            secondTap = false
            if (points.size == 3) thirdAt = time
        }
        physical = physical || pressed
        maxCount = maxOf(points.size, maxCount)
        base(points, time)
    }

    private fun base(points: List<Finger>, time: Long) {
        initial = points.associateBy { it.id }
        previous = initial
        sample = time
    }

    fun move(points: List<Finger>, time: Long, pressed: Boolean = false) {
        if (previous.isEmpty() || points.size != previous.size || points.any { it.id !in previous }) return
        physical = physical || pressed
        if (quietUntil != 0L && !pressed && !dragging) {
            if (time >= quietUntil) quietUntil = 0
            base(points, time)
            return
        }
        val old = previous
        val dt = time - sample
        sample = time
        previous = points.associateBy { it.id }
        if (!moved && points.none { it.distance(initial.getValue(it.id)) > slop }) return
        moved = true
        if (maxCount >= 3 || (!raw && points.size < maxCount)) return
        if (raw && secondTap && !physical) drag(true)
        val delta = points.map { p ->
            val from = old.getValue(p.id)
            Finger(p.id, p.x - from.x, p.y - from.y)
        }
        val scroll = points.size == 2 && !pressed && !dragging
        val vector = if (raw || !scroll) {
            delta.maxBy { hypot(it.x / motion.xPerMm, it.y / motion.yPerMm) }
        } else {
            Finger(0, (delta[0].x + delta[1].x) / 2, (delta[0].y + delta[1].y) / 2)
        }
        var x = vector.x
        var y = vector.y
        if (raw && scroll) {
            val ax = abs(x / motion.xPerMm)
            val ay = abs(y / motion.yPerMm)
            if (ay < ax * 0.577350269) y = 0f
            if (ay > ax * 1.191753593) x = 0f
        }
        if (x != 0f || y != 0f) motion.move(x, y, dt, scroll)
    }

    fun up(points: List<Finger>, id: Int, time: Long, pressed: Boolean = false) {
        if (id !in previous) return
        move(points, time, pressed)
        val rest = points.filterNot { it.id == id }
        if (rest.isNotEmpty()) {
            base(rest, time)
            if (raw && rest.size == 1) quietUntil = time + 200
            return
        }
        val count = maxCount
        val tap = !moved && !physical && !dragging && time - started in 0..tapMs
        val ime = !raw && count == 3 && !moved && time - thirdAt in 0 until 300L
        cancel()
        when {
            ime -> sink.keyboard()
            tap && count == 1 -> {
                sink.click(StreamButton.Left)
                lastTap = points.first()
                liftedAt = time
            }
            tap && count == 2 -> sink.click(StreamButton.Right)
        }
    }

    private fun drag(down: Boolean) {
        if (dragging != down) sink.button(StreamButton.Left, down)
        dragging = down
    }

    fun cancel() {
        drag(false)
        motion.reset()
        initial = emptyMap()
        previous = emptyMap()
        maxCount = 0
        moved = false
        secondTap = false
        physical = false
        lastTap = null
        quietUntil = 0
    }
}
