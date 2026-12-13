package org.miocube.onboarding

import kotlin.math.abs

private fun speedCurve() {
    val steps = listOf(0.0, 32.002, 52.83, 119.124, 240.0)
    for (setting in -7..7) {
        val samples = steps.flatMap { listOf(it, it + 0.000001) }
        val gains = samples.map { padGain(it, setting) }
        check(gains.all { it.isFinite() && it > 0 })
        check(gains.zipWithNext().all { (a, b) -> b >= a })
        check(padGain(0.0, setting, false) == padGain(500.0, setting, false))
    }
    for ((speed, gain) in listOf(0.0 to 3.19, 40.0 to 3.50865,
        100.0 to 5.45263, 200.0 to 9.50222)) {
        check(abs(padGain(speed) - gain * 0.64 * 133 / 25.4) < 0.000001)
    }
    check(padGain(100.0, -8) == padGain(100.0, -7))
    check(padGain(100.0, 8) == padGain(100.0, 7))
}

private fun geometry() {
    val rect = StreamViewport.fit(1600, 1000, 1920, 1080, 0)
    check(rect.top == 50 && rect.height == 900)
    check(rect.map(0f, 49f) == null && rect.map(0f, 950f) == null)
    check(rect.map(-2f, 30f, true) == StreamPoint(0, 0))
    check(rect.map(1599f, 949f) == StreamPoint(65535, 65535))
    check(rect.map(799.5f, 499.5f) == StreamPoint(32768, 32768))
    check(rect.map(Float.NaN, 440f) == null)
    val side = StreamViewport.fit(1600, 900, 1600, 900, 90)
    check(side.left > 0 && side.map(0f, 0f) == null)
    check(side.map(side.left.toFloat(), 0f) == StreamPoint(0, 65535))
    check(rect.copy(rotation = 180).map(0f, 50f) == StreamPoint(65535, 65535))
    check(side.copy(rotation = 270).map(side.left.toFloat(), 0f) == StreamPoint(65535, 0))
    check(StreamViewport.fit(0, 1, 0, 1, 0).map(0f, 0f, true) == null)
}

private class Recorder : StreamSink {
    val events = mutableListOf<String>()
    override fun relative(dx: Double, dy: Double) { events.add("move") }
    override fun wheel(horizontal: Double, vertical: Double) {
        check(horizontal < 0 && vertical > 0)
        events.add("scroll")
    }
    override fun button(button: StreamButton, down: Boolean) { events.add("$button:$down") }
    override fun keyboard() { events.add("ime") }
    fun expect(vararg expected: String) {
        check(events == expected.toList()) { "Got $events; expected ${expected.toList()}" }
        events.clear()
    }
}

private fun trackpad() {
    val sink = Recorder()
    val pad = StreamTouchTrackpad(PadMotion(sink, 10.0, 10.0, 48.0, 48.0), 5f)
    val a = Finger(9, 0f, 0f)
    val b = Finger(4, 90f, 0f)
    val c = Finger(2, 60f, 45f)
    pad.down(listOf(a), 10)
    pad.up(listOf(a), 9, 60)
    sink.expect("Left:true", "Left:false")
    pad.down(listOf(a), 220)
    sink.expect("Left:true")
    val moved = a.copy(x = 10f)
    pad.move(listOf(moved), 240)
    pad.up(listOf(moved), 9, 300)
    sink.expect("move", "Left:false")
    pad.down(listOf(a), 400)
    pad.down(listOf(a, b), 410)
    pad.up(listOf(b, a), 9, 450)
    pad.up(listOf(b), 4, 600)
    sink.expect("Right:true", "Right:false")
    pad.down(listOf(a), 700)
    pad.down(listOf(a, b), 720)
    val diagonal = listOf(b, a).map { it.copy(x = it.x + 10, y = it.y + 20) }
    pad.move(diagonal, 750)
    pad.up(diagonal, 4, 760)
    pad.up(diagonal.drop(1), 9, 770)
    sink.expect("scroll")
    pad.down(listOf(a), 800)
    pad.down(listOf(a, b), 810)
    pad.down(listOf(a, b, c), 820)
    pad.move(listOf(moved, b, c), 840)
    pad.up(listOf(moved, b, c), 2, 850)
    pad.up(listOf(moved, b), 4, 860)
    pad.up(listOf(moved), 9, 870)
    sink.expect()
    pad.down(listOf(a), 900)
    pad.cancel()
    pad.up(listOf(a), 9, 930)
    sink.expect()
}

private fun contacts() {
    val frames = mutableListOf<List<List<Int>>>()
    val gestures = mutableListOf<Long>()
    val touch = StreamNativeMultiTouch { gesture, _, packed ->
        frames.add(packed.toList().chunked(4))
        gestures.add(gesture)
    }
    repeat(11) { touch.down(30 - it, StreamPoint(it, it), it.toLong()) }
    check(touch.count == 10 && frames.size == 10)
    check(frames.last().map { it[0] } == (0..9).toList())
    check(frames.last().last()[1] == ContactPhase.Down.ordinal)
    touch.position(29, StreamPoint(80, 120))
    touch.position(29, StreamPoint(160, 240))
    touch.flush(20)
    touch.flush(21)
    check(frames.size == 11 && frames.last()[1] == listOf(1, ContactPhase.Move.ordinal, 160, 240))
    touch.up(29, 22)
    check(frames.last()[1][1] == ContactPhase.Up.ordinal)
    touch.down(29, StreamPoint(0, 0), 23)
    check(frames.last().map { it[0] } == listOf(0, 2, 3, 4, 5, 6, 7, 8, 9, 10))
    touch.cancel(24)
    touch.cancel(25)
    check(frames.size == 14 && touch.count == 0)
    check(frames.last().size == 10 && frames.last().all { it[1] == ContactPhase.Cancel.ordinal })
    touch.down(2, StreamPoint(0, 0), 26)
    check(frames.last().single()[0] == 0 && gestures.last() > gestures.first())
}

private fun commits() {
    check(commitChunks(null).isEmpty() && commitChunks("").isEmpty())
    check(commitChunks("abc\u0000").isEmpty() && commitChunks("\ud800").isEmpty())
    val message = "你好，MioCube🙂"
    check(commitChunks(message) == listOf(message))
    val long = "汉".repeat(341) + "🙂" + message.repeat(100)
    val parts = commitChunks(long)
    check(parts.first().length == 341 && parts[1].startsWith("🙂"))
    check(parts.all { it.toByteArray().size <= 1024 } && parts.joinToString("") == long)
}

private fun completeEdits() {
    check(ImeEdit.commit("hello")?.chunks == listOf("hello"))
    check(ImeEdit.commit("") == ImeEdit(emptyList(), emptyList()))
    check(ImeEdit.commit("\n")?.taps == listOf(0x28))
    check(ImeEdit.commit("x".repeat(1024) + "\ud800") == null)
    check(ImeEdit.delete(17, 1)?.taps == List(17) { 0x2a } + 0x4c)
    check(ImeEdit.delete(32, 1) == null && ImeEdit.delete(-1, 0) == null)
}

private fun projection() {
    val portrait = 1080 to 2400
    val landscape = 2400 to 1080
    for (screenFirst in listOf(true, false)) {
        val scope = ProjectionScope(true)
        scope.observe(portrait, 0, portrait)
        check(scope.state == ProjectionScope.State.Full)
        if (screenFirst) scope.observe(landscape, 1, portrait) else scope.observe(portrait, 0, landscape)
        check(scope.state == ProjectionScope.State.Waiting)
        scope.observe(landscape, 1, landscape)
        check(scope.state == ProjectionScope.State.Full)
        scope.observe(landscape, 1, 1200 to 900)
        scope.timeout()
        scope.observe(landscape, 1, landscape)
        check(scope.state == ProjectionScope.State.Restricted)
    }
    val unknown = ProjectionScope(false)
    unknown.observe(portrait, 0, portrait)
    check(unknown.state != ProjectionScope.State.Full)
}

fun main() {
    check(startupOffer(setOf(Triple(2, 1080, 60), Triple(1, 720, 60)), true) == 4096 + 2 + 64)
    projection()
    completeEdits()
    speedCurve()
    geometry()
    trackpad()
    contacts()
    commits()
    println("StreamControlsTest passed")
}
