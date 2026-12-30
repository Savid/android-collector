package dev.savid.androidcollector;

import android.app.*;
import android.content.*;
import android.content.res.ColorStateList;
import android.graphics.*;
import android.graphics.drawable.*;
import android.os.*;
import android.text.*;
import android.view.*;
import android.widget.*;
import java.util.concurrent.*;
import org.json.*;

public final class MainActivity extends Activity {
    static final int INK = 0xff151c36, MUTED = 0xff657087, ACCENT = 0xff4356dc, PALE = 0xffedf0ff;
    static final int WHITE = Color.WHITE, EDGE = 0xffe4e7ef, MATCH = -1, WRAP = -2;
    static final String[] LABELS = {"Telegram", "Discord", "Signal"};
    static final String[] NOTES = {"Local messages", "Local history and threads", "Local messages or exports"};
    static final String PLACEHOLDER = "https://collector.invalid/v1/logs";
    final ExecutorService io = Executors.newSingleThreadExecutor();
    final boolean[] enabled = new boolean[3];
    Worker worker;
    String url = "", device = "phone", revision = "";
    boolean busy, headers, dirty, missing;
    enum Service { SETUP, STOPPED, REQUESTED, RUNNING }
    Service service = Service.SETUP;
    String boot = "off";
    boolean discordChanged, dms, rulesFileOnly;
    int openDialogs;
    String rules = "";
    TextView feedback;
    LinearLayout page;
    ScrollView scroll;
    boolean active() {
        return service == Service.RUNNING || service == Service.REQUESTED;
    }
    int dp(float n) {
        return Math.round(getResources().getDisplayMetrics().density * n);
    }
    GradientDrawable shape(int fill, int radius, int stroke) {
        GradientDrawable g = new GradientDrawable();
        g.setColor(fill);
        g.setCornerRadius(dp(radius));
        if (stroke != 0)
            g.setStroke(dp(1), stroke);
        return g;
    }
    LinearLayout group(boolean row) {
        LinearLayout l = new LinearLayout(this);
        l.setOrientation(row ? LinearLayout.HORIZONTAL : LinearLayout.VERTICAL);
        if (row)
            l.setGravity(Gravity.CENTER_VERTICAL);
        return l;
    }
    TextView text(String s, int size, int color, boolean bold) {
        TextView t = new TextView(this);
        t.setText(s);
        t.setTextSize(size);
        t.setTextColor(color);
        t.setTypeface(Typeface.create(Typeface.SANS_SERIF, bold ? 620 : 400, false));
        t.setIncludeFontPadding(false);
        t.setGravity(Gravity.CENTER_VERTICAL);
        return t;
    }
    TextView button(String label, int bg, int fg, Runnable click) {
        TextView t = text(label, 15, fg, true);
        t.setGravity(Gravity.CENTER);
        t.setMinHeight(dp(46));
        t.setPadding(dp(16), dp(8), dp(16), dp(8));
        t.setBackground(new RippleDrawable(ColorStateList.valueOf(0x226778fb), shape(bg, 14, 0), null));
        t.setOnClickListener(v -> {
            if (!busy)
                click.run();
        });
        return t;
    }
    void row(LinearLayout parent, View view, int gap) {
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(MATCH, WRAP);
        lp.topMargin = dp(gap);
        parent.addView(view, lp);
    }
    void fill(LinearLayout l, View v) {
        l.addView(v, new LinearLayout.LayoutParams(0, WRAP, 1));
    }
    LinearLayout panel() {
        LinearLayout l = group(false);
        l.setBackground(shape(WHITE, 20, EDGE));
        l.setPadding(dp(16), dp(4), dp(16), dp(4));
        return l;
    }
    void title(String label, String right) {
        LinearLayout l = group(true);
        fill(l, text(label, 18, INK, true));
        l.addView(text(right, 13, MUTED, false));
        row(page, l, 22);
    }
    void label(LinearLayout l, String title, String detail) {
        LinearLayout copy = group(false);
        copy.setPadding(dp(13), 0, dp(6), 0);
        TextView name = text(title, 16, INK, true);
        name.setSingleLine();
        name.setEllipsize(TextUtils.TruncateAt.END);
        row(copy, name, 0);
        TextView note = text(detail, 13, MUTED, false);
        note.setSingleLine();
        note.setEllipsize(TextUtils.TruncateAt.MIDDLE);
        row(copy, note, 4);
        fill(l, copy);
    }
    void message(String s, boolean error) {
        feedback.setText(s);
        feedback.setTextColor(error ? 0xffb63537 : 0xff226c54);
        feedback.setVisibility(s.isEmpty() ? View.GONE : View.VISIBLE);
        if (error)
            scroll.smoothScrollTo(0, 0);
    }
    int count() {
        int n = 0;
        for (boolean b : enabled)
            if (b)
                n++;
        return n;
    }
    void dashboard() {
        page.removeAllViews();
        boolean ready = !revision.isEmpty();
        boolean unavailable = !ready && service != Service.SETUP;
        boolean setup = service == Service.SETUP || (missing && !active());
        boolean running = service == Service.RUNNING;
        boolean requested = service == Service.REQUESTED;
        LinearLayout top = group(true);
        ImageView mark = new ImageView(this);
        mark.setImageResource(getApplicationInfo().icon);
        top.addView(mark, dp(36), dp(36));
        TextView name = text("Collector", 25, INK, true);
        name.setSingleLine();
        name.setAutoSizeTextTypeUniformWithConfiguration(14, 25, 1, android.util.TypedValue.COMPLEX_UNIT_SP);
        name.setLetterSpacing(-.035f);
        name.setPadding(dp(10), 0, 0, 0);
        fill(top, name);
        top.addView(button("Settings", PALE, ACCENT, this::settings));
        row(page, top, 0);
        FrameLayout hero = new FrameLayout(this);
        hero.setBackground(shape(0xff182141, 23, 0));
        hero.setClipToOutline(true);
        hero.addView(new Artwork(this, -1), MATCH, MATCH);
        LinearLayout front = group(false);
        front.setPadding(dp(21), dp(19), dp(21), dp(20));
        LinearLayout key = group(true);
        View dot = new View(this);
        dot.setBackground(shape(running ? 0xff74efbc : 0xffaebaff, 6, 0));
        key.addView(dot, dp(8), dp(8));
        TextView state = text("   " + service.name(), 11, 0xffd7deff, true);
        state.setLetterSpacing(.12f);
        key.addView(state);
        row(front, key, 0);
        TextView h = text(running       ? "Collecting"
                        : requested     ? "Worker offline"
                        : unavailable   ? "Check settings"
                        : !ready        ? "Connect device"
                        : dirty         ? "Unsaved changes"
                        : url.isEmpty() ? "Add a receiver"
                                        : "Collection paused",
                24, WHITE, true);
        h.setLetterSpacing(-.03f);
        row(front, h, 10);
        String sub = unavailable ? "Cannot load collector.toml"
                : requested ? (boot.equals("on") ? "Waiting for automatic restart" : "Automatic restart paused")
                : !ready ? "Root access required" : count() + " of " + LABELS.length + " sources  ·  " + device;
        TextView summary = text(sub, 14, 0xffccd4ee, false);
        summary.setMaxLines(1);
        summary.setEllipsize(TextUtils.TruncateAt.END);
        row(front, summary, 6);
        TextView action = button(active() ? "Stop collection"
                        : setup         ? "Set up"
                        : unavailable   ? "Reload settings"
                        : url.isEmpty() ? "Set destination"
                        : dirty         ? "Save changes"
                                        : "Start collection",
                0xfff3f5ff, INK, () -> {
                    if (active())
                        operation("stop", null);
                    else if (setup)
                        connect();
                    else if (unavailable)
                        operation("show", null);
                    else if (url.isEmpty())
                        destination();
                    else if (dirty)
                        operation("save", form());
                    else if (count() == 0)
                        message("Choose at least one source.", true);
                    else {
                        JSONObject confirmed = form();
                        confirm("Start collection?",
                                "Saved history from the selected sources and any pending records will be "
                                        + "sent to " + url + ".",
                                "Start", () -> operation("start", confirmed));
                    }
                });
        LinearLayout.LayoutParams ap = new LinearLayout.LayoutParams(WRAP, WRAP);
        ap.topMargin = dp(17);
        front.addView(action, ap);
        hero.addView(front, MATCH, WRAP);
        row(page, hero, 17);
        feedback = text("", 14, MUTED, true);
        feedback.setVisibility(View.GONE);
        row(page, feedback, 12);
        if (unavailable) {
            String help = missing
                    ? "collector.toml is missing. Restore it and reload, or set up again after stopping collection."
                    : "Check collector.toml, then reload from Settings.";
            row(page, text(help, 14, MUTED, false), 16);
            return;
        }
        title("Destination", url.startsWith("http://") ? "HTTP · Plaintext" : "OTLP / JSON");
        LinearLayout delivery = panel(), line = group(true);
        line.setMinimumHeight(dp(69));
        line.addView(new Artwork(this, 3), dp(40), dp(40));
        label(line, url.isEmpty() ? "Set receiver URL" : android.net.Uri.parse(url).getHost(),
                url.isEmpty() ? "HTTPS recommended" : url);
        TextView edit = text("›", 26, MUTED, false);
        line.addView(edit);
        delivery.addView(line, MATCH, WRAP);
        delivery.setOnClickListener(v -> {
            if (!busy) {
                if (ready)
                    destination();
                else
                    connect();
            }
        });
        row(page, delivery, 10);
        title("Sources", count() + " selected");
        LinearLayout sources = panel();
        for (int i = 0; i < LABELS.length; i++) {
            int index = i;
            LinearLayout l = group(true);
            l.setMinimumHeight(dp(66));
            l.addView(new Artwork(this, i), dp(38), dp(38));
            label(l, LABELS[i],
                    i == 1 && ready ? (rulesFileOnly ? "Scope in collector.toml"
                                                      : rules.trim().isEmpty() ? "All channels + DMs"
                                                      : dms   ? "Selected servers + DMs"
                                                              : "Selected servers")
                                    : NOTES[i]);
            if (i == 1 && ready) {
                TextView scopeButton = button("Scope", PALE, ACCENT, this::discordScope);
                scopeButton.setPadding(dp(10), dp(4), dp(10), dp(4));
                scopeButton.setMinHeight(dp(36));
                l.addView(scopeButton);
            }
            Switch sw = new Switch(this);
            sw.setContentDescription(LABELS[i]);
            sw.setChecked(enabled[i]);
            sw.setEnabled(ready && !active() && !busy);
            sw.setThumbTintList(new ColorStateList(
                    new int[][] {{android.R.attr.state_checked}, {}}, new int[] {ACCENT, 0xfffafafa}));
            sw.getTrackDrawable().mutate().setAlpha(255);
            sw.setTrackTintList(new ColorStateList(
                    new int[][] {{android.R.attr.state_checked}, {}}, new int[] {ACCENT, 0xff77849b}));
            sw.setOnCheckedChangeListener((v, on) -> {
                if (busy) {
                    if (on != enabled[index])
                        sw.setChecked(enabled[index]);
                    return;
                }
                enabled[index] = on;
                dirty = true;
                dashboard();
            });
            l.addView(sw);
            l.setOnClickListener(v -> {
                if (index == 1 && ready && !busy)
                    discordScope();
                else if (sw.isEnabled() && !busy)
                    sw.toggle();
            });
            sources.addView(l, MATCH, WRAP);
            if (i < LABELS.length - 1) {
                View divider = new View(this);
                divider.setBackgroundColor(EDGE);
                LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(MATCH, dp(1));
                lp.leftMargin = dp(51);
                sources.addView(divider, lp);
            }
        }
        row(page, sources, 10);
        TextView foot = text(!ready ? "Choose a receiver and sources after setup."
                        : active()  ? "Stop collection to edit settings."
                                    : "Settings are stored in collector.toml on this device.",
                13, MUTED, false);
        foot.setGravity(Gravity.CENTER);
        row(page, foot, 18);
    }
    void confirm(String title, String message, String ok, Runnable act) {
        present(new AlertDialog.Builder(this)
                .setTitle(title)
                .setMessage(message)
                .setNegativeButton("Cancel", null)
                .setPositiveButton(ok, (d, i) -> act.run())
                .create());
    }
    // A dialog can outlive onStop. Keep its original file revision until
    // the user finishes editing or confirming, including nested dialogs.
    void present(Dialog dialog) {
        dialog.setOnDismissListener(ignored -> openDialogs--);
        dialog.show();
        openDialogs++;
    }
    void connect() {
        confirm("Set up Collector",
                "Grant root access to create a private settings file. All sources start off. You decide when "
                        + "collection begins.",
                "Continue", () -> operation("setup", null));
    }
    void settings() {
        if (service == Service.SETUP) {
            connect();
            return;
        }
        String msg = "Configuration file\n" + Worker.DIRECTORY
                + ("/collector.toml\n\nEdit the file for custom headers, schedules and unread rules. "
                        + "Reload after manual edits.")
                + (!revision.isEmpty() && headers ? "\n\nThis file contains custom headers. Change the address in the file." : "")
                + (dirty ? "\n\nReloading discards your unsaved edits." : "");
        boolean on = boot.equals("on");
        boolean external = boot.equals("external");
        boolean stale = boot.equals("stale");
        String status = external ? "Managed outside this app" : on ? "On"
                : stale ? "Needs approval for this build" : "Off";
        AlertDialog.Builder dialog = new AlertDialog.Builder(this)
                .setTitle("Settings")
                .setMessage(msg + "\n\nStart at boot · " + status
                        + (service == Service.REQUESTED && !on
                                ? "\nEnabling boot will restart collection. Use Stop collection to cancel."
                                : "\nMagisk restarts collection only if you left it running."))
                .setPositiveButton("Reload", (d, i) -> operation("show", null))
                .setNegativeButton("Cancel", null);
        if ((on || stale) && !dirty)
            dialog.setNeutralButton("Disable boot", (d, i) -> operation("boot-off", null));
        if (!external && !on && !dirty && !revision.isEmpty()) {
            if (stale)
                dialog.setNegativeButton("Enable boot", (d, i) -> operation("boot-on", null));
            else
                dialog.setNeutralButton("Enable boot", (d, i) -> operation("boot-on", null));
        }
        present(dialog.create());
    }
    JSONObject form() {
        try {
            JSONArray a = new JSONArray();
            for (boolean b : enabled) a.put(b);
            JSONObject data = new JSONObject()
                                      .put("device", device)
                                      .put("collector", url)
                                      .put("enabled", a)
                                      .put("revision", revision);
            if (discordChanged)
                data.put("discord",
                        new JSONObject().put("all", rules.isEmpty()).put("dms", dms).put("rules", rules));
            return data;
        } catch (JSONException e) {
            throw new IllegalStateException(e);
        }
    }
    EditText input(String value, String hint) {
        EditText e = new EditText(this);
        e.setText(value);
        e.setSingleLine();
        e.setHint(hint);
        e.setTextSize(15);
        e.setBackground(shape(0xfff5f6fa, 12, EDGE));
        e.setTextColor(INK);
        e.setHintTextColor(MUTED);
        e.setPadding(dp(13), dp(15), dp(13), dp(15));
        e.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        return e;
    }
    void discordScope() {
        if (rulesFileOnly) {
            message("This scope is too large for the editor. Edit collector.toml directly.", false);
            return;
        }
        Dialog d = new Dialog(this);
        LinearLayout box = group(false);
        box.setPadding(dp(22), dp(24), dp(22), dp(24));
        box.setBackground(shape(WHITE, 24, 0));
        row(box, text("Discord scope", 23, INK, true), 0);
        row(box,
                text(active() ? "Stop collection to change these rules."
                             : "Choose which Discord messages reach the receiver.",
                        14, MUTED, false),
                8);
        RadioGroup modes = new RadioGroup(this);
        modes.setOrientation(LinearLayout.HORIZONTAL);
        RadioButton selected = new RadioButton(this), all = new RadioButton(this);
        selected.setText("Selected");
        all.setText("All");
        for (RadioButton b : new RadioButton[] {selected, all}) {
            b.setId(View.generateViewId());
            b.setEnabled(!active());
            b.setTextColor(INK);
            modes.addView(b, new RadioGroup.LayoutParams(0, dp(48), 1));
        }
        row(box, modes, 10);
        LinearLayout custom = group(false);
        row(custom, text("Server list  ·  TOML", 14, INK, true), 5);
        EditText toml = input(rules, "[[capture]]\nserver = \"123\"\nchannels = [\"456\", \"789\"]");
        toml.setSingleLine(false);
        toml.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_MULTI_LINE
                | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        toml.setTypeface(Typeface.MONOSPACE);
        toml.setTextSize(14);
        toml.setMinLines(4);
        toml.setMaxLines(9);
        toml.setGravity(Gravity.TOP | Gravity.START);
        toml.setFocusable(!active());
        toml.setTextIsSelectable(active());
        row(custom, toml, 8);
        row(custom,
                text("Repeat [[capture]] for each server ID. Omit channels to include the whole server. "
                     + "Threads follow their parent channel.",
                        13, MUTED, false),
                9);
        Switch dm = new Switch(this);
        dm.setText("Include direct and group messages");
        dm.setTextColor(INK);
        dm.setTextSize(14);
        dm.setEnabled(!active());
        dm.setChecked(dms);
        dm.setMinHeight(dp(48));
        row(custom, dm, 6);
        row(box, custom, 2);
        TextView allNote = text("Include all cached servers, channels and direct messages. This clears the "
                                + "server list. It does not visit every channel.",
                14, INK, false);
        row(box, allNote, 8);
        modes.setOnCheckedChangeListener((g, id) -> {
            custom.setVisibility(selected.isChecked() ? View.VISIBLE : View.GONE);
            allNote.setVisibility(selected.isChecked() ? View.GONE : View.VISIBLE);
        });
        modes.check(rules.trim().isEmpty() ? all.getId() : selected.getId());
        row(box,
                text("Unread rules and schedules stay in collector.toml.",
                        13, MUTED, false),
                10);
        row(box, button(active() ? "Done" : "Apply", ACCENT, WHITE, () -> {
            if (active()) {
                d.dismiss();
                return;
            }
            String next = selected.isChecked() ? toml.getText().toString().trim() : "";
            if (selected.isChecked() && next.isEmpty()) {
                toml.setError("Enter a server or choose All.");
                return;
            }
            Runnable update = () -> {
                if (!next.equals(rules.trim()) || (selected.isChecked() && dm.isChecked() != dms)) {
                    rules = next;
                    if (selected.isChecked())
                        dms = dm.isChecked();
                    discordChanged = dirty = true;
                    dashboard();
                    scroll.scrollTo(0, 0);
                }
                d.dismiss();
            };
            if (next.isEmpty() && !rules.isEmpty())
                confirm("Include all Discord history?",
                        "This removes the server filter and includes all cached DMs once you save changes.",
                        "Include all", update);
            else
                update.run();
        }), 18);
        ScrollView sheet = new ScrollView(this);
        sheet.addView(box);
        d.setContentView(sheet);
        Window w = d.getWindow();
        w.setBackgroundDrawable(new ColorDrawable(Color.TRANSPARENT));
        w.setGravity(Gravity.BOTTOM);
        w.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE);
        w.setLayout(MATCH, WRAP);
        present(d);
    }

    void destination() {
        Dialog d = new Dialog(this);
        LinearLayout box = group(false);
        box.setPadding(dp(22), dp(24), dp(22), dp(26));
        box.setBackground(shape(WHITE, 24, 0));
        row(box, text("Destination", 23, INK, true), 0);
        row(box,
                text("Use an OTLP logs receiver. Tests send one sample event without any messages.", 14,
                        MUTED, false),
                8);
        row(box, text("Receiver URL", 14, INK, true), 21);
        EditText endpoint = input(url.isEmpty() ? "https://" : url, "https://example.org/v1/logs");
        endpoint.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI);
        endpoint.setEnabled(!headers && !active());
        endpoint.setSelection(endpoint.length());
        row(box, endpoint, 7);
        TextView info = text("", 13, MUTED, false);
        row(box, info, 8);
        Runnable hint = () -> {
            boolean http = endpoint.getText().toString().startsWith("http://");
            info.setTextColor(http ? 0xffae5610 : MUTED);
            info.setText(http         ? "HTTP is unencrypted. Use only on a trusted local link."
                            : headers ? "URL locked while custom headers are set in the file."
                                      : "HTTPS verifies the receiver certificate.");
        };
        endpoint.addTextChangedListener(new TextWatcher() {
            public void onTextChanged(CharSequence s, int a, int b, int c) {
                hint.run();
            }
            public void beforeTextChanged(CharSequence s, int a, int b, int c) {}
            public void afterTextChanged(Editable e) {}
        });
        hint.run();
        row(box, text("Device name", 14, INK, true), 18);
        EditText who = input(device, "phone");
        who.setEnabled(!active());
        row(box, who, 7);
        TextView result = text("", 14, ACCENT, true);
        row(box, result, 13);
        LinearLayout actions = group(true);
        fill(actions, button("Send test", PALE, ACCENT, () -> {
            JSONObject data = form();
            try {
                data.put("collector", endpoint.getText().toString().trim())
                        .put("device", who.getText().toString().trim());
            } catch (JSONException ignored) {
                return;
            }
            result.setText("Testing…");
            result.setTextColor(ACCENT);
            endpoint.setEnabled(false);
            who.setEnabled(false);
            run("test", data, (ok, s) -> {
                endpoint.setEnabled(!headers && !active());
                who.setEnabled(!active());
                result.setTextColor(ok ? 0xff217653 : 0xffb63537);
                result.setText(ok ? "Receiver accepted the test." : s);
            });
        }));
        actions.addView(new View(this), dp(10), 1);
        fill(actions, button(active() ? "Done" : "Apply", ACCENT, WHITE, () -> {
            if (!active()) {
                String s = endpoint.getText().toString().trim();
                if (!(s.startsWith("https://") || s.startsWith("http://"))
                        || TextUtils.isEmpty(android.net.Uri.parse(s).getHost())) {
                    endpoint.setError("Enter an HTTP or HTTPS URL");
                    return;
                }
                if (who.getText().toString().trim().isEmpty()) {
                    who.setError("Enter a name");
                    return;
                }
                url = s;
                device = who.getText().toString().trim();
                dirty = true;
                dashboard();
                scroll.scrollTo(0, 0);
            }
            d.dismiss();
        }));
        row(box, actions, 12);
        ScrollView sheet = new ScrollView(this);
        sheet.addView(box);
        d.setContentView(sheet);
        Window w = d.getWindow();
        w.setBackgroundDrawable(new ColorDrawable(Color.TRANSPARENT));
        w.setGravity(Gravity.BOTTOM);
        w.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE);
        w.setLayout(MATCH, WRAP);
        present(d);
    }
    interface Result {
        void done(boolean ok, String response);
    }
    void run(String action, JSONObject input, Result result) {
        if (busy)
            return;
        busy = true;
        io.execute(() -> {
            try {
                String s = worker.run(action, input);
                runOnUiThread(() -> {
                    busy = false;
                    if (!isDestroyed())
                        result.done(true, s);
                });
            } catch (Exception e) {
                runOnUiThread(() -> {
                    busy = false;
                    if (!isDestroyed())
                        result.done(false, e.getMessage());
                });
            }
        });
    }
    static Service parseService(String status) throws JSONException {
        switch (status) {
            case "running": return Service.RUNNING;
            case "requested": return Service.REQUESTED;
            case "stopped": return Service.STOPPED;
            default: throw new JSONException("status");
        }
    }
    void operation(String op, JSONObject data) {
        message("Working…", false);
        run(op, data, (ok, s) -> {
            if (!ok) {
                message(s, true);
                return;
            }
            try {
                if (!op.equals("save")) {
                    String[] v = s.split("\\n", 3);
                    if (v.length != 3)
                        throw new JSONException("status");
                    service = parseService(v[0]);
                    boot = v[1];
                    s = v[2];
                    getPreferences(0).edit().putBoolean("ready", true).apply();
                    missing = s.equals("missing");
                    if (missing || s.equals("unavailable")) {
                        revision = "";
                        dirty = false;
                        dashboard();
                        return;
                    }
                }
                JSONObject j = new JSONObject(s);
                revision = j.getString("revision");
                device = j.getString("device");
                url = j.getString("collector");
                if (PLACEHOLDER.equals(url))
                    url = "";
                headers = j.getBoolean("headers");
                rules = j.getString("rules");
                rulesFileOnly = j.getBoolean("rules_file_only");
                dms = j.getBoolean("dms");
                discordChanged = false;
                JSONArray a = j.getJSONArray("enabled");
                for (int i = 0; i < LABELS.length; i++) enabled[i] = a.getBoolean(i);
                dirty = false;
                dashboard();
                if (op.startsWith("boot-"))
                    message(boot.equals("on") ? "Start at boot enabled" : "Start at boot disabled", false);
                if (op.equals("save"))
                    message("Saved to collector.toml", false);
            } catch (JSONException e) {
                message("Unexpected worker response. Reload settings.", true);
            }
        });
    }
    @Override
    public void onCreate(Bundle saved) {
        super.onCreate(saved);
        worker = new Worker(this);
        scroll = new ScrollView(this);
        page = group(false);
        page.setPadding(dp(19), dp(13), dp(19), dp(28));
        scroll.addView(page);
        setContentView(scroll);
        dashboard();
    }
    @Override
    protected void onStart() {
        super.onStart();
        if (!busy && !dirty && openDialogs == 0 && getPreferences(0).getBoolean("ready", false))
            operation("show", null);
    }
    @Override
    protected void onDestroy() {
        io.shutdown();
        super.onDestroy();
    }
}
