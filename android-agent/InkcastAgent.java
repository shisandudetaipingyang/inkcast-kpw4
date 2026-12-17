// InkCast v1 Android zero-compression screen capture & input injection agent.
// Runs via: adb shell CLASSPATH=/data/local/tmp/inkcast-agent.jar app_process / InkcastAgent <host> <port> <token_hex>
// Identity: UID 0 (root in Redroid) or UID 2000 (com.android.shell via ADB) — both hold
// INJECT_EVENTS and READ_FRAME_BUFFER/ACCESS_SURFACE_FLINGER on Android 11-14.
// Fails closed with explicit AGENT_ERR_* status codes if capture or injection permission is denied.

import android.graphics.PixelFormat;
import android.graphics.Rect;
import android.hardware.input.InputManager;
import android.media.Image;
import android.media.ImageReader;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.os.Looper;
import android.os.SystemClock;
import android.view.InputDevice;
import android.view.InputEvent;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.Surface;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.lang.reflect.Method;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.ByteBuffer;

public final class InkcastAgent {
    private static final int TARGET_W = 1072;
    private static final int TARGET_H = 1448;

    private static final int PKT_READY  = 0x01;
    private static final int PKT_RGBA   = 0x02;
    private static final int PKT_ERROR  = 0x7F;

    private static final int CMD_TOUCH  = 0x10;
    private static final int CMD_KEY    = 0x11;
    private static final int CMD_SLEEP  = 0x12;
    private static final int CMD_FORCE  = 0x13;

    private static Method mCreateDisplay, mSetSurface, mSetProj, mSetLayerStack;
    private static Method mOpenTx, mCloseTx, mDestroyDisplay;
    private static InputManager inputMgr;
    private static Method mInjectInput;

    private static IBinder virtualDisplay;
    private static ImageReader reader;
    private static HandlerThread capThread;
    private static Handler capHandler;
    private static volatile DataOutputStream out;
    private static final Object outLock = new Object();
    private static volatile boolean sleeping = false;
    private static long touchDownTime = 0L;
    private static byte[] frameScratch = new byte[TARGET_W * TARGET_H * 4];

    public static void main(String[] args) {
        String host = args.length > 0 ? args[0] : "127.0.0.1";
        int port = args.length > 1 ? Integer.parseInt(args[1]) : 9766;
        String authHex = args.length > 2 ? args[2] : "";

        if (Looper.getMainLooper() == null) {
            Looper.prepareMainLooper();
        }
        try {
            initReflection();
        } catch (Throwable t) {
            System.err.println("AGENT_ERR_REFLECTION_FAILED: " + t);
            System.exit(10);
        }

        capThread = new HandlerThread("inkcast-cap");
        capThread.start();
        capHandler = new Handler(capThread.getLooper());

        try (Socket sock = new Socket()) {
            sock.connect(new InetSocketAddress(host, port), 5000);
            sock.setTcpNoDelay(true);
            DataOutputStream dos = new DataOutputStream(new BufferedOutputStream(sock.getOutputStream(), 1 << 18));
            DataInputStream dis = new DataInputStream(new BufferedInputStream(sock.getInputStream()));

            synchronized (outLock) {
                out = dos;
                byte[] hello = ("INKAGENT1 " + authHex + "\n").getBytes("UTF-8");
                dos.write(hello);
                dos.flush();
            }

            try {
                setupDisplayMirror();
            } catch (Throwable t) {
                sendError("AGENT_ERR_CAPTURE_DENIED: " + t.getMessage());
                System.exit(11);
            }

            // Self-test input injection permission (fail-closed)
            try {
                injectKey(KeyEvent.KEYCODE_UNKNOWN);
            } catch (Throwable t) {
                sendError("AGENT_ERR_INJECT_DENIED: " + t.getMessage());
                System.exit(12);
            }

            sendReady(TARGET_W, TARGET_H);
            capHandler.post(InkcastAgent::captureLatest);

            while (true) {
                int cmd = dis.readUnsignedByte();
                if (cmd == CMD_TOUCH) {
                    int action = dis.readUnsignedByte();
                    int x = dis.readUnsignedShort();
                    int y = dis.readUnsignedShort();
                    injectTouch(action, x, y);
                } else if (cmd == CMD_KEY) {
                    int keycode = dis.readInt();
                    injectKey(keycode);
                } else if (cmd == CMD_SLEEP) {
                    sleeping = (dis.readUnsignedByte() != 0);
                } else if (cmd == CMD_FORCE) {
                    sleeping = false;
                    capHandler.post(InkcastAgent::captureLatest);
                }
            }
        } catch (Throwable t) {
            System.err.println("inkcast-agent exit: " + t);
        } finally {
            releaseDisplayMirror();
        }
    }

    private static void initReflection() throws Exception {
        Class<?> sc = Class.forName("android.view.SurfaceControl");
        mCreateDisplay = sc.getMethod("createDisplay", String.class, boolean.class);
        mSetSurface = sc.getMethod("setDisplaySurface", IBinder.class, Surface.class);
        mSetProj = sc.getMethod("setDisplayProjection", IBinder.class, int.class, Rect.class, Rect.class);
        mSetLayerStack = sc.getMethod("setDisplayLayerStack", IBinder.class, int.class);
        mOpenTx = sc.getMethod("openTransaction");
        mCloseTx = sc.getMethod("closeTransaction");
        mDestroyDisplay = sc.getMethod("destroyDisplay", IBinder.class);

        inputMgr = (InputManager) InputManager.class.getMethod("getInstance").invoke(null);
        mInjectInput = InputManager.class.getMethod("injectInputEvent", InputEvent.class, int.class);
    }

    private static void setupDisplayMirror() throws Exception {
        reader = ImageReader.newInstance(TARGET_W, TARGET_H, PixelFormat.RGBA_8888, 3);
        virtualDisplay = (IBinder) mCreateDisplay.invoke(null, "inkcast", false);
        mOpenTx.invoke(null);
        try {
            mSetSurface.invoke(null, virtualDisplay, reader.getSurface());
            Rect rect = new Rect(0, 0, TARGET_W, TARGET_H);
            mSetProj.invoke(null, virtualDisplay, 0, rect, new Rect(rect));
            mSetLayerStack.invoke(null, virtualDisplay, 0);
        } finally {
            mCloseTx.invoke(null);
        }

        reader.setOnImageAvailableListener(ir -> {
            if (sleeping) {
                Image junk = ir.acquireLatestImage();
                if (junk != null) junk.close();
                return;
            }
            captureLatest();
        }, capHandler);
    }

    private static void releaseDisplayMirror() {
        if (virtualDisplay != null) {
            try { mDestroyDisplay.invoke(null, virtualDisplay); } catch (Throwable ignored) {}
            virtualDisplay = null;
        }
        if (reader != null) {
            try { reader.close(); } catch (Throwable ignored) {}
            reader = null;
        }
    }

    private static void captureLatest() {
        if (reader == null || out == null || sleeping) return;
        Image img = null;
        try {
            img = reader.acquireLatestImage();
            if (img == null) return;
            Image.Plane plane = img.getPlanes()[0];
            ByteBuffer buf = plane.getBuffer();
            int rowStride = plane.getRowStride();
            int w = Math.min(img.getWidth(), TARGET_W);
            int h = Math.min(img.getHeight(), TARGET_H);
            int rowBytes = w * 4;
            if (rowStride == rowBytes && w == TARGET_W && h == TARGET_H) {
                buf.position(0);
                buf.get(frameScratch, 0, rowBytes * h);
            } else {
                for (int y = 0; y < h; y++) {
                    buf.position(y * rowStride);
                    buf.get(frameScratch, y * TARGET_W * 4, rowBytes);
                }
            }
            long tsNs = SystemClock.elapsedRealtimeNanos();
            synchronized (outLock) {
                if (out == null) return;
                out.writeByte(PKT_RGBA);
                out.writeLong(tsNs);
                out.writeInt(TARGET_W * TARGET_H * 4);
                out.write(frameScratch, 0, TARGET_W * TARGET_H * 4);
                out.flush();
            }
        } catch (Throwable t) {
            System.err.println("capture err: " + t);
        } finally {
            if (img != null) img.close();
        }
    }

    private static void injectTouch(int action, int x, int y) throws Exception {
        long now = SystemClock.uptimeMillis();
        int androidAct;
        if (action == 0) {
            touchDownTime = now;
            androidAct = MotionEvent.ACTION_DOWN;
        } else if (action == 1) {
            androidAct = MotionEvent.ACTION_MOVE;
        } else if (action == 2) {
            androidAct = MotionEvent.ACTION_UP;
        } else {
            androidAct = MotionEvent.ACTION_CANCEL;
        }
        MotionEvent ev = MotionEvent.obtain(touchDownTime, now, androidAct, (float) x, (float) y, 0);
        ev.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        try {
            mInjectInput.invoke(inputMgr, ev, 0);
        } finally {
            ev.recycle();
        }
    }

    private static void injectKey(int keycode) throws Exception {
        long now = SystemClock.uptimeMillis();
        KeyEvent down = new KeyEvent(now, now, KeyEvent.ACTION_DOWN, keycode, 0, 0, -1, 0, 0, InputDevice.SOURCE_KEYBOARD);
        KeyEvent up = new KeyEvent(now, now, KeyEvent.ACTION_UP, keycode, 0, 0, -1, 0, 0, InputDevice.SOURCE_KEYBOARD);
        mInjectInput.invoke(inputMgr, down, 0);
        mInjectInput.invoke(inputMgr, up, 0);
    }

    private static void sendReady(int w, int h) throws Exception {
        synchronized (outLock) {
            if (out == null) return;
            out.writeByte(PKT_READY);
            out.writeShort(w);
            out.writeShort(h);
            out.flush();
        }
    }

    private static void sendError(String msg) {
        try {
            byte[] b = msg.getBytes("UTF-8");
            synchronized (outLock) {
                if (out == null) return;
                out.writeByte(PKT_ERROR);
                out.writeShort(b.length);
                out.write(b);
                out.flush();
            }
        } catch (Throwable ignored) {}
    }
}
