package livechat.share

import android.app.NotificationManager
import android.content.ComponentName
import android.content.Intent
import android.content.pm.PackageManager
import android.view.WindowManager
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.shadows.ShadowToast
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue

// Protects the promise of the share target: it shows no screen, closes by
// itself, and hands the media to the background service.
@RunWith(RobolectricTestRunner::class)
class ShareActivityTest {
    @Before
    fun setUp() {
        useTestCipher()
    }

    private fun share(
        alias: String,
        intent: Intent,
    ): ShareActivity {
        intent.component = ComponentName(app, "livechat.share.$alias")
        return Robolectric.buildActivity(ShareActivity::class.java, intent).create().get()
    }

    private fun text(value: String) = Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, value)

    private fun startedJob(): SendJob? = shadowOf(app).nextStartedService?.let { SendJob.from(it, Outbox(app)) }

    private fun toast(): String? {
        idleMain()
        return ShadowToast.getTextOfLatestToast()
    }

    @Test
    fun `a shared link goes to the service and the activity closes at once`() {
        pairWith("https://live.example")
        val activity = share("SharePlay", text("Regarde https://youtu.be/abc !"))

        assertTrue(activity.isFinishing)
        val job = assertNotNull(startedJob())
        assertEquals("https://youtu.be/abc", job.url)
        assertEquals(ShareTarget.PLAY, job.target)
        assertNull(shadowOf(app).nextStartedService, "one share, one job")
        assertEquals(app.getString(R.string.toast_sending), toast())
    }

    @Test
    fun `the board entry makes a board job`() {
        pairWith("https://live.example")
        share("ShareBoard", text("https://youtu.be/abc"))
        assertEquals(ShareTarget.BOARD, startedJob()?.target)
    }

    @Test
    fun `it never takes the touches of the app below`() {
        pairWith("https://live.example")
        val activity = share("SharePlay", text("https://youtu.be/abc"))
        val flags = activity.window.attributes.flags
        assertTrue(flags and WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE != 0)
        assertTrue(flags and WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE != 0)
    }

    @Test
    fun `an unpaired phone sends nothing and says how to fix it`() {
        val activity = share("SharePlay", text("https://youtu.be/abc"))
        assertTrue(activity.isFinishing)
        assertNull(shadowOf(app).nextStartedService)
        assertEquals(app.getString(R.string.toast_not_paired), toast())
    }

    @Test
    fun `text without a link sends nothing and says why`() {
        pairWith("https://live.example")
        val activity = share("SharePlay", text("pas de lien ici"))
        assertTrue(activity.isFinishing)
        assertNull(shadowOf(app).nextStartedService)
        assertEquals(app.getString(R.string.toast_no_link), toast())
    }

    @Test
    fun `an empty share sends nothing and says so`() {
        pairWith("https://live.example")
        val activity = share("SharePlay", Intent(Intent.ACTION_SEND).setType("image/png"))
        assertTrue(activity.isFinishing)
        assertNull(shadowOf(app).nextStartedService)
        assertEquals(app.getString(R.string.toast_nothing), toast())
    }

    @Test
    fun `shared files are copied then sent one job each and the activity closes`() {
        pairWith("https://live.example")
        val first = sharedFile("a.jpg", byteArrayOf(1, 2), "image/jpeg")
        val second = sharedFile("b.mp4", byteArrayOf(3, 4, 5), "video/mp4")
        val intent = Intent(Intent.ACTION_SEND_MULTIPLE).setType("*/*").putParcelableArrayListExtra(Intent.EXTRA_STREAM, arrayListOf(first, second))

        val activity = share("ShareBoard", intent)
        waitUntil { activity.isFinishing }

        val jobs = listOfNotNull(startedJob(), startedJob())
        assertEquals(listOf("a.jpg", "b.mp4"), jobs.map { it.filename })
        assertEquals(listOf("image/jpeg", "video/mp4"), jobs.map { it.mimeType })
        assertContentEquals(byteArrayOf(1, 2), jobs[0].file!!.readBytes())
        assertContentEquals(byteArrayOf(3, 4, 5), jobs[1].file!!.readBytes())
        assertTrue(jobs.all { it.target == ShareTarget.BOARD })
        assertNull(shadowOf(app).nextStartedService)
    }

    @Test
    fun `a file that cannot be read is said and the others still leave`() {
        pairWith("https://live.example")
        val missing = missingFile()
        val good = sharedFile("ok.png", byteArrayOf(9), "image/png")
        val intent = Intent(Intent.ACTION_SEND_MULTIPLE).setType("image/*").putParcelableArrayListExtra(Intent.EXTRA_STREAM, arrayListOf(missing, good))

        val activity = share("SharePlay", intent)
        waitUntil { activity.isFinishing }

        assertEquals("ok.png", startedJob()?.filename)
        assertNull(shadowOf(app).nextStartedService)
        assertEquals(app.getString(R.string.error_unreadable_file), toast())
    }

    @Test
    fun `a start that android refuses keeps the copy and offers to send it`() {
        pairWith("https://live.example")
        val start = Dependencies.startSend
        var refusals = 0
        Dependencies.startSend = { context, intent ->
            // What Android 12 and later throws once the app is in the background.
            if (refusals++ == 0) throw IllegalStateException("startForegroundService() not allowed") else start(context, intent)
        }
        try {
            val first = sharedFile("big.mp4", byteArrayOf(7, 8), "video/mp4")
            val second = sharedFile("next.png", byteArrayOf(9), "image/png")
            val intent = Intent(Intent.ACTION_SEND_MULTIPLE).setType("*/*").putParcelableArrayListExtra(Intent.EXTRA_STREAM, arrayListOf(first, second))

            val activity = share("SharePlay", intent)
            waitUntil { activity.isFinishing }

            assertEquals("next.png", startedJob()?.filename, "the other file still leaves")
            assertNull(shadowOf(app).nextStartedService)
            val notification = shadowOf(app.getSystemService(NotificationManager::class.java)).allNotifications.single()
            assertEquals(app.getString(R.string.error_send_not_started), shadowOf(notification).contentText.toString())
            val retry = shadowOf(notification.actions.single().actionIntent)
            assertTrue(retry.isForegroundService, "a tap may start the service where the activity could not")
            val job = assertNotNull(SendJob.from(retry.savedIntent, Outbox(app)), "the retry carries a job the service accepts")
            assertEquals("big.mp4", job.filename)
            assertContentEquals(byteArrayOf(7, 8), job.file!!.readBytes())
        } finally {
            Dependencies.startSend = start
        }
    }

    @Test
    fun `the share sheet offers two entries for a link and for media and none for other files`() {
        fun entries(intent: Intent): List<String> =
            app.packageManager
                .queryIntentActivities(intent, PackageManager.MATCH_DEFAULT_ONLY)
                .map { it.activityInfo.name.substringAfterLast('.') }
                .sorted()

        val both = listOf("ShareBoard", "SharePlay")
        assertEquals(both, entries(Intent(Intent.ACTION_SEND).setType("text/plain")))
        assertEquals(both, entries(Intent(Intent.ACTION_SEND).setType("video/mp4")))
        assertEquals(both, entries(Intent(Intent.ACTION_SEND).setType("image/jpeg")))
        assertEquals(both, entries(Intent(Intent.ACTION_SEND).setType("audio/mpeg")))
        assertEquals(both, entries(Intent(Intent.ACTION_SEND_MULTIPLE).setType("image/*")))
        assertEquals(emptyList(), entries(Intent(Intent.ACTION_SEND).setType("application/pdf")))
        assertEquals(emptyList(), entries(Intent(Intent.ACTION_SEND_MULTIPLE).setType("text/plain")))
    }
}
