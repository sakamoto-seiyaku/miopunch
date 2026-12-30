package org.miocube.onboarding

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.net.VpnService
import android.os.Build
import android.os.Bundle
import android.util.Log
import android.view.Gravity
import android.view.View
import android.view.WindowInsetsController
import android.widget.FrameLayout
import android.widget.TextView
import android.widget.Toast
import android.window.OnBackInvokedCallback
import android.window.OnBackInvokedDispatcher
import com.longbridge.nsh.NshView
import java.io.File
import java.io.IOException
import java.util.concurrent.Executors

// A rejected service intent leaves the stopped lease actionable in the mounted UI.
internal fun openWorkbench(
    mount: () -> Unit,
    hasIdentity: () -> Boolean,
    blocksAutoStart: () -> Boolean,
    isRunning: () -> Boolean,
    requestStart: () -> Unit,
) {
    mount()
    if (hasIdentity() && !blocksAutoStart() && !isRunning()) requestStart()
}

@Suppress("DEPRECATION")
class MioCubeAppActivity : Activity() {
    private var nshView: NshView? = null
    private var backHost: BackHost? = null
    private var workbenchResumed = false
    private var preferredDarkBars: Boolean? = null
    private var lastUiModeNight: Int = Configuration.UI_MODE_NIGHT_UNDEFINED
    private var clipboardListenerGeneration = 0L
    private var pendingPick: Long? = null
    private var pendingConsent = false
    private var deliveryInProgress = false
    private val pendingIntents = ArrayDeque<Pair<Intent, Boolean>>()

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        lastUiModeNight = resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK
        pendingConsent = state?.getBoolean(CONSENT_PENDING) == true
        if (state?.containsKey(PICK_ID) == true) pendingPick = state.getLong(PICK_ID)
        val queued = if (Build.VERSION.SDK_INT >= 33) {
            state?.getParcelableArrayList(QUEUED_INTENTS, Intent::class.java)
        } else {
            state?.getParcelableArrayList<Intent>(QUEUED_INTENTS)
        }
        val linkFlags = state?.getBooleanArray(QUEUED_LINKS)
        queued?.forEachIndexed { index, intent -> pendingIntents.add(intent to (linkFlags?.getOrNull(index) ?: false)) }
        val mirror = AndroidNotificationBridge.isMirror(intent)
        if (mirror && state == null) AndroidNotificationBridge.mirrorIntent(intent, hide = false)
        if (!mirror && queued.isNullOrEmpty()) pendingIntents.add(intent to (state == null))

        try {
            NshShell.edgeToEdge(this)
            try {
                NativeAndroidBridge.initAppContext(this)
            } catch (failure: RuntimeException) {
                return showFatalBridgeError(failure)
            }
            val app = applicationContext
            fileCopies.execute {
                try {
                    AndroidFileBridge.reconcileSendStaging(app)
                } catch (error: Exception) {
                    Log.e("MioCube", "Send staging cleanup failed", error)
                    runOnUiThread {
                        Toast.makeText(app, "未能清理上次发送的暂存文件，请检查存储空间。", Toast.LENGTH_LONG).show()
                    }
                }
            }
            NativeAndroidBridge.registerWorkbench(this)
            openWorkbench(
                mount = ::mount,
                hasIdentity = { HostService.hasIdentity(this) },
                blocksAutoStart = { mirror || NativeAndroidBridge.nativeIsHostStopRequested() },
                isRunning = { NativeAndroidBridge.nativeIsHostRunning() },
                requestStart = { HostService.start(this) },
            )
        } catch (failure: LinkageError) {
            showFatalBridgeError(failure)
        }
    }

    private fun mount() {
        val view = NshView(this)
        nshView = view
        NshShell.prepare(view)
        if (Build.VERSION.SDK_INT >= 33) {
            val container = BackHost(view)
            backHost = container
            setContentView(container)
        } else {
            setContentView(view)
        }
        while (pendingIntents.isNotEmpty()) {
            val (incoming, forwardLink) = pendingIntents.removeFirst()
            view.handleNotificationIntent(incoming)
            if (forwardLink) view.handleUrlSchemeIntent(incoming)
        }
        NativeAndroidBridge.runWorkbench(view)

        if (Build.VERSION.SDK_INT >= 33 &&
            !getPreferences(MODE_PRIVATE).getBoolean(NOTIFICATION_ASKED, false) &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            getPreferences(MODE_PRIVATE).edit().putBoolean(NOTIFICATION_ASKED, true).apply()
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), NOTIFICATION_REQUEST)
        }
    }

    private fun destroyWorkbench() {
        backHost?.unregister()
        backHost = null
        nshView?.destroy()
        nshView = null
    }

    private fun showFatalBridgeError(failure: Throwable) {
        Log.e("MioCube", "Android JNI unavailable", failure)
        destroyWorkbench()
        setContentView(TextView(this).apply {
            gravity = Gravity.CENTER
            textSize = 17f
            text = "MioCube 的 Android 节点组件不可用。"
        })
    }

    override fun onResume() {
        super.onResume()
        NativeAndroidBridge.attachResumed(this)
        AndroidNotificationBridge.refresh()
        if (hasWindowFocus()) NativeAndroidBridge.attach(this)
        workbenchResumed = true
        backHost?.sync()
        updateClipboardListener()
        val currentNight = resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK
        if (lastUiModeNight != Configuration.UI_MODE_NIGHT_UNDEFINED && currentNight != lastUiModeNight) {
            lastUiModeNight = currentNight
            preferredDarkBars = null
            NshShell.systemBars(this)
        } else {
            (preferredDarkBars ?: NativeAndroidBridge.latestDarkBars)?.let(::applySystemBarAppearance)
        }
    }

    private fun detachClipboardListener() {
        val previous = clipboardListenerGeneration
        clipboardListenerGeneration = 0
        if (previous != 0L) AndroidClipboardBridge.detach(this, previous)
    }

    internal fun updateClipboardListener() {
        val active = NativeAndroidBridge.clipboardSessionGeneration
        val desired = if (nshView != null && workbenchResumed && hasWindowFocus() &&
            NativeAndroidBridge.canUseClipboard(active)) active else 0L
        if (desired == clipboardListenerGeneration) return
        detachClipboardListener()
        if (desired != 0L) {
            clipboardListenerGeneration = desired
            AndroidClipboardBridge.attach(this, desired)
            // Focus also wakes a deferred write when the clipboard is empty or owned.
            NativeAndroidBridge.nativeOnClipboardChanged(desired)
        }
    }

    override fun onPause() {
        workbenchResumed = false
        backHost?.unregister()
        detachClipboardListener()
        NativeAndroidBridge.detachResumed(this)
        NativeAndroidBridge.detach(this)
        super.onPause()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus && workbenchResumed) NativeAndroidBridge.attach(this)
        else NativeAndroidBridge.detach(this)
        updateClipboardListener()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        if (AndroidNotificationBridge.isMirror(intent)) {
            AndroidNotificationBridge.mirrorIntent(intent, hide = false)
            return
        }
        setIntent(intent)
        val view = nshView
        if (view == null) {
            pendingIntents.add(intent to true)
        } else {
            view.handleNotificationIntent(intent)
            view.handleUrlSchemeIntent(intent)
        }
    }

    override fun onConfigurationChanged(config: Configuration) {
        super.onConfigurationChanged(config)
        val currentNight = config.uiMode and Configuration.UI_MODE_NIGHT_MASK
        val nightChanged =
            lastUiModeNight != Configuration.UI_MODE_NIGHT_UNDEFINED && currentNight != lastUiModeNight
        lastUiModeNight = currentNight
        if (nightChanged) {
            // Do not re-apply stale startup bar appearance after night-mode changed;
            // let NshShell apply initial bars and Rust's reactive effect push the authoritative state.
            preferredDarkBars = null
        }
        NshShell.systemBars(this)
        nshView?.let(NshShell::applyAppBars)
        if (!nightChanged) {
            preferredDarkBars?.let(::applySystemBarAppearance)
        }
    }

    internal fun applySystemBarAppearance(dark: Boolean) {
        preferredDarkBars = dark
        lastUiModeNight = resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK
        if (isFinishing || isDestroyed) return
        if (Build.VERSION.SDK_INT >= 30) {
            val mask = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS or
                WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS
            val appearance = if (dark) 0 else mask
            window.insetsController?.setSystemBarsAppearance(appearance, mask)
        } else {
            val decor = window.decorView
            val lightFlags = View.SYSTEM_UI_FLAG_LIGHT_STATUS_BAR or
                View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR
            decor.systemUiVisibility = if (dark) {
                decor.systemUiVisibility and lightFlags.inv()
            } else {
                decor.systemUiVisibility or lightFlags
            }
        }
    }

    internal fun updateBackRegistration(viewId: Int, canConsumeBack: Boolean) {
        if (nshView?.id == viewId) backHost?.sync(canConsumeBack)
    }

    @android.annotation.TargetApi(33)
    private inner class BackHost(private val content: NshView) : FrameLayout(this@MioCubeAppActivity) {
        private val dispatcher = this@MioCubeAppActivity.onBackInvokedDispatcher
        private var available = false
        private var registered = false
        private val callback = OnBackInvokedCallback {
            if (registered) content.handleBack()
        }

        init {
            addView(content)
        }

        // NSH 0.6.1 also tries to register directly. Only the Activity owns
        // the window callback; leave descendant dispatch (e.g. inputs) alone.
        override fun findOnBackInvokedDispatcherForChild(child: View, requester: View): OnBackInvokedDispatcher? =
            if (requester === content) null else super.findOnBackInvokedDispatcherForChild(child, requester)

        override fun onAttachedToWindow() {
            super.onAttachedToWindow()
            sync()
        }

        override fun onDetachedFromWindow() {
            unregister()
            super.onDetachedFromWindow()
        }

        fun sync(canConsumeBack: Boolean = available) {
            available = canConsumeBack
            if (!available || !workbenchResumed || !isAttachedToWindow || backHost !== this) {
                unregister()
            } else if (!registered) {
                dispatcher.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT, callback)
                registered = true
            }
        }

        fun unregister() {
            if (!registered) return
            dispatcher.unregisterOnBackInvokedCallback(callback)
            registered = false
        }
    }

    @Deprecated("Legacy Activity back callback before API 33")
    override fun onBackPressed() {
        if (Build.VERSION.SDK_INT < 33 && nshView?.handleBack() == true) return
        super.onBackPressed()
    }

    internal fun requestVpnConsent(): Boolean {
        if (pendingConsent) return false
        return try {
            val intent = VpnService.prepare(this)
            if (intent == null) {
                NativeAndroidBridge.deliverVpnConsent(true)
            } else {
                pendingConsent = true
                startActivityForResult(intent, VPN_CONSENT_REQUEST)
            }
            true
        } catch (_: RuntimeException) {
            pendingConsent = false
            false
        }
    }

    internal fun pickFileForSend(requestId: Long): Boolean {
        if (pendingPick != null || deliveryInProgress) return false
        val picker = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        pendingPick = requestId
        return try {
            startActivityForResult(picker, PICK_REQUEST)
            true
        } catch (_: RuntimeException) {
            pendingPick = null
            false
        }
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        // NSH's platform pickers own their own Fragment results.
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == VPN_CONSENT_REQUEST) {
            if (pendingConsent) NativeAndroidBridge.deliverVpnConsent(resultCode == RESULT_OK)
            pendingConsent = false
            return
        }
        if (requestCode != PICK_REQUEST) return
        val requestId = pendingPick ?: return
        pendingPick = null
        val uri = data?.data?.takeIf { resultCode == RESULT_OK }
        val app = applicationContext
        deliveryInProgress = true
        fileCopies.execute {
            try {
                if (uri == null) {
                    deliverFile(requestId, error = "已取消文件选择。")
                } else {
                    val file = try {
                        AndroidFileBridge.copyContentUriToStaging(app, uri)
                    } catch (_: IOException) {
                        null
                    } catch (_: RuntimeException) {
                        null
                    }
                    if (file != null) deliverFile(requestId, file)
                    else deliverFile(requestId, error = "无法读取选中的文件。")
                }
            } finally {
                runOnUiThread { deliveryInProgress = false }
            }
        }
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, results: IntArray) {
        // The framework dispatches NSH's Fragment-scoped permission requests.
        super.onRequestPermissionsResult(requestCode, permissions, results)
        if (requestCode == NOTIFICATION_REQUEST) AndroidNotificationBridge.refresh()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putBoolean(CONSENT_PENDING, pendingConsent)
        pendingPick?.let { outState.putLong(PICK_ID, it) }
        outState.putParcelableArrayList(QUEUED_INTENTS, ArrayList(pendingIntents.map { it.first }))
        outState.putBooleanArray(QUEUED_LINKS, pendingIntents.map { it.second }.toBooleanArray())
        super.onSaveInstanceState(outState)
    }

    override fun onDestroy() {
        detachClipboardListener()
        NativeAndroidBridge.detachResumed(this)
        NativeAndroidBridge.detach(this)
        NativeAndroidBridge.unregisterWorkbench(this)
        destroyWorkbench()
        if (!isChangingConfigurations && pendingConsent) NativeAndroidBridge.deliverVpnConsent(false)
        if (!isChangingConfigurations) pendingPick?.let { id ->
            fileCopies.execute { deliverFile(id, error = "已取消文件选择。") }
        }
        super.onDestroy()
    }

    private companion object {
        const val VPN_CONSENT_REQUEST = 43
        const val CONSENT_PENDING = "vpnConsentPending"
        const val PICK_REQUEST = 41
        const val NOTIFICATION_REQUEST = 42
        const val PICK_ID = "pickRequestId"
        const val QUEUED_INTENTS = "queuedNshIntents"
        const val QUEUED_LINKS = "queuedNshLinks"
        const val NOTIFICATION_ASKED = "notificationPermissionAsked"
        val fileCopies = Executors.newSingleThreadExecutor { Thread(null, it, "miocube-file-picker", 4L * 1024 * 1024) }

        fun deliverFile(requestId: Long, file: AndroidFileBridge.PickedFile? = null, error: String? = null) {
            try {
                NativeAndroidBridge.nativeDeliverPickedFile(requestId, file?.path, file?.displayName, error)
            } catch (failure: LinkageError) {
                file?.let { File(it.path).delete() }
                Log.e("MioCube", "Android file JNI unavailable", failure)
            } catch (failure: RuntimeException) {
                file?.let { File(it.path).delete() }
                Log.e("MioCube", "File delivery failed: ${failure.javaClass.simpleName}")
            }
        }
    }
}

/** AppActivity is final and its standalone hooks are package-private in pinned NSH v0.11.1. */
private object NshShell {
    private val devActivity = Class.forName("com.longbridge.nsh.DevActivity")
    private val edge = devActivity.getDeclaredMethod("edgeToEdge", Activity::class.java).apply { isAccessible = true }
    private val bars = devActivity.getDeclaredMethod("systemBars", Activity::class.java).apply { isAccessible = true }
    private val limits = NshView::class.java.getDeclaredMethod("useStandaloneLimits").apply { isAccessible = true }
    private val ownsBars = NshView::class.java.getDeclaredMethod("ownSystemBars").apply { isAccessible = true }
    private val mounter = NshView::class.java.getDeclaredMethod("mounter").apply { isAccessible = true }
    private val applyBars = mounter.returnType.getDeclaredMethod("applySystemBars").apply { isAccessible = true }

    fun edgeToEdge(activity: Activity) { edge.invoke(null, activity) }
    fun systemBars(activity: Activity) { bars.invoke(null, activity) }

    fun prepare(view: NshView) {
        limits.invoke(view)
        ownsBars.invoke(view)
    }

    fun applyAppBars(view: NshView) { applyBars.invoke(mounter.invoke(view)) }
}
