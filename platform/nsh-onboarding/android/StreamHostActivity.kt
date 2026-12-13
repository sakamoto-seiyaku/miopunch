package org.miocube.onboarding

import android.Manifest
import android.app.*
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.media.projection.MediaProjectionConfig
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.widget.Toast
import java.lang.ref.WeakReference
import moe.shizuku.api.ShizukuInputInjector
import org.miocube.onboarding.NativeAndroidBridge as Bridge

internal data class HostPlan(
    val codec: Int, val width: Int, val height: Int, val fps: Int, val bitrate: Int, val audio: Boolean,
    val constant: Boolean = false,
)

internal data class HostRequest(
    val id: Long, val plan: HostPlan, val peer: String, val opus: Boolean,
    var control: Boolean = false, var playback: Boolean = false,
    var defaultDisplayRequested: Boolean = false,
)

internal fun Context.unlocked(): Boolean =
    getSystemService(PowerManager::class.java)?.isInteractive == true &&
        getSystemService(KeyguardManager::class.java)?.isKeyguardLocked == false

class StreamHostActivity : Activity() {
    companion object {
        private const val REQUEST = 4721
        private var pending: HostRequest? = null
        private var current = WeakReference<StreamHostActivity>(null)

        internal fun busy() = pending != null || StreamHostService.active != null

        internal fun request(context: Context, foreground: Activity?, request: HostRequest) {
            check(context.unlocked()) { "请先解锁本机再共享屏幕。" }
            check(foreground !is StreamViewerActivity) { "请先结束本机的远程观看。" }
            pending?.let { cancel(context, it.id) }
            pending = request
            val intent = Intent(context, StreamHostActivity::class.java).putExtra("id", request.id)
            if (foreground is MioCubeAppActivity) {
                foreground.startActivity(intent)
                return
            }
            // Background nodes must wait for an explicit local notification tap.
            val manager = checkNotNull(context.getSystemService(NotificationManager::class.java))
            check(manager.areNotificationsEnabled()) { "请在本机打开 MioCube 后重试共享。" }
            val channel = "miocube.projection.request"
            manager.createNotificationChannel(NotificationChannel(channel, "屏幕共享请求", NotificationManager.IMPORTANCE_HIGH))
            val tap = PendingIntent.getActivity(context, request.id.toInt(), intent,
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_ONE_SHOT)
            manager.notify(REQUEST, Notification.Builder(context, channel)
                .setSmallIcon(android.R.drawable.ic_menu_view)
                .setContentTitle("MioCube · 屏幕共享请求")
                .setContentText("设备 ${request.peer.take(12)}… 请求观看，点按确认")
                .setContentIntent(tap).setAutoCancel(true).setTimeoutAfter(7500).build())
        }

        internal fun take(id: Long): HostRequest? {
            val request = pending?.takeIf { it.id == id } ?: return null
            pending = null
            return request
        }

        internal fun cancel(context: Context, id: Long) {
            if (take(id) != null) {
                context.getSystemService(NotificationManager::class.java)?.cancel(REQUEST)
            }
            current.get()?.takeIf { it.id == id }?.finish()
        }
    }

    private val id get() = intent.getLongExtra("id", 0)
    private val audioGranted get() = Build.VERSION.SDK_INT >= 29 &&
        checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Bridge.initAppContext(this)
        if (id == 0L) {
            if (savedInstanceState == null) options() else finish()
            return
        }
        val request = pending?.takeIf { it.id == id && Bridge.nativeProjectionCurrent(id) }
        if (request == null || !unlocked()) {
            if (request != null) Bridge.nativeProjectionStopped(id, "本机已锁屏。")
            finish()
            return
        }
        current = WeakReference(this)
        if (savedInstanceState?.getBoolean("asking") == true) {
            asking = true
            return
        }
        request.control = false
        request.playback = false
        val audio = request.opus && audioGranted
        val control = ShizukuInputInjector.authorized()
        val choices = mutableListOf<String>()
        if (audio) choices.add("共享允许录制的系统声音")
        if (control) choices.add("允许 Shizuku 控制及文本粘贴（会替换剪贴板）")
        AlertDialog.Builder(this)
            .setTitle("向设备 ${request.peer.take(12)}… 共享屏幕？")
            .apply {
                if (choices.isEmpty()) setMessage("本次仅供观看。")
                else setMultiChoiceItems(choices.toTypedArray(), BooleanArray(choices.size)) { _, index, checked ->
                    if (audio && index == 0) request.playback = checked else request.control = checked
                }
            }
            .setPositiveButton("继续") { _, _ -> ask() }
            .setNegativeButton("拒绝") { _, _ -> userDenied() }
            .setOnCancelListener { userDenied() }
            .show()
    }

    private fun options() {
        val actions = mutableListOf<String>()
        if (Build.VERSION.SDK_INT >= 29) actions.add(if (audioGranted) "系统声音 · 已授权" else "授权系统声音")
        actions.add(if (ShizukuInputInjector.authorized()) "Shizuku · 已授权" else "授权 Shizuku 控制")
        AlertDialog.Builder(this).setTitle("共享前授权，每次共享时单独选择")
            .setItems(actions.toTypedArray()) { _, index ->
                if (index == actions.lastIndex) {
                    if (!ShizukuInputInjector.requestPermission()) {
                        Toast.makeText(this, "请先安装并启动 Shizuku。", Toast.LENGTH_LONG).show()
                    }
                    finish()
                } else if (!audioGranted) {
                    requestPermissions(arrayOf(Manifest.permission.RECORD_AUDIO), REQUEST)
                } else finish()
            }
            .setOnCancelListener { finish() }.show()
    }

    override fun onRequestPermissionsResult(code: Int, permissions: Array<out String>, results: IntArray) {
        super.onRequestPermissionsResult(code, permissions, results)
        finish()
    }

    private var asking = false

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putBoolean("asking", asking)
        super.onSaveInstanceState(outState)
    }

    private fun ask() {
        if (!Bridge.nativeProjectionCurrent(id) || !unlocked()) return userDenied()
        runCatching {
            val manager = checkNotNull(getSystemService(MediaProjectionManager::class.java))
            val capture = if (Build.VERSION.SDK_INT >= 34) {
                manager.createScreenCaptureIntent(MediaProjectionConfig.createConfigForDefaultDisplay())
            } else manager.createScreenCaptureIntent()
            pending?.takeIf { it.id == id }?.defaultDisplayRequested = true
            asking = true
            startActivityForResult(capture, REQUEST)
        }.onFailure {
            Bridge.nativeProjectionStopped(id, "无法打开系统录屏授权。")
            finish()
        }
    }

    private fun userDenied() {
        Bridge.nativeProjectionConsent(id, false)
        Toast.makeText(this, "已拒绝本次屏幕共享。", Toast.LENGTH_SHORT).show()
        finish()
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != REQUEST) return
        if (resultCode != RESULT_OK || data == null || !unlocked()) return userDenied()
        if (Bridge.nativeProjectionConsent(id, true)) {
            runCatching {
                startForegroundService(Intent(this, StreamHostService::class.java)
                    .putExtra("id", id).putExtra("code", resultCode).putExtra("data", data))
            }.onFailure { Bridge.nativeProjectionStopped(id, "无法启动屏幕共享前台服务。") }
        }
        finish()
    }
}
