package livechat.share.core

import kotlin.test.AfterTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertIs
import kotlin.test.assertTrue

// Protects what the user is told after the server accepted a media: a failure
// only when the server says so, never because the phone lost patience.
class TrackerTest {
    private val server = FakeServer()
    private val credentials get() = Credentials(server.baseUrl, "t")
    private var clock = 1_000L
    private val sleeps = mutableListOf<Long>()
    private val tracker =
        Tracker(
            IngestClient(connectTimeoutMs = 2_000, readTimeoutMs = 5_000),
            now = { clock },
            sleep = {
                sleeps += it
                clock += it
            },
        )

    @AfterTest
    fun stop() = server.close()

    private fun processing() = server.reply(200, """{"status":"processing"}""")

    @Test
    fun `it asks again until the media is ready`() {
        processing()
        processing()
        server.reply(200, """{"status":"ready","jobId":"j"}""")
        assertEquals(Outcome.Done, tracker.await(credentials, "id"))
        assertEquals(3, server.requests.size)
        assertEquals(listOf(1_500L, 1_500L), sleeps)
        assertEquals("/ingest/ingestions/id", server.requests.first().target)
    }

    @Test
    fun `a failed media stops the wait with its reason`() {
        processing()
        server.reply(200, """{"status":"failed","error":{"code":"media_ingestion_failed","mediaCode":"INVALID_MEDIA"}}""")
        val outcome = assertIs<Outcome.Failed>(tracker.await(credentials, "id"))
        assertEquals("INVALID_MEDIA", outcome.failure.mediaCode)
        assertEquals(2, server.requests.size)
    }

    @Test
    fun `a busy or failing server is asked again`() {
        server.reply(503, """{"error":"ingest_unavailable"}""")
        server.reply(429)
        server.reply(500)
        server.reply(200, """{"status":"ready"}""")
        assertEquals(Outcome.Done, tracker.await(credentials, "id"))
        assertEquals(4, server.requests.size)
    }

    @Test
    fun `an answer that will not change ends the wait`() {
        server.reply(404, """{"error":"ingestion_not_found"}""")
        assertEquals(Failure.Kind.TRACKING_LOST, assertIs<Outcome.Failed>(tracker.await(credentials, "id")).failure.kind)
        server.reply(401, """{"error":"unauthorized"}""")
        assertEquals(Failure.Kind.NOT_PAIRED_ANYMORE, assertIs<Outcome.Failed>(tracker.await(credentials, "id")).failure.kind)
        assertEquals(2, server.requests.size)
    }

    @Test
    fun `the budget ends the wait without calling it a failure`() {
        repeat(10) { processing() }
        val outcome = tracker.await(credentials, "id", budgetMs = 3_000, intervalMs = 1_000)
        assertEquals(Outcome.StillProcessing, outcome)
        // Asked at 0, 1, 2 and 3 s: the last question lands exactly on the deadline.
        assertEquals(4, server.requests.size)
        assertEquals(listOf(1_000L, 1_000L, 1_000L), sleeps)
    }

    @Test
    fun `a budget shorter than one pause still asks once`() {
        processing()
        assertEquals(Outcome.StillProcessing, tracker.await(credentials, "id", budgetMs = 999, intervalMs = 1_000))
        assertEquals(1, server.requests.size)
        assertEquals(emptyList(), sleeps)
    }

    @Test
    fun `without injected clock it really waits between two questions`() {
        val real = Tracker(IngestClient(connectTimeoutMs = 2_000, readTimeoutMs = 5_000))
        repeat(50) { processing() }
        val started = System.nanoTime()
        val outcome = real.await(credentials, "id", budgetMs = 300, intervalMs = 100)
        val elapsedMs = (System.nanoTime() - started) / 1_000_000
        assertEquals(Outcome.StillProcessing, outcome)
        assertTrue(elapsedMs >= 200, "waited only $elapsedMs ms")
        assertTrue(server.requests.size in 2..4, "asked ${server.requests.size} times")
    }

    @Test
    fun `the default pace is the one of the browser extension`() {
        assertEquals(300_000L, Tracker.BUDGET_MS)
        assertEquals(1_500L, Tracker.INTERVAL_MS)
    }
}
