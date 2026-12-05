package livechat.share

import android.content.ComponentName
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.os.Build
import android.provider.MediaStore
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import livechat.share.core.Credentials
import livechat.share.core.Pairing
import org.junit.After
import org.junit.Assume.assumeTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue

// Protects the whole promise on a real Android: a share from another app
// reaches the server while no LiveChat screen ever comes to the front, and
// the token survives the real Keystore.
@RunWith(AndroidJUnit4::class)
class ShareEndToEndTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val context: Context = instrumentation.targetContext
    private val server = LoopbackServer()

    @Before
    fun pair() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            instrumentation.uiAutomation.grantRuntimePermission(context.packageName, "android.permission.POST_NOTIFICATIONS")
        }
        PairingStore(context).save(Pairing(Credentials(server.baseUrl, "tok-e2e"), "Android - e2e - 000000", null))
    }

    @After
    fun stop() {
        PairingStore(context).clear()
        server.close()
    }

    private fun share(
        alias: String,
        intent: Intent,
    ) {
        intent.component = ComponentName(context, "livechat.share.$alias")
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        context.startActivity(intent)
    }

    /** LiveChat activities that are, right now, the screen the user sees. */
    private fun resumedActivities(): List<String> {
        var names = emptyList<String>()
        instrumentation.runOnMainSync {
            names = ActivityLifecycleMonitorRegistry.getInstance().getActivitiesInStage(Stage.RESUMED).map { it.javaClass.simpleName }
        }
        return names
    }

    private fun waitForNoActivity() {
        val deadline = System.currentTimeMillis() + 10_000
        while (true) {
            var alive = 0
            instrumentation.runOnMainSync {
                val monitor = ActivityLifecycleMonitorRegistry.getInstance()
                alive = Stage.entries.filter { it != Stage.DESTROYED }.sumOf { monitor.getActivitiesInStage(it).size }
            }
            if (alive == 0) return
            assertTrue(System.currentTimeMillis() < deadline, "the share activity is still alive")
            Thread.sleep(100)
        }
    }

    @Test
    fun a_shared_link_reaches_the_server_and_no_livechat_screen_stays() {
        server.reply(202, """{"accepted":true,"ingestionId":"e1"}""")
        server.reply(200, """{"ingestionId":"e1","status":"ready","jobId":"j"}""")

        share("SharePlay", Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, "Regarde https://youtu.be/e2e !"))

        val sent = assertNotNull(server.take(), "the link never reached the server")
        assertEquals("POST", sent.method)
        assertEquals("/ingest", sent.target)
        assertEquals("Bearer tok-e2e", sent.headers["authorization"])
        val body = String(sent.body)
        assertTrue(""""url":"https://youtu.be/e2e"""" in body, body)
        assertTrue(""""saveToBoard":false""" in body, body)

        val status = assertNotNull(server.take(), "the ingestion was never followed")
        assertEquals("GET", status.method)
        assertEquals("/ingest/ingestions/e1", status.target)

        waitForNoActivity()
        assertEquals(emptyList(), resumedActivities())
        assertNull(server.take(1_500), "one share, one send")
    }

    @Test
    fun a_shared_picture_is_uploaded_to_the_board() {
        // Inserting a picture without a storage permission needs Android 10.
        assumeTrue(Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q)
        val bytes = ByteArray(150_000) { (it % 251).toByte() }
        val values =
            ContentValues().apply {
                put(MediaStore.Images.Media.DISPLAY_NAME, "livechat-e2e-${System.nanoTime()}.png")
                put(MediaStore.Images.Media.MIME_TYPE, "image/png")
            }
        val uri = assertNotNull(context.contentResolver.insert(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, values))
        try {
            context.contentResolver.openOutputStream(uri)!!.use { it.write(bytes) }
            server.reply(202, """{"accepted":true,"ingestionId":"e2"}""")
            server.reply(200, """{"ingestionId":"e2","status":"ready","created":true,"itemId":"i"}""")

            share(
                "ShareBoard",
                Intent(Intent.ACTION_SEND).setType("image/png").putExtra(Intent.EXTRA_STREAM, uri).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION),
            )

            val sent = assertNotNull(server.take(), "the picture never reached the server")
            assertEquals("POST", sent.method)
            assertTrue(sent.target.startsWith("/ingest/file?filename=livechat-e2e-"), sent.target)
            assertTrue(sent.target.endsWith(".png&saveToBoard=true"), sent.target)
            assertEquals("image/png", sent.headers["content-type"])
            assertEquals("Bearer tok-e2e", sent.headers["authorization"])
            assertContentEquals(bytes, sent.body)

            assertNotNull(server.take(), "the ingestion was never followed")
            waitForNoActivity()
            assertEquals(emptyList(), resumedActivities())
        } finally {
            context.contentResolver.delete(uri, null, null)
        }
    }

    @Test
    fun an_unpaired_phone_sends_nothing() {
        PairingStore(context).clear()
        share("SharePlay", Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, "https://youtu.be/e2e"))
        assertNull(server.take(3_000))
        waitForNoActivity()
    }

    @Test
    fun the_token_survives_the_real_keystore_and_is_not_stored_in_clear() {
        val cipher = KeystoreCipher()
        val sealed = cipher.encrypt("secret-token-é")
        assertEquals("secret-token-é", cipher.decrypt(sealed))
        assertTrue("secret-token" !in sealed)
        assertTrue(sealed != cipher.encrypt("secret-token-é"), "a fresh nonce for each encryption")
        assertNull(cipher.decrypt("not-base64-%%%"))
        assertNull(cipher.decrypt(sealed.dropLast(4) + "AAAA"))
        assertNull(cipher.decrypt("AAAA"))

        assertEquals(Credentials(server.baseUrl, "tok-e2e"), PairingStore(context).credentials())
        val stored =
            context
                .getSharedPreferences("pairing", Context.MODE_PRIVATE)
                .all.values
                .map { it.toString() }
        assertTrue(stored.none { "tok-e2e" in it })
    }
}
