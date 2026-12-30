package dev.savid.signalinbox;

import android.database.Cursor;
import android.database.MatrixCursor;
import android.os.CancellationSignal;
import android.os.ParcelFileDescriptor;
import android.provider.DocumentsContract.Document;
import android.provider.DocumentsContract.Root;
import android.provider.DocumentsProvider;
import java.io.File;
import java.io.FileNotFoundException;
import java.io.IOException;

/** Write-only destination for Signal's native export without media. No shared storage. */
public final class Inbox extends DocumentsProvider {
    private static final String ROOT = "inbox";
    private static final String TITLE = "Signal inbox";
    private static final String DIR = "signal-export-[0-9]{4}(-[0-9]{2}){5}";
    private static final String FILE = "(main[.]jsonl|metadata[.]json|[.]nomedia)";
    private static final String[] ROOTS = {Root.COLUMN_ROOT_ID, Root.COLUMN_DOCUMENT_ID,
        Root.COLUMN_TITLE, Root.COLUMN_FLAGS, Root.COLUMN_MIME_TYPES, Root.COLUMN_ICON};
    private static final String[] DOCS = {Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME,
        Document.COLUMN_FLAGS, Document.COLUMN_MIME_TYPE, Document.COLUMN_SIZE, Document.COLUMN_LAST_MODIFIED};

    @Override public boolean onCreate() { return true; }

    private void checkSignal() {
        if (!"org.thoughtcrime.securesms".equals(getCallingPackage())) {
            throw new SecurityException("Only Signal can write exports");
        }
    }

    private File resolve(String id) throws FileNotFoundException {
        File dir = getContext().getNoBackupFilesDir();
        if (ROOT.equals(id)) return dir;
        checkSignal();
        if (!id.matches(DIR + "(/" + FILE + ")?")) throw new FileNotFoundException();
        return new File(dir, id);
    }

    @Override public Cursor queryRoots(String[] columns) {
        MatrixCursor c = new MatrixCursor(columns == null ? ROOTS : columns);
        c.newRow().add(Root.COLUMN_ROOT_ID, ROOT).add(Root.COLUMN_DOCUMENT_ID, ROOT)
            .add(Root.COLUMN_TITLE, TITLE).add(Root.COLUMN_MIME_TYPES, "*/*")
            .add(Root.COLUMN_ICON, android.R.drawable.ic_menu_save)
            .add(Root.COLUMN_FLAGS, Root.FLAG_LOCAL_ONLY | Root.FLAG_SUPPORTS_CREATE | Root.FLAG_SUPPORTS_IS_CHILD);
        return c;
    }

    @Override public Cursor queryDocument(String id, String[] columns) throws FileNotFoundException {
        File f = resolve(id);
        if (!f.exists()) throw new FileNotFoundException();
        MatrixCursor c = new MatrixCursor(columns == null ? DOCS : columns);
        c.newRow().add(Document.COLUMN_DOCUMENT_ID, id)
            .add(Document.COLUMN_DISPLAY_NAME, ROOT.equals(id) ? TITLE : f.getName())
            .add(Document.COLUMN_MIME_TYPE, f.isDirectory() ? Document.MIME_TYPE_DIR : "application/octet-stream")
            .add(Document.COLUMN_FLAGS, f.isDirectory() ? Document.FLAG_DIR_SUPPORTS_CREATE : Document.FLAG_SUPPORTS_WRITE)
            .add(Document.COLUMN_SIZE, f.length()).add(Document.COLUMN_LAST_MODIFIED, f.lastModified());
        return c;
    }

    @Override public Cursor queryChildDocuments(String parent, String[] columns, String sort) {
        // Never list past exports in a system file picker or to other apps.
        MatrixCursor c = new MatrixCursor(columns == null ? DOCS : columns);
        if (!ROOT.equals(parent) || !"com.android.documentsui".equals(getCallingPackage())) return c;
        // This read-only virtual folder binds the open picker to this app's private
        // storage. Never return a marker to an exporting app or list real children.
        try {
            String label = proof();
            c.newRow().add(Document.COLUMN_DOCUMENT_ID, "verification")
                .add(Document.COLUMN_DISPLAY_NAME, label)
                .add(Document.COLUMN_MIME_TYPE, Document.MIME_TYPE_DIR)
                .add(Document.COLUMN_FLAGS, 0);
        } catch (IOException ignored) {} // No proof, no automatic grant.
        return c;
    }

    private synchronized String proof() throws IOException {
        File dir = getContext().getNoBackupFilesDir();
        File f = new File(dir, ".picker");
        if (!f.exists()) {
            byte[] bytes = new byte[12];
            new java.security.SecureRandom().nextBytes(bytes);
            String label = "ID-" + android.util.Base64.encodeToString(bytes,
                android.util.Base64.URL_SAFE | android.util.Base64.NO_WRAP);
            File tmp = new File(dir, ".picker.tmp");
            java.nio.file.Files.write(tmp.toPath(), label.getBytes(java.nio.charset.StandardCharsets.US_ASCII));
            if (!tmp.renameTo(f)) throw new IOException();
        }
        return new String(java.nio.file.Files.readAllBytes(f.toPath()), java.nio.charset.StandardCharsets.US_ASCII);
    }

    @Override public boolean isChildDocument(String parent, String child) {
        return (ROOT.equals(parent) && child.matches(DIR + "(/" + FILE + ")?"))
            || (parent.matches(DIR) && child.startsWith(parent + "/") && child.matches(DIR + "/" + FILE));
    }

    @Override public String createDocument(String parent, String mime, String name) throws FileNotFoundException {
        checkSignal();
        if (ROOT.equals(parent) && Document.MIME_TYPE_DIR.equals(mime) && name.matches(DIR)) {
            if (resolve(name).mkdir()) return name;
        } else if (parent.matches(DIR) && name.matches(FILE) && !Document.MIME_TYPE_DIR.equals(mime)) {
            String id = parent + "/" + name;
            try {
                if (resolve(id).createNewFile()) return id;
            } catch (IOException ignored) {}
        }
        throw new FileNotFoundException("Unsupported or existing export");
    }

    @Override public ParcelFileDescriptor openDocument(String id, String mode, CancellationSignal cancel)
            throws FileNotFoundException {
        checkSignal();
        if (!"w".equals(mode) || !id.matches(DIR + "/" + FILE)) throw new FileNotFoundException();
        return ParcelFileDescriptor.open(resolve(id), ParcelFileDescriptor.MODE_WRITE_ONLY | ParcelFileDescriptor.MODE_TRUNCATE);
    }
}
