package io.github.fluffydisk.airdrop.android;

import android.app.Activity;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.res.ColorStateList;
import android.database.Cursor;
import android.graphics.Color;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.net.ConnectivityManager;
import android.net.LinkAddress;
import android.net.LinkProperties;
import android.net.Network;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.provider.OpenableColumns;
import android.view.Gravity;
import android.view.View;
import android.view.WindowInsets;
import android.widget.Button;
import android.widget.EditText;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import org.json.JSONArray;
import org.json.JSONObject;

public final class MainActivity extends Activity {
    private static final int PAPER = Color.rgb(255, 254, 250);
    private static final int CANVAS = Color.rgb(245, 246, 240);
    private static final int INK = Color.rgb(23, 43, 38);
    private static final int MUTED = Color.rgb(80, 94, 86);
    private static final int GREEN = Color.rgb(22, 77, 61);
    private static final int WASH = Color.rgb(227, 238, 228);
    private static final int BORDER = Color.rgb(216, 223, 212);
    private static final int ERROR = Color.rgb(142, 41, 41);
    private static final int OPEN_FILE = 1;
    private static final int SAVE_FILE = 2;
    private static final long UPLOAD_LIMIT = 100L * 1024 * 1024;

    private final ExecutorService work = Executors.newSingleThreadExecutor();
    private final ExecutorService monitor = Executors.newSingleThreadExecutor();
    private final Handler ui = new Handler(android.os.Looper.getMainLooper());
    private SharedPreferences preferences;
    private ConnectivityManager connectivity;
    private ConnectivityManager.NetworkCallback networkCallback;
    private File root;
    private LinearLayout tabs;
    private LinearLayout body;
    private ScrollView scroll;
    private TextView connection;
    private TextView message;
    private TextView connectionHelp;
    private EditText linkField;
    private Button signIn;
    private Button start;
    private Button disconnect;
    private Button share;
    private Button copyShare;
    private TextView receiveHelp;
    private LinearLayout remoteList;
    private LinearLayout localList;
    private LinearLayout connectionCard;
    private Button send;
    private Button refresh;
    private JSONObject status = new JSONObject();
    private JSONArray remote = new JSONArray();
    private JSONArray local = new JSONArray();
    private String tab = "Transfer";
    private String loadedLink = "";
    private String linkDraft = "";
    private String exporting;
    private String pickerLink;
    private boolean visible;
    private boolean busy;
    private int polls;

    @Override public void onCreate(Bundle saved) {
        super.onCreate(saved);
        preferences = getSharedPreferences("workspace", MODE_PRIVATE);
        root = new File(getFilesDir(), "workspace");
        linkDraft = preferences.getString("link", "");
        if (saved != null) {
            linkDraft = saved.getString("linkDraft", linkDraft);
            exporting = saved.getString("exporting");
            pickerLink = saved.getString("pickerLink");
            tab = saved.getString("tab", tab);
        }
        buildShell();
        showTab(tab);
        connectivity = getSystemService(ConnectivityManager.class);
        networkCallback = new ConnectivityManager.NetworkCallback() {
            @Override public void onLinkPropertiesChanged(Network network, LinkProperties properties) {
                try { monitor.execute(() -> updateNetwork(properties)); }
                catch (java.util.concurrent.RejectedExecutionException ignored) {}
            }

            @Override public void onLost(Network network) {
                try { monitor.execute(() -> updateNetwork(connectivity.getLinkProperties(connectivity.getActiveNetwork()))); }
                catch (java.util.concurrent.RejectedExecutionException ignored) {}
            }
        };
        connectivity.registerDefaultNetworkCallback(networkCallback);
        if (preferences.getBoolean("connect", true)) connect();
    }

    @Override protected void onStart() {
        super.onStart();
        visible = true;
        ui.removeCallbacks(poll);
        ui.post(poll);
    }

    @Override protected void onStop() {
        visible = false;
        ui.removeCallbacks(poll);
        super.onStop();
    }

    @Override protected void onSaveInstanceState(Bundle output) {
        super.onSaveInstanceState(output);
        keepDraft();
        output.putString("tab", tab);
        output.putString("linkDraft", linkDraft);
        output.putString("exporting", exporting);
        output.putString("pickerLink", pickerLink);
    }

    @Override protected void onDestroy() {
        if (connectivity != null && networkCallback != null) {
            connectivity.unregisterNetworkCallback(networkCallback);
        }
        work.shutdown();
        monitor.shutdown();
        super.onDestroy();
    }

    private final Runnable poll = new Runnable() {
        @Override public void run() {
            if (!visible) return;
            monitor.execute(() -> {
                try {
                    JSONObject next = (JSONObject) NativeBridge.run("status");
                    JSONArray files = null;
                    if (++polls % 2 == 0 && !next.optString("state").equals("Stopped")) {
                        files = (JSONArray) NativeBridge.run("local");
                    }
                    JSONArray captured = files;
                    ui.post(() -> {
                        if (!visible || isDestroyed()) return;
                        status = next;
                        updateControls();
                        if (captured != null) showLocal(captured);
                    });
                } catch (Exception error) {
                    ui.post(() -> {
                        if (visible && !isDestroyed()) notice(error.getMessage(), true);
                    });
                } finally {
                    ui.post(() -> {
                        ui.removeCallbacks(this);
                        if (visible && !isDestroyed()) ui.postDelayed(this, 1000);
                    });
                }
            });
        }
    };

    private void updateNetwork(LinkProperties properties) {
        JSONArray addresses = new JSONArray();
        String name = properties == null ? "" : properties.getInterfaceName();
        if (name == null) name = "";
        if (properties != null) {
            for (LinkAddress link : properties.getLinkAddresses()) {
                String address = link.getAddress().getHostAddress();
                if (address != null) {
                    addresses.put(address.split("%", 2)[0] + "/" + link.getPrefixLength());
                }
            }
        }
        try { NativeBridge.run("network", "interface", name, "addresses", addresses); }
        catch (Exception ignored) {}
    }

    private void buildShell() {
        LinearLayout shell = column();
        shell.setBackgroundColor(CANVAS);
        setContentView(shell);
        shell.setOnApplyWindowInsetsListener((view, inset) -> {
            if (Build.VERSION.SDK_INT >= 30) {
                android.graphics.Insets bars = inset.getInsets(WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout());
                int bottom = Math.max(bars.bottom, inset.getInsets(WindowInsets.Type.ime()).bottom);
                view.setPadding(bars.left, bars.top, bars.right, bottom);
            }
            return inset;
        });
        if (Build.VERSION.SDK_INT >= 30 && Build.VERSION.SDK_INT <= 34) {
            getWindow().setDecorFitsSystemWindows(false);
        }

        LinearLayout header = row();
        header.setBackgroundColor(PAPER);
        header.setPadding(dp(18), dp(12), dp(18), dp(10));
        ImageView mark = new ImageView(this);
        mark.setImageResource(R.drawable.airdrop);
        header.addView(mark, new LinearLayout.LayoutParams(dp(37), dp(37)));
        TextView brand = text("Airdrop", 23, INK, true);
        LinearLayout.LayoutParams brandLayout = new LinearLayout.LayoutParams(0, -2, 1);
        brandLayout.leftMargin = dp(10);
        header.addView(brand, brandLayout);
        connection = text("Starting…", 12, GREEN, true);
        connection.setPadding(dp(10), dp(6), dp(10), dp(6));
        connection.setBackground(shape(WASH, 20, WASH));
        header.addView(connection);
        shell.addView(header);
        tabs = row();
        tabs.setBackgroundColor(PAPER);
        tabs.setPadding(dp(14), 0, dp(14), 0);
        shell.addView(tabs);

        scroll = new ScrollView(this);
        scroll.setFillViewport(true);
        shell.addView(scroll, new LinearLayout.LayoutParams(-1, 0, 1));
        body = column();
        body.setPadding(dp(20), dp(25), dp(20), dp(24));
        scroll.addView(body);

        message = text("", 14, GREEN, true);
        message.setAccessibilityLiveRegion(View.ACCESSIBILITY_LIVE_REGION_POLITE);
        message.setPadding(dp(20), dp(10), dp(20), dp(12));
        message.setBackgroundColor(WASH);
        message.setVisibility(View.GONE);
        shell.addView(message);
    }

    private void keepDraft() {
        if (linkField != null) linkDraft = linkField.getText().toString();
    }

    private void showTab(String name) {
        keepDraft();
        tab = name;
        linkField = null;
        remoteList = localList = null;
        connectionCard = null;
        connectionHelp = receiveHelp = null;
        signIn = start = disconnect = share = copyShare = send = refresh = null;
        tabs.removeAllViews();
        for (String item : new String[]{"Transfer", "Files", "Settings"}) {
            boolean active = item.equals(name);
            Button button = button(item, false, () -> showTab(item));
            button.setTextColor(active ? GREEN : MUTED);
            button.setTypeface(Typeface.DEFAULT, active ? Typeface.BOLD : Typeface.NORMAL);
            button.setBackground(shape(active ? WASH : PAPER, 8, PAPER));
            button.setSelected(active);
            tabs.addView(button, new LinearLayout.LayoutParams(0, dp(44), 1));
        }
        body.removeAllViews();
        switch (name) {
            case "Files": filesPage(); break;
            case "Settings": settingsPage(); break;
            default: transferPage();
        }
        updateControls();
        scroll.scrollTo(0, 0);
    }

    private void transferPage() {
        heading("Share files", "Send files to a workspace or download files to this phone.");
        connectionCard = card();
        connectionCard.addView(text("Tailscale", 20, INK, true));
        connectionHelp = text("", 14, MUTED, false);
        spaced(connectionCard, connectionHelp, 6);
        signIn = button("Open Tailscale sign-in", true, this::openLogin);
        start = button("Connect Tailscale", true, this::connect);
        spaced(connectionCard, signIn, 8);
        spaced(connectionCard, start, 8);
        LinearLayout panel = card();
        panel.addView(text("Connect to a workspace", 20, INK, true));
        panel.addView(text("Paste the workspace link from Airdrop on Linux or Android.", 14, MUTED, false));
        linkField = new EditText(this);
        linkField.setTextSize(15);
        linkField.setSingleLine(true);
        linkField.setInputType(android.text.InputType.TYPE_CLASS_TEXT | android.text.InputType.TYPE_TEXT_VARIATION_URI);
        linkField.setHint("Workspace link");
        linkField.setText(linkDraft);
        linkField.setPadding(dp(12), dp(10), dp(12), dp(10));
        linkField.setBackground(shape(CANVAS, 9, BORDER));
        spaced(panel, linkField, 12);
        refresh = button("Load files", false, this::loadRemote);
        send = button("Choose file to send", true, this::pickUpload);
        spaced(panel, refresh, 12);
        spaced(panel, send, 8);

        LinearLayout listing = card();
        listing.addView(text("Files on the other device", 19, INK, true));
        remoteList = column();
        spaced(listing, remoteList, 10);
        showRemote();
    }

    private void filesPage() {
        heading("Files on this phone", "Files stay here until you save a copy to another folder.");
        LinearLayout receiver = card();
        receiver.addView(text("Receive from a device", 20, INK, true));
        receiveHelp = text("", 14, MUTED, false);
        spaced(receiver, receiveHelp, 6);
        share = button("Open phone workspace", true, this::toggleReceiver);
        copyShare = button("Copy workspace link", false, () -> {
            String address = status.optString("share");
            if (address.isEmpty()) return;
            ClipboardManager clipboard = getSystemService(ClipboardManager.class);
            ClipData clip = ClipData.newPlainText("Airdrop workspace", address);
            if (Build.VERSION.SDK_INT >= 33) {
                android.os.PersistableBundle extras = new android.os.PersistableBundle();
                extras.putBoolean(ClipDescriptionKey.SENSITIVE, true);
                clip.getDescription().setExtras(extras);
            }
            clipboard.setPrimaryClip(clip);
            if (Build.VERSION.SDK_INT < 33) Toast.makeText(this, "Workspace link copied", Toast.LENGTH_SHORT).show();
        });
        spaced(receiver, share, 12);
        spaced(receiver, copyShare, 8);
        LinearLayout list = card();
        list.addView(text("Received files", 19, INK, true));
        localList = column();
        spaced(list, localList, 8);
        renderLocal();
        scanInbox();
    }

    private static final class ClipDescriptionKey {
        private static final String SENSITIVE = "android.content.extra.IS_SENSITIVE";
    }

    private void settingsPage() {
        heading("Settings", "Manage Airdrop’s private Tailscale connection.");
        LinearLayout panel = card();
        panel.addView(text("Tailscale", 20, INK, true));
        connectionHelp = text("", 14, MUTED, false);
        spaced(panel, connectionHelp, 8);
        signIn = button("Open Tailscale sign-in", true, this::openLogin);
        start = button("Connect Tailscale", true, this::connect);
        disconnect = button("Disconnect", false, () -> {
            preferences.edit().putBoolean("connect", false).apply();
            runWork(() -> NativeBridge.run("stop"), value -> {
                status = new JSONObject();
                putStatus("state", "Stopped");
                updateControls();
                notice("Tailscale disconnected.", false);
            });
        });
        spaced(panel, signIn, 12);
        spaced(panel, start, 8);
        spaced(panel, disconnect, 8);
        TextView version = text("Airdrop Android 0.1.0", 14, MUTED, false);
        spaced(body, version, 6);
    }

    private void updateControls() {
        String state = status.optString("state", "Starting");
        boolean ready = state.equals("Running");
        boolean failed = state.equals("Error") || state.equals("Stopped") || state.equals("NoState");
        String auth = status.optString("auth");
        String receiver = status.optString("share");
        String label = ready ? "Connected" : failed ? "Disconnected"
            : state.equals("NeedsMachineAuth") ? "Awaiting approval" : !auth.isEmpty() ? "Sign in" : "Connecting…";
        connection.setText(label);
        connection.setOnClickListener(v -> showTab("Settings"));
        connection.setContentDescription(label + ". Open Tailscale settings");
        if (connectionCard != null) connectionCard.setVisibility(ready ? View.GONE : View.VISIBLE);
        if (connectionHelp != null) {
            connectionHelp.setText(ready ? "You can share with other devices on this tailnet."
                : state.equals("NeedsMachineAuth") ? "Your tailnet administrator needs to approve this device."
                : failed ? "Connect to the same tailnet as your other device to start sharing."
                : auth.isEmpty() ? "Waiting for a Tailscale connection." : "Finish signing in in your browser, then return to Airdrop.");
        }
        if (send != null) send.setEnabled(ready && !busy);
        if (refresh != null) refresh.setEnabled(ready && !busy);
        if (start != null) start.setVisibility(failed ? View.VISIBLE : View.GONE);
        if (start != null) start.setEnabled(!busy);
        if (signIn != null) signIn.setVisibility(auth.isEmpty() ? View.GONE : View.VISIBLE);
        if (disconnect != null) disconnect.setVisibility(failed ? View.GONE : View.VISIBLE);
        if (disconnect != null) disconnect.setEnabled(!busy);
        if (share != null) {
            share.setText(receiver.isEmpty() ? "Open phone workspace" : "Close phone workspace");
            share.setEnabled(ready && !busy);
            copyShare.setVisibility(receiver.isEmpty() ? View.GONE : View.VISIBLE);
            receiveHelp.setText(receiver.isEmpty()
                ? "Open a link to receive files from devices on your tailnet. Anyone on the tailnet with the link can access this inbox."
                : "Open the link on another device connected to your tailnet. Close the workspace when you finish sharing.");
        }
    }

    private void connect() {
        preferences.edit().putBoolean("connect", true).apply();
        runWork(() -> {
            updateNetwork(connectivity.getLinkProperties(connectivity.getActiveNetwork()));
            return NativeBridge.run("start", "root", root.getAbsolutePath());
        }, value -> {
            status = (JSONObject) value;
            updateControls();
        });
    }

    private void openLogin() {
        Uri uri = Uri.parse(status.optString("auth"));
        if (!"https".equals(uri.getScheme()) || !"login.tailscale.com".equals(uri.getHost())) return;
        try { startActivity(new Intent(Intent.ACTION_VIEW, uri)); }
        catch (android.content.ActivityNotFoundException e) { notice("A browser is needed for Tailscale sign-in.", true); }
    }

    private void toggleReceiver() {
        boolean open = status.optString("share").isEmpty();
        runWork(() -> NativeBridge.run(open ? "receive" : "stop-receiving"), output -> {
            if (open) putStatus("share", (String) output);
            else status.remove("share");
            updateControls();
        });
    }

    private void putStatus(String key, String value) {
        try { status.put(key, value); }
        catch (org.json.JSONException impossible) { throw new IllegalStateException(impossible); }
    }

    private String currentLink() {
        keepDraft();
        String link = linkDraft.trim();
        if (link.isEmpty()) notice("Paste a workspace link first.", true);
        return link;
    }

    private void loadRemote() {
        String link = currentLink();
        if (link.isEmpty()) return;
        runWork(() -> NativeBridge.run("list", "link", link), result -> {
            loadedLink = link;
            preferences.edit().putString("link", link).apply();
            remote = (JSONArray) result;
            showRemote();
        });
    }

    private void showRemote() {
        if (remoteList == null) return;
        remoteList.removeAllViews();
        if (remote.length() == 0) {
            remoteList.addView(text(loadedLink.isEmpty() ? "Load a workspace to see its files." : "No files are shared yet.", 14, MUTED, false));
            return;
        }
        String link = loadedLink;
        for (int index = 0; index < remote.length(); index++) {
            String name = remote.optJSONObject(index).optString("name");
            addFileRow(remoteList, name, "Receive", () -> runWork(
                () -> NativeBridge.run("download", "link", link, "name", name),
                output -> { notice("Received " + output + ". Find it in Files.", false); scanInbox(); }));
        }
    }

    private void scanInbox() {
        monitor.execute(() -> {
            try {
                JSONArray result = (JSONArray) NativeBridge.run("local");
                ui.post(() -> { if (!isDestroyed()) showLocal(result); });
            } catch (Exception ignored) {}
        });
    }

    private void showLocal(JSONArray files) {
        if (!local.toString().equals(files.toString())) {
            local = files;
            renderLocal();
        }
    }

    private void renderLocal() {
        if (localList == null) return;
        localList.removeAllViews();
        if (local.length() == 0) {
            localList.addView(text("No files received yet.", 14, MUTED, false));
            return;
        }
        for (int index = 0; index < local.length(); index++) {
            String name = local.optJSONObject(index).optString("name");
            addFileRow(localList, name, "Save copy", () -> pickExport(name));
        }
    }

    private void addFileRow(LinearLayout list, String name, String action, Runnable callback) {
        LinearLayout row = row();
        row.setPadding(0, dp(6), 0, dp(6));
        TextView title = text(name, 15, INK, true);
        row.addView(title, new LinearLayout.LayoutParams(0, -2, 1));
        Button button = button(action, false, callback);
        button.setContentDescription(action + " " + name);
        row.addView(button);
        list.addView(row);
    }

    private void pickUpload() {
        pickerLink = currentLink();
        if (pickerLink.isEmpty()) return;
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
        intent.setType("*/*").addCategory(Intent.CATEGORY_OPENABLE);
        openPicker(intent, OPEN_FILE);
    }

    private void pickExport(String name) {
        exporting = name;
        Intent intent = new Intent(Intent.ACTION_CREATE_DOCUMENT);
        intent.setType("application/octet-stream").addCategory(Intent.CATEGORY_OPENABLE);
        intent.putExtra(Intent.EXTRA_TITLE, name);
        openPicker(intent, SAVE_FILE);
    }

    private void openPicker(Intent intent, int request) {
        try { startActivityForResult(intent, request); }
        catch (android.content.ActivityNotFoundException e) { notice("Android’s file picker is unavailable.", true); }
    }

    @Override protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        if (result != RESULT_OK || data == null || data.getData() == null) return;
        Uri uri = data.getData();
        if (request == OPEN_FILE && pickerLink != null) {
            String link = pickerLink;
            pickerLink = null;
            runWork(() -> upload(link, uri), name -> {
                preferences.edit().putString("link", link).apply();
                notice("Sent " + name + ".", false);
                if (link.equals(loadedLink)) loadRemote();
            });
        } else if (request == SAVE_FILE && exporting != null) {
            String name = exporting;
            exporting = null;
            runWork(() -> {
                File source = new File(new File(root, "inbox"), name);
                try (InputStream input = new FileInputStream(source);
                     OutputStream output = getContentResolver().openOutputStream(uri, "wt")) {
                    if (output == null) throw new IOException("Could not open the chosen destination.");
                    copyBounded(input, output, Long.MAX_VALUE);
                }
                return name;
            }, value -> notice("Saved a copy of " + value + ".", false));
        }
    }

    private String upload(String link, Uri uri) throws Exception {
        String name = "shared-file";
        try (Cursor cursor = getContentResolver().query(uri, new String[]{OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (cursor != null && cursor.moveToFirst() && cursor.getString(0) != null) name = cursor.getString(0);
        }
        File file = File.createTempFile("airdrop-upload-", ".tmp", getCacheDir());
        try {
            try (InputStream input = getContentResolver().openInputStream(uri);
                 OutputStream output = new FileOutputStream(file)) {
                if (input == null) throw new IOException("Could not open the chosen file.");
                copyBounded(input, output, UPLOAD_LIMIT);
            }
            NativeBridge.run("upload", "link", link, "name", name, "path", file.getAbsolutePath());
            return name;
        } finally {
            file.delete();
        }
    }

    private static void copyBounded(InputStream input, OutputStream output, long limit) throws IOException {
        byte[] buffer = new byte[64 * 1024];
        long size = 0;
        for (int count; (count = input.read(buffer)) != -1;) {
            size += count;
            if (size > limit) throw new IOException("Choose a file up to 100 MiB.");
            output.write(buffer, 0, count);
        }
    }

    private interface Job<T> { T run() throws Exception; }
    private interface Done<T> { void accept(T value); }

    private <T> void runWork(Job<T> job, Done<T> done) {
        if (busy) {
            notice("A workspace task is already running.", false);
            return;
        }
        busy = true;
        message.setVisibility(View.GONE);
        updateControls();
        work.execute(() -> {
            try {
                T value = job.run();
                ui.post(() -> {
                    busy = false;
                    if (!isDestroyed()) {
                        updateControls();
                        done.accept(value);
                    }
                });
            } catch (Exception e) {
                ui.post(() -> {
                    busy = false;
                    if (!isDestroyed()) {
                        updateControls();
                        notice(e.getMessage(), true);
                    }
                });
            }
        });
    }

    private void notice(String value, boolean error) {
        message.setText(value == null ? "The operation could not be completed." : value);
        message.setTextColor(error ? ERROR : GREEN);
        message.setVisibility(View.VISIBLE);
    }

    private void heading(String title, String subtitle) {
        body.addView(text(title, 32, INK, true));
        spaced(body, text(subtitle, 15, MUTED, false), 6);
    }

    private LinearLayout card() {
        LinearLayout panel = column();
        panel.setBackground(shape(PAPER, 18, BORDER));
        panel.setPadding(dp(16), dp(15), dp(16), dp(16));
        spaced(body, panel, 16);
        return panel;
    }

    private void spaced(LinearLayout container, View view, int gap) {
        LinearLayout.LayoutParams layout = new LinearLayout.LayoutParams(-1, -2);
        layout.topMargin = dp(gap);
        container.addView(view, layout);
    }

    private LinearLayout column() {
        LinearLayout layout = new LinearLayout(this);
        layout.setOrientation(LinearLayout.VERTICAL);
        return layout;
    }

    private LinearLayout row() {
        LinearLayout layout = new LinearLayout(this);
        layout.setOrientation(LinearLayout.HORIZONTAL);
        layout.setGravity(Gravity.CENTER_VERTICAL);
        return layout;
    }

    private TextView text(String value, int size, int color, boolean bold) {
        TextView text = new TextView(this);
        text.setText(value);
        text.setTextSize(size);
        text.setTextColor(color);
        if (bold) text.setTypeface(Typeface.DEFAULT, Typeface.BOLD);
        return text;
    }

    private Button button(String value, boolean primary, Runnable click) {
        Button button = new Button(this);
        button.setText(value);
        button.setAllCaps(false);
        button.setMinHeight(dp(44));
        button.setMinimumHeight(dp(44));
        button.setPadding(dp(12), dp(8), dp(12), dp(8));
        button.setTextColor(new ColorStateList(new int[][]{new int[]{-android.R.attr.state_enabled}, new int[]{}},
            new int[]{MUTED, primary ? Color.WHITE : GREEN}));
        button.setBackground(new android.graphics.drawable.RippleDrawable(
            ColorStateList.valueOf(primary ? 0x33FFFFFF : 0x22164D3D),
            shape(primary ? GREEN : PAPER, 9, primary ? GREEN : BORDER), null));
        button.setOnClickListener(view -> click.run());
        return button;
    }

    private GradientDrawable shape(int color, int radius, int stroke) {
        GradientDrawable shape = new GradientDrawable();
        shape.setColor(color);
        shape.setCornerRadius(dp(radius));
        shape.setStroke(dp(1), stroke);
        return shape;
    }

    private int dp(int value) {
        return Math.round(value * getResources().getDisplayMetrics().density);
    }
}
