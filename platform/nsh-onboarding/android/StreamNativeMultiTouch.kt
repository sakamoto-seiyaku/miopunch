package org.miocube.onboarding

internal enum class ContactPhase { Down, Move, Up, Cancel }

/** Linked insertion order is wire down order. A retired slot is reusable only in a new gesture. */
internal class StreamNativeMultiTouch(
    private val send: (gesture: Long, sampleUs: Long, contacts: IntArray) -> Unit
) {
    private data class Contact(val slot: Int, var point: StreamPoint)
    private val active = linkedMapOf<Int, Contact>()
    private var next = 0
    private var gesture = 0L
    private var lastSample = 0L
    private var dirty = false
    val count get() = active.size

    fun down(id: Int, point: StreamPoint, time: Long, limit: Int = 10) {
        if (id in active || active.size >= minOf(10, limit)) return
        if (active.isEmpty()) {
            next = 0
            gesture++
        }
        if (next >= 32) return
        active[id] = Contact(next++, point)
        emit(id, ContactPhase.Down, time)
    }

    fun position(id: Int, point: StreamPoint) {
        val c = active[id] ?: return
        if (c.point != point) {
            c.point = point
            dirty = true
        }
    }

    fun flush(time: Long) {
        if (dirty) emit(null, ContactPhase.Move, time)
    }

    fun up(id: Int, time: Long) {
        if (id !in active) return
        emit(id, ContactPhase.Up, time)
        active.remove(id)
    }

    fun cancel(time: Long) {
        if (active.isNotEmpty()) emit(null, ContactPhase.Cancel, time)
        active.clear()
    }

    private fun emit(id: Int?, phase: ContactPhase, time: Long) {
        dirty = false
        val packed = IntArray(active.size * 4)
        var at = 0
        for ((pointer, c) in active) {
            packed[at++] = c.slot
            packed[at++] = if (id == null || pointer == id) phase.ordinal else ContactPhase.Move.ordinal
            packed[at++] = c.point.x
            packed[at++] = c.point.y
        }
        lastSample = maxOf(lastSample, time * 1000)
        send(gesture, lastSample, packed)
    }
}
