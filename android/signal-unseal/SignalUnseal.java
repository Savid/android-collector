package dev.savid.signalunseal;

import java.security.KeyStore;
import java.security.Provider;
import java.security.Security;
import java.util.Base64;
import javax.crypto.Cipher;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/**
 * Recovers Signal's database secret from the AndroidKeyStore key "SignalSecret".
 *
 * <p>Run on the phone as Signal's uid, where the key is bound:
 * {@code app_process64 -Djava.class.path=signal-unseal.jar dev.savid.signalunseal.SignalUnseal
 * <iv-base64> <data-base64>}. The sealed {iv, data} pair comes from Signal's shared_prefs; this
 * helper only decrypts it. Prints {@code DB_KEY_HEX=<lowercase hex>} and {@code RESULT ok} on
 * success, otherwise {@code RESULT <reason>}.
 */
public final class SignalUnseal {
    private static final String ALIAS = "SignalSecret";
    private static final String PROVIDER = "KeystoreCipher";
    // The AndroidKeyStore provider registers no Cipher services, and the AndroidOpenSSL ciphers
    // need an encodable key, which the keystore's non-exportable key is not. This SPI is the
    // concrete one that works with it.
    private static final String SPI =
            "android.security.keystore2.AndroidKeyStoreAuthenticatedAESCipherSpi$GCM$NoPadding";

    private SignalUnseal() {}

    public static void main(String[] args) {
        try {
            unseal(args);
        } catch (Throwable t) {
            System.out.println("RESULT error");
        }
    }

    private static void unseal(String[] args) throws Exception {
        if (Security.getProvider("AndroidKeyStore") == null) {
            Security.addProvider((Provider) Class.forName("android.security.keystore2.AndroidKeyStoreProvider")
                    .getDeclaredConstructor().newInstance());
        }
        Provider ciphers = new Provider(PROVIDER, 1.0, "keystore AES/GCM cipher") {
            {
                putService(new Provider.Service(this, "Cipher", "AES/GCM/NoPadding", SPI, null, null));
            }
        };
        Security.addProvider(ciphers);

        KeyStore keystore = KeyStore.getInstance("AndroidKeyStore");
        keystore.load(null);
        KeyStore.Entry entry = keystore.getEntry(ALIAS, null);
        if (!(entry instanceof KeyStore.SecretKeyEntry)) {
            System.out.println("RESULT no-key");
            return;
        }
        if (args.length < 2) {
            System.out.println("RESULT missing-sealed-data");
            return;
        }
        SecretKey key = ((KeyStore.SecretKeyEntry) entry).getSecretKey();
        byte[] iv = Base64.getDecoder().decode(args[0]);
        byte[] data = Base64.getDecoder().decode(args[1]);
        for (String provider : new String[] {PROVIDER, "AndroidOpenSSL"}) {
            try {
                Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding", provider);
                cipher.init(Cipher.DECRYPT_MODE, key, new GCMParameterSpec(128, iv));
                System.out.println("DB_KEY_HEX=" + hex(cipher.doFinal(data)));
                System.out.println("RESULT ok");
                return;
            } catch (Throwable t) {
                // The next provider may still have a cipher the keystore key accepts.
            }
        }
        System.out.println("RESULT decrypt-failed");
    }

    private static String hex(byte[] bytes) {
        StringBuilder out = new StringBuilder(bytes.length * 2);
        for (byte b : bytes) {
            out.append(Character.forDigit((b >> 4) & 0xf, 16)).append(Character.forDigit(b & 0xf, 16));
        }
        return out.toString();
    }
}