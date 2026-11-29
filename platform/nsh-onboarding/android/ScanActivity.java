package org.miocube.onboarding;

import android.Manifest;
import android.app.Activity;
import android.content.pm.PackageManager;
import android.graphics.ImageFormat;
import android.hardware.Camera;
import android.os.Bundle;
import android.os.SystemClock;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.widget.Toast;
import java.io.IOException;

@SuppressWarnings("deprecation")
public final class ScanActivity extends Activity implements SurfaceHolder.Callback {
    static { System.loadLibrary("nsh"); }
    private static native boolean requested();
    private static native String decode(byte[] image, int width, int height);

    private Camera camera;
    private long lastFrame;

    @Override public void onCreate(Bundle saved) {
        super.onCreate(saved);
        if (!requested()) {
            finish();
            return;
        }
        if (checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
            showPreview();
        } else {
            requestPermissions(new String[] { Manifest.permission.CAMERA }, 1);
        }
    }

    @Override public void onRequestPermissionsResult(int request, String[] names, int[] decisions) {
        super.onRequestPermissionsResult(request, names, decisions);
        if (request == 1 && decisions.length > 0 && decisions[0] == PackageManager.PERMISSION_GRANTED) {
            showPreview();
        } else {
            finish();
        }
    }

    private void showPreview() {
        SurfaceView surface = new SurfaceView(this);
        surface.getHolder().addCallback(this);
        setContentView(surface);
    }

    @Override public void surfaceCreated(SurfaceHolder holder) {
        try {
            camera = Camera.open();
            Camera.Parameters parameters = camera.getParameters();
            parameters.setPreviewFormat(ImageFormat.NV21);
            if (parameters.getSupportedFocusModes().contains(Camera.Parameters.FOCUS_MODE_CONTINUOUS_PICTURE)) {
                parameters.setFocusMode(Camera.Parameters.FOCUS_MODE_CONTINUOUS_PICTURE);
            }
            camera.setParameters(parameters);
            Camera.Size size = camera.getParameters().getPreviewSize();
            camera.setDisplayOrientation(90);
            camera.setPreviewDisplay(holder);
            camera.setPreviewCallback((data, ignored) -> {
                long now = SystemClock.elapsedRealtime();
                if (now - lastFrame < 250) return;
                lastFrame = now;
                if (decode(data, size.width, size.height) != null) finish();
            });
            camera.startPreview();
        } catch (IOException | RuntimeException failure) {
            Toast.makeText(this, "无法打开相机，请尝试粘贴邀请链接。", Toast.LENGTH_LONG).show();
            finish();
        }
    }

    @Override public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {}

    @Override public void surfaceDestroyed(SurfaceHolder holder) {
        releaseCamera();
    }

    @Override protected void onPause() {
        releaseCamera();
        super.onPause();
    }

    private void releaseCamera() {
        if (camera == null) return;
        camera.setPreviewCallback(null);
        camera.stopPreview();
        camera.release();
        camera = null;
    }
}
