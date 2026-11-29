package org.miocube.onboarding;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.OutputStream;

public final class SaveActivity extends Activity {
    static { System.loadLibrary("nsh"); }
    private static native String requestedFile();
    private static native void completed(boolean saved);
    private String source;

    @Override public void onCreate(Bundle saved) {
        super.onCreate(saved);
        source = saved == null ? requestedFile() : saved.getString("source");
        if (source == null) {
            finish();
            return;
        }
        if (saved == null) {
            Intent picker = new Intent(Intent.ACTION_CREATE_DOCUMENT);
            picker.addCategory(Intent.CATEGORY_OPENABLE);
            picker.setType("text/plain");
            picker.putExtra(Intent.EXTRA_TITLE, "MioCube-恢复卡.txt");
            startActivityForResult(picker, 1);
        }
    }

    @Override protected void onSaveInstanceState(Bundle saved) {
        saved.putString("source", source);
        super.onSaveInstanceState(saved);
    }

    @Override protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        boolean saved = false;
        if (request == 1 && result == RESULT_OK && data != null && data.getData() != null) {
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
        completed(saved);
        finish();
    }
}
