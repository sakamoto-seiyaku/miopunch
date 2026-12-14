package org.miocube.onboarding

import kotlin.math.hypot
import kotlin.math.roundToInt

internal enum class StreamMode(val title: String) {
    DirectTouch("触控直点"), TouchTrackpad("触控板"), OnScreenTouchpad("屏上板"), NativeMultiTouch("原生多点")
}

internal data class StreamCaps(val bits: Int) {
    val absolute get() = bits and 1 != 0
    val relative get() = bits and 2 != 0
    val keyboard get() = bits and 4 != 0
    val text get() = bits and 8 != 0
    val extended get() = bits and 16 != 0
    val horizontal get() = bits and 32 != 0
    val sas get() = bits and 64 != 0
    val windows get() = bits and 128 != 0
    val contacts get() = (bits ushr 8) and 15
    val audio get() = bits and 4096 != 0
    val android get() = bits and 8192 != 0

    fun supports(mode: StreamMode) = when (mode) {
        StreamMode.DirectTouch -> absolute
        StreamMode.NativeMultiTouch -> contacts > 0
        else -> relative
    }

    fun resolveMode(preferred: StreamMode): StreamMode =
        preferred.takeIf(::supports) ?: StreamMode.entries.firstOrNull(::supports) ?: StreamMode.DirectTouch
}

internal data class StreamPoint(val x: Int, val y: Int)
internal data class Finger(val id: Int, val x: Float, val y: Float) {
    fun distance(other: Finger) = hypot(x - other.x, y - other.y)
}

internal data class StreamViewport(
    val left: Int, val top: Int, val width: Int, val height: Int, val rotation: Int
) {
    fun map(x: Float, y: Float, clamp: Boolean = false): StreamPoint? {
        if (width <= 0 || height <= 0 || !x.isFinite() || !y.isFinite()) return null
        if (!clamp && (x < left || x >= left + width || y < top || y >= top + height)) return null
        val u = ((x - left) / (width - 1).coerceAtLeast(1)).coerceIn(0f, 1f)
        val v = ((y - top) / (height - 1).coerceAtLeast(1)).coerceIn(0f, 1f)
        fun point(a: Float, b: Float) = StreamPoint((a * 65535).roundToInt(), (b * 65535).roundToInt())
        return when (rotation) {
            90 -> point(v, 1 - u)
            180 -> point(1 - u, 1 - v)
            270 -> point(1 - v, u)
            else -> point(u, v)
        }
    }

    companion object {
        fun fit(w: Int, h: Int, sourceWidth: Int, sourceHeight: Int, rotation: Int): StreamViewport {
            if (minOf(w, h, sourceWidth, sourceHeight) <= 0) return StreamViewport(0, 0, 0, 0, rotation)
            val sideways = rotation == 90 || rotation == 270
            val sw = if (sideways) sourceHeight else sourceWidth
            val sh = if (sideways) sourceWidth else sourceHeight
            val scale = minOf(w.toDouble() / sw, h.toDouble() / sh)
            val width = (sw * scale).roundToInt().coerceIn(1, w)
            val height = (sh * scale).roundToInt().coerceIn(1, h)
            return StreamViewport((w - width) / 2, (h - height) / 2, width, height, rotation)
        }
    }
}

internal enum class StreamButton { Left, Right, Middle, X1, X2 }

internal interface StreamSink {
    fun relative(dx: Double, dy: Double)
    fun wheel(horizontal: Double, vertical: Double)
    fun button(button: StreamButton, down: Boolean)
    fun keyboard()
    fun click(button: StreamButton) {
        this.button(button, true)
        this.button(button, false)
    }
}

private val speeds = intArrayOf(1, 2, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 16, 18, 20)

// Pixels/mm, not pixels/sample. The multiplier is applied once after acceleration.
internal fun padGain(speed: Double, setting: Int = 0, accelerate: Boolean = true): Double {
    val index = setting.coerceIn(-7, 7) + 7
    // Rounded section coefficients overlap slightly at the joins. Keep gain nondecreasing.
    val curve = when {
        speed <= 32.002 -> 3.19
        speed <= 52.83 -> maxOf(3.19, 4.79 - 51.254 / speed)
        speed <= 119.124 -> maxOf(4.79 - 51.254 / 52.83, 7.28 - 182.737 / speed)
        else -> maxOf(7.28 - 182.737 / 119.124, 15.04 - 1107.556 / speed)
    }
    val gain = if (accelerate) 0.64 * speeds[index] / 10 * curve else 1 + index * 2.5 / 14
    return gain * 133 / 25.4
}

internal class PadTuning(var pointerPercent: Int = 100, var scrollPercent: Int = 100) {
    val pointerScale get() = pointerPercent / 100.0
    val scrollScale get() = scrollPercent / 100.0
}

internal class PadMotion(
    val sink: StreamSink, val xPerMm: Double, val yPerMm: Double,
    val horizontalFactor: Double, val verticalFactor: Double, val setting: Int = 0,
    private val tuning: PadTuning = PadTuning()
) {
    private var interval = 50L

    fun move(dx: Float, dy: Float, elapsed: Long, scroll: Boolean) {
        if (elapsed in 3..50) interval = elapsed
        val x = dx / xPerMm
        val y = dy / yPerMm
        val gain = padGain(hypot(x, y) * 1000 / interval, setting)
        if (scroll) sink.wheel(-x * gain * tuning.scrollScale / horizontalFactor, y * gain * tuning.scrollScale / verticalFactor)
        else sink.relative(x * gain * tuning.pointerScale, y * gain * tuning.pointerScale)
    }

    fun reset() { interval = 50 }
}

// All chunks and key pairs share one native queue reservation. An empty
// replacement cancels composition; malformed text is not a cancellation.
internal data class ImeEdit(val chunks: List<String>, val taps: List<Int>) {
    companion object {
        fun commit(text: CharSequence?): ImeEdit? {
            if (text == null || text.length > 64 * 1024) return null
            if (text.toString() == "\n") return ImeEdit(emptyList(), listOf(0x28))
            val parts = commitChunks(text)
            if ((text.isNotEmpty() && parts.isEmpty()) || parts.size > 64) return null
            return ImeEdit(parts, emptyList())
        }

        fun delete(before: Int, after: Int): ImeEdit? {
            if (before !in 0..32 || after !in 0..(32 - before)) return null
            return ImeEdit(emptyList(), List(before) { 0x2a } + List(after) { 0x4c })
        }
    }
}

internal fun startupOffer(profiles: Set<Triple<Int, Int, Int>>, opus: Boolean): Int {
    var bits = if (opus) 4096 else 0
    for ((index, quality) in listOf(1080 to 60, 1080 to 30, 720 to 60, 720 to 30).withIndex()) {
        for (codec in 1..3) {
            if (Triple(codec, quality.first, quality.second) in profiles) {
                bits = bits or (1 shl (3 * index + codec - 1))
            }
        }
    }
    return bits
}

// Android IMEs compose locally. Only a final commit reaches this UTF-8 byte budget.
internal fun commitChunks(text: CharSequence?): List<String> {
    if (text.isNullOrEmpty() || '\u0000' in text) return emptyList()
    val result = mutableListOf<String>()
    var start = 0
    var index = 0
    var bytes = 0
    while (index < text.length) {
        val code = Character.codePointAt(text, index)
        val size = when {
            code in 0xd800..0xdfff -> return emptyList()
            code <= 0x7f -> 1
            code <= 0x7ff -> 2
            code <= 0xffff -> 3
            else -> 4
        }
        if (bytes + size > 1024) {
            result.add(text.subSequence(start, index).toString())
            start = index
            bytes = 0
        }
        bytes += size
        index += Character.charCount(code)
    }
    result.add(text.subSequence(start, index).toString())
    return result
}

// One instance per projection grant. Once restricted, later size equality
// cannot turn app sharing into display-wide control.
internal class ProjectionScope(private val defaultDisplayRequested: Boolean) {
    enum class State { Waiting, Full, Restricted }

    var state = State.Waiting
        private set
    private var confirmed: Pair<Int, Int>? = null
    private var rotation = -1

    fun observe(screen: Pair<Int, Int>, orientation: Int, content: Pair<Int, Int>?) {
        if (state == State.Restricted) return
        val old = confirmed
        val same = state == State.Full && old == screen && rotation == orientation
        val rotated = old != null && (rotation + orientation) % 2 == 1 &&
            screen == (old.second to old.first)
        val halfTurn = old == screen && kotlin.math.abs(rotation - orientation) == 2
        if (defaultDisplayRequested && content == screen && (old == null || same || rotated || halfTurn)) {
            confirmed = screen
            rotation = orientation
            state = State.Full
        } else state = State.Waiting
    }

    fun pause() {
        if (state == State.Full) state = State.Waiting
    }

    fun timeout() {
        if (state == State.Waiting) state = State.Restricted
    }
}
