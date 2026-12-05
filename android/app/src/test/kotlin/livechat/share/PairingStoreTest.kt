package livechat.share

import android.content.Context
import livechat.share.core.Credentials
import livechat.share.core.Pairing
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

// Protects the stored pairing: the token is never written in clear, and a
// token that cannot be read back means "not paired", not a crash.
@RunWith(RobolectricTestRunner::class)
class PairingStoreTest {
    private val pairing = Pairing(Credentials("https://live.example", "secret-token"), "Android - Pixel - a1b2c3", "Zoé")

    private fun raw() = app.getSharedPreferences("pairing", Context.MODE_PRIVATE)

    @Test
    fun `a new install is not paired`() {
        val store = PairingStore(app, PlainCipher)
        assertNull(store.credentials())
        assertNull(store.info())
    }

    @Test
    fun `a saved pairing is read back by another instance`() {
        PairingStore(app, PlainCipher).save(pairing)
        val store = PairingStore(app, PlainCipher)
        assertEquals(Credentials("https://live.example", "secret-token"), store.credentials())
        assertEquals(PairingStore.Info("https://live.example", "Zoé"), store.info())
    }

    @Test
    fun `the token is not written in clear`() {
        PairingStore(app, PlainCipher).save(pairing)
        val stored = raw().all.values.map { it.toString() }
        assertTrue(stored.none { "secret-token" in it }, "stored values: $stored")
        assertEquals(PlainCipher.encrypt("secret-token"), raw().getString("token", null))
    }

    @Test
    fun `a token that cannot be read anymore means not paired`() {
        PairingStore(app, PlainCipher).save(pairing)
        raw().edit().putString("token", "damaged").commit()
        val store = PairingStore(app, PlainCipher)
        assertNull(store.credentials())
        assertNull(store.info())
    }

    @Test
    fun `an author name is optional`() {
        PairingStore(app, PlainCipher).save(pairing.copy(authorName = null))
        assertEquals(PairingStore.Info("https://live.example", null), PairingStore(app, PlainCipher).info())
    }

    @Test
    fun `unpairing forgets the server and the token but keeps the install id`() {
        val store = PairingStore(app, PlainCipher)
        val id = store.installId()
        store.save(pairing)
        store.clear()
        assertNull(store.credentials())
        assertFalse(raw().contains("token"))
        assertFalse(raw().contains("server"))
        assertFalse(raw().contains("author"))
        assertEquals(id, store.installId())
    }

    @Test
    fun `the install id is six hex digits and stays the same`() {
        val id = PairingStore(app, PlainCipher).installId()
        assertTrue(Regex("[0-9a-f]{6}").matches(id), id)
        assertEquals(id, PairingStore(app, PlainCipher).installId())
    }
}
