package a11y.autopilot;

import java.io.File;
import java.lang.instrument.Instrumentation;
import java.util.jar.JarFile;

/** javaagent entry point and AWT's deferred assistive technology constructor. */
public final class JavaAccess {
    private static final String PROPERTY = "javax.accessibility.assistive_technologies";
    private static final String WRAPPER = "org.GNOME.Accessibility.AtkWrapper";

    public static void premain(String ignored, Instrumentation instrumentation) {
        try {
            File dir = new File(JavaAccess.class.getProtectionDomain().getCodeSource()
                    .getLocation().toURI()).getParentFile();
            File wrapper = new File(dir, "java-atk-wrapper.jar");
            // A session can still inherit this agent after the bridge is uninstalled.
            if (!wrapper.isFile() || !new File(dir, "libatk-wrapper.so").isFile()) {
                return;
            }
            String configured = System.getProperty(PROPERTY);
            if (configured != null && !configured.equals(WRAPPER)) {
                return; // Respect an explicit JVM accessibility setting.
            }
            // Native ATK threads use FindClass with the system loader, not the boot loader.
            instrumentation.appendToSystemClassLoaderSearch(new JarFile(wrapper));
            System.setProperty(PROPERTY, JavaAccess.class.getName());
        } catch (Exception | LinkageError error) {
            warn(error);
        }
    }

    public JavaAccess() {
        try {
            // Not in premain: Ghidra and other launchers run headless helper JVMs.
            Class.forName(WRAPPER).getConstructor().newInstance();
        } catch (ReflectiveOperationException | LinkageError error) {
            warn(error);
        }
    }

    private static void warn(Throwable error) {
        System.err.println("a11y-autopilot could not enable Java accessibility: " + error);
    }
}
