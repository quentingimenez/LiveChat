package livechat.share.core

import io.kotest.property.Arb
import io.kotest.property.arbitrary.element
import io.kotest.property.arbitrary.int
import io.kotest.property.arbitrary.list
import io.kotest.property.arbitrary.map
import io.kotest.property.arbitrary.string
import io.kotest.property.checkAll
import kotlinx.coroutines.runBlocking
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

// Protects what a scanned QR code or a typed address may turn into: the token
// is later sent to this address, so only a clean https server is accepted.
class PairingTest {
    @Test
    fun `a server address is canonical after the check`() {
        assertEquals("https://live.example", PairingInput.server("  https://Live.Example/  "))
        assertEquals("https://live.example:8443/api", PairingInput.server("HTTPS://live.example:8443/api//"))
        assertEquals("https://[::1]:3000", PairingInput.server("https://[::1]:3000"))
    }

    @Test
    fun `an address that could leak the token is refused`() {
        assertNull(PairingInput.server(null))
        assertNull(PairingInput.server(""))
        assertNull(PairingInput.server("http://live.example"))
        assertNull(PairingInput.server("live.example"))
        assertNull(PairingInput.server("https://"))
        assertNull(PairingInput.server("https://user:secret@live.example"))
        assertNull(PairingInput.server("https://live.example/?next=1"))
        assertNull(PairingInput.server("https://live.example/#frag"))
        assertNull(PairingInput.server("https://live exemple"))
        assertNull(PairingInput.server("https://live_example.test"))
        assertNull(PairingInput.server("javascript:https://live.example"))
    }

    @Test
    fun `the server length limit is exact`() {
        val prefix = "https://live.example/"
        val atLimit = prefix + "a".repeat(PairingInput.MAX_SERVER_LENGTH - prefix.length)
        assertEquals(atLimit, PairingInput.server(atLimit))
        assertNull(PairingInput.server(atLimit + "a"))
    }

    @Test
    fun `a code is trimmed and upper-cased`() {
        assertEquals("ABCD2345", PairingInput.code(" abcd2345\n"))
        assertEquals("A", PairingInput.code("a"))
        assertEquals("Z9", PairingInput.code("z9"))
        assertEquals("AZAZ09", PairingInput.code("AZaz09"))
    }

    @Test
    fun `a code the server would refuse is refused first`() {
        assertNull(PairingInput.code(null))
        assertNull(PairingInput.code("   "))
        assertNull(PairingInput.code("ABCD-2345"))
        assertNull(PairingInput.code("ABCD 2345"))
        assertNull(PairingInput.code("ÉTÉ"))
        assertNull(PairingInput.code("ß"))
        assertNull(PairingInput.code("ABC/"))
        assertNull(PairingInput.code("ABC:"))
        assertNull(PairingInput.code("ABC@"))
        assertNull(PairingInput.code("ABC["))
        assertNull(PairingInput.code("ABC`"))
        assertNull(PairingInput.code("ABC{"))
    }

    @Test
    fun `the code length limit is exact`() {
        assertEquals("A".repeat(32), PairingInput.code("a".repeat(32)))
        assertNull(PairingInput.code("a".repeat(33)))
    }

    @Test
    fun `the qr code of the board is read`() {
        val link = PairingLink.parse("livechat://pair?server=https%3A%2F%2Flive.example%2Fapi&code=abcd2345")
        assertEquals("https://live.example/api", link?.server)
        assertEquals("ABCD2345", link?.code)
        assertEquals("livechat://pair?server=https%3A%2F%2Flive.example%2Fapi&code=ABCD2345", link?.format())
    }

    @Test
    fun `parameter order unknown parameters and a fragment do not matter`() {
        val link = PairingLink.parse(" LiveChat://pair?v=2&code=XY12&server=https%3A%2F%2Flive.example#x ")
        assertEquals(PairingLink("https://live.example", "XY12"), link)
    }

    @Test
    fun `the first value of a repeated parameter wins`() {
        val link = PairingLink.parse("livechat://pair?code=AAAA&code=BBBB&server=https%3A%2F%2Fa.example&server=https%3A%2F%2Fb.example")
        assertEquals(PairingLink("https://a.example", "AAAA"), link)
    }

    @Test
    fun `a qr code that is not a complete pairing link gives nothing`() {
        assertNull(PairingLink.parse(null))
        assertNull(PairingLink.parse("https://live.example/pair?code=AAAA"))
        assertNull(PairingLink.parse("livechat://other?server=https%3A%2F%2Fa.example&code=AAAA"))
        assertNull(PairingLink.parse("livechat://pair?code=AAAA"))
        assertNull(PairingLink.parse("livechat://pair?server=https%3A%2F%2Fa.example"))
        assertNull(PairingLink.parse("livechat://pair?server=http%3A%2F%2Fa.example&code=AAAA"))
        assertNull(PairingLink.parse("livechat://pair?server=https%3A%2F%2Fa.example&code=AA-AA"))
        assertNull(PairingLink.parse("livechat://pair?server=https%3A%2F%2Fa.example&code=%ZZ"))
        assertNull(PairingLink.parse("livechat://pair?server&code=AAAA"))
    }

    @Test
    fun `what the board writes is what the phone reads`(): Unit =
        runBlocking {
            val alphabet = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789".toList()
            val codes = Arb.list(Arb.element(alphabet), 1..32).map { it.joinToString("") }
            val hosts = Arb.element("live.example", "a.b.example", "xn--caf-dma.example", "192.0.2.7")
            val paths = Arb.element("", "/api", "/a%20b", "/live+chat", "/é")
            checkAll(1_000, codes, hosts, Arb.int(0..65535), paths) { code, host, port, path ->
                val server = PairingInput.server("https://$host${if (port == 0) "" else ":$port"}$path")!!
                assertEquals(PairingLink(server, code), PairingLink.parse(PairingLink(server, code).format()))
            }
        }

    @Test
    fun `no scanned text ever makes the reader fail`(): Unit =
        runBlocking {
            checkAll(2_000, Arb.string(0..120)) { noise ->
                PairingLink.parse(noise)
                val link = PairingLink.parse("livechat://pair?server=$noise&code=$noise")
                if (link != null) {
                    assertTrue(link.server.startsWith("https://"))
                    assertEquals(link.server, PairingInput.server(link.server))
                    assertEquals(link.code, PairingInput.code(link.code))
                }
            }
        }

    @Test
    fun `two phones of the same model get different names`() {
        val first = DeviceNames.build("Pixel 9", "a1b2c3")
        assertEquals("Android - Pixel 9 - a1b2c3", first)
        assertFalse(first == DeviceNames.build("Pixel 9", "ffff00"))
    }

    @Test
    fun `a missing or huge model still gives a usable name`() {
        assertEquals("Android - appareil - id", DeviceNames.build(null, "id"))
        assertEquals("Android - appareil - id", DeviceNames.build(" \u0000 ", "id"))
        val long = DeviceNames.build("M".repeat(500), "id")
        assertEquals("Android - " + "M".repeat(DeviceNames.MAX_MODEL_LENGTH) + " - id", long)
        assertEquals("Android - a - id", DeviceNames.build("a" + " ".repeat(80) + "b", "id"))
        assertTrue(long.startsWith(DeviceNames.PREFIX))
    }
}
