// SPDX-License-Identifier: GPL-3.0-or-later
package org.trames.jitlab;

import android.app.Activity;
import android.graphics.Bitmap;
import android.graphics.Matrix;
import android.os.Bundle;
import android.os.ParcelFileDescriptor;
import android.view.*;
import android.widget.*;
import java.io.IOException;

public final class Main extends Activity {
    static { System.loadLibrary("android_jit"); }
    private static native void start(int directory);
    private static native long render(Bitmap bitmap, long revision);
    private static native void tap(int x, int y);

    // One test session per process, including Activity recreation.
    private static boolean started;
    private static volatile boolean finished;
    private long revision;
    private final Bitmap bitmap = Bitmap.createBitmap(1024, 768, Bitmap.Config.ARGB_8888);

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        FrameLayout root = new FrameLayout(this);
        ImageView view = new ImageView(this);
        bitmap.setHasAlpha(false);
        view.setImageBitmap(bitmap);
        view.setScaleType(ImageView.ScaleType.FIT_CENTER);
        root.addView(view);
        TextView status = new TextView(this);
        status.setTextSize(19);
        status.setGravity(Gravity.CENTER);
        status.setText("Trames   /   Android 13   ·   JIT v2");
        root.addView(status);
        setContentView(root);
        getWindow().getInsetsController().hide(WindowInsets.Type.systemBars());
        if (!getFileStreamPath("store").isDirectory()) {
            status.setText("Waiting for Android image");
            return;
        }
        if (!started) {
            try (ParcelFileDescriptor dir = ParcelFileDescriptor.open(
                    getFilesDir(), ParcelFileDescriptor.MODE_READ_ONLY)) {
                int fd = dir.detachFd();
                started = true;
                new Thread(null, () -> {
                    start(fd);
                    finished = true;
                }, "Android13", 8L << 20).start();
            } catch (IOException e) {
                status.setText(e.toString());
                return;
            }
        }
        view.setOnTouchListener((v, event) -> {
            if (event.getActionMasked() == MotionEvent.ACTION_UP && revision != 0) {
                Matrix inverse = new Matrix();
                if (!view.getImageMatrix().invert(inverse)) return false;
                float[] p = {event.getX(), event.getY()};
                inverse.mapPoints(p);
                if (p[0] >= 0 && p[0] < bitmap.getWidth()
                        && p[1] >= 0 && p[1] < bitmap.getHeight()) {
                    tap((int)p[0], (int)p[1]);
                }
            }
            return true;
        });
        view.post(new Runnable() {
            @Override public void run() {
                if (isDestroyed()) return;
                if (finished) {
                    getWindow().clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
                    status.setText("Session ended · see files/boot.log");
                    status.setVisibility(View.VISIBLE);
                    return;
                }
                long id = render(bitmap, revision);
                if (id != revision) {
                    revision = id;
                    view.invalidate();
                    status.setVisibility(View.GONE);
                }
                view.postDelayed(this, 32);
            }
        });
    }
}
