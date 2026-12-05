package livechat.share.core

import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

// Protects the reason shown in the failure notification: each stable code of
// lc-server leads to its own sentence, and the server's text is never shown.
class FailuresTest {
    private fun body(
        error: String,
        code: String? = null,
    ): String = """{"error":"$error","message":"TEXTE SERVEUR"${if (code != null) ""","code":"$code"""" else ""}}"""

    @Test
    fun `each server answer has its kind`() {
        assertEquals(Failure.Kind.INVALID_REQUEST, Failures.http(400, body("invalid_payload")).kind)
        assertEquals(Failure.Kind.NOT_PAIRED_ANYMORE, Failures.http(401, body("unauthorized")).kind)
        assertEquals(Failure.Kind.NOT_PAIRED_ANYMORE, Failures.http(401, body("ingest_token_expired")).kind)
        assertEquals(Failure.Kind.FORBIDDEN, Failures.http(403, body("forbidden_role")).kind)
        assertEquals(Failure.Kind.FORBIDDEN, Failures.http(403, body("guild_mismatch")).kind)
        assertEquals(Failure.Kind.TOO_LARGE, Failures.http(413, body("payload_too_large")).kind)
        assertEquals(Failure.Kind.MEDIA, Failures.http(422, body("media_ingestion_failed", "DRM_PROTECTED")).kind)
        assertEquals(Failure.Kind.BUSY, Failures.http(429, body("too_many_ingestions")).kind)
        assertEquals(Failure.Kind.SERVER, Failures.http(500, body("internal_error")).kind)
        assertEquals(Failure.Kind.DISABLED, Failures.http(503, body("ingest_api_disabled")).kind)
        assertEquals(Failure.Kind.UNAVAILABLE, Failures.http(503, body("ingest_unavailable")).kind)
        assertEquals(Failure.Kind.UNAVAILABLE, Failures.http(504, body("ingest_timeout")).kind)
        assertEquals(Failure.Kind.UNEXPECTED, Failures.http(418, "").kind)
    }

    @Test
    fun `the status alone is enough when a proxy answers without json`() {
        assertEquals(Failure.Kind.INVALID_REQUEST, Failures.http(400, "<html>").kind)
        assertEquals(Failure.Kind.NOT_PAIRED_ANYMORE, Failures.http(401, "").kind)
        assertEquals(Failure.Kind.FORBIDDEN, Failures.http(403, "nope").kind)
        assertEquals(Failure.Kind.TOO_LARGE, Failures.http(413, "<html>Request Entity Too Large</html>").kind)
        assertEquals(Failure.Kind.MEDIA, Failures.http(422, "").kind)
        assertEquals(Failure.Kind.UNAVAILABLE, Failures.http(503, "").kind)
        assertEquals(Failure.Kind.UNAVAILABLE, Failures.http(504, "").kind)
        assertEquals(Failure.Kind.SERVER, Failures.http(502, "Bad Gateway").kind)
        assertEquals(Failure.Kind.UNEXPECTED, Failures.http(499, "").kind)
        assertEquals(Failure.Kind.SERVER, Failures.http(500, "").kind)
    }

    @Test
    fun `the code alone is enough when the status is unusual`() {
        assertEquals(Failure.Kind.INVALID_REQUEST, Failures.http(409, body("invalid_payload")).kind)
        assertEquals(Failure.Kind.NOT_PAIRED_ANYMORE, Failures.http(409, body("unauthorized")).kind)
        assertEquals(Failure.Kind.NOT_PAIRED_ANYMORE, Failures.http(409, body("ingest_token_expired")).kind)
        assertEquals(Failure.Kind.TOO_LARGE, Failures.http(409, body("payload_too_large")).kind)
        assertEquals(Failure.Kind.MEDIA, Failures.http(409, body("media_ingestion_failed")).kind)
        assertEquals(Failure.Kind.FORBIDDEN, Failures.http(409, body("forbidden_role")).kind)
        assertEquals(Failure.Kind.DISABLED, Failures.http(409, body("ingest_api_disabled")).kind)
        assertEquals(Failure.Kind.UNAVAILABLE, Failures.http(409, body("ingest_unavailable")).kind)
        assertEquals(Failure.Kind.UNAVAILABLE, Failures.http(409, body("ingest_timeout")).kind)
    }

    @Test
    fun `an expired pairing and a revoked one are told apart`() {
        val expired = Failures.http(401, body("ingest_token_expired"))
        val revoked = Failures.http(401, body("unauthorized"))
        assertTrue("expiré" in expired.message)
        assertTrue("plus autorisé" in revoked.message)
    }

    @Test
    fun `a role without the right to send is named`() {
        assertTrue("rôle" in Failures.http(403, body("forbidden_role")).message)
        assertFalse("rôle" in Failures.http(403, body("forbidden")).message)
    }

    @Test
    fun `the media code picks the sentence and is kept`() {
        val failure = Failures.http(422, body("media_ingestion_failed", "PRIVATE_OR_AUTH_REQUIRED"))
        assertEquals("Ce média est privé ou demande une connexion.", failure.message)
        assertEquals("PRIVATE_OR_AUTH_REQUIRED", failure.mediaCode)
        assertEquals(422, failure.status)
        val unknown = Failures.http(422, body("media_ingestion_failed", "SOMETHING_NEW"))
        assertEquals(Failures.DEFAULT_MEDIA_MESSAGE, unknown.message)
        assertEquals("SOMETHING_NEW", unknown.mediaCode)
    }

    @Test
    fun `every media code of the server has its own sentence`() {
        val codes =
            listOf(
                "UNSUPPORTED_SOURCE",
                "PRIVATE_OR_AUTH_REQUIRED",
                "DRM_PROTECTED",
                "MEDIA_NOT_FOUND",
                "BOARD_STORAGE_LIMIT_REACHED",
                "CACHE_STORAGE_LIMIT_REACHED",
                "VIDEO_TOO_LONG",
                "FILE_TOO_LARGE",
                "INVALID_MEDIA",
                "TRANSCODE_FAILED",
                "DOWNLOAD_TIMEOUT",
                "DOWNLOAD_FAILED",
                "LIVE_OFFLINE",
            )
        val messages = codes.map { Failures.http(422, body("media_ingestion_failed", it)).message }
        assertEquals(codes.size, messages.toSet().size)
        assertFalse(Failures.DEFAULT_MEDIA_MESSAGE in messages)
    }

    @Test
    fun `the text written by the server is never shown`() {
        val statuses = listOf(400, 401, 403, 404, 413, 418, 422, 429, 500, 503, 504)
        val errors = listOf("invalid_payload", "unauthorized", "media_ingestion_failed", "ingest_api_disabled", "x")
        for (status in statuses) {
            for (error in errors) {
                assertFalse("TEXTE SERVEUR" in Failures.http(status, body(error)).message)
                assertFalse("TEXTE SERVEUR" in Failures.pairing(status, body(error)).message)
            }
        }
    }

    @Test
    fun `only what a later try can fix is retryable`() {
        assertTrue(Failures.network().retryable)
        assertTrue(Failures.http(503, "").retryable)
        assertTrue(Failures.http(429, "").retryable)
        assertTrue(Failures.http(500, "").retryable)
        assertFalse(Failures.http(401, "").retryable)
        assertFalse(Failures.http(422, "").retryable)
        assertFalse(Failures.http(413, "").retryable)
        assertFalse(Failures.http(400, "").retryable)
        assertFalse(Failures.http(403, "").retryable)
        assertFalse(Failures.http(503, body("ingest_api_disabled")).retryable)
        assertFalse(Failures.trackingLost().retryable)
        assertFalse(Failures.unexpectedReply(200).retryable)
    }

    @Test
    fun `a revoked or expired pairing asks for a new one`() {
        assertTrue(Failures.http(401, "").needsPairing)
        assertTrue(Failures.http(503, body("ingest_api_disabled")).needsPairing)
        assertFalse(Failures.http(503, "").needsPairing)
        assertFalse(Failures.http(403, "").needsPairing)
        assertFalse(Failures.network().needsPairing)
    }

    @Test
    fun `pairing errors have their own sentences`() {
        val expired = Failures.pairing(404, body("pairing_code_invalid_or_expired"))
        assertEquals(Failure.Kind.PAIRING, expired.kind)
        assertTrue("expiré" in expired.message)
        assertTrue("banni" in Failures.pairing(403, body("member_banned")).message)
        assertTrue("ne permet pas" in Failures.pairing(403, body("pairing_code_scope_mismatch")).message)
        val wrongServer = Failures.pairing(404, "<html>Not Found</html>")
        assertEquals(Failure.Kind.PAIRING, wrongServer.kind)
        assertTrue("adresse" in wrongServer.message)
        assertEquals(Failure.Kind.BUSY, Failures.pairing(429, body("too_many_requests")).kind)
        assertTrue("minutes" in Failures.pairing(429, "").message)
        assertEquals(Failure.Kind.UNAVAILABLE, Failures.pairing(503, "").kind)
        assertEquals(Failure.Kind.INVALID_REQUEST, Failures.pairing(400, body("invalid_payload")).kind)
    }

    @Test
    fun `a failed ingestion is explained from its codes`() {
        fun error(
            code: String,
            mediaCode: String? = null,
        ) = JsonObject(
            buildMap {
                put("code", JsonPrimitive(code))
                put("message", JsonPrimitive("TEXTE SERVEUR"))
                if (mediaCode != null) put("mediaCode", JsonPrimitive(mediaCode))
            },
        )
        val media = Failures.ingestion(error("media_ingestion_failed", "MEDIA_NOT_FOUND"))
        assertEquals(Failure.Kind.MEDIA, media.kind)
        assertEquals("Média introuvable à cette adresse.", media.message)
        assertEquals("MEDIA_NOT_FOUND", media.mediaCode)
        assertEquals(Failures.DEFAULT_MEDIA_MESSAGE, Failures.ingestion(error("media_ingestion_failed")).message)
        assertEquals(Failure.Kind.UNAVAILABLE, Failures.ingestion(error("ingest_unavailable")).kind)
        assertEquals(Failure.Kind.SERVER, Failures.ingestion(error("internal_error")).kind)
        assertEquals(Failure.Kind.SERVER, Failures.ingestion(null).kind)
        assertFalse("TEXTE SERVEUR" in Failures.ingestion(error("internal_error")).message)
    }

    @Test
    fun `json fields of the wrong type are not read as codes`() {
        assertEquals(Failure.Kind.UNEXPECTED, Failures.http(409, """{"error":401}""").kind)
        assertEquals(Failure.Kind.UNEXPECTED, Failures.http(409, """{"error":true}""").kind)
        assertEquals(Failure.Kind.UNEXPECTED, Failures.http(409, """["unauthorized"]""").kind)
        assertEquals(Failure.Kind.UNEXPECTED, Failures.http(409, """{"error":{"unauthorized":1}}""").kind)
        assertEquals(Failure.Kind.NOT_PAIRED_ANYMORE, Failures.http(409, """{"error":" unauthorized "}""").kind)
    }
}
