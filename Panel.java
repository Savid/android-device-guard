// Set physical display power without waking Android.
import android.os.IBinder;
import java.lang.reflect.Method;

final class Panel {
    static void dark() throws Exception {
        Class<?> surface = Class.forName("android.view.SurfaceControl");
        // The physical displays' tokens belong to the system server's DisplayControl.
        Class<?> source = displayControl();
        Method ids = source.getMethod("getPhysicalDisplayIds");
        Method token = source.getMethod("getPhysicalDisplayToken", long.class);
        Method power = surface.getMethod("setDisplayPowerMode", IBinder.class, int.class);
        long[] panels = (long[]) ids.invoke(null);
        if (panels.length == 0) throw new IllegalStateException("no physical display");
        for (long id : panels) {
            power.invoke(null, token.invoke(null, id), 0);
        }
    }

    private static Class<?> displayControl() throws Exception {
        Class<?> factory = Class.forName("com.android.internal.os.ClassLoaderFactory");
        Method create = factory.getDeclaredMethod("createClassLoader", String.class, String.class, String.class,
                ClassLoader.class, int.class, boolean.class, String.class);
        ClassLoader loader = (ClassLoader) create.invoke(null, "/system/framework/services.jar", null, null,
                ClassLoader.getSystemClassLoader(), 0, true, null);
        Class<?> control = loader.loadClass("com.android.server.display.DisplayControl");
        Method load = Runtime.class.getDeclaredMethod("loadLibrary0", Class.class, String.class);
        load.setAccessible(true);
        load.invoke(Runtime.getRuntime(), control, "android_servers");
        return control;
    }
}
