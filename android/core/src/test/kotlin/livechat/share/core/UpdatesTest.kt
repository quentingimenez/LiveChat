package livechat.share.core

import io.kotest.property.Arb
import io.kotest.property.arbitrary.int
import io.kotest.property.arbitrary.string
import io.kotest.property.checkAll
import kotlinx.coroutines.runBlocking
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

// Protects the update notice: it appears only for a strictly newer version,
// and its download link can only point at the releases of this project.
class UpdatesTest {
    private val trusted = "https://github.com/owner/repo/releases/download/"

    @Test
    fun `a version is exactly three numbers`() {
        val parsed = Version.parse(" 1.20.3 ")
        assertEquals(Version(1, 20, 3), parsed)
        assertEquals(listOf(1, 20, 3), listOf(parsed?.major, parsed?.minor, parsed?.patch))
        assertEquals(Version(0, 0, 0), Version.parse("0.0.0"))
        assertEquals(Version(99999, 0, 1), Version.parse("99999.0.1"))
        assertEquals("1.20.3", Version(1, 20, 3).toString())
        for (bad in listOf(null, "", "1.2", "1.2.3.4", "v1.2.3", "1.2.3-rc1", "01.2.3", "1.02.3", "1.2.03", "1.2.x", "100000.0.0", "1..3", "-1.2.3")) {
            assertNull(Version.parse(bad), "must refuse $bad")
        }
    }

    @Test
    fun `versions are ordered number by number`() {
        assertTrue(Version(1, 10, 0) > Version(1, 9, 9))
        assertTrue(Version(2, 0, 0) > Version(1, 99, 99))
        assertTrue(Version(1, 0, 1) > Version(1, 0, 0))
        assertEquals(0, Version(1, 2, 3).compareTo(Version(1, 2, 3)))
        assertTrue(Version(0, 9, 0) < Version(0, 10, 0))
    }

    @Test
    fun `the order of parsed versions follows the numbers`(): Unit =
        runBlocking {
            val n = Arb.int(0..99999)
            checkAll(1_000, n, n, n, n, n, n) { a, b, c, d, e, f ->
                val left = Version.parse("$a.$b.$c")!!
                val right = Version.parse("$d.$e.$f")!!
                val expected = compareValuesBy(Triple(a, b, c), Triple(d, e, f), { it.first }, { it.second }, { it.third })
                assertEquals(Integer.signum(expected), Integer.signum(left.compareTo(right)))
                assertEquals(left, Version.parse(left.toString()))
            }
        }

    @Test
    fun `the manifest of the release is read`() {
        val manifest = UpdateManifest.parse("""{"version":"0.2.0","apkUrl":"${trusted}android-v0.2.0/livechat.apk"}""", trusted)
        assertEquals(Version(0, 2, 0), manifest?.version)
        assertEquals("${trusted}android-v0.2.0/livechat.apk", manifest?.apkUrl)
    }

    @Test
    fun `only a strictly newer version is an update`() {
        val manifest = UpdateManifest(Version(0, 2, 0), "${trusted}x.apk")
        assertTrue(manifest.isNewerThan(Version(0, 1, 9)))
        assertFalse(manifest.isNewerThan(Version(0, 2, 0)))
        assertFalse(manifest.isNewerThan(Version(0, 2, 1)))
    }

    @Test
    fun `a manifest that points elsewhere or is incomplete is ignored`() {
        assertNull(UpdateManifest.parse("""{"version":"0.2.0","apkUrl":"https://evil.example/livechat.apk"}""", trusted))
        assertNull(UpdateManifest.parse("""{"version":"0.2.0","apkUrl":"https://evil.example/?$trusted"}""", trusted))
        assertNull(UpdateManifest.parse("""{"version":"0.2.0","apkUrl":"${trusted}a b.apk"}""", trusted))
        assertNull(UpdateManifest.parse("""{"version":"0.2.0","apkUrl":"${trusted}a\nb.apk"}""", trusted))
        assertNull(UpdateManifest.parse("""{"version":"0.2","apkUrl":"${trusted}x.apk"}""", trusted))
        assertNull(UpdateManifest.parse("""{"apkUrl":"${trusted}x.apk"}""", trusted))
        assertNull(UpdateManifest.parse("""{"version":"0.2.0"}""", trusted))
        assertNull(UpdateManifest.parse("""{"version":20,"apkUrl":"${trusted}x.apk"}""", trusted))
        assertNull(UpdateManifest.parse("<html>", trusted))
        assertNull(UpdateManifest.parse("", trusted))
    }

    @Test
    fun `no downloaded text ever makes the reader fail`(): Unit =
        runBlocking {
            checkAll(2_000, Arb.string(0..200)) { noise ->
                UpdateManifest.parse(noise, trusted)
                UpdateManifest.parse("""{"version":"$noise","apkUrl":"$trusted$noise"}""", trusted)
                Version.parse(noise)
            }
        }
}
