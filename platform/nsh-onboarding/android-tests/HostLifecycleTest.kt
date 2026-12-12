package org.miocube.onboarding

// JVM test: drive the Activity and service policies with scripted JNI replies.
// The Rust lease tests own generation admission and client reuse.
fun main() {
    val events = mutableListOf<String>()
    var identity: String? = "saved-node"
    var blocked = false
    var running = false

    fun createActivity() {
        openWorkbench(
            mount = { events.add("mount") },
            hasIdentity = { identity != null },
            blocksAutoStart = { blocked },
            isRunning = { running },
            requestStart = { events.add("auto-start") },
        )
    }

    fun deliver(reply: String) = deliverHostReply(
        reply,
        updateResources = {
            if (it != running) events.add(if (it) "acquire:$identity" else "release-resources")
            running = it
        },
        releaseService = { events.add("release-service") },
        completeStop = { events.add("complete-stop") },
    )

    // Cold failure releases the service without acknowledging a user stop.
    createActivity()
    check(deliver("starting") == HostCommand.Start)
    check(deliver("failed:节点打开失败") == null)
    blocked = true
    check(events == listOf("mount", "auto-start", "release-service"))

    // An Activity created while the failure is visible must not retry on its own.
    events.clear()
    createActivity()
    check(events == listOf("mount"))

    // Settings explicitly reserves another generation on this same workbench.
    blocked = false
    check(deliver("starting") == HostCommand.Start)
    deliver("running")
    check(events == listOf("mount", "acquire:saved-node"))
    createActivity()
    check(events == listOf("mount", "acquire:saved-node", "mount"))

    events.clear()
    blocked = true
    check(deliver("stopping") == HostCommand.Stop)
    createActivity()
    check(events == listOf("release-resources", "mount"))
    check(deliver("stopped") == null)
    createActivity()
    check(events == listOf("release-resources", "mount", "release-service", "complete-stop", "mount"))

    identity = null
    blocked = false
    events.clear()
    createActivity()
    check(events == listOf("mount"))
    println("Android host lifecycle passed")
}
