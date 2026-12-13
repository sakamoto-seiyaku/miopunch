package org.miocube.onboarding

import java.util.concurrent.Executor

// The standalone JVM harness has no Android classes. Queue the production
// service's worker and looper tasks separately so a reply can be held back.
private class Tasks : Executor {
    private val queue = ArrayDeque<Runnable>()
    override fun execute(command: Runnable) {
        queue.addLast(command)
    }

    fun take(): Runnable = queue.removeFirst()
    fun runNext() = take().run()
    fun isEmpty() = queue.isEmpty()
}

private class ScriptedHost : HostPlatform {
    val worker = Tasks()
    val main = Tasks()
    val service = HostLifecycle(this, worker, main)
    val events = mutableListOf<String>()
    val errors = mutableListOf<String>()
    val held = mutableSetOf<String>()
    var generation = 1L
    var reply = "starting"
    var identity = true
    var failSecond = false
    var failRelease = false
    var rejectCommit = false

    override fun command(expected: Long, stop: Boolean): Long {
        if (stop && expected == generation) {
            generation++
            reply = "stopping"
        }
        return generation
    }

    override fun state(token: Long): String? = reply.takeIf { token == generation }
    override fun hasIdentity() = identity
    override fun showForeground(token: Long) {
        events.add("foreground:$token")
    }

    override fun prepare(token: Long): Boolean {
        events.add("open:$token")
        if (token == generation && reply == "starting") {
            reply = if (identity) "prepared" else "missingIdentity"
        }
        return true
    }

    private fun acquire(name: String): () -> Unit {
        val key = "$name:$generation"
        events.add("+$key")
        check(held.add(key))
        return {
            events.add("-$key")
            check(held.remove(key))
            if (name == "default" && failRelease) error("unregister failed")
        }
    }

    override fun trackWork(token: Long) = acquire("work-observer")
    override fun registerDefaultNetwork() = acquire("default")
    override fun registerNetwork(): () -> Unit {
        if (failSecond) throw SecurityException("second registration denied")
        return acquire("network")
    }

    override fun scheduleNetworkRefresh() {
        events.add("refresh:$generation")
    }

    override fun commit(token: Long): Boolean {
        events.add("commit:$token")
        if (rejectCommit || token != generation || reply != "prepared") return false
        reply = "running"
        events.add("running:$token")
        events.add("vpn-ready:$token")
        return true
    }

    override fun abort(token: Long, detail: String) {
        events.add("abort:$token")
        if (token != generation) return
        events.add("retire:$token")
        reply = "failed:$detail"
        events.add("failed:$token")
    }

    override fun stop(token: Long, byUser: Boolean): Boolean {
        events.add("stop:$token:$byUser")
        if (token == generation) reply = "stopped"
        return true
    }

    override fun releaseService(id: Int) {
        events.add("release-service:$id")
    }

    override fun completeStop(token: Long) {
        events.add("complete-stop:$token")
    }

    override fun log(failure: Throwable) {
        errors.add(failure.javaClass.simpleName)
    }

    fun createActivity() {
        openWorkbench(
            mount = { events.add("mount") },
            hasIdentity = { identity },
            blocksAutoStart = { reply.startsWith("failed:") || reply in listOf("stopping", "stopped") },
            isRunning = { reply == "running" },
            requestStart = { events.add("auto-start") },
        )
    }
}

private fun failedSecondRegistration() = with(ScriptedHost()) {
    failSecond = true
    failRelease = true
    createActivity()
    check(service.command(1, 0L, stop = false))
    worker.runNext()
    check(reply == "prepared" && held.isEmpty())
    main.runNext() // The exception must be contained inside this posted completion.
    check(errors == listOf("SecurityException", "IllegalStateException"))
    check(held.isEmpty() && !service.watchingNetwork)
    check(reply == "prepared")
    check(events == listOf(
        "mount", "auto-start", "foreground:1", "open:1",
        "+work-observer:1", "+default:1", "-default:1", "-work-observer:1",
    ))
    worker.runNext()
    check(reply.startsWith("failed:") && reply.contains("SecurityException"))
    val releaseFailedService = main.take()
    check(events.takeLast(3) == listOf("abort:1", "retire:1", "failed:1"))
    check(events.count { it == "-default:1" } == 1)
    check(events.none { it.startsWith("commit:") || it.startsWith("running:") || it.startsWith("vpn-ready:") })
    check(worker.isEmpty() && main.isEmpty())

    events.clear()
    createActivity()
    check(events == listOf("mount"))

    // Settings can reserve a new generation as soon as Rust reports Failed.
    generation = 2L
    reply = "starting"
    failSecond = false
    failRelease = false
    check(service.command(2, generation, stop = false))
    worker.runNext()
    main.runNext()
    events.clear()
    releaseFailedService.run()
    check(events.isEmpty() && worker.isEmpty() && main.isEmpty())
    check(reply == "running" && held == setOf("work-observer:2", "default:2", "network:2"))
    service.destroy()
    worker.runNext()
    check(held.isEmpty() && events.count { it == "stop:2:false" } == 1)
}

private fun rejectedCommitUnwindsEveryResource() = with(ScriptedHost()) {
    rejectCommit = true
    check(service.command(1, 1L, stop = false))
    worker.runNext()
    main.runNext()
    check(events.takeLast(4) == listOf("commit:1", "-network:1", "-default:1", "-work-observer:1"))
    check(held.isEmpty())
    worker.runNext()
    main.runNext()
    check(reply.startsWith("failed:"))
    check(events.takeLast(4) == listOf("abort:1", "retire:1", "failed:1", "release-service:1"))
}

private fun lateCompletionAndDoubleStop() = with(ScriptedHost()) {
    check(service.command(1, 1L, stop = false))
    worker.runNext()
    val late = main.take()
    check(!service.command(2, 1L, stop = true))
    check(!service.command(3, 1L, stop = true))
    worker.runNext()
    main.runNext()
    check(events.takeLast(3) == listOf("stop:2:true", "release-service:3", "complete-stop:2"))
    check(worker.isEmpty() && main.isEmpty())

    // Settings reserves a fresh generation after the stop generation.
    generation = 3L
    reply = "starting"
    events.clear()
    check(service.command(4, generation, stop = false))
    worker.runNext()
    main.runNext()
    check(events == listOf(
        "foreground:3", "open:3", "+work-observer:3", "+default:3", "+network:3",
        "refresh:3", "commit:3", "running:3", "vpn-ready:3",
    ))
    events.clear()
    late.run()
    check(service.command(5, 1L, stop = true)) // Delayed notification from the first host.
    check(events.isEmpty() && errors.isEmpty() && worker.isEmpty() && main.isEmpty())
    check(held == setOf("work-observer:3", "default:3", "network:3"))
    check(reply == "running" && service.watchingNetwork)
    createActivity()
    check(events == listOf("mount"))

    events.clear()
    check(!service.command(6, 3L, stop = true))
    check(!service.command(7, 3L, stop = true))
    createActivity()
    check(held.isEmpty())
    worker.runNext()
    main.runNext()
    service.destroy()
    createActivity()
    check(events == listOf(
        "-network:3", "-default:3", "-work-observer:3", "mount",
        "stop:4:true", "release-service:7", "complete-stop:4", "mount",
    ))
    check(worker.isEmpty() && main.isEmpty() && errors.isEmpty())
}

private fun missingIdentity() = with(ScriptedHost()) {
    identity = false
    createActivity()
    check(events == listOf("mount"))
    check(!service.command(1, 0L, stop = false))
    worker.runNext()
    main.runNext()
    check(events == listOf("mount", "foreground:1", "open:1", "release-service:1"))
}

private fun quietAndOverlappingWork() {
    val work = WorkDeadlines()
    check(!work.active)
    check(work.change("send", true, 0) == 15_000L)
    check(work.change("send", true, 100) == null)
    check(work.change("copy", true, 1_000) == 15_000L)
    check(work.change("send", true, 6_000) == 15_000L)
    check(work.change("send", false, 7_000) == 9_000L)
    check(work.change("copy", false, 8_000) == 0L)
    check(!work.active)
    work.change("stalled", true, 9_000)
    check(work.change("stalled", false, 25_000) == null && !work.active)
}

fun main() {
    quietAndOverlappingWork()
    failedSecondRegistration()
    rejectedCommitUnwindsEveryResource()
    lateCompletionAndDoubleStop()
    missingIdentity()
    println("Android host lifecycle passed")
}
