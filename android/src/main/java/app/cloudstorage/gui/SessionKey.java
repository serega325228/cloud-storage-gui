package app.cloudstorage.gui;

import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;

import java.io.IOException;
import java.security.GeneralSecurityException;
import java.security.KeyStore;
import java.util.Arrays;

import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

final class SessionKey {
    private static final String PROVIDER = "AndroidKeyStore";
    private static final String ALIAS = "app.cloudstorage.gui.session";
    private static final int IV_BYTES = 12;
    private static final int TAG_BITS = 128;

    private SessionKey() {}

    static byte[] transform(byte[] bytes, boolean encrypt) throws GeneralSecurityException, IOException {
        KeyStore store = KeyStore.getInstance(PROVIDER);
        store.load(null);
        SecretKey key = (SecretKey) store.getKey(ALIAS, null);
        if (key == null) {
            if (!encrypt) throw new GeneralSecurityException("Missing session key");
            KeyGenerator generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, PROVIDER);
            generator.init(new KeyGenParameterSpec.Builder(ALIAS,
                    KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                .setKeySize(256)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .build());
            key = generator.generateKey();
        }

        Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
        if (encrypt) {
            // Keystore generates a fresh nonce. Persist IV || ciphertext || tag.
            cipher.init(Cipher.ENCRYPT_MODE, key);
            byte[] iv = cipher.getIV();
            if (iv.length != IV_BYTES) throw new GeneralSecurityException("Invalid nonce length");
            byte[] blob = Arrays.copyOf(iv, IV_BYTES + cipher.getOutputSize(bytes.length));
            int written = cipher.doFinal(bytes, 0, bytes.length, blob, IV_BYTES);
            if (written != blob.length - IV_BYTES) throw new GeneralSecurityException("Incomplete encryption");
            return blob;
        }
        if (bytes.length < IV_BYTES + TAG_BITS / 8) throw new GeneralSecurityException("Incomplete record");
        cipher.init(Cipher.DECRYPT_MODE, key, new GCMParameterSpec(TAG_BITS, bytes, 0, IV_BYTES));
        return cipher.doFinal(bytes, IV_BYTES, bytes.length - IV_BYTES);
    }
}
