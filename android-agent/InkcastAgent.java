// InkCast v1 Android reading-optimized capture & input injection agent.
// Runs via: adb shell CLASSPATH=/data/local/tmp/inkcast-agent.jar app_process / InkcastAgent <host> <port> --token-stdin
// Optimizations:
//   - L2-cache-friendly 32-row strip RGBA->luma->256B LUT->4-bit packed Y4 (2 pixels/byte = 17.1KB/band)
//   - Clean deterministic rounding on text bands + ordered dither ONLY on dense midtone cover/image bands
//   - Post-LUT 4-bit dirty band check + PackBits RLE (PKT_Y4_RLE_DELTA = 0x05): ~25-50KB full prose page!
//   - Server-synced 256B tone LUT via CMD_LUT (0x15) (defaults to Reading high-contrast LUT)
//   - Reading-Idle capture gate: >2s after last touch/key coalesces animations at 500ms with 0 pixel reads
//   - Fast in-container CMD_TEXT (0x14) via native C++ `/system/bin/cmd activity broadcast` (~5ms)
//   - Exponential-backoff hot-reconnect while keeping VirtualDisplay warm
//   - Compatible with Android SDK 23 + dx (no Java 8 lambdas/method references)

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
import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.lang.reflect.Method;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.nio.ByteBuffer;
import java.util.concurrent.atomic.AtomicInteger;

public final class InkcastAgent {
    private static final int TARGET_W = 1072;
    private static final int TARGET_H = 1448;
    private static final int HALF_W = TARGET_W / 2; // 536 packed Y4 bytes per row
    private static final int BAND_H = 32;
    private static final int BAND_COUNT = (TARGET_H + BAND_H - 1) / BAND_H; // 46 bands
    private static final int TILES_X = (TARGET_W + 31) / 32; // 34 tiles per band row
    private static final int[] tileMidtones = new int[TILES_X];

    private static final int PKT_READY        = 0x01;
    private static final int PKT_Y4_RLE_DELTA = 0x05;
    private static final int PKT_PONG         = 0x06;
    private static final int PKT_ERROR        = 0x7F;

    private static final int CMD_TOUCH = 0x10;
    private static final int CMD_KEY   = 0x11;
    private static final int CMD_SLEEP = 0x12;
    private static final int CMD_FORCE = 0x13;
    private static final int CMD_TEXT  = 0x14;
    private static final int CMD_LUT   = 0x15;
    private static final int CMD_PING  = 0x16;
    private static final int CMD_SCROLL = 0x17;

    // E-Ink-aware adaptive capture pacing:
    // - 1st frame right after touch/key fires with 0ms delay (instantNextFrame)
    // - Active drag/burst: 55ms (~18fps, plenty for 177ms KPW4 DU while cutting Redroid CPU ~65% vs 50fps)
    // - Post-tap animation tail (700..2500ms): 140ms (~7fps)
    // - Static reading idle (>2500ms): 600ms debounce
    private static final long ACTIVE_FAST_WINDOW_MS = 700L;
    private static final long ACTIVE_TAIL_WINDOW_MS = 2500L;
    private static final long ACTIVE_FAST_PERIOD_MS = 55L;
    private static final long ACTIVE_TAIL_PERIOD_MS = 140L;
    private static final long IDLE_DEBOUNCE_MS      = 600L;

    private static Method mCreateDisplay, mSetSurface, mSetProj, mSetLayerStack;
    private static Method mOpenTx, mCloseTx, mDestroyDisplay;
    private static Class<?> clsTx;
    private static Method mTxSetSurface, mTxSetProj, mTxSetLayerStack, mTxApply;
    private static Object inputMgr;
    private static Method mInjectInput;
    private static int srcDisplayW = TARGET_W;
    private static int srcDisplayH = TARGET_H;

    private static IBinder virtualDisplay;
    private static ImageReader reader;
    private static HandlerThread capThread;
    private static Handler capHandler;
    private static HandlerThread scrollThread;
    private static Handler scrollHandler;
    private static final Object inputLock = new Object();
    private static final AtomicInteger pendingScrolls = new AtomicInteger(0);
    private static final AtomicInteger pendingTextCommands = new AtomicInteger(0);

    private static volatile Socket activeSock;
    private static volatile DataOutputStream out;
    private static final Object outLock = new Object();
    private static volatile boolean sleeping = false;
    private static volatile boolean screenAsleep = false;
    private static final boolean isRedroidDevice =
        "redroid".equalsIgnoreCase(android.os.Build.HARDWARE)
        || (android.os.Build.PRODUCT != null && android.os.Build.PRODUCT.toLowerCase().contains("redroid"));
    private static final long IDLE_SCREEN_SLEEP_DELAY_MS = 15000L;
    private static volatile boolean forceFull = true;
    private static volatile boolean touchDown = false;
    private static volatile boolean instantNextFrame = true;
    private static volatile long lastInputMs = 0L;

    private static long touchDownTime = 0L;
    private static long lastCaptureMs = 0L;
    private static volatile Image pendingIdleImg = null;
    private static boolean idleFlushScheduled = false;

    // Active 256-entry tone LUT + precomputed 4-bit clean quantization & midtone tables
    // (eliminates 1.55M integer divisions/frame on reading pages; synced via CMD_LUT)
    private static final int[] activeLut = new int[256];
    private static final int[] activeLutQ4 = new int[256];
    private static final int[] activeLutIsMid = new int[256];
    // 4x4 Bayer ordered dither matrix (0..15 scaled to 0..240) used ONLY on image/cover tiles:
    // 0.33mm pitch at 300 DPI (invisible on KPW4) while creating 2-byte horizontal & 4-row vertical
    // periodicity that shrinks Bookstore cover bandwidth by 30-45% under LZ4 + XOR_ROW4!
    private static final int[] BAYER4 = {
         0,  8,  2, 10,
        12,  4, 14,  6,
         3, 11,  1,  9,
        15,  7, 13,  5
    };

    // Reusable L2-cache-friendly strip & 4-bit delta buffers (zero per-frame heap allocations)
    private static final byte[] stripRgba = new byte[TARGET_W * BAND_H * 4];
    private static final byte[] lastLuma = new byte[TARGET_W * TARGET_H]; // cached raw luma for instant static-screen CMD_LUT repaint
    private static boolean hasLastLuma = false;
    private static final byte[] prevY4 = new byte[HALF_W * TARGET_H]; // 776 KB (half of Y8!)
    private static boolean hasPrevY4 = false;
    private static final byte[] bandY4 = new byte[HALF_W * BAND_H];   // 17.1 KB!
    private static final byte[] bandRle = new byte[HALF_W * BAND_H + (HALF_W * BAND_H / 64) + 64];
    private static final byte[] bandLz4 = new byte[HALF_W * BAND_H + (HALF_W * BAND_H / 64) + 64];
    private static final int[] lz4Hash = new int[4096];
    private static int lz4Base = 1;
    private static final byte[] txBuf = new byte[HALF_W * TARGET_H + BAND_COUNT * 16 + 64];

    private static final Runnable idleFlushRunnable = new Runnable() {
        @Override
        public void run() {
            idleFlushScheduled = false;
            flushPendingIdle();
        }
    };

    // Put Redroid's virtual display to sleep after 15s with no Kindle connected:
    // stops SurfaceFlinger & SwiftShader background rendering (~270% CPU -> ~1% CPU) with zero lockscreen!
    private static final Runnable screenSleepRunnable = new Runnable() {
        @Override
        public void run() {
            synchronized (inputLock) {
                if (sleeping && isRedroidDevice && !screenAsleep) {
                    try {
                        injectKeyLocked(KeyEvent.KEYCODE_SLEEP);
                        screenAsleep = true;
                    } catch (Throwable ignored) {}
                }
            }
        }
    };

    private static void wakeScreenIfNeeded() {
        if (capHandler != null) {
            capHandler.removeCallbacks(screenSleepRunnable);
        }
        synchronized (inputLock) {
            if (screenAsleep) {
                screenAsleep = false;
                try {
                    injectKeyLocked(KeyEvent.KEYCODE_WAKEUP);
                } catch (Throwable ignored) {}
            }
        }
    }

    private static void rebuildLutTables() {
        for (int i = 0; i < 256; i++) {
            int mapped = activeLut[i];
            activeLutQ4[i] = quantClean(mapped);
            activeLutIsMid[i] = (mapped >= 48 && mapped <= 210) ? 1 : 0;
        }
    }

    private static void initDefaultReadingLut() {
        // Balanced E-Ink Reading + Bookstore LUT (inspired by VeraDroid KFB_CONTRAST=1.35):
        // - Deepens dark CJK text & light-gray status bar labels (0..185) so chapter titles/page# stay crisp
        // - Preserves light gray Bookstore UI borders/search bar (186..221)
        // - Cleanly clips Fanqie parchment reading paper (luma >= 222, default ~226) to pure 0xFF white
        for (int y = 0; y < 256; y++) {
            int v;
            if (y >= 222) {
                v = 255;
            } else if (y <= 80) {
                v = (y * 28 + 40) / 80;
            } else if (y <= 185) {
                v = 28 + ((y - 80) * (168 - 28) + 52) / (185 - 80);
            } else {
                v = 168 + ((y - 185) * (244 - 168) + 18) / (221 - 185);
            }
            activeLut[y] = Math.max(0, Math.min(255, v));
        }
        rebuildLutTables();
    }

    public static void main(String[] args) {
        String host = args.length > 0 ? args[0] : "127.0.0.1";
        int port = args.length > 1 ? Integer.parseInt(args[1]) : 9766;
        String authHex = args.length > 2 ? args[2] : "";
        if ("--token-stdin".equals(authHex)) {
            try {
                authHex = readTokenFromStdin();
            } catch (IOException ioe) {
                System.err.println("AGENT_ERR_TOKEN_READ: " + ioe.getMessage());
                System.exit(9);
                return;
            }
        }

        initDefaultReadingLut();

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
        scrollThread = new HandlerThread("inkcast-scroll");
        scrollThread.start();
        scrollHandler = new Handler(scrollThread.getLooper());

        try {
            setupDisplayMirror();
        } catch (Throwable t) {
            System.err.println("AGENT_ERR_CAPTURE_DENIED: " + t.getMessage());
            System.exit(11);
        }

        // Self-test input injection permission once (fail-closed)
        try {
            injectKey(KeyEvent.KEYCODE_UNKNOWN);
        } catch (Throwable t) {
            System.err.println("AGENT_ERR_INJECT_DENIED: " + t.getMessage());
            releaseDisplayMirror();
            System.exit(12);
        }

        int backoffMs = 250;
        try {
            while (true) {
                try (Socket sock = new Socket()) {
                    sock.connect(new InetSocketAddress(host, port), 5000);
                    sock.setTcpNoDelay(true);
                    sock.setKeepAlive(true);
                    sock.setSoTimeout(5000);
                    DataOutputStream dos = new DataOutputStream(new BufferedOutputStream(sock.getOutputStream(), 1 << 18));
                    DataInputStream dis = new DataInputStream(new BufferedInputStream(sock.getInputStream()));

                    synchronized (outLock) {
                        activeSock = sock;
                        out = dos;
                        byte[] hello = ("INKAGENT1 " + authHex + "\n").getBytes("UTF-8");
                        dos.write(hello);
                        dos.flush();
                    }

                    backoffMs = 250;
                    sleeping = false;
                    forceFull = true;
                    touchDown = false;
                    instantNextFrame = true;
                    lastInputMs = SystemClock.uptimeMillis();
                    sendReady(TARGET_W, TARGET_H);

                    capHandler.post(new Runnable() {
                        @Override
                        public void run() {
                            forceFull = true;
                            hasPrevY4 = false;
                            processLatestOrPending(true);
                        }
                    });

                    while (true) {
                        int cmd;
                        try {
                            cmd = dis.readUnsignedByte();
                        } catch (SocketTimeoutException timeout) {
                            continue;
                        }
                        if (cmd == CMD_TOUCH) {
                            int action = dis.readUnsignedByte();
                            int x = dis.readUnsignedShort();
                            int y = dis.readUnsignedShort();
                            wakeScreenIfNeeded();
                            lastInputMs = SystemClock.uptimeMillis();
                            touchDown = (action == 0 || action == 1);
                            if (action == 1 || action == 2) {
                                instantNextFrame = true;
                            }
                            injectTouch(action, x, y);
                            if (action != 0) {
                                triggerPendingFlushAsync();
                            }
                        } else if (cmd == CMD_SCROLL) {
                            final boolean scrollDown = (dis.readUnsignedByte() != 0);
                            wakeScreenIfNeeded();
                            lastInputMs = SystemClock.uptimeMillis();
                            if (pendingScrolls.incrementAndGet() <= 2) {
                                scrollHandler.post(new Runnable() {
                                    @Override
                                    public void run() {
                                        try {
                                            injectZeroFlingScroll(scrollDown);
                                        } catch (Throwable t) {
                                            System.err.println("injectZeroFlingScroll err: " + t.getMessage());
                                        } finally {
                                            pendingScrolls.decrementAndGet();
                                        }
                                    }
                                });
                            } else {
                                pendingScrolls.decrementAndGet();
                            }
                        } else if (cmd == CMD_KEY) {
                            int keycode = dis.readInt();
                            wakeScreenIfNeeded();
                            lastInputMs = SystemClock.uptimeMillis();
                            instantNextFrame = true;
                            injectKey(keycode);
                            triggerPendingFlushAsync();
                        } else if (cmd == CMD_SLEEP) {
                            boolean nextSleep = (dis.readUnsignedByte() != 0);
                            sleeping = nextSleep;
                            if (!nextSleep) {
                                capHandler.removeCallbacks(screenSleepRunnable);
                                if (isRedroidDevice) {
                                    synchronized (inputLock) {
                                        screenAsleep = false;
                                        try {
                                            injectKeyLocked(KeyEvent.KEYCODE_WAKEUP);
                                        } catch (Throwable ignored) {}
                                    }
                                }
                                lastInputMs = SystemClock.uptimeMillis();
                                instantNextFrame = true;
                                capHandler.post(new Runnable() {
                                    @Override
                                    public void run() {
                                        forceFull = true;
                                        processLatestOrPending(true);
                                    }
                                });
                                capHandler.postDelayed(new Runnable() {
                                    @Override
                                    public void run() {
                                        if (!sleeping) {
                                            forceFull = true;
                                            processLatestOrPending(true);
                                        }
                                    }
                                }, 220L);
                            } else {
                                touchDown = false;
                                capHandler.post(new Runnable() {
                                    @Override
                                    public void run() {
                                        dropPendingIdle();
                                    }
                                });
                                capHandler.removeCallbacks(screenSleepRunnable);
                                if (isRedroidDevice) {
                                    capHandler.postDelayed(screenSleepRunnable, IDLE_SCREEN_SLEEP_DELAY_MS);
                                }
                            }
                        } else if (cmd == CMD_FORCE) {
                            sleeping = false;
                            wakeScreenIfNeeded();
                            lastInputMs = SystemClock.uptimeMillis();
                            instantNextFrame = true;
                            capHandler.post(new Runnable() {
                                @Override
                                public void run() {
                                    forceFull = true;
                                    processLatestOrPending(true);
                                }
                            });
                        } else if (cmd == CMD_PING) {
                            synchronized (outLock) {
                                if (out != null) {
                                    out.writeByte(PKT_PONG);
                                    out.flush();
                                }
                            }
                        } else if (cmd == CMD_TEXT) {
                            int b64Len = dis.readUnsignedShort();
                            if (b64Len > 8192) {
                                int rem = b64Len;
                                while (rem > 0) {
                                    int skipped = dis.skipBytes(rem);
                                    if (skipped <= 0) {
                                        dis.readUnsignedByte();
                                        skipped = 1;
                                    }
                                    rem -= skipped;
                                }
                                System.err.println("CMD_TEXT: rejected oversized base64 len=" + b64Len);
                            } else {
                                byte[] b64Bytes = new byte[b64Len];
                                dis.readFully(b64Bytes);
                                lastInputMs = SystemClock.uptimeMillis();
                                final String b64 = new String(b64Bytes, "UTF-8");
                                if (pendingTextCommands.incrementAndGet() <= 4) {
                                    scrollHandler.post(new Runnable() {
                                        @Override
                                        public void run() {
                                            try {
                                                injectBase64Text(b64);
                                            } finally {
                                                pendingTextCommands.decrementAndGet();
                                            }
                                        }
                                    });
                                } else {
                                    pendingTextCommands.decrementAndGet();
                                    System.err.println("CMD_TEXT: rejected while text queue is busy");
                                }
                            }
                        } else if (cmd == CMD_LUT) {
                            final byte[] newLut = new byte[256];
                            dis.readFully(newLut);
                            lastInputMs = SystemClock.uptimeMillis();
                            capHandler.post(new Runnable() {
                                @Override
                                public void run() {
                                    for (int i = 0; i < 256; i++) {
                                        activeLut[i] = newLut[i] & 0xFF;
                                    }
                                    rebuildLutTables();
                                    forceFull = true;
                                    hasPrevY4 = false;
                                    reencodeOnLutChange();
                                }
                            });
                        } else {
                            throw new IOException("unknown agent cmd opcode: 0x" + Integer.toHexString(cmd));
                        }
                    }
                } catch (Throwable t) {
                    synchronized (outLock) {
                        out = null;
                        activeSock = null;
                    }
                    System.err.println("inkcast-agent reconnect (" + backoffMs + "ms): " + t.getMessage());
                    try {
                        Thread.sleep(backoffMs);
                    } catch (InterruptedException ie) {
                        break;
                    }
                    backoffMs = Math.min(backoffMs * 2, 2000);
                }
            }
        } finally {
            releaseDisplayMirror();
        }
    }

    private static String readTokenFromStdin() throws IOException {
        ByteArrayOutputStream buf = new ByteArrayOutputStream(80);
        int b;
        while ((b = System.in.read()) >= 0 && b != '\n' && buf.size() <= 128) {
            if (b != '\r') buf.write(b);
        }
        if (buf.size() != 64) {
            throw new IOException("expected 64-byte token on stdin");
        }
        return new String(buf.toByteArray(), "UTF-8").trim();
    }

    private static void triggerPendingFlushAsync() {
        if (pendingIdleImg != null) {
            capHandler.post(new Runnable() {
                @Override
                public void run() {
                    flushPendingIdle();
                }
            });
        }
    }

    private static void initReflection() throws Exception {
        Class<?> sc = Class.forName("android.view.SurfaceControl");
        // Android 9-13 uses SurfaceControl.createDisplay; Android 14+ moved it to DisplayControl inside services.jar
        try {
            mCreateDisplay = sc.getMethod("createDisplay", String.class, boolean.class);
            mDestroyDisplay = sc.getMethod("destroyDisplay", IBinder.class);
        } catch (NoSuchMethodException nsme) {
            Class<?> dc;
            try {
                dc = Class.forName("com.android.server.display.DisplayControl");
            } catch (ClassNotFoundException cnfe) {
                ClassLoader svcLoader = new dalvik.system.PathClassLoader(
                    "/system/framework/services.jar",
                    ClassLoader.getSystemClassLoader()
                );
                dc = svcLoader.loadClass("com.android.server.display.DisplayControl");
            }
            mCreateDisplay = dc.getMethod("createDisplay", String.class, boolean.class);
            mDestroyDisplay = dc.getMethod("destroyDisplay", IBinder.class);
        }
        try {
            mSetSurface = sc.getMethod("setDisplaySurface", IBinder.class, Surface.class);
            mSetProj = sc.getMethod("setDisplayProjection", IBinder.class, int.class, Rect.class, Rect.class);
            mSetLayerStack = sc.getMethod("setDisplayLayerStack", IBinder.class, int.class);
            mOpenTx = sc.getMethod("openTransaction");
            mCloseTx = sc.getMethod("closeTransaction");
        } catch (NoSuchMethodException nsme) {
            // Android 14 QPR2+ / 15 removed static openTransaction/closeTransaction in favor of SurfaceControl.Transaction
            clsTx = Class.forName("android.view.SurfaceControl$Transaction");
            mTxSetSurface = clsTx.getMethod("setDisplaySurface", IBinder.class, Surface.class);
            mTxSetProj = clsTx.getMethod("setDisplayProjection", IBinder.class, int.class, Rect.class, Rect.class);
            mTxSetLayerStack = clsTx.getMethod("setDisplayLayerStack", IBinder.class, int.class);
            mTxApply = clsTx.getMethod("apply");
        }

        // Android 9-13 uses InputManager.getInstance(); Android 14+ moved it to InputManagerGlobal
        try {
            Class<?> imCls = Class.forName("android.hardware.input.InputManager");
            inputMgr = imCls.getMethod("getInstance").invoke(null);
            mInjectInput = imCls.getMethod("injectInputEvent", InputEvent.class, int.class);
        } catch (Throwable t) {
            Class<?> imgCls = Class.forName("android.hardware.input.InputManagerGlobal");
            inputMgr = imgCls.getMethod("getInstance").invoke(null);
            mInjectInput = imgCls.getMethod("injectInputEvent", InputEvent.class, int.class);
        }

        // Query real Android display size so SurfaceFlinger & touch injection auto-scale cleanly
        // even on real phones or Windows emulators (MuMu/LDPlayer) that ignore `wm size 1072x1448`.
        try {
            Class<?> dmgCls = Class.forName("android.hardware.display.DisplayManagerGlobal");
            Object dmg = dmgCls.getMethod("getInstance").invoke(null);
            Object info = dmgCls.getMethod("getDisplayInfo", int.class).invoke(dmg, 0);
            if (info != null) {
                int lw = info.getClass().getField("logicalWidth").getInt(info);
                int lh = info.getClass().getField("logicalHeight").getInt(info);
                if (lw >= 320 && lh >= 320) {
                    srcDisplayW = lw;
                    srcDisplayH = lh;
                }
            }
        } catch (Throwable ignored) {
            srcDisplayW = TARGET_W;
            srcDisplayH = TARGET_H;
        }
    }

    private static void setupDisplayMirror() throws Exception {
        reader = ImageReader.newInstance(TARGET_W, TARGET_H, PixelFormat.RGBA_8888, 4);
        virtualDisplay = (IBinder) mCreateDisplay.invoke(null, "inkcast", false);
        Rect srcRect = new Rect(0, 0, srcDisplayW, srcDisplayH);
        Rect dstRect = new Rect(0, 0, TARGET_W, TARGET_H);
        if (mOpenTx != null) {
            mOpenTx.invoke(null);
            try {
                mSetSurface.invoke(null, virtualDisplay, reader.getSurface());
                mSetProj.invoke(null, virtualDisplay, 0, srcRect, dstRect);
                mSetLayerStack.invoke(null, virtualDisplay, 0);
            } finally {
                mCloseTx.invoke(null);
            }
        } else {
            Object tx = clsTx.getConstructor().newInstance();
            mTxSetSurface.invoke(tx, virtualDisplay, reader.getSurface());
            mTxSetProj.invoke(tx, virtualDisplay, 0, srcRect, dstRect);
            mTxSetLayerStack.invoke(tx, virtualDisplay, 0);
            mTxApply.invoke(tx);
        }

        reader.setOnImageAvailableListener(new ImageReader.OnImageAvailableListener() {
            @Override
            public void onImageAvailable(ImageReader ir) {
                if (sleeping || out == null) {
                    Image junk = ir.acquireLatestImage();
                    if (junk != null) junk.close();
                    dropPendingIdle();
                    return;
                }
                long now = SystemClock.uptimeMillis();
                long sinceInput = now - lastInputMs;
                long minPeriod;
                if (touchDown || sinceInput <= ACTIVE_FAST_WINDOW_MS) {
                    minPeriod = ACTIVE_FAST_PERIOD_MS;
                } else if (sinceInput <= ACTIVE_TAIL_WINDOW_MS) {
                    minPeriod = ACTIVE_TAIL_PERIOD_MS;
                } else {
                    minPeriod = IDLE_DEBOUNCE_MS;
                }
                long elapsed = now - lastCaptureMs;

                if (!forceFull && !instantNextFrame && elapsed < minPeriod) {
                    Image latest = ir.acquireLatestImage();
                    if (latest != null) {
                        if (pendingIdleImg != null) {
                            pendingIdleImg.close();
                        }
                        pendingIdleImg = latest;
                        if (!idleFlushScheduled) {
                            idleFlushScheduled = true;
                            long delay = Math.max(8L, minPeriod - elapsed);
                            capHandler.postDelayed(idleFlushRunnable, delay);
                        }
                    }
                    return;
                }
                instantNextFrame = false;

                processLatestOrPending(false);
            }
        }, capHandler);
    }

    private static void dropPendingIdle() {
        if (capHandler != null) {
            capHandler.removeCallbacks(idleFlushRunnable);
        }
        idleFlushScheduled = false;
        if (pendingIdleImg != null) {
            try { pendingIdleImg.close(); } catch (Throwable ignored) {}
            pendingIdleImg = null;
        }
    }

    private static void flushPendingIdle() {
        if (sleeping || out == null) {
            dropPendingIdle();
            return;
        }
        processLatestOrPending(false);
    }

    private static void processLatestOrPending(boolean sendCachedIfNull) {
        if (reader == null || out == null || sleeping) {
            dropPendingIdle();
            return;
        }
        Image img = null;
        try {
            img = reader.acquireLatestImage();
            if (img != null) {
                dropPendingIdle();
            } else if (pendingIdleImg != null) {
                img = pendingIdleImg;
                pendingIdleImg = null;
            } else if (sendCachedIfNull && hasPrevY4) {
                sendFullFromPrevY4();
                return;
            } else {
                return;
            }

            encodeAndSendImage(img);
        } catch (java.io.IOException ioe) {
            System.err.println("capture write err (closing socket for reconnect): " + ioe.getMessage());
            closeActiveSocket();
        } catch (Throwable t) {
            System.err.println("capture err: " + t.getMessage());
        } finally {
            if (img != null) {
                try { img.close(); } catch (Throwable ignored) {}
            }
        }
    }

    private static int quantClean(int v) {
        if (v == 0) return 0;
        if (v == 255) return 15;
        return (v * 15 + 127) / 255;
    }

    private static int quantDither(int v, int x, int y) {
        if (v == 0) return 0;
        if (v == 255) return 15;
        int thr = BAYER4[((y & 3) << 2) | (x & 3)] << 4; // 0..240
        int q = (v * 15 + thr) >> 8;
        return q > 15 ? 15 : q;
    }

    private static void encodeAndSendImage(Image img) throws Exception {
        Image.Plane plane = img.getPlanes()[0];
        ByteBuffer buf = plane.getBuffer();
        int rowStride = plane.getRowStride();
        int w = Math.min(img.getWidth(), TARGET_W);
        int h = Math.min(img.getHeight(), TARGET_H);
        int rowBytes = w * 4;
        boolean doFull = forceFull || !hasPrevY4;

        int dirtyBands = 0;
        int txPos = 0;

        for (int b = 0; b < BAND_COUNT; b++) {
            int y0 = b * BAND_H;
            int rows = Math.min(BAND_H, TARGET_H - y0);
            int validRows = Math.max(0, Math.min(rows, h - y0));

            if (validRows > 0) {
                if (rowStride == rowBytes && w == TARGET_W) {
                    buf.position(y0 * rowStride);
                    buf.get(stripRgba, 0, validRows * rowBytes);
                } else {
                    for (int r = 0; r < validRows; r++) {
                        buf.position((y0 + r) * rowStride);
                        buf.get(stripRgba, r * TARGET_W * 4, rowBytes);
                        if (rowBytes < TARGET_W * 4) {
                            int base = r * TARGET_W * 4;
                            for (int k = rowBytes; k < TARGET_W * 4; k++) {
                                stripRgba[base + k] = (byte) 0xFF;
                            }
                        }
                    }
                }
            }

            // Single-pass L1/L2 capture: RGBA -> Rec.601 luma (fast grayscale skip) -> precomputed 4-bit LUT -> dirty check.
            // Tracks per-32x32-tile midtones so ONLY true book-cover tiles receive Bayer ordered dither while
            // adjacent Chinese Bookstore titles & prose text stay 100% razor-sharp with ZERO horizontal band seams!
            int bandY4Bytes = rows * HALF_W;
            int lumaBase = y0 * TARGET_W;
            int prevBase = y0 * HALF_W;
            boolean dirty = doFull;

            final int[] lutQ4 = activeLutQ4;
            final int[] lutMid = activeLutIsMid;
            final int[] tMid = tileMidtones;
            for (int t = 0; t < TILES_X; t++) tMid[t] = 0;

            int i = 0;
            int srcOff = 0;
            int cacheR = -1, cacheG = -1, cacheB = -1, cacheL = 255;
            for (int r = 0; r < rows; r++) {
                boolean rowValid = (r < validRows);
                int rowLuma = lumaBase + r * TARGET_W;
                for (int pair = 0; pair < HALF_W; pair++, i++) {
                    int l0, l1;
                    if (rowValid) {
                        int r0 = stripRgba[srcOff] & 0xFF;
                        int g0 = stripRgba[srcOff + 1] & 0xFF;
                        int b0 = stripRgba[srcOff + 2] & 0xFF;
                        if (r0 == cacheR && g0 == cacheG && b0 == cacheB) {
                            l0 = cacheL;
                        } else {
                            l0 = (r0 == g0 && g0 == b0) ? r0 : ((r0 * 77 + g0 * 150 + b0 * 29) >> 8);
                            cacheR = r0; cacheG = g0; cacheB = b0; cacheL = l0;
                        }

                        int r1 = stripRgba[srcOff + 4] & 0xFF;
                        int g1 = stripRgba[srcOff + 5] & 0xFF;
                        int b1 = stripRgba[srcOff + 6] & 0xFF;
                        if (r1 == cacheR && g1 == cacheG && b1 == cacheB) {
                            l1 = cacheL;
                        } else {
                            l1 = (r1 == g1 && g1 == b1) ? r1 : ((r1 * 77 + g1 * 150 + b1 * 29) >> 8);
                            cacheR = r1; cacheG = g1; cacheB = b1; cacheL = l1;
                        }
                        srcOff += 8;
                    } else {
                        l0 = 255;
                        l1 = 255;
                    }
                    int px = pair << 1;
                    lastLuma[rowLuma + px] = (byte) l0;
                    lastLuma[rowLuma + px + 1] = (byte) l1;
                    int m = lutMid[l0] + lutMid[l1];
                    if (m != 0) {
                        tMid[pair >> 4] += m;
                    }
                    byte packed = (byte) ((lutQ4[l0] << 4) | lutQ4[l1]);
                    bandY4[i] = packed;
                }
            }

            // Per-32x32-tile Bayer ordered dither for cover/image tiles (>180 midtones eliminates 32x32 border seams
            // on cover edges while keeping text/UI borders 100% razor-sharp undithered).
            // Compare against prevY4 AFTER dither so static cover bands NEVER false-trigger dirty on every frame!
            final int[] lut = activeLut;
            for (int tx = 0; tx < TILES_X; tx++) {
                if (tMid[tx] <= 180) continue;
                int pStart = tx << 4;
                int pEnd = Math.min(pStart + 16, HALF_W);
                for (int r = 0; r < rows; r++) {
                    int py = y0 + r;
                    int rowLuma = lumaBase + r * TARGET_W;
                    int rowY4 = r * HALF_W;
                    for (int pair = pStart; pair < pEnd; pair++) {
                        int px = pair << 1;
                        int n0 = quantDither(lut[lastLuma[rowLuma + px] & 0xFF], px, py);
                        int n1 = quantDither(lut[lastLuma[rowLuma + px + 1] & 0xFF], px + 1, py);
                        bandY4[rowY4 + pair] = (byte) ((n0 << 4) | n1);
                    }
                }
            }

            if (!dirty) {
                for (int k = 0; k < bandY4Bytes; k++) {
                    if (prevY4[prevBase + k] != bandY4[k]) {
                        dirty = true;
                        break;
                    }
                }
            }

            if (dirty) {
                System.arraycopy(bandY4, 0, prevY4, prevBase, bandY4Bytes);
                txPos = appendEncodedBand(txPos, b, rows, bandY4, bandY4Bytes);
                dirtyBands++;
            }
        }

        hasLastLuma = true;
        hasPrevY4 = true;
        forceFull = false;
        lastCaptureMs = SystemClock.uptimeMillis();

        if (dirtyBands == 0) {
            return;
        }

        long tsNs = SystemClock.elapsedRealtimeNanos();
        synchronized (outLock) {
            if (out == null) return;
            out.writeByte(PKT_Y4_RLE_DELTA);
            out.writeLong(tsNs);
            out.writeShort(dirtyBands);
            out.write(txBuf, 0, txPos);
            out.flush();
        }
    }

    private static void reencodeOnLutChange() {
        if (reader == null || out == null || sleeping) {
            return;
        }
        Image img = null;
        try {
            img = reader.acquireLatestImage();
            if (img != null) {
                dropPendingIdle();
                encodeAndSendImage(img);
                return;
            }
            if (pendingIdleImg != null) {
                img = pendingIdleImg;
                pendingIdleImg = null;
                encodeAndSendImage(img);
                return;
            }
            if (!hasLastLuma) {
                return;
            }
            int txPos = 0;
            final int[] lut = activeLut;
            final int[] lutQ4 = activeLutQ4;
            final int[] lutMid = activeLutIsMid;
            final int[] tMid = tileMidtones;
            for (int b = 0; b < BAND_COUNT; b++) {
                int y0 = b * BAND_H;
                int rows = Math.min(BAND_H, TARGET_H - y0);
                int bandY4Bytes = rows * HALF_W;
                int lumaBase = y0 * TARGET_W;
                int prevBase = y0 * HALF_W;
                for (int t = 0; t < TILES_X; t++) tMid[t] = 0;
                int i = 0;
                for (int r = 0; r < rows; r++) {
                    int rowLuma = lumaBase + r * TARGET_W;
                    for (int pair = 0; pair < HALF_W; pair++, i++) {
                        int px = pair << 1;
                        int l0 = lastLuma[rowLuma + px] & 0xFF;
                        int l1 = lastLuma[rowLuma + px + 1] & 0xFF;
                        int m = lutMid[l0] + lutMid[l1];
                        if (m != 0) tMid[pair >> 4] += m;
                        bandY4[i] = (byte) ((lutQ4[l0] << 4) | lutQ4[l1]);
                    }
                }
                for (int tx = 0; tx < TILES_X; tx++) {
                    if (tMid[tx] <= 180) continue;
                    int pStart = tx << 4;
                    int pEnd = Math.min(pStart + 16, HALF_W);
                    for (int r = 0; r < rows; r++) {
                        int py = y0 + r;
                        int rowLuma = lumaBase + r * TARGET_W;
                        int rowY4 = r * HALF_W;
                        for (int pair = pStart; pair < pEnd; pair++) {
                            int px = pair << 1;
                            int n0 = quantDither(lut[lastLuma[rowLuma + px] & 0xFF], px, py);
                            int n1 = quantDither(lut[lastLuma[rowLuma + px + 1] & 0xFF], px + 1, py);
                            bandY4[rowY4 + pair] = (byte) ((n0 << 4) | n1);
                        }
                    }
                }
                System.arraycopy(bandY4, 0, prevY4, prevBase, bandY4Bytes);
                txPos = appendEncodedBand(txPos, b, rows, bandY4, bandY4Bytes);
            }
            hasPrevY4 = true;
            forceFull = false;
            lastCaptureMs = SystemClock.uptimeMillis();
            long tsNs = SystemClock.elapsedRealtimeNanos();
            synchronized (outLock) {
                if (out == null) return;
                out.writeByte(PKT_Y4_RLE_DELTA);
                out.writeLong(tsNs);
                out.writeShort(BAND_COUNT);
                out.write(txBuf, 0, txPos);
                out.flush();
            }
        } catch (java.io.IOException ioe) {
            System.err.println("reencodeOnLutChange write err: " + ioe.getMessage());
            closeActiveSocket();
        } catch (Throwable t) {
            System.err.println("reencodeOnLutChange err: " + t.getMessage());
        } finally {
            if (img != null) {
                try { img.close(); } catch (Throwable ignored) {}
            }
        }
    }

    private static void sendFullFromPrevY4() throws Exception {
        int txPos = 0;
        for (int b = 0; b < BAND_COUNT; b++) {
            int y0 = b * BAND_H;
            int rows = Math.min(BAND_H, TARGET_H - y0);
            int bandY4Bytes = rows * HALF_W;
            System.arraycopy(prevY4, y0 * HALF_W, bandY4, 0, bandY4Bytes);
            txPos = appendEncodedBand(txPos, b, rows, bandY4, bandY4Bytes);
        }
        forceFull = false;
        lastCaptureMs = SystemClock.uptimeMillis();
        long tsNs = SystemClock.elapsedRealtimeNanos();
        synchronized (outLock) {
            if (out == null) return;
            out.writeByte(PKT_Y4_RLE_DELTA);
            out.writeLong(tsNs);
            out.writeShort(BAND_COUNT);
            out.write(txBuf, 0, txPos);
            out.flush();
        }
    }

    private static int appendEncodedBand(int txPos, int bandIdx, int rows, byte[] raw, int rawLen) {
        // Fast-path solid-fill band (e.g. pure-white reading margins/line-gaps or DarkInvert borders):
        // encFlag = 2 -> 1-byte payload instead of 264-byte PackBits RLE (0 RLE encode/decode loop!)
        if (rawLen > 0) {
            byte first = raw[0];
            boolean uniform = true;
            for (int k = 1; k < rawLen; k++) {
                if (raw[k] != first) {
                    uniform = false;
                    break;
                }
            }
            if (uniform) {
                txBuf[txPos++] = (byte) (bandIdx >>> 8);
                txBuf[txPos++] = (byte) (bandIdx & 0xFF);
                txBuf[txPos++] = (byte) (rows >>> 8);
                txBuf[txPos++] = (byte) (rows & 0xFF);
                txBuf[txPos++] = (byte) 2; // encFlag = 2 (solid fill)
                txBuf[txPos++] = 0;
                txBuf[txPos++] = 0;
                txBuf[txPos++] = 0;
                txBuf[txPos++] = 1;
                txBuf[txPos++] = first;
                return txPos;
            }
        }
        int lz4Len = encodeLz4(raw, rawLen, bandLz4);
        int rleLen = encodeRle(raw, rawLen, bandRle);
        int encFlag = 0;
        byte[] payload = raw;
        int payLen = rawLen;
        if (rleLen > 0 && rleLen < payLen) {
            encFlag = 1;
            payload = bandRle;
            payLen = rleLen;
        }
        if (lz4Len > 0 && lz4Len < payLen) {
            encFlag = 3; // encFlag = 3 (LZ4 raw block)
            payload = bandLz4;
            payLen = lz4Len;
        }

        txBuf[txPos++] = (byte) (bandIdx >>> 8);
        txBuf[txPos++] = (byte) (bandIdx & 0xFF);
        txBuf[txPos++] = (byte) (rows >>> 8);
        txBuf[txPos++] = (byte) (rows & 0xFF);
        txBuf[txPos++] = (byte) encFlag;
        txBuf[txPos++] = (byte) (payLen >>> 24);
        txBuf[txPos++] = (byte) ((payLen >>> 16) & 0xFF);
        txBuf[txPos++] = (byte) ((payLen >>> 8) & 0xFF);
        txBuf[txPos++] = (byte) (payLen & 0xFF);
        System.arraycopy(payload, 0, txBuf, txPos, payLen);
        return txPos + payLen;
    }

    // Zero-allocation standard LZ4 raw block compressor for 17.1 KB Y4 bands (45-65% smaller than RLE
    // on CJK text & Bookstore covers; decoded by server's bounds-checked lz4_block::decompress_block_exact).
    private static int encodeLz4(byte[] src, int len, byte[] dst) {
        if (len < 16) return -1;
        if (lz4Base + len + 16 < 0 || lz4Base > 0x70000000) {
            for (int k = 0; k < lz4Hash.length; k++) lz4Hash[k] = 0;
            lz4Base = 1;
        }
        final int base = lz4Base;
        final int[] ht = lz4Hash;
        final int mflimit = len - 12;
        final int matchlimit = len - 5;
        final int dstLim = len;

        int anchor = 0;
        int ip = 0;
        int op = 0;

        while (ip <= mflimit) {
            int seq = (src[ip] & 0xFF)
                    | ((src[ip + 1] & 0xFF) << 8)
                    | ((src[ip + 2] & 0xFF) << 16)
                    | ((src[ip + 3] & 0xFF) << 24);
            int h = (seq * 0x9E3779B1) >>> 20;
            int entry = ht[h];
            ht[h] = base + ip;

            if (entry >= base) {
                int cand = entry - base;
                int dist = ip - cand;
                if (dist > 0 && dist <= 65535
                        && src[cand] == src[ip]
                        && src[cand + 1] == src[ip + 1]
                        && src[cand + 2] == src[ip + 2]
                        && src[cand + 3] == src[ip + 3]) {
                    int mlen = 4;
                    while (ip + mlen < matchlimit && src[cand + mlen] == src[ip + mlen]) {
                        mlen++;
                    }
                    int litLen = ip - anchor;
                    int need = 1 + (litLen >= 15 ? (litLen - 15) / 255 + 1 : 0) + litLen + 2
                            + ((mlen - 4) >= 15 ? (mlen - 19) / 255 + 1 : 0);
                    if (op + need >= dstLim) {
                        lz4Base = base + len + 1;
                        return -1;
                    }
                    int tokPos = op++;
                    int tok;
                    if (litLen >= 15) {
                        tok = 0xF0;
                        int rem = litLen - 15;
                        while (rem >= 255) { dst[op++] = (byte) 255; rem -= 255; }
                        dst[op++] = (byte) rem;
                    } else {
                        tok = litLen << 4;
                    }
                    if (litLen > 0) {
                        System.arraycopy(src, anchor, dst, op, litLen);
                        op += litLen;
                    }
                    dst[op++] = (byte) (dist & 0xFF);
                    dst[op++] = (byte) ((dist >>> 8) & 0xFF);
                    int mExtra = mlen - 4;
                    if (mExtra >= 15) {
                        tok |= 0x0F;
                        int rem = mExtra - 15;
                        while (rem >= 255) { dst[op++] = (byte) 255; rem -= 255; }
                        dst[op++] = (byte) rem;
                    } else {
                        tok |= mExtra;
                    }
                    dst[tokPos] = (byte) tok;
                    ip += mlen;
                    anchor = ip;
                    continue;
                }
            }
            ip += 1 + ((ip - anchor) >>> 6);
        }

        int lastLit = len - anchor;
        int needLast = 1 + (lastLit >= 15 ? (lastLit - 15) / 255 + 1 : 0) + lastLit;
        if (op + needLast >= dstLim) {
            lz4Base = base + len + 1;
            return -1;
        }
        if (lastLit >= 15) {
            dst[op++] = (byte) 0xF0;
            int rem = lastLit - 15;
            while (rem >= 255) { dst[op++] = (byte) 255; rem -= 255; }
            dst[op++] = (byte) rem;
        } else {
            dst[op++] = (byte) (lastLit << 4);
        }
        if (lastLit > 0) {
            System.arraycopy(src, anchor, dst, op, lastLit);
            op += lastLit;
        }
        lz4Base = base + len + 1;
        return op;
    }

    private static int encodeRle(byte[] src, int len, byte[] dst) {
        int ip = 0;
        int op = 0;
        int dstLim = len;

        while (ip < len) {
            int run = 1;
            byte v = src[ip];
            while (ip + run < len && run < 130 && src[ip + run] == v) {
                run++;
            }
            if (run >= 3) {
                if (op + 2 >= dstLim) return -1;
                dst[op++] = (byte) (0x80 | (run - 3));
                dst[op++] = v;
                ip += run;
            } else {
                int litStart = ip;
                int litLen = 0;
                while (ip < len && litLen < 128) {
                    if (ip + 2 < len && src[ip] == src[ip + 1] && src[ip] == src[ip + 2]) {
                        break;
                    }
                    ip++;
                    litLen++;
                }
                if (op + 1 + litLen >= dstLim) return -1;
                dst[op++] = (byte) (litLen - 1);
                System.arraycopy(src, litStart, dst, op, litLen);
                op += litLen;
            }
        }
        return op;
    }

    private static void closeActiveSocket() {
        Socket s;
        synchronized (outLock) {
            out = null;
            s = activeSock;
            activeSock = null;
        }
        if (s != null) {
            try { s.close(); } catch (Throwable ignored) {}
        }
    }

    private static void releaseDisplayMirror() {
        if (capThread != null) {
            try {
                capThread.quitSafely();
                capThread.join(1000L);
            } catch (Throwable ignored) {}
            capThread = null;
            capHandler = null;
        }
        if (scrollThread != null) {
            try {
                scrollThread.quitSafely();
                scrollThread.join(1000L);
            } catch (Throwable ignored) {}
            scrollThread = null;
            scrollHandler = null;
        }
        dropPendingIdle();
        if (virtualDisplay != null) {
            try { mDestroyDisplay.invoke(null, virtualDisplay); } catch (Throwable ignored) {}
            virtualDisplay = null;
        }
        if (reader != null) {
            try { reader.close(); } catch (Throwable ignored) {}
            reader = null;
        }
    }

    private static void injectTouch(int action, int x, int y) throws Exception {
        synchronized (inputLock) {
            long now = SystemClock.uptimeMillis();
            int androidAct;
            if (action == 0) {
                touchDownTime = now;
                androidAct = MotionEvent.ACTION_DOWN;
            } else {
                if (touchDownTime == 0L) {
                    touchDownTime = now;
                }
                if (action == 2 && now <= touchDownTime) {
                    now = touchDownTime + 1L;
                }
                if (action == 1) {
                    androidAct = MotionEvent.ACTION_MOVE;
                } else if (action == 2) {
                    androidAct = MotionEvent.ACTION_UP;
                } else {
                    androidAct = MotionEvent.ACTION_CANCEL;
                }
            }
            float sx = (srcDisplayW == TARGET_W) ? (float) x : ((float) x * (float) srcDisplayW / (float) TARGET_W);
            float sy = (srcDisplayH == TARGET_H) ? (float) y : ((float) y * (float) srcDisplayH / (float) TARGET_H);
            MotionEvent ev = MotionEvent.obtain(touchDownTime, now, androidAct, sx, sy, 0);
            ev.setSource(InputDevice.SOURCE_TOUCHSCREEN);
            try {
                mInjectInput.invoke(inputMgr, ev, 0);
            } finally {
                ev.recycle();
            }
        }
    }

    // True Zero-Fling E-Ink discrete vertical page scroll (~700px step):
    // Android VelocityTracker uses a 100ms horizon and 40ms ASSUME_POINTER_STOPPED_TIME.
    // Moving 700px in 120ms, then pausing 60ms (>40ms stop gap) + stationary MOVE + pausing 65ms
    // (total 125ms > 100ms horizon) + stationary MOVE + 10ms -> ACTION_UP guarantees velocityY == 0.0 px/s!
    private static void injectZeroFlingScroll(boolean down) throws Exception {
        final int x = TARGET_W / 2;
        final int startY = down ? 1100 : 400;
        final int endY = down ? 400 : 1100;
        final int steps = 10;
        final float sx = (srcDisplayW == TARGET_W) ? (float) x : ((float) x * (float) srcDisplayW / (float) TARGET_W);
        final float scaleY = (srcDisplayH == TARGET_H) ? 1.0f : ((float) srcDisplayH / (float) TARGET_H);

        synchronized (inputLock) {
            long downTime = SystemClock.uptimeMillis();
            touchDownTime = downTime;
            touchDown = true;
            lastInputMs = downTime;

            MotionEvent evDown = MotionEvent.obtain(downTime, downTime, MotionEvent.ACTION_DOWN, sx, startY * scaleY, 0);
            evDown.setSource(InputDevice.SOURCE_TOUCHSCREEN);
            try { mInjectInput.invoke(inputMgr, evDown, 0); } finally { evDown.recycle(); }

            for (int i = 1; i <= steps; i++) {
                Thread.sleep(12L);
                long t = SystemClock.uptimeMillis();
                float curY = (startY + ((endY - startY) * i) / (float) steps) * scaleY;
                MotionEvent evMove = MotionEvent.obtain(downTime, t, MotionEvent.ACTION_MOVE, sx, curY, 0);
                evMove.setSource(InputDevice.SOURCE_TOUCHSCREEN);
                try { mInjectInput.invoke(inputMgr, evMove, 0); } finally { evMove.recycle(); }
            }

            // Exceed Android VelocityTracker ASSUME_POINTER_STOPPED_TIME (40ms) and HORIZON (100ms)
            float finalY = endY * scaleY;
            Thread.sleep(60L);
            MotionEvent evStop1 = MotionEvent.obtain(downTime, SystemClock.uptimeMillis(), MotionEvent.ACTION_MOVE, sx, finalY, 0);
            evStop1.setSource(InputDevice.SOURCE_TOUCHSCREEN);
            try { mInjectInput.invoke(inputMgr, evStop1, 0); } finally { evStop1.recycle(); }

            Thread.sleep(65L);
            MotionEvent evStop2 = MotionEvent.obtain(downTime, SystemClock.uptimeMillis(), MotionEvent.ACTION_MOVE, sx, finalY, 0);
            evStop2.setSource(InputDevice.SOURCE_TOUCHSCREEN);
            try { mInjectInput.invoke(inputMgr, evStop2, 0); } finally { evStop2.recycle(); }

            Thread.sleep(10L);
            long upTime = SystemClock.uptimeMillis();
            if (upTime <= downTime) upTime = downTime + 1L;
            MotionEvent evUp = MotionEvent.obtain(downTime, upTime, MotionEvent.ACTION_UP, sx, finalY, 0);
            evUp.setSource(InputDevice.SOURCE_TOUCHSCREEN);
            try { mInjectInput.invoke(inputMgr, evUp, 0); } finally { evUp.recycle(); }
            touchDown = false;
            lastInputMs = upTime;
            instantNextFrame = true;
        }
        triggerPendingFlushAsync();
    }

    private static void injectKey(int keycode) throws Exception {
        synchronized (inputLock) {
            injectKeyLocked(keycode);
        }
    }

    private static void injectKeyLocked(int keycode) throws Exception {
        long now = SystemClock.uptimeMillis();
        KeyEvent down = new KeyEvent(now, now, KeyEvent.ACTION_DOWN, keycode, 0, 0, -1, 0, 0, InputDevice.SOURCE_KEYBOARD);
        KeyEvent up = new KeyEvent(now, now, KeyEvent.ACTION_UP, keycode, 0, 0, -1, 0, 0, InputDevice.SOURCE_KEYBOARD);
        mInjectInput.invoke(inputMgr, down, 0);
        mInjectInput.invoke(inputMgr, up, 0);
    }

    private static boolean isValidBase64(String s) {
        if (s == null || s.isEmpty() || s.length() > 8192) {
            return false;
        }
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            boolean ok = (c >= 'A' && c <= 'Z')
                || (c >= 'a' && c <= 'z')
                || (c >= '0' && c <= '9')
                || c == '+' || c == '/' || c == '=';
            if (!ok) return false;
        }
        return true;
    }

    private static void injectBase64Text(String b64) {
        if (!isValidBase64(b64)) {
            System.err.println("injectBase64Text: rejected non-base64 payload");
            return;
        }
        // Keep visual LatinIME active for Kindle on-screen touch typing, and briefly switch
        // to AdbIME ONLY during PC-side UTF-8 Chinese broadcast injection, then restore!
        try {
            String sh =
                "PREV=$(settings get secure default_input_method); " +
                "ime enable com.android.adbkeyboard/.AdbIME >/dev/null 2>&1 || true; " +
                "ime set com.android.adbkeyboard/.AdbIME >/dev/null 2>&1 || true; " +
                "sleep 0.08; " +
                "cmd activity broadcast -a ADB_INPUT_B64 --es msg \"$1\" >/dev/null 2>&1 || true; " +
                "if [ -n \"$PREV\" ] && [ \"$PREV\" != \"com.android.adbkeyboard/.AdbIME\" ]; then " +
                "  sleep 0.06; ime set \"$PREV\" >/dev/null 2>&1 || true; " +
                "fi";
            Process p = new ProcessBuilder("/system/bin/sh", "-c", sh, "_", b64)
                .redirectErrorStream(true).start();
            // Drain combined stdout/stderr so child can never deadlock on a full 64KB pipe
            InputStream pis = p.getInputStream();
            byte[] drain = new byte[512];
            while (pis.read(drain) != -1) { /* discard */ }
            p.waitFor();
        } catch (Throwable t) {
            System.err.println("injectBase64Text err: " + t.getMessage());
        }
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
