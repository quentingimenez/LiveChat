package livechat.share.core

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import java.io.ByteArrayInputStream
import java.io.IOException
import java.io.InputStream
import java.net.ServerSocket
import kotlin.test.AfterTest
import kotlin.test.Test
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertNull
import kotlin.test.assertTrue

// Protects the wire contract with lc-server (apps/lc-server/src/http/ingest/):
// routes, headers, bodies, and how each answer is read. The requests are real
// HTTP requests against a local server; nothing of the client is replaced.
class IngestClientTest {
    private val server = FakeServer()
    private val client = IngestClient(connectTimeoutMs = 2_000, readTimeoutMs = 5_000)
    private val credentials get() = Credentials(server.baseUrl, "tok-123")

    @AfterTest
    fun stop() = server.close()

    private fun json(text: String): JsonObject = Json.parseToJsonElement(text) as JsonObject

    private fun upload(
        bytes: ByteArray,
        name: String = "clip.mp4",
        type: String? = "video/mp4",
        length: Long = bytes.size.toLong(),
    ) = FileUpload(name, type, length) { ByteArrayInputStream(bytes) }

    // --- pairing ---

    @Test
    fun `pairing posts the code and the device name without any token`() {
        server.reply(200, """{"apiBaseUrl":"https://public.example","ingestApiToken":"secret","deviceName":"Android - Pixel - x","authorName":"Zoé"}""")

        val result = client.pair(server.baseUrl, "ABCD2345", "Android - Pixel - x")

        val request = server.requests.single()
        assertEquals("POST", request.method)
        assertEquals("/ingest/pair/consume", request.target)
        assertEquals("application/json", request.headers["content-type"])
        assertNull(request.headers["authorization"])
        assertEquals(
            mapOf("code" to JsonPrimitive("ABCD2345"), "deviceName" to JsonPrimitive("Android - Pixel - x")),
            json(request.text).toMap(),
        )
        val pairing = assertIs<ApiResult.Ok<Pairing>>(result).value
        assertEquals(Credentials("https://public.example", "secret"), pairing.credentials)
        assertEquals("Android - Pixel - x", pairing.deviceName)
        assertEquals("Zoé", pairing.authorName)
    }

    @Test
    fun `the typed address is kept when the server sends none the phone accepts`() {
        server.reply(200, """{"apiBaseUrl":"http://insecure.example","ingestApiToken":"secret"}""")
        val pairing = assertIs<ApiResult.Ok<Pairing>>(client.pair(server.baseUrl, "A", "n")).value
        assertEquals(server.baseUrl, pairing.credentials.apiBaseUrl)
        assertEquals("n", pairing.deviceName)
        assertNull(pairing.authorName)
    }

    @Test
    fun `a refused code is a pairing failure`() {
        server.reply(404, """{"error":"pairing_code_invalid_or_expired","message":"x"}""")
        val failure = assertIs<ApiResult.Err>(client.pair(server.baseUrl, "A", "n")).failure
        assertEquals(Failure.Kind.PAIRING, failure.kind)
        assertEquals(404, failure.status)
    }

    @Test
    fun `a pairing answer without token is not a success`() {
        server.reply(200, """{"apiBaseUrl":"https://public.example"}""")
        assertEquals(Failure.Kind.UNEXPECTED, assertIs<ApiResult.Err>(client.pair(server.baseUrl, "A", "n")).failure.kind)
        server.reply(201, """{"ingestApiToken":"secret"}""")
        assertEquals(Failure.Kind.UNEXPECTED, assertIs<ApiResult.Err>(client.pair(server.baseUrl, "A", "n")).failure.kind)
    }

    // --- link ---

    @Test
    fun `a link is posted as json with the bearer token`() {
        server.reply(202, """{"accepted":true,"ingestionId":"7b0c","guildId":"g"}""")

        val result = client.sendLink(credentials, "https://youtu.be/x?a=1&b=é", saveToBoard = false)

        val request = server.requests.single()
        assertEquals("POST", request.method)
        assertEquals("/ingest", request.target)
        assertEquals("Bearer tok-123", request.headers["authorization"])
        assertEquals("application/json", request.headers["content-type"])
        assertEquals("application/json", request.headers["accept"])
        assertEquals(
            mapOf("url" to JsonPrimitive("https://youtu.be/x?a=1&b=é"), "saveToBoard" to JsonPrimitive(false)),
            json(request.text).toMap(),
        )
        assertEquals("7b0c", assertIs<ApiResult.Ok<Accepted>>(result).value.ingestionId)
    }

    @Test
    fun `add to board is said in the body`() {
        server.reply(202, """{"ingestionId":"1"}""")
        client.sendLink(credentials, "https://a.example", saveToBoard = true)
        assertEquals(JsonPrimitive(true), json(server.requests.single().text)["saveToBoard"])
    }

    @Test
    fun `an error answer becomes its failure`() {
        server.reply(401, """{"error":"ingest_token_expired","message":"x"}""")
        val failure = assertIs<ApiResult.Err>(client.sendLink(credentials, "https://a.example", false)).failure
        assertEquals(Failure.Kind.NOT_PAIRED_ANYMORE, failure.kind)
        assertEquals(401, failure.status)
        assertTrue("expiré" in failure.message)
    }

    @Test
    fun `only a 202 with an ingestion id is an accepted media`() {
        server.reply(202, """{"accepted":true}""")
        assertEquals(Failure.Kind.UNEXPECTED, assertIs<ApiResult.Err>(client.sendLink(credentials, "https://a.example", false)).failure.kind)
        server.reply(200, """{"ingestionId":"1"}""")
        assertEquals(Failure.Kind.UNEXPECTED, assertIs<ApiResult.Err>(client.sendLink(credentials, "https://a.example", false)).failure.kind)
        server.reply(201, """{"accepted":true,"jobId":"j","hasMedia":false}""")
        assertEquals(Failure.Kind.UNEXPECTED, assertIs<ApiResult.Err>(client.sendLink(credentials, "https://a.example", false)).failure.kind)
    }

    @Test
    fun `answers below 400 are never read as server errors and 400 is`() {
        server.reply(399, """{"error":"unauthorized","ingestionId":"1"}""")
        val below = assertIs<ApiResult.Err>(client.sendLink(credentials, "https://a.example", false)).failure
        assertEquals(Failures.UNEXPECTED_REPLY_MESSAGE, below.message)
        assertEquals(399, below.status)
        server.reply(400, """{"error":"invalid_payload","message":"x"}""")
        val at = assertIs<ApiResult.Err>(client.sendLink(credentials, "https://a.example", false)).failure
        assertEquals(Failure.Kind.INVALID_REQUEST, at.kind)
        assertEquals(400, at.status)
    }

    @Test
    fun `a server that does not answer in time is a network failure`() {
        val impatient = IngestClient(connectTimeoutMs = 2_000, readTimeoutMs = 200)
        server.reply(202, """{"ingestionId":"late"}""", delayMs = 1_500)
        val started = System.nanoTime()
        val result = impatient.sendLink(credentials, "https://a.example", false)
        val elapsedMs = (System.nanoTime() - started) / 1_000_000
        assertEquals(Failure.Kind.NETWORK, assertIs<ApiResult.Err>(result).failure.kind)
        assertTrue(elapsedMs < 1_400, "gave up after $elapsedMs ms")
    }

    @Test
    fun `a token that is not a string is not a pairing`() {
        server.reply(200, """{"ingestApiToken":12345}""")
        assertEquals(Failure.Kind.UNEXPECTED, assertIs<ApiResult.Err>(client.pair(server.baseUrl, "A", "n")).failure.kind)
        server.reply(200, """{"ingestApiToken":"  "}""")
        assertEquals(Failure.Kind.UNEXPECTED, assertIs<ApiResult.Err>(client.pair(server.baseUrl, "A", "n")).failure.kind)
    }

    @Test
    fun `an empty file is sent with a zero length not in chunks`() {
        server.reply(202, """{"ingestionId":"f0"}""")
        client.sendFile(credentials, upload(ByteArray(0)), saveToBoard = false)
        val request = server.requests.single()
        assertEquals("0", request.headers["content-length"])
        assertNull(request.headers["transfer-encoding"])
    }

    @Test
    fun `an answer is read up to its bound whatever the pace of the stream`() {
        val text = "abcdefghij".repeat(10)
        val slow =
            object : InputStream() {
                private val source = ByteArrayInputStream(text.toByteArray())

                override fun read(): Int = source.read()

                override fun read(
                    buffer: ByteArray,
                    offset: Int,
                    length: Int,
                ): Int {
                    java.util.Objects.checkFromIndexSize(offset, length, buffer.size)
                    return source.read(buffer, offset, minOf(length, 3))
                }
            }
        assertEquals(text.take(25), readBounded(slow, 25))
        assertEquals(text, readBounded(ByteArrayInputStream(text.toByteArray()), 100))
        assertEquals(text, readBounded(ByteArrayInputStream(text.toByteArray()), 101))
        assertEquals(text.take(99), readBounded(ByteArrayInputStream(text.toByteArray()), 99))
        assertEquals("", readBounded(ByteArrayInputStream(ByteArray(0)), 10))
    }

    @Test
    fun `a redirect is never followed with the token`() {
        FakeServer().use { other ->
            other.reply(202, """{"ingestionId":"stolen"}""")
            server.reply(307, "", mapOf("Location" to "${other.baseUrl}/ingest"))
            val result = client.sendLink(credentials, "https://a.example", false)
            assertIs<ApiResult.Err>(result)
            assertTrue(other.requests.isEmpty(), "the token must not reach another host")
        }
    }

    @Test
    fun `an unreachable server is a network failure`() {
        val freePort = ServerSocket(0, 1, java.net.InetAddress.getLoopbackAddress()).use { it.localPort }
        val nowhere = Credentials("http://127.0.0.1:$freePort", "t")
        assertEquals(Failure.Kind.NETWORK, assertIs<ApiResult.Err>(client.sendLink(nowhere, "https://a.example", false)).failure.kind)
        assertEquals(Failure.Kind.NETWORK, assertIs<ApiResult.Err>(client.pair(nowhere.apiBaseUrl, "A", "n")).failure.kind)
        assertEquals(Failure.Kind.NETWORK, assertIs<ApiResult.Err>(client.status(nowhere, "1")).failure.kind)
        assertEquals(Failure.Kind.NETWORK, assertIs<ApiResult.Err>(client.sendFile(nowhere, upload(byteArrayOf(1)), false)).failure.kind)
    }

    @Test
    fun `an address that is not one is a network failure not a crash`() {
        val broken = Credentials("pas une adresse", "t")
        assertEquals(Failure.Kind.NETWORK, assertIs<ApiResult.Err>(client.sendLink(broken, "https://a.example", false)).failure.kind)
    }

    @Test
    fun `a huge error page is read up to a bound`() {
        server.reply(502, "x".repeat(300_000))
        assertEquals(Failure.Kind.SERVER, assertIs<ApiResult.Err>(client.sendLink(credentials, "https://a.example", false)).failure.kind)
    }

    // --- file ---

    @Test
    fun `a file is posted as raw bytes with its name in the query`() {
        server.reply(202, """{"accepted":true,"ingestionId":"f1"}""")
        val bytes = ByteArray(200_000) { (it % 251).toByte() }
        val progress = mutableListOf<Pair<Long, Long>>()

        val result = client.sendFile(credentials, upload(bytes, name = "été 1&2.mp4"), saveToBoard = false) { sent, total -> progress += sent to total }

        val request = server.requests.single()
        assertEquals("POST", request.method)
        assertEquals("/ingest/file?filename=%C3%A9t%C3%A9%201%262.mp4&saveToBoard=false", request.target)
        assertEquals("Bearer tok-123", request.headers["authorization"])
        assertEquals("video/mp4", request.headers["content-type"])
        assertEquals("200000", request.headers["content-length"])
        assertContentEquals(bytes, request.body)
        assertEquals(Accepted("f1"), assertIs<ApiResult.Ok<Accepted>>(result).value)
        assertEquals(200_000L to 200_000L, progress.last())
        assertTrue(progress.size > 1, "progress is reported while sending")
        assertEquals(progress.map { it.first }.sorted(), progress.map { it.first })
    }

    @Test
    fun `add to board is said in the query of a file`() {
        server.reply(202, """{"ingestionId":"f1"}""")
        client.sendFile(credentials, upload(byteArrayOf(1, 2, 3)), saveToBoard = true)
        assertTrue(
            server.requests
                .single()
                .target
                .endsWith("&saveToBoard=true"),
        )
    }

    @Test
    fun `a file of unknown type or size is still sent whole`() {
        server.reply(202, """{"ingestionId":"f1"}""")
        val bytes = ByteArray(70_000) { 7 }
        client.sendFile(credentials, upload(bytes, type = null, length = -1), saveToBoard = false)
        val request = server.requests.single()
        assertEquals("application/octet-stream", request.headers["content-type"])
        assertEquals("chunked", request.headers["transfer-encoding"])
        assertContentEquals(bytes, request.body)
    }

    @Test
    fun `a refused file gives the reason of the server`() {
        server.reply(413, """{"error":"payload_too_large","message":"x","maxBytes":10}""")
        val failure = assertIs<ApiResult.Err>(client.sendFile(credentials, upload(ByteArray(20)), false)).failure
        assertEquals(Failure.Kind.TOO_LARGE, failure.kind)
    }

    @Test
    fun `a file that cannot be read is a failure not a crash`() {
        val unreadable = FileUpload("a.mp4", "video/mp4", 10) { throw IOException("gone") }
        assertIs<ApiResult.Err>(client.sendFile(credentials, unreadable, false))
        val shorter =
            FileUpload("a.mp4", "video/mp4", 10) {
                object : InputStream() {
                    override fun read(): Int = -1
                }
            }
        assertIs<ApiResult.Err>(client.sendFile(credentials, shorter, false))
    }

    // --- status ---

    @Test
    fun `the status is asked with the token on the ingestion route`() {
        server.reply(200, """{"ingestionId":"a b","status":"processing"}""")
        val result = client.status(credentials, "a b")
        val request = server.requests.single()
        assertEquals("GET", request.method)
        assertEquals("/ingest/ingestions/a%20b", request.target)
        assertEquals("Bearer tok-123", request.headers["authorization"])
        assertEquals(IngestionState.Processing, assertIs<ApiResult.Ok<IngestionState>>(result).value)
    }

    @Test
    fun `ready and failed are read`() {
        server.reply(200, """{"status":"ready","created":false,"jobId":"j"}""")
        assertEquals(IngestionState.Ready, assertIs<ApiResult.Ok<IngestionState>>(client.status(credentials, "1")).value)
        server.reply(200, """{"status":"failed","error":{"code":"media_ingestion_failed","mediaCode":"DRM_PROTECTED","message":"x"}}""")
        val failed = assertIs<IngestionState.Failed>(assertIs<ApiResult.Ok<IngestionState>>(client.status(credentials, "1")).value)
        assertEquals(Failure.Kind.MEDIA, failed.failure.kind)
        assertEquals("DRM_PROTECTED", failed.failure.mediaCode)
    }

    @Test
    fun `a forgotten ingestion and a strange answer are told apart`() {
        server.reply(404, """{"error":"ingestion_not_found"}""")
        assertEquals(Failure.Kind.TRACKING_LOST, assertIs<ApiResult.Err>(client.status(credentials, "1")).failure.kind)
        server.reply(200, """{"status":"paused"}""")
        assertEquals(Failure.Kind.UNEXPECTED, assertIs<ApiResult.Err>(client.status(credentials, "1")).failure.kind)
        server.reply(401, """{"error":"unauthorized"}""")
        assertEquals(Failure.Kind.NOT_PAIRED_ANYMORE, assertIs<ApiResult.Err>(client.status(credentials, "1")).failure.kind)
        server.reply(204)
        assertEquals(Failure.Kind.UNEXPECTED, assertIs<ApiResult.Err>(client.status(credentials, "1")).failure.kind)
    }

    @Test
    fun `the token is not printed with the credentials`() {
        assertFalse("tok-123" in credentials.toString())
        assertTrue(server.baseUrl in credentials.toString())
    }
}
