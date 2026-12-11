import android.app.UiAutomation;
import android.accessibilityservice.AccessibilityServiceInfo;
import android.graphics.Rect;
import android.os.Build;
import android.os.Bundle;
import android.os.HandlerThread;
import android.os.Looper;
import android.os.SystemClock;
import android.view.InputDevice;
import android.view.InputEvent;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.accessibility.AccessibilityEvent;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;
import java.io.BufferedReader;
import java.io.File;
import java.io.FileOutputStream;
import java.io.FileDescriptor;
import java.io.InputStreamReader;
import java.io.PrintStream;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import org.json.JSONArray;
import org.json.JSONObject;

/**
 * Runs on the phone as the shell user (app_process, nothing is installed): one JSON line in, one out,
 * until the Mac closes the connection. The screen's elements come from UiAutomation without its wait for
 * an idle screen; touches and keys are injected as `input` does, without a process for each.
 */
public final class FastAgent {
    private static final int MAX_NODES = 3000;
    private static final long MAX_MILLIS = 4000;
    private static final int MAX_TEXT = 1000;
    private static final int WAIT_FOR_FINISH = 2;

    private static UiAutomation ui;
    private static Object input;
    private static Method inject;

    public static void main(String[] args) throws Exception {
        PrintStream out = new PrintStream(new FileOutputStream(FileDescriptor.out), false, "UTF-8");
        // What the system's own code prints must not land between the answers.
        System.setOut(System.err);
        // The file was needed only to load it.
        String path = System.getenv("CLASSPATH");
        if (path != null && path.startsWith("/data/local/tmp/")) new File(path).delete();
        try {
            connect();
            out.println(new JSONObject().put("ready", true).put("sdk", Build.VERSION.SDK_INT));
        } catch (Throwable error) {
            out.println(failure(error));
            out.flush();
            System.exit(1);
        }
        out.flush();
        BufferedReader in = new BufferedReader(new InputStreamReader(System.in, "UTF-8"));
        for (String line; (line = in.readLine()) != null; ) {
            JSONObject answer;
            try {
                answer = answer(new JSONObject(line));
            } catch (Throwable error) {
                answer = failure(error);
            }
            out.println(answer);
            out.flush();
        }
        try {
            // The next one can connect at once.
            UiAutomation.class.getDeclaredMethod("disconnect").invoke(ui);
        } catch (Throwable ignored) {
            // The system notices by itself, a moment later.
        }
        System.exit(0);
    }

    private static JSONObject failure(Throwable error) throws Exception {
        while (error.getCause() != null && !String.valueOf(error.getCause().getMessage()).startsWith("Remote stack trace"))
            error = error.getCause();
        return new JSONObject().put("error", error.getMessage() != null ? error.getMessage() : error.toString());
    }

    private static void connect() throws Exception {
        Looper.prepareMainLooper();
        HandlerThread thread = new HandlerThread("fast-agent");
        thread.start();
        Class<?> link = Class.forName("android.app.UiAutomationConnection");
        Class<?> type = Class.forName("android.app.IUiAutomationConnection");
        ui = UiAutomation.class.getDeclaredConstructor(Looper.class, type)
                .newInstance(thread.getLooper(), link.getDeclaredConstructor().newInstance());
        try {
            // The phone's own accessibility services keep running.
            UiAutomation.class.getDeclaredMethod("connect", int.class)
                    .invoke(ui, UiAutomation.FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES);
        } catch (NoSuchMethodException old) {
            UiAutomation.class.getDeclaredMethod("connect").invoke(ui);
        }
        AccessibilityServiceInfo info = ui.getServiceInfo();
        info.eventTypes = AccessibilityEvent.TYPES_ALL_MASK;
        info.flags |= AccessibilityServiceInfo.FLAG_RETRIEVE_INTERACTIVE_WINDOWS
                | AccessibilityServiceInfo.FLAG_REPORT_VIEW_IDS;
        ui.setServiceInfo(info);
        Class<?> manager;
        try {
            manager = Class.forName("android.hardware.input.InputManagerGlobal");
        } catch (ClassNotFoundException old) {
            manager = Class.forName("android.hardware.input.InputManager");
        }
        input = manager.getDeclaredMethod("getInstance").invoke(null);
        inject = manager.getMethod("injectInputEvent", InputEvent.class, int.class);
    }

    private static JSONObject answer(JSONObject request) throws Exception {
        JSONObject ok = new JSONObject();
        switch (request.getString("op")) {
            case "dump":
                return dump();
            case "front": {
                AccessibilityNodeInfo root = ui.getRootInActiveWindow();
                return ok.put("front", root == null ? "" : String.valueOf(root.getPackageName()));
            }
            case "gesture":
                gesture(request);
                return ok;
            case "key": {
                long now = SystemClock.uptimeMillis();
                int code = request.getInt("code"), meta = request.optInt("meta");
                key(new KeyEvent(now, now, KeyEvent.ACTION_DOWN, code, 0, meta, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0,
                        InputDevice.SOURCE_KEYBOARD));
                key(new KeyEvent(now, SystemClock.uptimeMillis(), KeyEvent.ACTION_UP, code, 0, meta,
                        KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD));
                return ok;
            }
            case "text":
                type(request.getString("text"));
                return ok;
            default:
                throw new IllegalArgumentException("unknown op");
        }
    }

    // MARK: - Screen

    private static JSONObject dump() throws Exception {
        forget();
        long deadline = SystemClock.uptimeMillis() + MAX_MILLIS;
        JSONObject screen = display();
        JSONArray windows = new JSONArray();
        int[] count = {0};
        boolean complete = true;
        List<AccessibilityWindowInfo> all = new ArrayList<>(ui.getWindows());
        Collections.sort(all, (a, b) -> a.getLayer() - b.getLayer());
        String front = "";
        for (AccessibilityWindowInfo window : all) {
            AccessibilityNodeInfo root = window.getRoot();
            if (root == null) {
                complete &= !window.isActive();
                continue;
            }
            if (window.isActive()) front = String.valueOf(root.getPackageName());
            complete &= add(windows, root, window.getType(), count, deadline, window);
        }
        if (windows.length() == 0) {
            AccessibilityNodeInfo root = ui.getRootInActiveWindow();
            if (root == null) {
                complete = false;
            } else {
                front = String.valueOf(root.getPackageName());
                complete &= add(windows, root, AccessibilityWindowInfo.TYPE_APPLICATION, count, deadline, null);
            }
        }
        return screen.put("front", front).put("windows", windows).put("complete", complete);
    }

    private static boolean add(JSONArray windows, AccessibilityNodeInfo root, int type, int[] count, long deadline,
            AccessibilityWindowInfo window) throws Exception {
        Rect r = new Rect();
        if (window != null) window.getBoundsInScreen(r); else root.getBoundsInScreen(r);
        JSONArray nodes = new JSONArray();
        // A keyboard's keys, and the status bar's icons, are nobody's target.
        boolean whole = type != AccessibilityWindowInfo.TYPE_INPUT_METHOD ? walk(root, -1, nodes, count, deadline) : true;
        windows.put(new JSONObject().put("type", type).put("pkg", String.valueOf(root.getPackageName()))
                .put("frame", frame(r)).put("nodes", nodes));
        return whole;
    }

    /** Reads that came before an event the phone has yet to send would answer from the cache. */
    private static void forget() {
        try {
            if (Build.VERSION.SDK_INT >= 34) {
                ui.clearCache();
            } else {
                Class<?> client = Class.forName("android.view.accessibility.AccessibilityInteractionClient");
                client.getDeclaredMethod("clearCache").invoke(client.getDeclaredMethod("getInstance").invoke(null));
            }
        } catch (Throwable ignored) {
            // The cache follows the phone's events anyway.
        }
    }

    private static JSONObject display() throws Exception {
        Class<?> manager = Class.forName("android.hardware.display.DisplayManagerGlobal");
        Object info = manager.getMethod("getDisplayInfo", int.class)
                .invoke(manager.getDeclaredMethod("getInstance").invoke(null), 0);
        return new JSONObject().put("width", field(info, "logicalWidth")).put("height", field(info, "logicalHeight"))
                .put("dpi", field(info, "logicalDensityDpi"));
    }

    private static int field(Object of, String name) throws Exception {
        Field f = of.getClass().getDeclaredField(name);
        f.setAccessible(true);
        return f.getInt(of);
    }

    private static JSONArray frame(Rect r) {
        return new JSONArray().put(r.left).put(r.top).put(r.width()).put(r.height());
    }

    private static String text(CharSequence s) {
        if (s == null) return "";
        return s.length() > MAX_TEXT ? s.subSequence(0, MAX_TEXT).toString() : s.toString();
    }

    /** Parents before children; whether all of it was read. */
    private static boolean walk(AccessibilityNodeInfo n, int parent, JSONArray nodes, int[] count, long deadline)
            throws Exception {
        if (count[0] >= MAX_NODES || SystemClock.uptimeMillis() > deadline) return false;
        if (!n.isVisibleToUser()) return true;
        count[0]++;
        int at = nodes.length();
        Rect r = new Rect();
        n.getBoundsInScreen(r);
        JSONObject o = new JSONObject().put("parent", parent).put("class", text(n.getClassName())).put("frame", frame(r));
        put(o, "text", n.getText());
        put(o, "desc", n.getContentDescription());
        put(o, "hint", n.getHintText());
        put(o, "id", n.getViewIdResourceName());
        if (Build.VERSION.SDK_INT >= 30) put(o, "state", n.getStateDescription());
        flag(o, "clickable", n.isClickable());
        flag(o, "checkable", n.isCheckable());
        flag(o, "checked", n.isChecked());
        flag(o, "disabled", !n.isEnabled());
        flag(o, "focused", n.isFocused());
        flag(o, "editable", n.isEditable());
        flag(o, "password", n.isPassword());
        flag(o, "hinting", n.isShowingHintText());
        flag(o, "list", n.getCollectionInfo() != null);
        if (n.getRangeInfo() != null) o.put("range", (double) n.getRangeInfo().getCurrent());
        nodes.put(o);
        boolean whole = true;
        for (int i = 0, children = n.getChildCount(); i < children; i++) {
            AccessibilityNodeInfo child = n.getChild(i);
            // One that went away while the screen was read.
            if (child != null) whole &= walk(child, at, nodes, count, deadline);
        }
        return whole;
    }

    private static void put(JSONObject o, String key, CharSequence value) throws Exception {
        if (value != null && value.length() > 0) o.put(key, text(value));
    }

    private static void flag(JSONObject o, String key, boolean value) throws Exception {
        if (value) o.put(key, true);
    }

    // MARK: - Touch and keys

    /** One finger: down at `from`, still for `hold` ms, to `to` in `ms`, up. */
    private static void gesture(JSONObject g) throws Exception {
        JSONArray from = g.getJSONArray("from"), to = g.getJSONArray("to");
        float x0 = (float) from.getDouble(0), y0 = (float) from.getDouble(1);
        float x1 = (float) to.getDouble(0), y1 = (float) to.getDouble(1);
        long hold = g.optLong("hold"), ms = g.optLong("ms");
        int taps = g.optInt("taps", 1);
        for (int tap = 0; tap < taps; tap++) {
            if (tap > 0) Thread.sleep(80);
            long down = SystemClock.uptimeMillis();
            try {
                touch(down, down, MotionEvent.ACTION_DOWN, x0, y0, WAIT_FOR_FINISH);
            } catch (IllegalStateException stuck) {
                // A finger the phone still counts as down (a gesture it cut off) refuses the next one: it never landed.
                touch(down, down, MotionEvent.ACTION_CANCEL, x0, y0, 0);
                down = SystemClock.uptimeMillis();
                touch(down, down, MotionEvent.ACTION_DOWN, x0, y0, WAIT_FOR_FINISH);
            }
            boolean up = false;
            float x = x0, y = y0;
            try {
                Thread.sleep(hold);
                long start = SystemClock.uptimeMillis();
                for (long now; (now = SystemClock.uptimeMillis()) - start < ms; Thread.sleep(8)) {
                    float part = (now - start) / (float) ms;
                    x = x0 + (x1 - x0) * part;
                    y = y0 + (y1 - y0) * part;
                    touch(down, now, MotionEvent.ACTION_MOVE, x, y, 0);
                }
                if (ms > 0) touch(down, SystemClock.uptimeMillis(), MotionEvent.ACTION_MOVE, x = x1, y = y1, WAIT_FOR_FINISH);
                // Still for a moment before the finger lifts: a list then stops where it was dragged.
                long rest = g.optLong("rest");
                if (rest > 0) {
                    Thread.sleep(rest);
                    touch(down, SystemClock.uptimeMillis(), MotionEvent.ACTION_MOVE, x1, y1, WAIT_FOR_FINISH);
                }
                up = true;
                touch(down, SystemClock.uptimeMillis(), MotionEvent.ACTION_UP, x, y, WAIT_FOR_FINISH);
            } finally {
                if (!up) touch(down, SystemClock.uptimeMillis(), MotionEvent.ACTION_CANCEL, x, y, 0);
            }
        }
    }

    private static void touch(long down, long now, int action, float x, float y, int mode) throws Exception {
        MotionEvent event = MotionEvent.obtain(down, now, action, x, y, action == MotionEvent.ACTION_UP ? 0f : 1f, 1f, 0, 1f, 1f, 0, 0);
        event.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        boolean sent = (Boolean) inject.invoke(input, event, mode);
        event.recycle();
        // The system takes an edge swipe over from the app (Back, Home): its later part then counts as unsent.
        if (!sent && action == MotionEvent.ACTION_DOWN) refused();
    }

    private static void key(KeyEvent event) throws Exception {
        if (!(Boolean) inject.invoke(input, event, WAIT_FOR_FINISH)) refused();
    }

    private static void refused() {
        throw new IllegalStateException("the phone refused the touch or key (on some phones: Developer options, "
                + "\"USB debugging (Security settings)\" on)");
    }

    private static void type(String text) throws Exception {
        KeyEvent[] events = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD).getEvents(text.toCharArray());
        if (events != null) {
            for (KeyEvent e : events) key(KeyEvent.changeTimeRepeat(e, SystemClock.uptimeMillis(), 0));
            return;
        }
        // Letters no key types (Vietnamese): the field takes its whole new text.
        AccessibilityNodeInfo field = null;
        AccessibilityNodeInfo root = ui.getRootInActiveWindow();
        if (root != null) field = editable(root);
        if (field == null) throw new IllegalStateException("no text field has the keyboard");
        String old = field.getText() == null || field.isShowingHintText() ? "" : field.getText().toString();
        if (field.isPassword() && !old.isEmpty())
            throw new IllegalStateException("a filled password field takes only characters a US keyboard has");
        int start = field.getTextSelectionStart(), end = field.getTextSelectionEnd();
        if (start < 0 || end < start || end > old.length()) start = end = old.length();
        Bundle value = new Bundle();
        value.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE,
                old.substring(0, start) + text + old.substring(end));
        if (!field.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, value))
            throw new IllegalStateException("the field refused the text");
        Bundle caret = new Bundle();
        caret.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, start + text.length());
        caret.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, start + text.length());
        field.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, caret);
    }

    private static AccessibilityNodeInfo editable(AccessibilityNodeInfo n) {
        if (n.isEditable() && n.isFocused()) return n;
        for (int i = 0; i < n.getChildCount(); i++) {
            AccessibilityNodeInfo child = n.getChild(i);
            AccessibilityNodeInfo found = child == null ? null : editable(child);
            if (found != null) return found;
        }
        return null;
    }
}
