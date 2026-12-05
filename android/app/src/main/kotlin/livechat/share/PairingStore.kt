package livechat.share

import android.content.Context
import android.content.Intent
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import livechat.share.core.Credentials
import livechat.share.core.Pairing
import java.security.GeneralSecurityException
import java.security.KeyStore
import java.security.ProviderException
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/** Protects the ingest token at rest. */
interface TokenCipher {
    fun encrypt(plain: String): String

    /** Null when [stored] cannot be read back (key lost, data damaged). */
    fun decrypt(stored: String): String?
}

/** AES-GCM with a key that never leaves the Android Keystore. */
class KeystoreCipher : TokenCipher {
    override fun encrypt(plain: String): String {
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.ENCRYPT_MODE, key())
        val sealed = cipher.iv + cipher.doFinal(plain.toByteArray(Charsets.UTF_8))
        return Base64.encodeToString(sealed, Base64.NO_WRAP)
    }

    override fun decrypt(stored: String): String? =
        try {
            val sealed = Base64.decode(stored, Base64.NO_WRAP)
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(TAG_BITS, sealed, 0, IV_BYTES))
            String(cipher.doFinal(sealed, IV_BYTES, sealed.size - IV_BYTES), Charsets.UTF_8)
        } catch (_: GeneralSecurityException) {
            null
        } catch (_: IllegalArgumentException) {
            null
        } catch (_: ProviderException) {
            // What the Keystore itself throws when it cannot use the key any more.
            null
        }

    private fun key(): SecretKey {
        val keyStore = KeyStore.getInstance(PROVIDER).apply { load(null) }
        (keyStore.getKey(ALIAS, null) as? SecretKey)?.let { return it }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, PROVIDER)
        generator.init(
            KeyGenParameterSpec
                .Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build(),
        )
        return generator.generateKey()
    }

    private companion object {
        const val PROVIDER = "AndroidKeyStore"
        const val ALIAS = "livechat.ingest.v1"
        const val TRANSFORMATION = "AES/GCM/NoPadding"
        const val IV_BYTES = 12
        const val TAG_BITS = 128
    }
}

/** What the app builds its collaborators with; tests replace the cipher. */
object Dependencies {
    @Volatile
    var cipher: () -> TokenCipher = { KeystoreCipher() }

    /** Hands a job to [SendService]. Throws IllegalStateException when Android does not allow the start. */
    @Volatile
    var startSend: (Context, Intent) -> Unit = { context, intent -> context.startForegroundService(intent) }
}

/** The pairing of this phone: where to send, and the token that allows it. */
class PairingStore(
    context: Context,
    private val cipher: TokenCipher = Dependencies.cipher(),
) {
    private val prefs = context.applicationContext.getSharedPreferences("pairing", Context.MODE_PRIVATE)

    data class Info(
        val server: String,
        val authorName: String?,
    )

    fun credentials(): Credentials? {
        val server = prefs.getString(KEY_SERVER, null) ?: return null
        val token = prefs.getString(KEY_TOKEN, null)?.let(cipher::decrypt) ?: return null
        return Credentials(server, token)
    }

    /** What the main screen shows. Null when the phone is not paired, or its token cannot be read anymore. */
    fun info(): Info? {
        val credentials = credentials() ?: return null
        return Info(credentials.apiBaseUrl, prefs.getString(KEY_AUTHOR, null))
    }

    fun save(pairing: Pairing) {
        prefs
            .edit()
            .putString(KEY_SERVER, pairing.credentials.apiBaseUrl)
            .putString(KEY_TOKEN, cipher.encrypt(pairing.credentials.token))
            .putString(KEY_AUTHOR, pairing.authorName)
            .apply()
    }

    fun clear() {
        prefs
            .edit()
            .remove(KEY_SERVER)
            .remove(KEY_TOKEN)
            .remove(KEY_AUTHOR)
            .apply()
    }

    /** A random id made once per install: it tells this phone apart in the name the server stores. */
    fun installId(): String {
        prefs.getString(KEY_INSTALL_ID, null)?.let { return it }
        val bytes = ByteArray(3).also(SecureRandom()::nextBytes)
        val id = bytes.joinToString("") { "%02x".format(it) }
        prefs.edit().putString(KEY_INSTALL_ID, id).apply()
        return id
    }

    private companion object {
        const val KEY_SERVER = "server"
        const val KEY_TOKEN = "token"
        const val KEY_AUTHOR = "author"
        const val KEY_INSTALL_ID = "install_id"
    }
}
