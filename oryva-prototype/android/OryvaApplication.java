package app.oryva;

import android.app.Application;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import android.util.AtomicFile;
import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.security.KeyStore;
import java.util.Arrays;
import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

public final class OryvaApplication extends Application {
    public byte[] pickAudio(android.app.Activity activity) throws Exception {
        return ImagePicker.pickAudio(activity);
    }

    public byte[] pickCsv(android.app.Activity activity) throws Exception {
        return ImagePicker.pick(activity, true);
    }

    public byte[] pickImage(android.app.Activity activity) throws Exception {
        return ImagePicker.pick(activity);
    }

    public PlaybackControls playbackControls() {
        return new PlaybackControls(this);
    }

    // Called from Rust provider workers through JNI.
    public String spotifyLogin() throws Exception {
        return SpotifyLogin.signIn(this);
    }

    public void spotifyLoginCancel() {
        SpotifyLogin.cancel();
    }

    public void spotifyLogout() {
        SpotifyLogin.clear();
    }

    private static final String ALIAS = "oryva.credentials.v1";

    // Called on Rust account/provider workers. Serialize key creation and
    // AtomicFile access even when Android recreates the activity.
    public byte[] credential(String id, byte[] value, boolean delete, boolean account) throws Exception {
        synchronized (OryvaApplication.class) {
            try {
                if (!id.matches("[0-9a-f]{64}")) throw new IllegalArgumentException();
                File path = new File(getNoBackupFilesDir(), ALIAS + "." + id);
                AtomicFile file = new AtomicFile(path);
                File migrated = new File(getNoBackupFilesDir(), "native-account-v2");
                if (account && delete) migrated.createNewFile();
                if (delete) {
                    file.delete();
                    if (path.exists() || new File(path + ".bak").exists())
                        throw new IOException("Credential deletion failed");
                    return null;
                }
                if (value == null && !path.exists() && !new File(path + ".bak").exists()) {
                    if (!account || migrated.exists() || !"com.therikky.lane".equals(getPackageName()))
                        return null;
                    byte[] imported = LegacySession.read(this);
                    if (imported == null) {
                        migrated.createNewFile();
                        return null;
                    }
                    credential(id, imported, false, true);
                    return credential(id, null, false, true);
                }
                KeyStore store = KeyStore.getInstance("AndroidKeyStore");
                store.load(null);
                SecretKey key = (SecretKey) store.getKey(ALIAS, null);
                if (key == null && value != null) {
                    KeyGenerator generator = KeyGenerator.getInstance("AES", "AndroidKeyStore");
                    generator.init(new KeyGenParameterSpec.Builder(ALIAS,
                        KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                        .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                        .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE).build());
                    key = generator.generateKey();
                }
                Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
                byte[] aad = id.getBytes(StandardCharsets.US_ASCII);
                if (value == null) {
                    byte[] data = file.readFully();
                    if (data.length < 28) throw new IOException("Truncated credential");
                    cipher.init(Cipher.DECRYPT_MODE, key, new GCMParameterSpec(128, data, 0, 12));
                    cipher.updateAAD(aad);
                    return cipher.doFinal(data, 12, data.length - 12);
                }
                cipher.init(Cipher.ENCRYPT_MODE, key);
                cipher.updateAAD(aad);
                byte[] iv = cipher.getIV();
                if (iv.length != 12) throw new IOException("Unexpected IV size");
                byte[] encrypted = cipher.doFinal(value);
                FileOutputStream out = file.startWrite();
                try {
                    out.write(iv);
                    out.write(encrypted);
                    out.getFD().sync();
                    file.finishWrite(out);
                } catch (IOException e) {
                    file.failWrite(out);
                    throw e;
                }
                // AtomicFile may only log rename failures.
                byte[] saved = file.readFully();
                if (saved.length != 12 + encrypted.length ||
                    !Arrays.equals(iv, Arrays.copyOf(saved, 12)) ||
                    !Arrays.equals(encrypted, Arrays.copyOfRange(saved, 12, saved.length)))
                    throw new IOException("Credential commit failed");
                if (account) migrated.createNewFile();
                return null;
            } finally {
                if (value != null) Arrays.fill(value, (byte) 0);
            }
        }
    }
}
