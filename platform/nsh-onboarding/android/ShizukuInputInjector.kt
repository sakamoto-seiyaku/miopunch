// The server sends a Parcelable with this exact fully qualified class name.
package moe.shizuku.api

import android.content.*
import android.content.pm.PackageManager
import android.database.Cursor
import android.net.Uri
import android.os.*
import android.util.Log
import android.view.*
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import org.json.JSONObject
import org.miocube.onboarding.unlocked
import org.miocube.onboarding.AndroidClipboardBridge

private const val TAG = "MioCubeInput"
private const val API = "moe.shizuku.server.IShizukuService"
private const val CONNECTION = "moe.shizuku.server.IShizukuServiceConnection"
private const val APP = "moe.shizuku.server.IShizukuApplication"
private const val INPUT = "org.miocube.onboarding.IStreamInput.v2"
private const val OPEN = 1
private const val APPLY = 2
private const val HEARTBEAT = 3
private const val RELEASE = 4
private const val CLOSE = 5
private const val DESTROY = 16777115

class BinderContainer(val binder: IBinder?) : Parcelable {
    override fun describeContents() = 0
    override fun writeToParcel(parcel: Parcel, flags: Int) = parcel.writeStrongBinder(binder)
    companion object {
        @JvmField val CREATOR = object : Parcelable.Creator<BinderContainer> {
            override fun createFromParcel(parcel: Parcel) = BinderContainer(parcel.readStrongBinder())
            override fun newArray(size: Int) = arrayOfNulls<BinderContainer>(size)
        }
    }
}

private fun privileged(uid: Int) = uid == 2000 || uid == 0

class StreamBinderProvider : ContentProvider() {
    override fun onCreate() = true
    override fun call(method: String, arg: String?, extras: Bundle?): Bundle? {
        if (method != "sendBinder" || !privileged(Binder.getCallingUid()) || extras == null) return null
        val app = context ?: return null
        return runCatching {
            extras.classLoader = BinderContainer::class.java.classLoader
            val key = "moe.shizuku.privileged.api.intent.extra.BINDER"
            val service = extras.getParcelable<BinderContainer>(key)?.binder ?: return null
            val token = Binder.clearCallingIdentity()
            try {
                app.packageManager.getApplicationInfo("moe.shizuku.privileged.api", 0)
                Shizuku.attach(service, app.packageName)
            } finally {
                Binder.restoreCallingIdentity(token)
            }
            Bundle()
        }.getOrNull()
    }

    override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
                       selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = null
    override fun getType(uri: Uri): String? = null
    override fun insert(uri: Uri, values: ContentValues?): Uri? = null
    override fun update(uri: Uri, values: ContentValues?, selection: String?, args: Array<out String>?) = 0
    override fun delete(uri: Uri, selection: String?, args: Array<out String>?) = 0
}

private fun IBinder.call(descriptor: String, code: Int, write: Parcel.() -> Unit = {}): Int {
    val data = Parcel.obtain()
    val result = Parcel.obtain()
    try {
        data.writeInterfaceToken(descriptor)
        data.write()
        check(transact(code, data, result, 0))
        result.readException()
        return if (result.dataAvail() >= 4) result.readInt() else 0
    } finally {
        data.recycle()
        result.recycle()
    }
}

private fun Parcel.options(bundle: Bundle) {
    writeInt(1)
    bundle.writeToParcel(this, 0)
}

// Shizuku v13 AIDL numbers include FIRST_CALL_TRANSACTION. No shell command,
// general-purpose system service relay or exported input endpoint.
private object Shizuku {
    @Volatile var server: IBinder? = null
        private set
    private val app = object : Binder() {
        override fun onTransact(code: Int, data: Parcel, reply: Parcel?, flags: Int): Boolean {
            if (code !in 2..3) return super.onTransact(code, data, reply, flags)
            data.enforceInterface(APP)
            return privileged(getCallingUid())
        }
    }

    fun attach(service: IBinder, pkg: String) {
        if (server == service && service.isBinderAlive) return
        // getVersion itself is permission gated; attach v13 before asking for access.
        check(service.interfaceDescriptor == API)
        service.call(API, 18) {
            writeStrongBinder(app)
            options(Bundle().apply {
                putInt("shizuku:attach-api-version", 13)
                putString("shizuku:attach-package-name", pkg)
            })
        }
        service.linkToDeath({ if (server == service) server = null }, 0)
        server = service
    }

    @Volatile private var verified: IBinder? = null

    fun permitted(binder: IBinder?) = runCatching {
        if (binder == null || binder != server || !binder.isBinderAlive || binder.call(API, 16) != 1) return false
        if (verified != binder) {
            if (binder.call(API, 3) < 13) return false
            verified = binder
        }
        binder == server
    }.getOrDefault(false)
}

// Only absolute pointer and same-gesture move snapshots can replace a
// predecessor. Relative samples, key/button edges and releases stay ordered.
private data class Point(
    val id: Int, val phase: String, val tool: String, val x: Int, val y: Int, val pressure: Int,
)

private data class Sample(
    val time: Long, val kind: String, val x: Int = 0, val y: Int = 0,
    val label: String = "", val points: List<Point> = emptyList(),
) {
    fun replaces(old: Sample): Boolean {
        if (kind != old.kind) return false
        if (kind == "pointer") return true
        return kind == "touch_frame" && label == old.label && points.size == old.points.size &&
            points.indices.all {
                val a = points[it]
                val b = old.points[it]
                a.phase == "move" && b.phase == "move" && a.id == b.id && a.tool == b.tool
            }
    }

    fun write(out: Parcel) {
        out.writeLong(time)
        out.writeString(kind)
        out.writeInt(x)
        out.writeInt(y)
        out.writeString(if (kind == "text_commit") "" else label)
        out.writeInt(points.size)
        for (point in points) {
            out.writeInt(point.id)
            out.writeString(point.phase)
            out.writeString(point.tool)
            out.writeInt(point.x)
            out.writeInt(point.y)
            out.writeInt(point.pressure)
        }
    }

    companion object {
        fun read(input: Parcel): Sample {
            val time = input.readLong()
            val kind = checkNotNull(input.readString())
            val x = input.readInt()
            val y = input.readInt()
            val label = checkNotNull(input.readString())
            val count = input.readInt()
            require(count in 0..10)
            val points = List(count) {
                Point(input.readInt(), checkNotNull(input.readString()), checkNotNull(input.readString()),
                    input.readInt(), input.readInt(), input.readInt())
            }
            return Sample(time, kind, x, y, label, points)
        }

        fun parse(json: String): Sample {
            val time = SystemClock.uptimeMillis()
            val event = JSONObject(json)
            val kind = event.getString("type")
            if (kind == "release_input") return Sample(time, kind)
            val data = event.getJSONObject("data")
            fun down() = if (data.getBoolean("down")) 1 else 0
            return when (kind) {
                "pointer" -> Sample(time, kind, data.getInt("x"), data.getInt("y"))
                "relative_pointer" -> Sample(time, kind, data.getInt("dx"), data.getInt("dy"))
                "wheel" -> Sample(time, kind, data.getInt("delta_x"), data.getInt("delta_y"))
                "button" -> Sample(time, kind, down(), label = data.getString("button"))
                "key" -> Sample(time, kind, down(), data.getInt("usage"))
                "text_commit" -> Sample(time, kind, label = data.getString("text"))
                "touch_frame" -> {
                    val contacts = data.getJSONArray("contacts")
                    require(contacts.length() in 1..10)
                    val gesture = data.getString("geometry_generation") + ":" + data.getString("gesture_id")
                    Sample(time, kind, label = gesture, points = List(contacts.length()) {
                        val p = contacts.getJSONObject(it)
                        Point(p.getInt("pointer_id"), p.getString("phase"), p.getString("tool"),
                            p.getInt("x"), p.getInt("y"), p.optInt("pressure", 65535))
                    })
                }
                else -> error("Invalid input kind")
            }
        }
    }
}

internal class ShizukuInputInjector private constructor(
    private val context: Context, private val generation: Long, private val server: IBinder,
    private val helper: IBinder, private val options: Bundle, private val lost: () -> Unit,
) {
    companion object {
        fun authorized() = Shizuku.permitted(Shizuku.server)

        fun requestPermission(): Boolean = runCatching {
            val server = Shizuku.server ?: return false
            if (!authorized()) server.call(API, 15) { writeInt(4723) }
            true
        }.getOrDefault(false)

        private fun remove(server: IBinder, args: Bundle) {
            runCatching {
                server.call(API, 13) {
                    writeStrongBinder(null)
                    options(Bundle(args).apply { putBoolean("shizuku:user-service-remove", true) })
                }
            }
        }

        // A null lease is WatchOnly. Never advertise from package presence alone.
        fun open(context: Context, id: Long, lost: () -> Unit): ShizukuInputInjector? {
            val server = Shizuku.server ?: return null
            if (!Shizuku.permitted(server)) return null
            val args = Bundle().apply {
                putParcelable("shizuku:user-service-arg-component", ComponentName(context, StreamInputService::class.java))
                putString("shizuku:user-service-arg-process-name", "miocube_input")
                putString("shizuku:user-service-arg-tag", "miocube.input.$id")
                putInt("shizuku:user-service-arg-version-code", 2)
                putBoolean("shizuku:user-service-arg-daemon", false)
            }
            val ready = CountDownLatch(1)
            var remote: IBinder? = null
            val connection = object : Binder() {
                override fun onTransact(code: Int, data: Parcel, reply: Parcel?, flags: Int): Boolean {
                    if (code !in 1..2) return super.onTransact(code, data, reply, flags)
                    data.enforceInterface(CONNECTION)
                    if (!privileged(getCallingUid())) return false
                    if (code == 1) remote = data.readStrongBinder()
                    ready.countDown()
                    return true
                }
            }
            return try {
                check(server.call(API, 5) { writeString("android.permission.INJECT_EVENTS") } ==
                    PackageManager.PERMISSION_GRANTED)
                server.call(API, 12) { writeStrongBinder(connection); options(args) }
                check(ready.await(1200, TimeUnit.MILLISECONDS))
                val helper = checkNotNull(remote)
                check(Shizuku.permitted(server) && context.unlocked())
                check(helper.call(INPUT, OPEN) {
                    writeLong(id)
                    writeStrongBinder(connection)
                } == 1)
                ShizukuInputInjector(context, id, server, helper, args, lost).also { it.watch() }
            } catch (e: Exception) {
                Log.w(TAG, "Enhanced input unavailable", e)
                remove(server, args)
                null
            }
        }
    }

    private val closed = AtomicBoolean()
    private val queued = AtomicInteger()
    private val thread = HandlerThread("miocube-input").apply { start() }
    private val worker = Handler(thread.looper)
    private val death = IBinder.DeathRecipient { fail() }
    @Volatile private var size: Pair<Int, Int>? = null
    fun resize(width: Int, height: Int) { size = width to height }

    private fun watch() {
        try {
            server.linkToDeath(death, 0)
            helper.linkToDeath(death, 0)
        } catch (failure: Exception) {
            close()
            throw failure
        }
    }

    fun live() = !closed.get() && server === Shizuku.server && server.isBinderAlive && helper.isBinderAlive

    fun authorizedNow() = !closed.get() && helper.isBinderAlive && Shizuku.permitted(server)

    private fun fail() {
        if (!closed.get()) {
            close()
            lost()
        }
    }

    private fun post(batch: Batch? = null, action: () -> Unit): Boolean {
        if (closed.get()) return false
        if (queued.incrementAndGet() > 128) {
            fail()
            return false
        }
        return worker.post command@{
            queued.decrementAndGet()
            if (closed.get()) return@command
            try {
                if (batch != null) synchronized(this) {
                    if (tail === batch) tail = null
                }
                check(context.unlocked() && authorizedNow())
                action()
            } catch (e: Exception) {
                Log.w(TAG, "Switching to watch only", e)
                fail()
            }
        }
    }

    fun heartbeat() = post { check(helper.call(INPUT, HEARTBEAT) { writeLong(generation) } == 1) }

    private class Batch(val bounds: Pair<Int, Int>, first: Sample) {
        val samples = mutableListOf(first)
    }
    private var tail: Batch? = null

    @Synchronized fun pauseInput() {
        tail = null
        size = null
        post { check(helper.call(INPUT, RELEASE) { writeLong(generation) } == 1) }
    }

    @Synchronized fun send(json: String): Boolean {
        if (closed.get()) return false
        val bounds = size ?: return true
        if (json.length > 8192) return false
        val sample = runCatching { Sample.parse(json) }.getOrElse { fail(); return false }
        val barrier = sample.kind == "text_commit" || sample.kind == "release_input"
        val batch = tail
        if (!barrier && batch != null && batch.bounds === bounds) {
            val list = batch.samples
            if (sample.replaces(list.last())) {
                list[list.lastIndex] = sample
                return true
            }
            if (list.size < 8) {
                list.add(sample)
                return true
            }
        }
        val next = Batch(bounds, sample)
        tail = if (barrier) null else next
        return post(next) {
            if (size !== bounds || closed.get()) return@post
            require(SystemClock.uptimeMillis() - next.samples.first().time in 0..1000L)
            if (sample.kind == "text_commit") {
                val text = sample.label
                require(text.toByteArray().size in 1..1024 && !text.contains('\u0000'))
                AndroidClipboardBridge.writeStreamPaste(
                    checkNotNull(context.getSystemService(ClipboardManager::class.java)), text,
                )
            }
            if (closed.get() || size !== bounds) return@post
            check(helper.call(INPUT, APPLY) {
                writeLong(generation)
                writeInt(bounds.first)
                writeInt(bounds.second)
                writeInt(next.samples.size)
                next.samples.forEach { it.write(this) }
            } == 1)
        }
    }

    fun close() {
        if (!closed.compareAndSet(false, true)) return
        worker.removeCallbacksAndMessages(null)
        worker.postAtFrontOfQueue {
            runCatching { helper.call(INPUT, CLOSE) { writeLong(generation) } }
            runCatching { helper.unlinkToDeath(death, 0) }
            runCatching { server.unlinkToDeath(death, 0) }
            remove(server, options)
            thread.quitSafely()
        }
    }
}

// Created by Shizuku, not by Android's application service manager.
class StreamInputService(private val context: Context) : Binder() {
    private val owner = context.applicationInfo.uid
    private var generation = 0L
    private var ledger: InputLedger? = null
    private var renewed = 0L
    private val watchdog = Handler(Looper.getMainLooper())
    private val checkLease = object : Runnable {
        override fun run() {
            synchronized(this@StreamInputService) {
                if (ledger == null) return
                if (SystemClock.elapsedRealtime() - renewed > 1000 || !runCatching { context.unlocked() }.getOrDefault(false)) {
                    revoke()
                } else watchdog.postDelayed(this, 150)
            }
        }
    }

    @Synchronized private fun revoke() {
        watchdog.removeCallbacks(checkLease)
        val old = ledger
        ledger = null
        runCatching { old?.release() }.onFailure { Log.w(TAG, "Cleanup incomplete", it) }
    }

    @Synchronized override fun onTransact(code: Int, data: Parcel, reply: Parcel?, flags: Int): Boolean {
        if (code == DESTROY && privileged(getCallingUid())) {
            revoke()
            android.os.Process.killProcess(android.os.Process.myPid())
            return true
        }
        if (code !in OPEN..CLOSE) return super.onTransact(code, data, reply, flags)
        if (getCallingUid() != owner || data.dataSize() > 32768 || reply == null) return false
        data.enforceInterface(INPUT)
        val id = data.readLong()
        if (id <= 0 || (code != OPEN && id != generation)) return false
        val identity = clearCallingIdentity()
        val accepted = try {
            if (code == OPEN) {
                check(generation == 0L && context.unlocked())
                check(privileged(android.os.Process.myUid()))
                val client = checkNotNull(data.readStrongBinder())
                client.linkToDeath({ revoke() }, 0)
                ledger = InputLedger()
                generation = id
                watchdog.postDelayed(checkLease, 150)
            } else {
                val input = checkNotNull(ledger)
                when (code) {
                    CLOSE -> revoke()
                    RELEASE -> input.release()
                    APPLY -> {
                        check(context.unlocked() && SystemClock.elapsedRealtime() - renewed <= 1000)
                        val w = data.readInt()
                        val h = data.readInt()
                        val count = data.readInt()
                        require(w in 1..32768 && h in 1..32768 && count in 1..8)
                        var previous = 0L
                        repeat(count) {
                            val sample = Sample.read(data)
                            require(sample.time >= previous && SystemClock.uptimeMillis() - sample.time in 0..1000L)
                            previous = sample.time
                            input.apply(sample, w, h)
                        }
                    }
                }
            }
            renewed = SystemClock.elapsedRealtime()
            true
        } catch (e: Exception) {
            Log.w(TAG, "Input lease closed", e)
            revoke()
            false
        } finally {
            restoreCallingIdentity(identity)
        }
        reply.writeNoException()
        reply.writeInt(if (accepted) 1 else 0)
        return true
    }
}

private data class Contact(val id: Int, val local: Int, val tool: Int, val x: Float, val y: Float, val pressure: Float)
private data class HeldKey(val downTime: Long, val repeats: Int)

private class InputLedger {
    private val managerClass = Class.forName(
        if (Build.VERSION.SDK_INT >= 34) "android.hardware.input.InputManagerGlobal"
        else "android.hardware.input.InputManager")
    private val manager = checkNotNull(managerClass.getMethod("getInstance").invoke(null))
    private val inject = managerClass.getMethod("injectInputEvent", InputEvent::class.java, Integer.TYPE)
    private val display = InputEvent::class.java.getMethod("setDisplayId", Integer.TYPE)
    private val actionButton = MotionEvent::class.java.getMethod("setActionButton", Integer.TYPE)
    private val keys = linkedMapOf<Int, HeldKey>()
    private var contacts = emptyList<Contact>()
    private var gesture = 0L
    private var mouseDown = 0L
    private var buttons = 0
    private var x = 0f
    private var y = 0f

    private fun dispatch(event: InputEvent) {
        display.invoke(event, Display.DEFAULT_DISPLAY)
        check(inject.invoke(manager, event, 0) == true)
    }

    private fun meta(): Int {
        var mask = 0
        for (code in keys.keys) mask = mask or when (code) {
            KeyEvent.KEYCODE_CTRL_LEFT -> KeyEvent.META_CTRL_LEFT_ON
            KeyEvent.KEYCODE_CTRL_RIGHT -> KeyEvent.META_CTRL_RIGHT_ON
            KeyEvent.KEYCODE_ALT_LEFT -> KeyEvent.META_ALT_LEFT_ON
            KeyEvent.KEYCODE_ALT_RIGHT -> KeyEvent.META_ALT_RIGHT_ON
            KeyEvent.KEYCODE_SHIFT_LEFT -> KeyEvent.META_SHIFT_LEFT_ON
            KeyEvent.KEYCODE_SHIFT_RIGHT -> KeyEvent.META_SHIFT_RIGHT_ON
            KeyEvent.KEYCODE_META_LEFT -> KeyEvent.META_META_LEFT_ON
            KeyEvent.KEYCODE_META_RIGHT -> KeyEvent.META_META_RIGHT_ON
            else -> 0
        }
        return KeyEvent.normalizeMetaState(mask)
    }

    private fun key(code: Int, down: Boolean, now: Long) {
        val old = keys[code]
        if (!down && old == null) return
        val held = HeldKey(old?.downTime ?: now, if (down && old != null) old.repeats + 1 else 0)
        if (down) keys[code] = held
        dispatch(KeyEvent(held.downTime, now, if (down) KeyEvent.ACTION_DOWN else KeyEvent.ACTION_UP,
            code, held.repeats, meta(), KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD))
        if (!down) keys.remove(code)
    }

    private fun motion(points: List<Contact>, action: Int, start: Long, now: Long, mouse: Boolean,
                       button: Int = 0, horizontal: Float = 0f, vertical: Float = 0f) {
        val properties = Array(points.size) { i -> MotionEvent.PointerProperties().apply {
            id = points[i].local
            toolType = points[i].tool
        } }
        val coords = Array(points.size) { i -> MotionEvent.PointerCoords().apply {
            x = points[i].x
            y = points[i].y
            pressure = points[i].pressure
            size = 1f
            if (action == MotionEvent.ACTION_SCROLL) {
                setAxisValue(MotionEvent.AXIS_HSCROLL, horizontal)
                setAxisValue(MotionEvent.AXIS_VSCROLL, vertical)
            }
        } }
        val event = MotionEvent.obtain(start, now, action, points.size, properties, coords, meta(),
            if (mouse) buttons else 0, 1f, 1f, 0, 0,
            if (mouse) InputDevice.SOURCE_MOUSE else InputDevice.SOURCE_TOUCHSCREEN, 0)
        try {
            if (button != 0) actionButton.invoke(event, button)
            dispatch(event)
        } finally {
            event.recycle()
        }
    }

    private fun mouse(action: Int, now: Long, button: Int = 0, h: Float = 0f, v: Float = 0f) {
        val point = Contact(0, 0, MotionEvent.TOOL_TYPE_MOUSE, x, y, if (buttons == 0) 0f else 1f)
        motion(listOf(point), action, mouseDown, now, true, button, h, v)
    }

    private fun button(bit: Int, down: Boolean, now: Long) {
        val old = buttons
        if ((old and bit != 0) == down) return
        if (down) {
            buttons = old or bit
            if (old == 0) {
                mouseDown = now
                mouse(MotionEvent.ACTION_DOWN, now)
            }
            mouse(MotionEvent.ACTION_BUTTON_PRESS, now, bit)
        } else {
            buttons = old and bit.inv()
            try {
                mouse(MotionEvent.ACTION_BUTTON_RELEASE, now, bit)
                if (buttons == 0) mouse(MotionEvent.ACTION_UP, now)
            } catch (e: Exception) {
                buttons = old
                throw e
            }
        }
    }

    private fun pixel(value: Int, extent: Int): Float {
        require(value in 0..65535)
        return value * ((extent - 1) / 65535f)
    }

    private fun touch(snapshot: List<Point>, w: Int, h: Int, now: Long) {
        require(snapshot.size in 1..10)
        val points = mutableListOf<Contact>()
        var change = -1
        var phase = "move"
        for ((index, point) in snapshot.withIndex()) {
            val id = point.id
            val state = point.phase
            if (state == "cancel") {
                cancelTouch(now)
                return
            }
            val old = contacts.getOrNull(index)
            if (state == "down") require(old == null && contacts.none { it.id == id })
            else require(old?.id == id)
            if (state != "move") {
                require(change == -1)
                change = index
                phase = state
            }
            val local = old?.local ?: (0..9).first { free -> contacts.none { it.local == free } }
            val tool = if (point.tool == "stylus") MotionEvent.TOOL_TYPE_STYLUS else MotionEvent.TOOL_TYPE_FINGER
            require(old == null || old.tool == tool)
            points += Contact(id, local, tool, pixel(point.x, w), pixel(point.y, h),
                if (state == "up") 0f else point.pressure / 65535f)
        }
        require(points.size == contacts.size + (if (phase == "down") 1 else 0))
        val offset = change shl MotionEvent.ACTION_POINTER_INDEX_SHIFT
        val action = when (phase) {
            "down" -> if (contacts.isEmpty()) MotionEvent.ACTION_DOWN else MotionEvent.ACTION_POINTER_DOWN or offset
            "up" -> if (points.size == 1) MotionEvent.ACTION_UP else MotionEvent.ACTION_POINTER_UP or offset
            "move" -> MotionEvent.ACTION_MOVE
            else -> error("Invalid touch phase")
        }
        if (contacts.isEmpty()) gesture = now
        // Include a possibly accepted down in the cleanup snapshot on IPC failure.
        contacts = points
        motion(points, action, gesture, now, false)
        if (phase == "up") contacts = points.filterIndexed { i, _ -> i != change }
    }

    private fun cancelTouch(now: Long) {
        if (contacts.isNotEmpty()) motion(contacts, MotionEvent.ACTION_CANCEL, gesture, now, false)
        contacts = emptyList()
    }

    fun apply(data: Sample, w: Int, h: Int) {
        val type = data.kind
        val now = data.time
        if (type == "release_input") return release()
        when (type) {
            "pointer", "relative_pointer" -> {
                if (type == "pointer") {
                    x = pixel(data.x, w)
                    y = pixel(data.y, h)
                } else {
                    x = (x + data.x / 65536f).coerceIn(0f, w - 1f)
                    y = (y + data.y / 65536f).coerceIn(0f, h - 1f)
                }
                mouse(if (buttons == 0) MotionEvent.ACTION_HOVER_MOVE else MotionEvent.ACTION_MOVE, now)
            }
            "button" -> button(when (data.label) {
                "left" -> MotionEvent.BUTTON_PRIMARY
                "right" -> MotionEvent.BUTTON_SECONDARY
                "middle" -> MotionEvent.BUTTON_TERTIARY
                "x1" -> MotionEvent.BUTTON_BACK
                "x2" -> MotionEvent.BUTTON_FORWARD
                else -> error("Invalid button")
            }, data.x != 0, now)
            "wheel" -> mouse(MotionEvent.ACTION_SCROLL, now, h = data.x / 65536f,
                v = data.y / 65536f)
            "key" -> hid(data.y)?.let { key(it, data.x != 0, now) }
            "touch_frame" -> touch(data.points, w, h, now)
            "text_commit" -> {
                key(KeyEvent.KEYCODE_PASTE, true, now)
                key(KeyEvent.KEYCODE_PASTE, false, now)
            }
            else -> error("Invalid input kind")
        }
    }

    fun release() {
        val now = SystemClock.uptimeMillis()
        var clean = true
        fun attempt(action: () -> Unit) {
            runCatching(action).onFailure { clean = false; Log.w(TAG, "Input release failed", it) }
        }
        attempt { cancelTouch(now) }
        for (bit in listOf(1, 2, 4, 8, 16)) attempt { button(bit, false, now) }
        for (code in keys.keys.sortedBy { if (KeyEvent.isModifierKey(it)) 1 else 0 }) attempt { key(code, false, now) }
        check(clean)
    }

    // USB HID keyboard page, not platform scan codes.
    private fun hid(usage: Int): Int? = when (usage) {
        in 4..29 -> KeyEvent.KEYCODE_A + usage - 4
        in 30..38 -> KeyEvent.KEYCODE_1 + usage - 30
        39 -> KeyEvent.KEYCODE_0
        in 40..57 -> intArrayOf(66, 111, 67, 61, 62, 69, 70, 71, 72, 73, 73, 74, 75, 68, 55, 56, 76, 115)[usage - 40]
        in 58..69 -> KeyEvent.KEYCODE_F1 + usage - 58
        in 70..88 -> intArrayOf(120, 116, 121, 124, 122, 92, 112, 123, 93, 22, 21, 20, 19, 143,
            154, 155, 156, 157, 160)[usage - 70]
        in 89..97 -> KeyEvent.KEYCODE_NUMPAD_1 + usage - 89
        98 -> KeyEvent.KEYCODE_NUMPAD_0
        99 -> KeyEvent.KEYCODE_NUMPAD_DOT
        100 -> KeyEvent.KEYCODE_BACKSLASH
        101 -> KeyEvent.KEYCODE_MENU
        103 -> KeyEvent.KEYCODE_NUMPAD_EQUALS
        in 224..231 -> intArrayOf(113, 59, 57, 117, 114, 60, 58, 118)[usage - 224]
        else -> null
    }
}
