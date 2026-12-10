package org.miocube.onboarding;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;
import java.io.File;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.OutputStream;

public final class SaveActivity extends Activity {
    static { System.loadLibrary("nsh"); }
    private static native String requestedFile();
    private static native void completed(boolean saved);
    private String source;
    private boolean resultReported;

    @Override public void onCreate(Bundle saved) {
        super.onCreate(saved);
        source = saved == null ? requestedFile() : saved.getString("source");
        resultReported = saved != null && saved.getBoolean("resultReported", false);
        if (source == null || source.isEmpty()) {
            resultReported = true;
            finish();
            return;
        }
        if (saved == null) {
            Intent picker = new Intent(Intent.ACTION_CREATE_DOCUMENT);
            picker.addCategory(Intent.CATEGORY_OPENABLE);
            picker.setType("text/plain");
            picker.putExtra(Intent.EXTRA_TITLE, "MioCube-恢复卡.txt");
            try {
                startActivityForResult(picker, 1);
            } catch (RuntimeException failure) {
                // Covers ActivityNotFoundException and other runtime launch failures.
                cleanupSource();
                reportCompleted(false);
                finish();
            }
        }
    }

    @Override protected void onSaveInstanceState(Bundle saved) {
        saved.putString("source", source);
        saved.putBoolean("resultReported", resultReported);
        super.onSaveInstanceState(saved);
    }

    @Override protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        boolean saved = false;
        try {
            if (request == 1 && result == RESULT_OK && data != null && data.getData() != null && source != null) {
                try (FileInputStream input = new FileInputStream(source);
                     OutputStream output = getContentResolver().openOutputStream(data.getData(), "w")) {
                    if (output != null) {
                        byte[] buffer = new byte[4096];
                        int length;
                        while ((length = input.read(buffer)) != -1) output.write(buffer, 0, length);
                        output.flush();
                        saved = true;
                    }
                } catch (IOException | RuntimeException failure) {
                    saved = false;
                }
            }
        } finally {
            cleanupSource();
            reportCompleted(saved);
            finish();
        }
    }

    @Override protected void onDestroy() {
        if (!isChangingConfigurations()) {
            cleanupSource();
            if (!resultReported) {
                reportCompleted(false);
            }
        }
        super.onDestroy();
    }

    private void reportCompleted(boolean saved) {
        if (!resultReported) {
            resultReported = true;
            completed(saved);
        }
    }

    private void cleanupSource() {
        String path = source;
        source = null;
        if (path == null || path.isEmpty()) return;
        try {
            new File(path).delete();
        } catch (RuntimeException ignored) {
            // Best-effort cleanup of staged plaintext recovery card.
        }
    }
}
