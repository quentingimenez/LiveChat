package livechat.share.core

import io.kotest.property.Arb
import io.kotest.property.arbitrary.element
import io.kotest.property.arbitrary.list
import io.kotest.property.arbitrary.string
import io.kotest.property.checkAll
import kotlinx.coroutines.runBlocking
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue

// Protects the link the phone sends: what apps put in the share sheet is a
// sentence, and the wrong cut sends a dead link to the stream.
class SharedTextTest {
    @Test
    fun `a bare link is returned as is`() {
        assertEquals("https://youtu.be/dQw4w9WgXcQ", SharedText.firstHttpUrl("https://youtu.be/dQw4w9WgXcQ"))
    }

    @Test
    fun `the link is cut out of the sentence tiktok shares`() {
        val shared = "Regarde cette vidéo ! https://vm.tiktok.com/ZNabc123/ Elle est drôle"
        assertEquals("https://vm.tiktok.com/ZNabc123/", SharedText.firstHttpUrl(shared))
    }

    @Test
    fun `the first of two links wins`() {
        assertEquals("http://a.example/1", SharedText.firstHttpUrl("http://a.example/1 puis https://b.example/2"))
    }

    @Test
    fun `punctuation that ends the sentence is not part of the link`() {
        assertEquals("https://a.example/x", SharedText.firstHttpUrl("Voir https://a.example/x."))
        assertEquals("https://a.example/x", SharedText.firstHttpUrl("(https://a.example/x)"))
        assertEquals("https://a.example/x", SharedText.firstHttpUrl("« https://a.example/x »,"))
        assertEquals("https://a.example/x?a=1", SharedText.firstHttpUrl("https://a.example/x?a=1!?"))
    }

    @Test
    fun `a closing bracket that belongs to the link is kept`() {
        val link = "https://fr.wikipedia.org/wiki/Rust_(langage)"
        assertEquals(link, SharedText.firstHttpUrl("Lis $link"))
        assertEquals(link, SharedText.firstHttpUrl("($link)"))
    }

    @Test
    fun `the scheme is found whatever its case and the link keeps it`() {
        assertEquals("HTTPS://A.example/x", SharedText.firstHttpUrl("ici HTTPS://A.example/x"))
    }

    @Test
    fun `a line break or a control character ends the link`() {
        assertEquals("https://a.example/x", SharedText.firstHttpUrl("https://a.example/x\nsuite"))
        assertEquals("https://a.example/x", SharedText.firstHttpUrl("https://a.example/x\u0000suite"))
    }

    @Test
    fun `a host made of letters only is a host`() {
        assertEquals("http://localhost", SharedText.firstHttpUrl("http://localhost"))
        assertEquals("https://intranet/x", SharedText.firstHttpUrl("vois https://intranet/x"))
    }

    @Test
    fun `text without a usable link gives nothing`() {
        assertNull(SharedText.firstHttpUrl(null))
        assertNull(SharedText.firstHttpUrl(""))
        assertNull(SharedText.firstHttpUrl("juste du texte"))
        assertNull(SharedText.firstHttpUrl("ftp://a.example/x"))
        assertNull(SharedText.firstHttpUrl("https://"))
        assertNull(SharedText.firstHttpUrl("https:///chemin"))
        assertNull(SharedText.firstHttpUrl("https://?x=1"))
        assertNull(SharedText.firstHttpUrl("https://#ancre"))
        assertNull(SharedText.firstHttpUrl("https://-_-/chemin"))
        assertNull(SharedText.firstHttpUrl("https://..."))
    }

    @Test
    fun `a link without a host is skipped for the next one`() {
        assertEquals("https://b.example/", SharedText.firstHttpUrl("https:// puis https://b.example/"))
    }

    @Test
    fun `the length limit is exact`() {
        val prefix = "https://a.example/"
        val atLimit = prefix + "x".repeat(SharedText.MAX_URL_LENGTH - prefix.length)
        assertEquals(atLimit, SharedText.firstHttpUrl(atLimit))
        assertNull(SharedText.firstHttpUrl(atLimit + "x"))
    }

    @Test
    fun `any text gives nothing or a clean http link taken from it`(): Unit =
        runBlocking {
            val pieces = Arb.element("https://", "http://", "a.example", "/x", " ", "\n", ".", ")", "(", "é", "?q=1", "HTTP://")
            checkAll(2_000, Arb.list(pieces, 0..8), Arb.string(0..40)) { parts, noise ->
                val text = noise + " " + parts.joinToString("") + " https://h.example/x " + noise
                val url = SharedText.firstHttpUrl(text)
                assertNotNull(url)
                assertTrue(text.contains(url), "the link must be a slice of the text")
                assertTrue(url.startsWith("http://", true) || url.startsWith("https://", true))
                assertTrue(url.none { it.isWhitespace() || it.isISOControl() })
                assertTrue(url.length <= SharedText.MAX_URL_LENGTH)
            }
        }

    @Test
    fun `no text ever makes the extraction fail`(): Unit =
        runBlocking {
            checkAll(2_000, Arb.string(0..200)) { text ->
                val url = SharedText.firstHttpUrl(text)
                if (url != null) assertTrue(text.contains(url))
            }
        }
}
