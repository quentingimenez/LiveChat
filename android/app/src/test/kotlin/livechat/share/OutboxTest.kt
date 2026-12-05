package livechat.share

import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import java.io.File
import java.io.IOException
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

// Protects the private copy of a shared file: the upload reads this copy, and
// nothing outside the outbox may ever be uploaded or deleted.
@RunWith(RobolectricTestRunner::class)
class OutboxTest {
    private lateinit var outbox: Outbox

    @Before
    fun setUp() {
        outbox = Outbox(app)
    }

    @Test
    fun `a shared file is copied byte for byte under a private folder`() {
        val bytes = ByteArray(300_000) { (it % 253).toByte() }
        val entry = outbox.copy(sharedFile("clip.mp4", bytes, "video/mp4"), "video/*")
        assertContentEquals(bytes, entry.file.readBytes())
        assertEquals("clip.mp4", entry.filename)
        assertEquals("video/mp4", entry.mimeType)
        assertTrue(entry.file.path.startsWith(app.cacheDir.path))
        assertTrue(outbox.owns(entry.file))
    }

    @Test
    fun `the declared type is used when the provider gives none and a wildcard is not a type`() {
        assertEquals("image/png", outbox.copy(sharedFile("a", byteArrayOf(1)), "image/png").mimeType)
        assertEquals("a.png", outbox.copy(sharedFile("a", byteArrayOf(1)), "image/png").filename)
        assertNull(outbox.copy(sharedFile("b", byteArrayOf(1)), "image/*").mimeType)
        assertNull(outbox.copy(sharedFile("c", byteArrayOf(1)), null).mimeType)
    }

    @Test
    fun `two copies of the same file do not overwrite each other`() {
        val uri = sharedFile("same.jpg", byteArrayOf(1, 2, 3))
        val first = outbox.copy(uri, null)
        val second = outbox.copy(uri, null)
        assertFalse(first.file == second.file)
        assertTrue(first.file.isFile && second.file.isFile)
    }

    @Test
    fun `a file that cannot be opened is an error and leaves nothing behind`() {
        assertFailsWith<IOException> { outbox.copy(missingFile(), null) }
        assertEquals(
            emptyList(),
            outbox.root
                .listFiles()
                .orEmpty()
                .toList(),
        )
    }

    @Test
    fun `only files of the outbox are owned`() {
        val entry = outbox.copy(sharedFile("a.jpg", byteArrayOf(1)), null)
        assertTrue(outbox.owns(entry.file))
        assertFalse(outbox.owns(File(app.filesDir, "media")))
        assertFalse(outbox.owns(File(app.cacheDir, "media")))
        assertFalse(outbox.owns(File(outbox.root, "media")))
        assertFalse(outbox.owns(File(outbox.root, "a/b/media")))
        assertFalse(outbox.owns(File(entry.file.parentFile, "../../../shared_prefs/pairing.xml")))
        assertFalse(outbox.owns(File("/")))
    }

    @Test
    fun `discard removes the copy and nothing else`() {
        val kept = outbox.copy(sharedFile("kept.jpg", byteArrayOf(1)), null)
        val gone = outbox.copy(sharedFile("gone.jpg", byteArrayOf(2)), null)
        val outside = File(app.filesDir, "outside").apply { writeText("x") }

        outbox.discard(gone.file)
        outbox.discard(outside)

        assertFalse(gone.file.exists())
        assertFalse(gone.file.parentFile!!.exists())
        assertTrue(kept.file.isFile)
        assertTrue(outside.isFile)
    }

    @Test
    fun `the sweep removes only copies older than a day`() {
        val old = outbox.copy(sharedFile("old.jpg", byteArrayOf(1)), null)
        val recent = outbox.copy(sharedFile("recent.jpg", byteArrayOf(2)), null)
        val now = 10L * Outbox.MAX_AGE_MS
        old.file.parentFile!!.setLastModified(now - Outbox.MAX_AGE_MS - 1)
        recent.file.parentFile!!.setLastModified(now - Outbox.MAX_AGE_MS)

        outbox.sweep(now)

        assertFalse(old.file.exists())
        assertTrue(recent.file.isFile)
        assertEquals(24L * 60 * 60 * 1000, Outbox.MAX_AGE_MS)
    }
}
