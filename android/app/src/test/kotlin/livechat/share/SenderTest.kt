package livechat.share

import livechat.share.core.Failure
import livechat.share.core.FakeServer
import livechat.share.core.IngestClient
import livechat.share.core.Tracker
import org.junit.After
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import java.io.File
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

// Protects one send from start to end against a local server: what is
// requested, what the user is told, and when the private copy is deleted.
@RunWith(RobolectricTestRunner::class)
class SenderTest {
    private val server = FakeServer()
    private val events = mutableListOf<String>()
    private var failure: Failure? = null
    private lateinit var outbox: Outbox
    private lateinit var sender: Sender

    private val feedback =
        object : SendFeedback {
            override fun progress(
                job: SendJob,
                sentBytes: Long,
                totalBytes: Long,
            ) {
                if (sentBytes == totalBytes) events += "progress:$sentBytes"
            }

            override fun accepted(job: SendJob) {
                events += "accepted"
            }

            override fun tracking(job: SendJob) {
                events += "tracking"
            }

            override fun failed(
                job: SendJob,
                failure: Failure,
            ) {
                events += "failed"
                this@SenderTest.failure = failure
            }
        }

    @Before
    fun setUp() {
        useTestCipher()
        pairWith(server.baseUrl)
        outbox = Outbox(app)
        val client = IngestClient(connectTimeoutMs = 2_000, readTimeoutMs = 5_000)
        sender = Sender(PairingStore(app), outbox, feedback, "PAS APPAIRÉ", client, Tracker(client, sleep = {}))
    }

    @After
    fun tearDown() = server.close()

    private fun fileJob(target: ShareTarget = ShareTarget.PLAY): SendJob = SendJob.file(outbox.copy(sharedFile("clip.mp4", byteArrayOf(1, 2, 3, 4), "video/mp4"), null), target)

    @Test
    fun `a link is sent then followed until the server is done`() {
        server.reply(202, """{"ingestionId":"i1"}""")
        server.reply(200, """{"status":"processing"}""")
        server.reply(200, """{"status":"ready"}""")

        sender.run(SendJob.link("https://youtu.be/x", ShareTarget.PLAY))

        assertEquals(listOf("/ingest", "/ingest/ingestions/i1", "/ingest/ingestions/i1"), server.requests.map { it.target })
        assertEquals("Bearer tok-123", server.requests.first().headers["authorization"])
        assertTrue(""""url":"https://youtu.be/x"""" in server.requests.first().text)
        assertTrue(""""saveToBoard":false""" in server.requests.first().text)
        assertEquals(listOf("accepted", "tracking"), events)
        assertNull(failure)
    }

    @Test
    fun `the board entry asks the server to save`() {
        server.reply(202, """{"ingestionId":"i1"}""")
        server.reply(200, """{"status":"ready"}""")
        sender.run(SendJob.link("https://youtu.be/x", ShareTarget.BOARD))
        assertTrue(""""saveToBoard":true""" in server.requests.first().text)
    }

    @Test
    fun `a file is uploaded from its private copy which is deleted once done`() {
        val job = fileJob(ShareTarget.BOARD)
        server.reply(202, """{"ingestionId":"f1"}""")
        server.reply(200, """{"status":"ready"}""")

        sender.run(job)

        val upload = server.requests.first()
        assertEquals("/ingest/file?filename=clip.mp4&saveToBoard=true", upload.target)
        assertEquals("video/mp4", upload.headers["content-type"])
        assertContentEquals(byteArrayOf(1, 2, 3, 4), upload.body)
        assertEquals(listOf("progress:4", "accepted", "tracking"), events)
        assertFalse(job.file!!.exists(), "the copy must not stay on the phone")
    }

    @Test
    fun `a refused media is reported and its copy deleted`() {
        val job = fileJob()
        server.reply(422, """{"error":"media_ingestion_failed","code":"INVALID_MEDIA"}""")

        sender.run(job)

        assertEquals("failed", events.last())
        assertEquals(Failure.Kind.MEDIA, failure?.kind)
        assertFalse(job.file!!.exists())
        assertEquals(1, server.requests.size)
    }

    @Test
    fun `a failure a retry can fix keeps the copy`() {
        val job = fileJob()
        server.reply(503, """{"error":"ingest_unavailable"}""")

        sender.run(job)

        assertEquals(Failure.Kind.UNAVAILABLE, failure?.kind)
        assertTrue(job.file!!.isFile, "retry needs the copy")

        events.clear()
        server.reply(202, """{"ingestionId":"f2"}""")
        server.reply(200, """{"status":"ready"}""")
        sender.run(job)
        assertEquals(listOf("progress:4", "accepted", "tracking"), events)
        assertFalse(job.file.exists())
    }

    @Test
    fun `a media that fails on the server after it was accepted is reported`() {
        val job = fileJob()
        server.reply(202, """{"ingestionId":"f1"}""")
        server.reply(200, """{"status":"failed","error":{"code":"media_ingestion_failed","mediaCode":"TRANSCODE_FAILED"}}""")

        sender.run(job)

        assertEquals(listOf("progress:4", "accepted", "tracking", "failed"), events)
        assertEquals("TRANSCODE_FAILED", failure?.mediaCode)
        assertFalse(job.file!!.exists())
    }

    @Test
    fun `an unpaired phone sends nothing and says so`() {
        PairingStore(app).clear()
        val job = fileJob()

        sender.run(job)

        assertTrue(server.requests.isEmpty())
        assertEquals(listOf("failed"), events)
        assertEquals("PAS APPAIRÉ", failure?.message)
        assertTrue(failure!!.needsPairing)
        assertFalse(job.file!!.exists())
    }

    @Test
    fun `a job read back from its intent is the same job`() {
        val job = fileJob(ShareTarget.BOARD)
        assertEquals(job, SendJob.from(job.toIntent(app), outbox))
        val link = SendJob.link("https://a.example/x", ShareTarget.PLAY)
        assertEquals(link, SendJob.from(link.toIntent(app), outbox))
        assertFalse(job.toIntent(app).data == link.toIntent(app).data, "two retries must not replace each other")
    }

    @Test
    fun `a job that points outside the outbox is refused`() {
        val secret = File(app.filesDir, "secret").apply { writeText("x") }
        val forged = SendJob("id", ShareTarget.PLAY, file = secret, filename = "secret.txt")
        assertNull(SendJob.from(forged.toIntent(app), outbox))

        val job = fileJob()
        assertNull(SendJob.from(job.copy(filename = null).toIntent(app), outbox))
        assertNull(SendJob.from(job.copy(url = "https://a.example").toIntent(app), outbox))
        assertNull(SendJob.from(job.toIntent(app).putExtra("livechat.share.TARGET", "NOPE"), outbox))
        assertNull(SendJob.from(job.toIntent(app).apply { removeExtra("livechat.share.ID") }, outbox))
        assertNull(SendJob.from(SendJob("id", ShareTarget.PLAY).toIntent(app), outbox))
        job.file!!.delete()
        assertNull(SendJob.from(job.toIntent(app), outbox), "a copy that is gone cannot be sent")
    }
}
