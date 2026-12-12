package org.miocube.onboarding

import android.Manifest
import android.app.Activity
import android.content.pm.PackageManager
import android.graphics.ImageFormat
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.widget.Toast
import java.io.IOException
import java.util.UUID
import java.util.concurrent.atomic.AtomicLong

@Suppress("DEPRECATION")
class ScanActivity : Activity(), SurfaceHolder.Callback {
    private var holder: SurfaceHolder? = null
    private var resumed = false
    private var scanning = false
    private val generation = AtomicLong()

    // All Camera operations, including preview and decode, belong to worker.
    private var camera: android.hardware.Camera? = null

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        NativeAndroidBridge.loadLibrary()
        scanning = if (state == null) requested()
            else state.getString("process") == process && state.getBoolean("scanning")
        if (!scanning) {
            finish()
            return
        }
        if (checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
            showPreview()
        } else if (state == null) {
            requestPermissions(arrayOf(Manifest.permission.CAMERA), CAMERA_REQUEST)
        }
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, results: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, results)
        if (requestCode != CAMERA_REQUEST) return
        if (results.firstOrNull() == PackageManager.PERMISSION_GRANTED) showPreview() else finish()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putBoolean("scanning", scanning)
        outState.putString("process", process)
        super.onSaveInstanceState(outState)
    }

    private fun showPreview() {
        setContentView(SurfaceView(this).also { it.holder.addCallback(this) })
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        this.holder = holder
        syncPreview()
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        this.holder = null
        syncPreview()
    }

    override fun onResume() {
        super.onResume()
        resumed = true
        syncPreview()
    }

    override fun onPause() {
        resumed = false
        syncPreview()
        super.onPause()
    }

    override fun onDestroy() {
        generation.incrementAndGet()
        worker.post { releaseCamera() }
        super.onDestroy()
    }

    private fun syncPreview() {
        val current = generation.incrementAndGet()
        val surface = holder.takeIf { resumed && scanning && !isFinishing }
        worker.post {
            if (current != generation.get()) return@post
            releaseCamera()
            if (surface != null) openCamera(surface, current)
        }
    }

    private fun openCamera(surface: SurfaceHolder, current: Long) {
        try {
            val opened = android.hardware.Camera.open()
            camera = opened
            opened.parameters = opened.parameters.apply {
                previewFormat = ImageFormat.NV21
                // Select the largest supported frame that fits the JNI luminance budget.
                val size = supportedPreviewSizes.filter { it.width.toLong() * it.height <= MAX_PIXELS }
                    .maxByOrNull { it.width.toLong() * it.height }
                    ?: throw IOException("No bounded QR preview size")
                setPreviewSize(size.width, size.height)
                val continuousFocus = android.hardware.Camera.Parameters.FOCUS_MODE_CONTINUOUS_PICTURE
                if (supportedFocusModes?.contains(continuousFocus) == true) {
                    focusMode = continuousFocus
                }
            }
            val size = opened.parameters.previewSize
            val pixels = size.width.toLong() * size.height
            if (pixels !in 1L..MAX_PIXELS.toLong()) throw IOException("Invalid QR preview size")
            opened.setDisplayOrientation(90)
            opened.setPreviewDisplay(surface)
            opened.startPreview()
            nextFrame(opened, size.width, size.height, pixels.toInt(), current)
        } catch (_: IOException) {
            cameraUnavailable(current)
        } catch (_: RuntimeException) {
            cameraUnavailable(current)
        }
    }

    private fun nextFrame(opened: android.hardware.Camera, width: Int, height: Int, pixels: Int, current: Long) {
        if (current != generation.get() || camera !== opened) return
        // One shot is cleared by Camera before the callback. Nothing is rearmed while decoding.
        opened.setOneShotPreviewCallback { frame, _ ->
            if (current != generation.get() || camera !== opened) return@setOneShotPreviewCallback
            val value = if (frame != null && frame.size >= pixels) {
                decode(frame.copyOfRange(0, pixels), width, height)
            } else null
            if (value != null) {
                runOnUiThread {
                    if (current == generation.get() && scanning && resumed && !isFinishing && !isDestroyed &&
                        deliver(value)) {
                        scanning = false
                        generation.incrementAndGet()
                        finish()
                    }
                }
            } else {
                worker.postDelayed({
                    try {
                        nextFrame(opened, width, height, pixels, current)
                    } catch (_: RuntimeException) {
                        cameraUnavailable(current)
                    }
                }, FRAME_INTERVAL_MS)
            }
        }
    }

    private fun cameraUnavailable(current: Long) {
        releaseCamera()
        runOnUiThread {
            if (current == generation.get() && !isFinishing && !isDestroyed) {
                Toast.makeText(this, "无法打开相机，请尝试粘贴邀请链接。", Toast.LENGTH_LONG).show()
                finish()
            }
        }
    }

    private fun releaseCamera() {
        val opened = camera ?: return
        camera = null
        runCatching { opened.setPreviewCallback(null) }
        runCatching { opened.stopPreview() }
        runCatching { opened.release() }
    }

    private companion object {
        const val CAMERA_REQUEST = 1
        const val MAX_PIXELS = 1280 * 720
        const val FRAME_INTERVAL_MS = 250L
        val process = UUID.randomUUID().toString()
        val worker by lazy {
            val thread = HandlerThread("MioCube-QR").apply { start() }
            Handler(thread.looper)
        }

        @JvmStatic external fun requested(): Boolean
        @JvmStatic external fun decode(yPlane: ByteArray, width: Int, height: Int): String?
        @JvmStatic external fun deliver(code: String): Boolean
    }
}
