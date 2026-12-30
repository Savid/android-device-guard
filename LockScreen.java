// Run only as the phone's privileged local guard. Request Android's own keyguard.
import android.content.Context;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;
import android.os.SystemClock;
import android.system.Os;
import android.system.OsConstants;
import android.system.StructPollfd;
import android.view.InputEvent;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import java.io.FileDescriptor;
import java.lang.reflect.InvocationTargetException;

public final class LockScreen {
    // A short renewable lease, scoped to the guard's pipe. Never wakes a
    // sleeping phone. The OS releases it on timeout or process death.
    @SuppressWarnings("deprecation")
    private static void stayAwake() throws Exception {
        Looper.prepareMainLooper();
        Class<?> activityThread = Class.forName("android.app.ActivityThread");
        Object thread = activityThread.getMethod("systemMain").invoke(null);
        Context context = (Context) activityThread.getMethod("getSystemContext").invoke(thread);
        PowerManager power = context.getSystemService(PowerManager.class);
        PowerManager.WakeLock lease = power.newWakeLock(PowerManager.SCREEN_DIM_WAKE_LOCK, "DeviceGuard:USB");
        lease.setReferenceCounted(false);
        boolean dark = false;
        try {
            StructPollfd fd = new StructPollfd();
            fd.fd = FileDescriptor.in;
            fd.events = (short) OsConstants.POLLIN;
            while (Os.poll(new StructPollfd[] {fd}, 6000) > 0 && System.in.read() != -1) {
                lease.acquire(8000);
                if (!dark) {
                    Panel.dark();
                    dark = true;
                }
            }
        } finally {
            if (lease.isHeld()) lease.release();
        }
    }

    private static final int WRONG = 3;
    private static final int THROTTLED = 4;
    private static final int UNSUPPORTED = 5;
    private static final int STUCK = 6;

    private static Object service(String name, String type) throws Exception {
        Object binder = Class.forName("android.os.ServiceManager")
            .getMethod("getService", String.class).invoke(null, name);
        return Class.forName(type + "$Stub")
            .getMethod("asInterface", IBinder.class).invoke(null, binder);
    }

    // Ask Android whether the credential is right before typing anything, so a
    // stale PIN costs one attempt each time. After a reboot this also decrypts
    // the user's storage. Returns 0 or an exit status.
    private static int verify(Object settings, int type, String pin) throws Exception {
        Class<?> credential = Class.forName("com.android.internal.widget.LockscreenCredential");
        Object value = credential.getMethod(type == 3 ? "createPin" : "createPassword", CharSequence.class)
            .invoke(null, pin);
        Object response = Class.forName("com.android.internal.widget.ILockSettings")
            .getMethod("checkCredential", credential, int.class,
                Class.forName("com.android.internal.widget.ICheckCredentialProgressCallback"))
            .invoke(settings, value, 0, null);
        Class<?> result = response.getClass();
        if ((Boolean) result.getMethod("isMatched").invoke(response)) return 0;
        return (Integer) result.getMethod("getTimeout").invoke(response) > 0 ? THROTTLED : WRONG;
    }

    // Deliver an event only to windows owned by uid. Android refuses it if any
    // other app, such as an alarm or a call, has focus over the keyguard.
    private static boolean inject(KeyEvent event, int uid) throws Exception {
        Class<?> manager = Class.forName("android.hardware.input.InputManagerGlobal");
        Object input = manager.getMethod("getInstance").invoke(null);
        return (Boolean) manager.getMethod("injectInputEvent", InputEvent.class, int.class, int.class)
            .invoke(input, KeyEvent.changeTimeRepeat(event, SystemClock.uptimeMillis(), 0), 2 /* wait */, uid);
    }

    // Android may already have accepted the last digit without Enter. Then
    // another app has the focus and refuses the key.
    private static void enter(int uid) throws Exception {
        try {
            key(KeyEvent.KEYCODE_ENTER, uid);
        } catch (InvocationTargetException e) {
            if (!(e.getCause() instanceof IllegalArgumentException)) throw e;
        }
    }

    private static boolean key(int code, int uid) throws Exception {
        return inject(new KeyEvent(KeyEvent.ACTION_DOWN, code), uid)
            & inject(new KeyEvent(KeyEvent.ACTION_UP, code), uid);
    }

    private static boolean type(KeyEvent[] typed, int uid) throws Exception {
        for (int i = 0; i < 16; i++) if (!key(KeyEvent.KEYCODE_DEL, uid)) return false;
        for (KeyEvent event : typed) if (!inject(event, uid)) return false;
        return true;
    }

    private static boolean locked(Object wm) throws Exception {
        return (Boolean) Class.forName("android.view.IWindowManager")
            .getMethod("isKeyguardLocked").invoke(wm);
    }

    private static boolean opened(Object wm, int millis) throws Exception {
        for (int i = 0; i < millis / 100; i++) {
            if (!locked(wm)) return true;
            Thread.sleep(100);
        }
        return !locked(wm);
    }

    private static int unlock(boolean prompt) throws Exception {
        byte[] data = new byte[65];
        int length = 0;
        for (int n; length < data.length && (n = System.in.read(data, length, data.length - length)) > 0; ) length += n;
        if (length < 4 || length == data.length) return UNSUPPORTED;
        String pin = new String(data, 0, length, "US-ASCII");

        Object settings = service("lock_settings", "com.android.internal.widget.ILockSettings");
        int type = (Integer) Class.forName("com.android.internal.widget.ILockSettings")
            .getMethod("getCredentialType", int.class).invoke(settings, 0);
        // 3 is a PIN and 4 a password. A pattern cannot be typed.
        if (type != 4 && (type != 3 || !pin.matches("[0-9]+"))) return UNSUPPORTED;

        Looper.prepareMainLooper();
        Class<?> activityThread = Class.forName("android.app.ActivityThread");
        Object thread = activityThread.getMethod("systemMain").invoke(null);
        Context context = (Context) activityThread.getMethod("getSystemContext").invoke(thread);
        int systemUi = context.getPackageManager().getPackageUid("com.android.systemui", 0);
        KeyEvent[] typed = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD).getEvents(pin.toCharArray());
        if (typed == null) return UNSUPPORTED;

        int status = verify(settings, type, pin);
        if (status != 0) return status;

        if (prompt) {
            // An app's request to confirm the screen lock is already in front.
            if (!type(typed, systemUi)) return STUCK;
            enter(systemUi);
            return 0;
        }

        Object wm = service("window", "android.view.IWindowManager");
        Class<?> windows = Class.forName("android.view.IWindowManager");
        key(KeyEvent.KEYCODE_WAKEUP, -1);
        Thread.sleep(700);
        // For a secure keyguard this only brings up the credential prompt.
        windows.getMethod("dismissKeyguard", Class.forName("com.android.internal.policy.IKeyguardDismissCallback"),
            CharSequence.class).invoke(wm, null, null);
        if (opened(wm, 1500)) return 0;
        if (!type(typed, systemUi)) return STUCK;
        if (locked(wm)) enter(systemUi);
        return opened(wm, 15000) ? 0 : STUCK;
    }

    public static void main(String[] args) throws Exception {
        if (args.length == 1 && (args[0].equals("unlock") || args[0].equals("confirm"))) {
            System.exit(unlock(args[0].equals("confirm")));
        }
        if (args.length == 1 && args[0].equals("awake")) {
            stayAwake();
            return;
        }
        Class<?> global = Class.forName("android.view.WindowManagerGlobal");
        Object wm = global.getMethod("getWindowManagerService").invoke(null);
        Class.forName("android.view.IWindowManager")
            .getMethod("lockNow", Class.forName("android.os.Bundle"))
            .invoke(wm, new Object[] {null});
    }
}
