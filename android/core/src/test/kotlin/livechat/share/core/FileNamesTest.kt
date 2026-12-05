package livechat.share.core

import io.kotest.property.Arb
import io.kotest.property.arbitrary.element
import io.kotest.property.arbitrary.orNull
import io.kotest.property.arbitrary.string
import io.kotest.property.checkAll
import kotlinx.coroutines.runBlocking
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

// Protects the `filename` parameter: lc-server answers 400 to a name with
// "..", a control character, one of : * ? " < > | or more than 255 bytes.
class FileNamesTest {
    @Test
    fun `a normal name is kept`() {
        assertEquals("VID_2026 été.mp4", FileNames.sanitize("VID_2026 été.mp4", "video/mp4"))
    }

    @Test
    fun `only the last path component is kept`() {
        assertEquals("clip.mp4", FileNames.sanitize("/storage/emulated/0/DCIM/clip.mp4", null))
        assertEquals("clip.mp4", FileNames.sanitize("C:\\Users\\moi\\clip.mp4", null))
    }

    @Test
    fun `characters the server refuses are removed`() {
        assertEquals("abcdefgh.png", FileNames.sanitize("a:b*c?d\"e<f>g|h.png", null))
        assertEquals("ab.png", FileNames.sanitize("a\u0000b\u001F.png", null))
        assertEquals("a.b.png", FileNames.sanitize("a..b....png", null))
        assertEquals("a.png", FileNames.sanitize("...a.png..", null))
    }

    @Test
    fun `an empty name becomes the default one`() {
        assertEquals("upload", FileNames.sanitize(null, null))
        assertEquals("upload", FileNames.sanitize("  ", null))
        assertEquals("upload", FileNames.sanitize("..", "application/x-unknown"))
        assertEquals("upload", FileNames.sanitize("dossier/", null))
    }

    @Test
    fun `the media type gives the extension a name lacks`() {
        assertEquals("upload.jpg", FileNames.sanitize(null, "image/jpeg"))
        assertEquals("clip.mp4", FileNames.sanitize("clip", "Video/MP4; codecs=avc1"))
        assertEquals("son.mp3", FileNames.sanitize("son", " audio/mpeg "))
        assertEquals("clip.webm", FileNames.sanitize("clip.webm", "video/mp4"))
        assertEquals("clip", FileNames.sanitize("clip", null))
    }

    @Test
    fun `the 255 byte limit is exact and keeps the extension`() {
        val atLimit = "a".repeat(251) + ".mp4"
        assertEquals(atLimit, FileNames.sanitize(atLimit, null))
        val over = FileNames.sanitize("a".repeat(252) + ".mp4", null)
        assertEquals("a".repeat(251) + ".mp4", over)
        val accents = FileNames.sanitize("é".repeat(200) + ".mp4", null)
        assertEquals("é".repeat(125) + ".mp4", accents)
        assertEquals(254, accents.toByteArray().size)
    }

    @Test
    fun `an emoji is never cut in half`() {
        val name = FileNames.sanitize("😀".repeat(100) + ".gif", null)
        assertEquals("😀".repeat(62) + ".gif", name)
        assertFalse(name.any { it.isSurrogate() } && name.contains('\uFFFD'))
        assertEquals(name, String(name.toByteArray(), Charsets.UTF_8))
    }

    @Test
    fun `a long name without extension is cut to the limit`() {
        assertEquals("b".repeat(255), FileNames.sanitize("b".repeat(400), null))
        // A dot far from the end is not an extension.
        assertEquals(255, FileNames.sanitize("v1." + "c".repeat(400), null).toByteArray().size)
    }

    @Test
    fun `what counts as an extension is exact`() {
        val kept = FileNames.sanitize("a".repeat(300) + ".abcdefghi", null)
        assertEquals("a".repeat(245) + ".abcdefghi", kept)
        val notAnExtension = FileNames.sanitize("a".repeat(300) + ".abcdefghij", null)
        assertEquals("a".repeat(255), notAnExtension)
    }

    @Test
    fun `a cut that ends on a dot does not leave two dots`() {
        val name = FileNames.sanitize("a".repeat(250) + ".b.mp4", null)
        assertEquals("a".repeat(250) + ".mp4", name)
        assertEquals(254, name.length)
    }

    @Test
    fun `any name becomes one the server accepts`(): Unit =
        runBlocking {
            val types = Arb.element("video/mp4", "image/png", "audio/mpeg", "text/plain").orNull()
            checkAll(3_000, Arb.string(0..400).orNull(), types) { raw, type ->
                val name = FileNames.sanitize(raw, type)
                assertTrue(name.isNotEmpty())
                assertTrue(name.toByteArray(Charsets.UTF_8).size <= FileNames.MAX_BYTES, name)
                assertFalse(".." in name)
                assertTrue(name.none { it.isISOControl() || it in ":*?\"<>|/\\" }, name)
                assertEquals(name, String(name.toByteArray(Charsets.UTF_8), Charsets.UTF_8), "valid UTF-8")
            }
        }
}
