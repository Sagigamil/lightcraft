package com.lightcraft.android;

import android.app.NativeActivity;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.PackageManager;
import android.Manifest;
import android.database.Cursor;
import android.net.Uri;
import android.os.Bundle;
import android.provider.DocumentsContract;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import android.util.Base64;
import org.json.JSONArray;
import org.json.JSONObject;
import java.io.*;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.StandardCopyOption;
import java.security.KeyStore;
import java.security.MessageDigest;
import java.util.*;
import java.util.concurrent.*;
import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/** Only platform services live here. All editing and UI code lives in Rust. */
public final class MainActivity extends NativeActivity {
    private static final int OPEN = 101, DESTINATION = 102, SAVE = 103, ALBUM_DESTINATION = 104, PHOTOS = 105, LOCATE = 106;
    private static final int PRESETS = 107, KEYWORDS = 108, SAVE_KEYWORDS = 109;
    private volatile long locateId = -1;
    private static final String KEYSTORE = "AndroidKeyStore", UGREEN_KEY = "lightcraft-ugreen";
    private final ConcurrentLinkedQueue<JSONObject> events = new ConcurrentLinkedQueue<>();
    private final ExecutorService worker = Executors.newSingleThreadExecutor();
    private final Object sourceLock = new Object();
    private final Object modelLock = new Object();
    private final Object qnnLock = new Object();
    private volatile boolean recursive = false;
    /** The album an "open" was for (an album's Add Photos from Folder...), -1 = none. */
    private volatile long openAlbum = -1;
    private volatile String lastExport = "", savePending = "";
    private SharedPreferences prefs;
    /** The soft keyboard's target; it only claims to be a text editor while Rust says a field has
     *  focus, so Android does not reopen the keyboard on its own at launch or on resume. */
    private ImeView imeView;
    /** Whether the last keyboard request asked for the keyboard: a restart only on a change. */
    private volatile boolean keyboardVisible;
    private volatile CountDownLatch saveResult;
    private volatile Uri saveUri;
    private static final Set<String> EXTENSIONS = new HashSet<>(Arrays.asList(
        "jpg","jpeg","png","tif","tiff","webp","dng","cr2","cr3","nef","nrw","arw","raf","orf","rw2","rwl","raw","pef","psd","jxl","gif","bmp","heic","avif"));

    @Override public void onCreate(Bundle state) {
        prefs = getSharedPreferences("folders", MODE_PRIVATE);
        // Discard only our abandoned per-read temporary files after process death.
        File[] stale = getCacheDir().listFiles((dir, name) -> name.startsWith("source-") && name.endsWith(".bin"));
        if (stale != null) for (File file : stale) file.delete();
        super.onCreate(state);
        // A sync runs in a dataSync foreground service; ask once so its progress is visible.
        if (android.os.Build.VERSION.SDK_INT >= 33
            && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(new String[] { Manifest.permission.POST_NOTIFICATIONS }, 120);
        }
        // NativeActivity surfaces otherwise lay out behind the transparent system
        // bars on some Android 10+ devices. Keep the egui toolbar below the clock
        // and navigation affordances so its hit targets match what is drawn.
        if (android.os.Build.VERSION.SDK_INT >= 30) getWindow().setDecorFitsSystemWindows(true);
        getWindow().getDecorView().setSystemUiVisibility(0);
        getWindow().setStatusBarColor(0xff191919);
        getWindow().setNavigationBarColor(0xff191919);
        // the soft keyboard's target (see ImeView): without it, Backspace is often dropped
        imeView = new ImeView(this);
        imeView.setEmitter(this::event);
        addContentView(imeView, new android.view.ViewGroup.LayoutParams(1, 1));
        imeView.requestFocus();
        Updater.register(this);
    }
    @Override public void onPause() { event("save", ""); super.onPause(); }
    @Override public void onResume() { super.onResume(); event("resume", ""); }
    @Override public void onTrimMemory(int level) { super.onTrimMemory(level); event("memory", Integer.toString(level)); }
    @Override public void onBackPressed() { event("back", ""); }

    private void event(String kind, String value) {
        try { events.add(new JSONObject().put("kind", kind).put("value", value)); }
        catch (org.json.JSONException ignored) { android.util.Log.e("LightCraft", "Could not queue event"); }
    }
    private void photoPicker(int code, boolean multiple) {
        runOnUiThread(() -> {
            // RAW files often have an application/octet-stream MIME type. Validate the display name below.
            Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE)
                .setType("*/*").putExtra(Intent.EXTRA_ALLOW_MULTIPLE, multiple)
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
            try { startActivityForResult(intent, code); }
            catch (RuntimeException e) { openAlbum = -1; event("error", "Cannot open document picker: " + e); }
        });
    }
    private JSONObject selectedPhoto(Uri uri) throws Exception {
        String[] cols = {DocumentsContract.Document.COLUMN_DISPLAY_NAME, DocumentsContract.Document.COLUMN_SIZE,
            DocumentsContract.Document.COLUMN_LAST_MODIFIED};
        try (Cursor c = getContentResolver().query(uri, cols, null, null, null)) {
            if (c == null || !c.moveToFirst()) throw new IOException("Document is unavailable");
            String name = c.getString(0);
            if (name == null || !EXTENSIONS.contains(name.substring(name.lastIndexOf('.') + 1).toLowerCase(Locale.ROOT)))
                throw new IOException("Unsupported photo: " + name);
            getContentResolver().takePersistableUriPermission(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION);
            return new JSONObject().put("uri", uri.toString()).put("name", name)
                .put("size", c.getLong(1)).put("modified", c.getLong(2));
        }
    }
    private void importSelection(Intent data, long album) {
        LinkedHashSet<Uri> selected = new LinkedHashSet<>();
        if (data.getData() != null) selected.add(data.getData());
        android.content.ClipData clip = data.getClipData();
        if (clip != null) for (int i = 0; i < clip.getItemCount(); i++) selected.add(clip.getItemAt(i).getUri());
        worker.execute(() -> {
            JSONArray files = new JSONArray();
            String failure = null;
            for (Uri uri : selected) {
                try { files.put(selectedPhoto(uri)); }
                catch (Exception e) { failure = e.getMessage(); }
            }
            if (failure != null) event("error", "Skipped " + (selected.size() - files.length()) + " document(s): " + failure);
            if (files.length() == 0) return;
            try {
                JSONObject found = new JSONObject().put("kind", "files").put("files", files);
                if (album >= 0) found.put("album", album);
                events.add(found);
            } catch (org.json.JSONException e) { event("error", e.toString()); }
        });
    }
    private void keywordDestination() {
        runOnUiThread(() -> {
            Intent intent = new Intent(Intent.ACTION_CREATE_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE)
                .setType("text/plain").putExtra(Intent.EXTRA_TITLE, "Keywords.txt");
            try { startActivityForResult(intent, SAVE_KEYWORDS); }
            catch (RuntimeException e) { event("error", "Cannot save keywords: " + e); }
        });
    }
    private void saveKeywords(Uri uri, String text) {
        worker.execute(() -> {
            try {
                try (OutputStream out = getContentResolver().openOutputStream(uri, "wt")) {
                    if (out == null) throw new IOException("No output stream");
                    out.write(text.getBytes(StandardCharsets.UTF_8));
                }
                event("notice", "Keywords exported");
            } catch (Exception e) { event("error", "Keyword export failed: " + e); }
        });
    }
    // Native importers need a path with the original extension and base name.
    // Use a private directory per document so equal names cannot collide.
    private File stageList(Uri uri, boolean presets) throws Exception {
        String name;
        try (Cursor c = getContentResolver().query(uri, new String[]{DocumentsContract.Document.COLUMN_DISPLAY_NAME}, null, null, null)) {
            if (c == null || !c.moveToFirst()) throw new IOException("Document unavailable");
            name = c.getString(0);
        }
        if (name == null || name.contains("/") || name.contains("\\") || name.indexOf('.') < 0)
            throw new IOException("Invalid document name");
        String ext = name.substring(name.lastIndexOf('.') + 1).toLowerCase(Locale.ROOT);
        if (!(presets ? Arrays.asList("lcpreset","xmp","lrtemplate","zip","dng","lmp","mplumpack","cube","dcp","lceffect")
                      : Arrays.asList("txt","utf8")).contains(ext))
            throw new IOException("Unsupported file: " + name);
        File tmp = materialize(uri);
        File folder = new File(getCacheDir(), "import-" + UUID.randomUUID());
        File target = new File(folder, name);
        if (!folder.mkdir() || !tmp.renameTo(target)) {
            tmp.delete();
            folder.delete();
            throw new IOException("Could not stage " + name);
        }
        return target;
    }
    private void importLists(Intent data, boolean presets) {
        Set<Uri> selected = new LinkedHashSet<>();
        if (data.getData() != null) selected.add(data.getData());
        android.content.ClipData clip = data.getClipData();
        if (presets && clip != null) for (int i = 0; i < clip.getItemCount(); i++) selected.add(clip.getItemAt(i).getUri());
        worker.execute(() -> {
            JSONArray paths = new JSONArray();
            for (Uri uri : selected) {
                try { paths.put(stageList(uri, presets).getAbsolutePath()); }
                catch (Exception e) { event("error", "Cannot import document: " + e); }
            }
            if (paths.length() == 0) return;
            try { events.add(new JSONObject().put("kind", presets ? "presets" : "keywords").put("paths", paths)); }
            catch (org.json.JSONException e) { event("error", e.toString()); }
        });
    }
    private void picker(int code) {
        runOnUiThread(() -> {
            Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE);
            intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION |
                Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION | Intent.FLAG_GRANT_PREFIX_URI_PERMISSION);
            startActivityForResult(intent, code);
        });
    }
    @Override protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        if (request == SAVE) {
            saveUri = result == RESULT_OK && data != null ? data.getData() : null;
            CountDownLatch waiting = saveResult;
            if (waiting != null) waiting.countDown();
            return;
        }
        // A cancelled picker must not assign its album to a later request.
        long album = request == OPEN || request == PHOTOS ? openAlbum : -1;
        if (request == OPEN || request == PHOTOS) openAlbum = -1;
        if (request == PRESETS || request == KEYWORDS || request == SAVE_KEYWORDS) {
            if (result == RESULT_OK && data != null) {
                if (request != SAVE_KEYWORDS) importLists(data, request == PRESETS);
                else if (data.getData() != null) event("keywordTarget", data.getData().toString());
            }
            return;
        }
        if (request == LOCATE) {
            long id = locateId;
            locateId = -1;
            if (result == RESULT_OK && data != null && data.getData() != null && id >= 0) {
                Uri document = data.getData();
                worker.execute(() -> {
                    try { events.add(selectedPhoto(document).put("kind", "relink").put("id", id)); }
                    catch (Exception e) { event("error", "Could not reconnect original: " + e); }
                });
            }
            return;
        }
        if (request == PHOTOS) {
            if (result == RESULT_OK && data != null) importSelection(data, album);
            return;
        }
        if (result != RESULT_OK || data == null || data.getData() == null) return;
        Uri uri = data.getData();
        try {
            int flags = data.getFlags() & (Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION);
            getContentResolver().takePersistableUriPermission(uri, flags);
            if (request == ALBUM_DESTINATION) {
                // The destination album root: LightCraft creates one folder per album below it.
                prefs.edit().putString("albumDestination", uri.toString()).commit();
                event("albumDestination", uri.toString());
            } else {
                prefs.edit().putString(request == OPEN ? "source" : "destination", uri.toString()).commit();
                if (request == OPEN) {
                    if (album >= 0) {
                        String key = "albumSources." + album;
                        Set<String> roots = new HashSet<>(prefs.getStringSet(key, Collections.emptySet()));
                        roots.add(uri.toString());
                        prefs.edit().putStringSet(key, roots).apply();
                    }
                    scan(Collections.singleton(uri.toString()), album, recursive);
                } else {
                    prefs.edit().putBoolean("createDocument", false).apply();
                    event("destination", uri.toString());
                    event("notice", "Export folder selected. Open File > Export to save photos.");
                }
            }
        } catch (Exception e) { event("error", "Folder permission: " + e); }
    }
    // One result per request, including when Refresh scans several folders of the same album.
    // Capture subfolder mode before queuing the work. A later picker can change it.
    private void scan(Collection<String> roots, long album, boolean subfolders) {
        event("notice", "Scanning for photos…");
        worker.execute(() -> {
            JSONArray files = new JSONArray();
            int scanned = 0;
            for (String path : roots) {
                try {
                    Uri root = Uri.parse(path);
                    walk(root, DocumentsContract.getTreeDocumentId(root), files, new HashSet<>(), 0, subfolders);
                    scanned++;
                } catch (Exception e) { event("error", "Cannot scan folder. Reopen it to check access: " + e); }
            }
            if (scanned == 0 && files.length() == 0) return;
            try {
                JSONObject found = new JSONObject().put("kind", "files").put("files", files);
                if (album >= 0) found.put("album", album);
                events.add(found);
            } catch (org.json.JSONException e) { event("error", "Could not prepare the folder listing: " + e); }
        });
    }
    private void walk(Uri tree, String parent, JSONArray files, Set<String> seen, int depth, boolean subfolders) throws Exception {
        if (depth > 64 || !seen.add(parent)) return;
        Uri children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, parent);
        String[] cols = {DocumentsContract.Document.COLUMN_DOCUMENT_ID, DocumentsContract.Document.COLUMN_DISPLAY_NAME,
            DocumentsContract.Document.COLUMN_MIME_TYPE, DocumentsContract.Document.COLUMN_SIZE, DocumentsContract.Document.COLUMN_LAST_MODIFIED};
        try (Cursor c = getContentResolver().query(children, cols, null, null, null)) {
            if (c == null) throw new IOException("Provider returned no directory listing");
            while (c.moveToNext()) {
                String id = c.getString(0), name = c.getString(1), mime = c.getString(2);
                if (DocumentsContract.Document.MIME_TYPE_DIR.equals(mime)) {
                    if (subfolders) walk(tree, id, files, seen, depth + 1, true);
                } else if (name != null && EXTENSIONS.contains(name.substring(name.lastIndexOf('.') + 1).toLowerCase(Locale.ROOT))) {
                    if (files.length() >= 100000) throw new IOException("Folder scan limit is 100000 photos");
                    files.put(new JSONObject().put("uri", DocumentsContract.buildDocumentUriUsingTree(tree, id).toString())
                        .put("name", name).put("size", c.getLong(3)).put("modified", c.getLong(4)));
                }
            }
        }
    }
    /** The app's one AES key in Android Keystore (generated once). */
    private SecretKey secureKey() throws Exception {
        KeyStore store = KeyStore.getInstance(KEYSTORE);
        store.load(null);
        if (!store.containsAlias(UGREEN_KEY)) {
            KeyGenerator generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE);
            generator.init(new KeyGenParameterSpec.Builder(UGREEN_KEY,
                    KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .build());
            generator.generateKey();
        }
        return (SecretKey) store.getKey(UGREEN_KEY, null);
    }

    private void securePut(String key, String value) throws Exception {
        Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
        cipher.init(Cipher.ENCRYPT_MODE, secureKey());
        byte[] iv = cipher.getIV(), data = cipher.doFinal(value.getBytes(StandardCharsets.UTF_8));
        String stored = Base64.encodeToString(iv, Base64.NO_WRAP) + ":" + Base64.encodeToString(data, Base64.NO_WRAP);
        prefs.edit().putString(key, stored).commit();
    }

    private String secureGet(String key) throws Exception {
        String stored = prefs.getString(key, null);
        if (stored == null) return null;
        int split = stored.indexOf(':');
        if (split < 1) return null;
        byte[] iv = Base64.decode(stored.substring(0, split), Base64.NO_WRAP);
        byte[] data = Base64.decode(stored.substring(split + 1), Base64.NO_WRAP);
        Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
        cipher.init(Cipher.DECRYPT_MODE, secureKey(), new GCMParameterSpec(128, iv));
        return new String(cipher.doFinal(data), StandardCharsets.UTF_8);
    }

    /** Resolve a relative path below a persisted SAF tree, one display-name component at a time. */
    private Uri resolveDestination(Uri tree, String path) throws Exception {
        String docId = DocumentsContract.getTreeDocumentId(tree);
        if (path != null && !path.isEmpty()) {
            for (String part : path.split("/")) {
                if (part.isEmpty() || part.equals(".") || part.equals(".."))
                    throw new IOException("Unsafe destination path");
                String next = null;
                String[] cols = {DocumentsContract.Document.COLUMN_DOCUMENT_ID, DocumentsContract.Document.COLUMN_DISPLAY_NAME};
                try (Cursor c = getContentResolver().query(DocumentsContract.buildChildDocumentsUriUsingTree(tree, docId), cols, null, null, null)) {
                    if (c == null) throw new IOException("Provider returned no directory listing");
                    while (c.moveToNext()) {
                        if (part.equals(c.getString(1))) { next = c.getString(0); break; }
                    }
                }
                if (next == null) throw new FileNotFoundException(path);
                docId = next;
            }
        }
        return DocumentsContract.buildDocumentUriUsingTree(tree, docId);
    }

    /** Like {@link #resolveDestination}, but creates missing directories (never replaces a file). */
    private Uri ensureDestinationDir(Uri tree, String path) throws Exception {
        String docId = DocumentsContract.getTreeDocumentId(tree);
        if (path == null || path.isEmpty()) return DocumentsContract.buildDocumentUriUsingTree(tree, docId);
        for (String part : path.split("/")) {
            if (part.isEmpty() || part.equals(".") || part.equals(".."))
                throw new IOException("Unsafe destination path");
            String next = null;
            String[] cols = {DocumentsContract.Document.COLUMN_DOCUMENT_ID, DocumentsContract.Document.COLUMN_DISPLAY_NAME,
                DocumentsContract.Document.COLUMN_MIME_TYPE};
            try (Cursor c = getContentResolver().query(DocumentsContract.buildChildDocumentsUriUsingTree(tree, docId), cols, null, null, null)) {
                if (c == null) throw new IOException("Provider returned no directory listing");
                while (c.moveToNext()) {
                    if (part.equals(c.getString(1))) {
                        if (!DocumentsContract.Document.MIME_TYPE_DIR.equals(c.getString(2)))
                            throw new IOException("Destination path component is a file: " + part);
                        next = c.getString(0); break;
                    }
                }
            }
            if (next == null) {
                Uri dir = DocumentsContract.createDocument(getContentResolver(),
                    DocumentsContract.buildDocumentUriUsingTree(tree, docId), DocumentsContract.Document.MIME_TYPE_DIR, part);
                if (dir == null) throw new IOException("Provider could not create folder " + part);
                next = DocumentsContract.getDocumentId(dir);
            }
            docId = next;
        }
        return DocumentsContract.buildDocumentUriUsingTree(tree, docId);
    }

    /** Write a new destination object; never overwrites one that exists. */
    private Uri writeDestination(Uri tree, String path, File source) throws Exception {
        int slash = path.lastIndexOf('/');
        String parent = slash < 0 ? "" : path.substring(0, slash);
        String name = slash < 0 ? path : path.substring(slash + 1);
        if (name.isEmpty() || name.contains("/") || name.contains("\\") || name.equals(".") || name.equals(".."))
            throw new IOException("Unsafe destination file name");
        Uri dir = ensureDestinationDir(tree, parent);
        try {
            resolveDestination(tree, path);
            throw new IOException("Destination object already exists: " + path);
        } catch (FileNotFoundException expected) { /* new object */ }
        Uri doc = DocumentsContract.createDocument(getContentResolver(), dir, mime(name), name);
        if (doc == null) throw new IOException("Provider could not create " + name);
        try {
            copyToDocument(source, doc);
        } catch (Exception e) {
            try { DocumentsContract.deleteDocument(getContentResolver(), doc); } catch (Exception ignored) { }
            throw e;
        }
        return doc;
    }

    private File materialize(Uri uri) throws Exception {
        // Providers may supply pipes. Sequential streams work for both pipes and regular files.
        synchronized (sourceLock) {
            File f = File.createTempFile("source-", ".bin", getCacheDir());
            try (InputStream in = getContentResolver().openInputStream(uri); FileOutputStream out = new FileOutputStream(f)) {
                if (in == null) throw new IOException("Provider returned no image stream");
                byte[] buffer = new byte[65536]; long size = 0; int n;
                while ((n = in.read(buffer)) != -1) {
                    size += n;
                    if (size > 512L * 1024 * 1024) throw new IOException("Image exceeds the 512 MiB source limit");
                    out.write(buffer, 0, n);
                }
                return f;
            } catch (Exception e) { f.delete(); throw e; }
        }
    }
    private void copyToDocument(File source, Uri target) throws Exception {
        try (InputStream in = new FileInputStream(source); OutputStream out = getContentResolver().openOutputStream(target, "w")) {
            if (out == null) throw new IOException("Provider returned no export stream");
            byte[] buf = new byte[65536]; int n;
            while ((n = in.read(buf)) != -1) out.write(buf, 0, n);
            out.flush();
        }
    }
    private Uri export(File file, String name) throws Exception {
        if (prefs.getBoolean("createDocument", false)) {
            saveUri = null;
            CountDownLatch waiting = new CountDownLatch(1);
            saveResult = waiting;
            runOnUiThread(() -> startActivityForResult(new Intent(Intent.ACTION_CREATE_DOCUMENT)
                .addCategory(Intent.CATEGORY_OPENABLE).setType(mime(name)).putExtra(Intent.EXTRA_TITLE, name), SAVE));
            if (!waiting.await(10, TimeUnit.MINUTES) || saveUri == null) throw new IOException("Export document selection cancelled");
            Uri target = saveUri;
            saveResult = null;
            // ACTION_CREATE_DOCUMENT creates a new document; Android resolves collisions.
            copyToDocument(file, target);
            lastExport = target.toString();
            return target;
        }
        String selected = prefs.getString("destination", "");
        if (selected.isEmpty()) throw new IOException("Choose Export Folder before exporting");
        Uri tree = Uri.parse(selected);
        Uri parent = DocumentsContract.buildDocumentUriUsingTree(tree, DocumentsContract.getTreeDocumentId(tree));
        Uri document = findExport(name);
        boolean created = document == null;
        if (document != null && !prefs.getStringSet("exports", Collections.emptySet()).contains(document.toString()))
            throw new IOException("Refusing to overwrite a source or a file not exported by LightCraft; choose Add number");
        if (created) document = DocumentsContract.createDocument(getContentResolver(), parent, mime(name), name);
        if (document == null) throw new IOException("Provider could not create export");
        try { copyToDocument(file, document); }
        catch (Exception e) { if (created) try { DocumentsContract.deleteDocument(getContentResolver(), document); } catch (Exception ignored) {} throw e; }
        lastExport = document.toString();
        Set<String> exported = new HashSet<>(prefs.getStringSet("exports", Collections.emptySet()));
        exported.add(lastExport);
        prefs.edit().putStringSet("exports", exported).commit();
        return document;
    }
    private static String mime(String name) {
        String ext = name.substring(name.lastIndexOf('.') + 1).toLowerCase(Locale.ROOT);
        return ext.equals("jpg") || ext.equals("jpeg") ? "image/jpeg" : ext.equals("png") ? "image/png" :
            ext.equals("tif") || ext.equals("tiff") ? "image/tiff" : "application/octet-stream";
    }
    private Uri findExport(String name) throws Exception {
        if (prefs.getBoolean("createDocument", false)) return null;
        String selected = prefs.getString("destination", "");
        if (selected.isEmpty()) return null;
        Uri tree = Uri.parse(selected);
        Uri children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, DocumentsContract.getTreeDocumentId(tree));
        try (Cursor c = getContentResolver().query(children, new String[]{DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_DISPLAY_NAME}, null, null, null)) {
            if (c == null) throw new IOException("Destination listing unavailable");
            while (c.moveToNext()) if (name.equals(c.getString(1))) return DocumentsContract.buildDocumentUriUsingTree(tree, c.getString(0));
        }
        return null;
    }

    /** Copy the MobileSAM encoder + decoder QNN contexts out of the APK once. */
    private File extractMobileSamQnn() throws Exception {
        return extractContexts(new File(getFilesDir(), "models/mobilesam"));
    }

    /** Copy the SAM 3 chained-encoder QNN contexts out of the APK once. */
    private File extractSam3Qnn() throws Exception {
        return extractContexts(new File(getFilesDir(), "models/sam3/qnn"));
    }

    /**
     * Extract this flavor's {@code assets/qnn} context binaries into {@code dir} once. They are
     * large and stored uncompressed, so each copy is a straight copy; the sizes in
     * {@code qnn/manifest.json} catch a truncated file. A .ready marker (holding that manifest)
     * skips the per-file size checks on later launches.
     */
    private File extractContexts(File dir) throws Exception {
        synchronized (qnnLock) {
            if (!dir.isDirectory() && !dir.mkdirs()) throw new IOException("Could not create " + dir);
            String manifest = new String(readAll(getAssets().open("qnn/manifest.json")), StandardCharsets.UTF_8);
            JSONObject files = new JSONObject(manifest).getJSONObject("files");
            File ready = new File(dir, ".ready");
            boolean current = ready.isFile();
            if (current) {
                for (Iterator<String> it = files.keys(); it.hasNext();) {
                    String name = it.next();
                    File target = new File(dir, name);
                    if (!target.isFile() || target.length() != files.getJSONObject(name).getLong("size")) { current = false; break; }
                }
            }
            if (current) return dir;
            JSONArray copied = new JSONArray();
            for (Iterator<String> it = files.keys(); it.hasNext();) {
                String name = it.next();
                File target = new File(dir, name);
                long size = files.getJSONObject(name).getLong("size");
                if (target.isFile() && target.length() == size) continue;
                copyAssetSized("qnn/" + name, target, size);
                copied.put(name);
            }
            Files.write(ready.toPath(), manifest.getBytes(StandardCharsets.UTF_8));
            android.util.Log.i("LightCraft", "NPU context assets: " + copied.length() + " copied into " + dir);
            return dir;
        }
    }

    /**
     * Copy the embedded SAM 3 point-prompt assets out of the APK once. Every file is
     * size- and SHA-256-verified against the packaged manifest; a .ready marker names
     * the model hash so later launches skip the copy. Nothing is downloaded.
     */
    private JSONObject extractModel() throws Exception {
        synchronized (modelLock) {
            File dir = new File(getFilesDir(), "models/sam3");
            if (!dir.isDirectory() && !dir.mkdirs()) throw new IOException("Could not create " + dir);
            JSONObject manifest = new JSONObject(new String(readAll(getAssets().open("sam3/manifest.json")), StandardCharsets.UTF_8));
            JSONObject files = manifest.getJSONObject("files");
            String modelSha = files.getJSONObject("model.safetensors").getString("sha256");
            File ready = new File(dir, ".ready");
            boolean current = ready.isFile() && modelSha.equals(new String(readAll(new FileInputStream(ready)), StandardCharsets.UTF_8).trim());
            String[] required = {"manifest.json", "model.safetensors", "vocab.json", "merges.txt", "LICENSE"};
            JSONArray copied = new JSONArray(), skipped = new JSONArray();
            for (String name : required) {
                File target = new File(dir, name);
                JSONObject info = name.equals("manifest.json") ? null : files.getJSONObject(name);
                if (current && target.isFile() && (info == null || target.length() == info.getLong("size"))) {
                    skipped.put(name);
                    continue;
                }
                copyAsset("sam3/" + name, target, info == null ? null : info.getString("sha256"));
                copied.put(name);
            }
            Files.write(ready.toPath(), modelSha.getBytes(StandardCharsets.UTF_8));
            android.util.Log.i("LightCraft", "AI model assets: " + copied.length() + " copied, " + skipped.length() + " already present");
            return new JSONObject().put("files", copied).put("skipped", skipped);
        }
    }

    private void copyAsset(String asset, File target, String expectedSha) throws Exception {
        File part = new File(target.getParentFile(), target.getName() + ".part");
        MessageDigest digest = MessageDigest.getInstance("SHA-256");
        try (InputStream in = getAssets().open(asset); OutputStream out = new FileOutputStream(part)) {
            byte[] buffer = new byte[1 << 20];
            int n;
            while ((n = in.read(buffer)) != -1) {
                out.write(buffer, 0, n);
                digest.update(buffer, 0, n);
            }
        } catch (Exception e) {
            part.delete();
            throw e;
        }
        String got = hex(digest.digest());
        if (expectedSha != null && !expectedSha.equals(got)) {
            part.delete();
            throw new IOException("Embedded model file " + asset + " is damaged (SHA-256 mismatch)");
        }
        Files.move(part.toPath(), target.toPath(), StandardCopyOption.REPLACE_EXISTING);
    }

    /** The chain spec for QnnEncoder (one stage per line) from the packaged manifest. */
    private String qnnSpec() throws Exception {
        String manifest = new String(readAll(getAssets().open("qnn/manifest.json")), StandardCharsets.UTF_8);
        JSONArray stages = new JSONObject(manifest).getJSONArray("stages");
        StringBuilder spec = new StringBuilder();
        for (int i = 0; i < stages.length(); i++) {
            JSONObject s = stages.getJSONObject(i);
            if (i > 0) spec.append('\n');
            spec.append(s.getString("context")).append('|').append(s.getString("graph")).append('|')
                .append(s.getString("input")).append('|').append(joinDims(s.getJSONArray("inputDims"))).append('|')
                .append(s.getInt("inputId")).append('|').append(s.getString("output")).append('|')
                .append(joinDims(s.getJSONArray("outputDims"))).append('|').append(s.getInt("outputId"));
        }
        return spec.toString();
    }

    private static String joinDims(JSONArray dims) throws Exception {
        StringBuilder s = new StringBuilder();
        for (int i = 0; i < dims.length(); i++) {
            if (i > 0) s.append(',');
            s.append(dims.getInt(i));
        }
        return s.toString();
    }

    private void copyAssetSized(String asset, File target, long size) throws Exception {
        File part = new File(target.getParentFile(), target.getName() + ".part");
        long total = 0;
        try (InputStream in = getAssets().open(asset); OutputStream out = new FileOutputStream(part)) {
            byte[] buffer = new byte[1 << 20];
            int n;
            while ((n = in.read(buffer)) != -1) {
                out.write(buffer, 0, n);
                total += n;
            }
        } catch (Exception e) {
            part.delete();
            throw e;
        }
        if (total != size) {
            part.delete();
            throw new IOException("Embedded NPU file " + asset + " is " + total + " bytes, expected " + size);
        }
        Files.move(part.toPath(), target.toPath(), StandardCopyOption.REPLACE_EXISTING);
    }

    private static byte[] readAll(InputStream in) throws IOException {
        try (InputStream input = in; ByteArrayOutputStream out = new ByteArrayOutputStream()) {
            byte[] buffer = new byte[8192];
            int n;
            while ((n = input.read(buffer)) != -1) out.write(buffer, 0, n);
            return out.toByteArray();
        }
    }

    private static String hex(byte[] bytes) {
        StringBuilder s = new StringBuilder(bytes.length * 2);
        for (byte b : bytes) s.append(String.format("%02x", b & 0xff));
        return s.toString();
    }

    /** Called by attached Rust worker threads; never blocks Android's main thread on IO. */
    public String bridge(String request) {
        try {
            JSONObject q = new JSONObject(request), r = new JSONObject();
            switch (q.getString("op")) {
                case "poll": { JSONArray a = new JSONArray(); JSONObject e; while ((e = events.poll()) != null) a.put(e); r.put("events", a); break; }
                case "syncServiceStart": {
                    SyncService.start(this, q.optString("title", "Syncing"), q.optLong("total", 0));
                    r.put("value", true); break;
                }
                case "syncServiceUpdate": {
                    SyncService.update(this, q.optString("title", "Syncing"), q.optLong("completed", 0), q.optLong("total", 0), q.optDouble("speed", 0));
                    r.put("value", true); break;
                }
                case "syncServiceStop": {
                    SyncService.finish(this);
                    r.put("value", true); break;
                }
                case "syncServicePause": {
                    SyncService.setPaused(q.optBoolean("paused", false));
                    r.put("value", true); break;
                }
                // Show the soft keyboard only while an egui text field has focus.
                case "keyboard": {
                    boolean visible = q.optBoolean("visible", false);
                    ImeView.setWanted(visible);
                    int caret = q.optInt("caret", -1);
                    if (imeView != null && caret >= 0) {
                        imeView.setModel(caret, q.optInt("selStart", caret), q.optInt("selEnd", caret));
                    }
                    // Show on every frame (the view must keep the focus), and when the keyboard
                    // goes up restart the input: a session already bound to the surface's own
                    // connection keeps it and drops deleteSurroundingText (and composing text).
                    runOnUiThread(() -> {
                        android.view.inputmethod.InputMethodManager imm =
                            (android.view.inputmethod.InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
                        if (imm == null || imeView == null) return;
                        boolean changed = visible != keyboardVisible;
                        keyboardVisible = visible;
                        if (visible) {
                            if (!imeView.hasFocus()) imeView.requestFocus();
                            // A keyboard already bound to the surface's connection would keep it
                            // (and drop deleteSurroundingText): restart the input so it asks this
                            // view for a connection now that a field has the focus.
                            if (changed) imm.restartInput(imeView);
                            imm.showSoftInput(imeView, android.view.inputmethod.InputMethodManager.SHOW_IMPLICIT);
                        } else {
                            imm.hideSoftInputFromWindow(imeView.getWindowToken(), 0);
                        }
                    });
                    r.put("value", true); break;
                }
                // How much of the window the soft keyboard covers, in pixels: Android does not
                // resize the window for the IME, so the app gives its dialogs and fields that room.
                case "keyboardInset": {
                    int inset = 0;
                    android.view.WindowInsets insets = getWindow().getDecorView().getRootWindowInsets();
                    if (insets != null) {
                        if (android.os.Build.VERSION.SDK_INT >= 30) {
                            inset = insets.getInsets(android.view.WindowInsets.Type.ime()).bottom;
                        } else {
                            inset = insets.getSystemWindowInsetBottom();
                        }
                    }
                    r.put("value", inset);
                    break;
                }
                // Check the LAN build server for a newer APK and hand it to the system installer.
                case "update": Updater.start(this); r.put("value", true); break;
                case "browser": {
                    Uri url = Uri.parse(q.getString("url"));
                    if (!"https".equalsIgnoreCase(url.getScheme()) || url.getHost() == null)
                        throw new IOException("Only secure website links are supported");
                    runOnUiThread(() -> {
                        try {
                            startActivity(new Intent(Intent.ACTION_VIEW, url).addCategory(Intent.CATEGORY_BROWSABLE));
                        } catch (android.content.ActivityNotFoundException | SecurityException e) {
                            android.content.ClipboardManager manager = getSystemService(android.content.ClipboardManager.class);
                            if (manager == null) { event("error", "No browser available"); return; }
                            manager.setPrimaryClip(android.content.ClipData.newPlainText("LightCraft link", url.toString()));
                            event("notice", "No browser available. Link copied to clipboard.");
                        }
                    });
                    break;
                }
                case "pickPresets": photoPicker(PRESETS, true); break;
                case "pickKeywords": photoPicker(KEYWORDS, false); break;
                case "keywordDestination": keywordDestination(); break;
                case "writeKeywords": saveKeywords(Uri.parse(q.getString("uri")), q.getString("text")); break;
                case "locate": locateId = q.getLong("id"); photoPicker(LOCATE, false); break;
                case "photos": openAlbum = q.optLong("album", -1); photoPicker(PHOTOS, true); break;
                case "open": recursive = q.optBoolean("recursive"); openAlbum = q.optLong("album", -1); picker(OPEN); break;
                case "destination": picker(DESTINATION); break;
                case "exportDestination": r.put("value", prefs.getBoolean("createDocument", false) ? "Android Save As" : prefs.getString("destination", "")); break;
                case "documentMode":
                    prefs.edit().putBoolean("createDocument", true).apply();
                    event("destination", "Android Save As");
                    event("notice", "Exports will use Android Save As"); break;
                case "sourceDestination": {
                    String source = prefs.getString("source", "");
                    if (source.isEmpty()) throw new IOException("Open a folder first");
                    prefs.edit().putString("destination", source).putBoolean("createDocument", false).apply();
                    event("destination", source); break;
                }
                case "exportExists": r.put("exists", findExport(q.getString("name")) != null); break;
                // The text-field menu's Paste/Copy: Android's clipboard is not reachable from
                // egui's own clipboard abstraction on this platform.
                case "clipboardGet": {
                    android.content.ClipboardManager clipboard =
                        (android.content.ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
                    android.content.ClipData clip = clipboard == null ? null : clipboard.getPrimaryClip();
                    String text = "";
                    if (clip != null && clip.getItemCount() > 0) {
                        CharSequence value = clip.getItemAt(0).coerceToText(this);
                        if (value != null) text = value.toString();
                    }
                    r.put("text", text);
                    break;
                }
                case "clipboardSet": {
                    android.content.ClipboardManager clipboard =
                        (android.content.ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
                    if (clipboard != null) {
                        clipboard.setPrimaryClip(android.content.ClipData.newPlainText("LightCraft", q.optString("text", "")));
                    }
                    break;
                }
                // Battery-optimization exemption: without it several OEM builds stop the sync
                // service not long after the screen locks. `request` opens the system dialog.
                case "batteryExempt": {
                    android.os.PowerManager power = (android.os.PowerManager) getSystemService(POWER_SERVICE);
                    boolean ignoring = power != null && power.isIgnoringBatteryOptimizations(getPackageName());
                    if (!ignoring && q.optBoolean("request", false)) {
                        try {
                            Intent intent = new Intent(android.provider.Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
                                Uri.parse("package:" + getPackageName()));
                            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
                            startActivity(intent);
                        } catch (RuntimeException e) {
                            // Some builds refuse the intent; the settings row still reports the state.
                        }
                    }
                    r.put("value", ignoring); break;
                }
                case "refresh": {
                    long album = q.optLong("album", -1);
                    boolean subfolders = q.optBoolean("recursive");
                    Set<String> roots = new TreeSet<>();
                    if (album >= 0) {
                        roots.addAll(prefs.getStringSet("albumSources." + album, Collections.emptySet()));
                        // Albums created before per-album picks can recover their own SAF folders.
                        JSONArray previous = q.optJSONArray("folders");
                        if (roots.isEmpty() && previous != null) {
                            for (int i = 0; i < previous.length(); i++) roots.add(previous.getString(i));
                        }
                    } else {
                        String last = prefs.getString("source", "");
                        if (!last.isEmpty()) roots.add(last);
                    }
                    if (roots.isEmpty()) {
                        recursive = subfolders;
                        openAlbum = album;
                        picker(OPEN);
                    } else {
                        scan(roots, album, subfolders);
                    }
                    break;
                }
                case "read": r.put("path", materialize(Uri.parse(q.getString("uri"))).getAbsolutePath()); break;
                case "exists": {
                    try (Cursor c = getContentResolver().query(Uri.parse(q.getString("uri")), new String[]{DocumentsContract.Document.COLUMN_DOCUMENT_ID}, null, null, null)) {
                        if (c != null) r.put("exists", c.moveToFirst());
                    } break;
                }
                // Keystore-backed values (the UGREEN keepalive session; never a password).
                case "secureSet": {
                    securePut(q.getString("key"), q.getString("value"));
                    r.put("value", true); break;
                }
                case "secureGet": {
                    r.put("value", secureGet(q.getString("key"))); break;
                }
                case "secureDelete": {
                    prefs.edit().remove(q.getString("key")).apply();
                    r.put("value", true); break;
                }
                // ---- destination-backed albums (SAF). Relative paths never leave the tree.
                case "albumDestination": picker(ALBUM_DESTINATION); break;
                case "destList": {
                    Uri tree = Uri.parse(q.getString("tree"));
                    Uri dir = resolveDestination(tree, q.optString("path"));
                    JSONArray names = new JSONArray();
                    try (Cursor c = getContentResolver().query(DocumentsContract.buildChildDocumentsUriUsingTree(tree, DocumentsContract.getDocumentId(dir)),
                            new String[]{DocumentsContract.Document.COLUMN_DISPLAY_NAME}, null, null, null)) {
                        if (c == null) throw new IOException("Provider returned no directory listing");
                        while (c.moveToNext()) names.put(c.getString(0));
                    }
                    r.put("names", names); break;
                }
                case "destRead": {
                    r.put("path", materialize(resolveDestination(Uri.parse(q.getString("tree")), q.getString("path"))).getAbsolutePath()); break;
                }
                case "destExists": {
                    try {
                        resolveDestination(Uri.parse(q.getString("tree")), q.getString("path"));
                        r.put("exists", true);
                    } catch (FileNotFoundException missing) {
                        r.put("exists", false);
                    }
                    break;
                }
                case "destUri": {
                    r.put("uri", resolveDestination(Uri.parse(q.getString("tree")), q.getString("path")).toString()); break;
                }
                case "destHash": {
                    Uri uri = resolveDestination(Uri.parse(q.getString("tree")), q.getString("path"));
                    MessageDigest sha = MessageDigest.getInstance("SHA-256");
                    long size = 0;
                    try (InputStream in = getContentResolver().openInputStream(uri)) {
                        if (in == null) throw new IOException("Provider returned no stream");
                        byte[] buf = new byte[65536]; int n;
                        while ((n = in.read(buf)) != -1) { sha.update(buf, 0, n); size += n; }
                    }
                    r.put("size", size).put("sha256", hex(sha.digest())); break;
                }
                case "destWrite": {
                    Uri target = writeDestination(Uri.parse(q.getString("tree")), q.getString("path"), new File(q.getString("source")));
                    r.put("uri", target.toString()); break;
                }
                case "destDelete": {
                    // Only used to replace an object this library wrote and found interrupted.
                    Uri target = resolveDestination(Uri.parse(q.getString("tree")), q.getString("path"));
                    if (!DocumentsContract.deleteDocument(getContentResolver(), target))
                        throw new IOException("Provider could not remove the interrupted object");
                    break;
                }
                case "export": r.put("uri", export(new File(q.getString("path")), q.getString("name")).toString()); break;
                case "share": {
                    if (lastExport.isEmpty()) throw new IOException("Export a photo before sharing");
                    Uri uri = Uri.parse(lastExport);
                    runOnUiThread(() -> {
                        Intent share = new Intent(Intent.ACTION_SEND).setType(getContentResolver().getType(uri));
                        share.putExtra(Intent.EXTRA_STREAM, uri).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
                        startActivity(Intent.createChooser(share, "Share edited photo"));
                    }); break;
                }
                case "mobileSamEncode": {
                    try {
                        File dir = extractMobileSamQnn();
                        Class<?> cls = Class.forName("com.lightcraft.android.MobileSam");
                        java.lang.reflect.Method encode = cls.getDeclaredMethod(
                            "encode", String.class, String.class, String.class, String.class);
                        encode.setAccessible(true);
                        long ms = (Long) encode.invoke(null, dir.getAbsolutePath(), getApplicationInfo().nativeLibraryDir,
                            q.getString("input"), q.getString("output"));
                        if (ms < 0) throw new IOException("encode failed (code " + ms + ")");
                        r.put("ms", ms);
                    } catch (java.lang.reflect.InvocationTargetException e) {
                        Throwable cause = e.getCause() != null ? e.getCause() : e;
                        throw new IOException("MobileSAM is unavailable: " + cause);
                    } catch (Throwable t) {
                        throw new IOException("MobileSAM is unavailable: " + t);
                    }
                    break;
                }
                case "mobileSamDecode": {
                    try {
                        File dir = extractMobileSamQnn();
                        Class<?> cls = Class.forName("com.lightcraft.android.MobileSam");
                        java.lang.reflect.Method decode = cls.getDeclaredMethod("decode", String.class, String.class,
                            String.class, String.class, String.class, String.class, String.class);
                        decode.setAccessible(true);
                        long ms = (Long) decode.invoke(null, dir.getAbsolutePath(), getApplicationInfo().nativeLibraryDir,
                            q.getString("embeddings"), q.getString("points"), q.getString("labels"), q.getString("mask"),
                            q.getString("score"));
                        if (ms < 0) throw new IOException("decode failed (code " + ms + ")");
                        r.put("ms", ms);
                    } catch (java.lang.reflect.InvocationTargetException e) {
                        Throwable cause = e.getCause() != null ? e.getCause() : e;
                        throw new IOException("MobileSAM is unavailable: " + cause);
                    } catch (Throwable t) {
                        throw new IOException("MobileSAM is unavailable: " + t);
                    }
                    break;
                }
                case "extractModel": r.put("result", extractModel()); break;
                case "qnnEncode": {
                    // Compiled only into the SAM 3 flavor (QnnEncoder lives in its source set).
                    try {
                        File dir = extractSam3Qnn();
                        Class<?> cls = Class.forName("com.lightcraft.android.QnnEncoder");
                        java.lang.reflect.Method encode = cls.getDeclaredMethod(
                            "encode", String.class, String.class, String.class, String.class, String.class);
                        encode.setAccessible(true);
                        long ms = (Long) encode.invoke(null, dir.getAbsolutePath(), getApplicationInfo().nativeLibraryDir, qnnSpec(),
                            q.getString("input"), q.getString("output"));
                        if (ms < 0) throw new IOException("encode failed (code " + ms + ")");
                        r.put("ms", ms);
                    } catch (java.lang.reflect.InvocationTargetException e) {
                        Throwable cause = e.getCause() != null ? e.getCause() : e;
                        throw new IOException("the Hexagon NPU is unavailable: " + cause);
                    } catch (Throwable t) {
                        throw new IOException("the Hexagon NPU is unavailable: " + t);
                    }
                    break;
                }
                case "finish": runOnUiThread(this::finish); break;
                default: throw new IOException("Unknown Android operation");
            }
            return r.toString();
        } catch (Exception e) {
            android.util.Log.e("LightCraft", "Platform operation failed", e);
            try { return new JSONObject().put("error", e.toString()).toString(); }
            catch (Exception ignored) { return "{\"error\":\"Android platform failure\"}"; }
        }
    }
}
