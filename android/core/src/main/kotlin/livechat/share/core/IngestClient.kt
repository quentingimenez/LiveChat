package livechat.share.core

import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import java.io.IOException
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URI
import java.net.URLEncoder

/** Where to send, and the secret that allows it. */
data class Credentials(
    val apiBaseUrl: String,
    val token: String,
) {
    // The token must never reach a log through string formatting.
    override fun toString(): String = "Credentials(apiBaseUrl=$apiBaseUrl, token=***)"
}

/** The answer of a successful pairing. */
data class Pairing(
    val credentials: Credentials,
    val deviceName: String,
    val authorName: String?,
)

/** The server took the media and works on it. */
data class Accepted(
    val ingestionId: String,
)

sealed interface ApiResult<out T> {
    data class Ok<T>(
        val value: T,
    ) : ApiResult<T>

    data class Err(
        val failure: Failure,
    ) : ApiResult<Nothing>
}

/** State of an accepted media, read on `GET /ingest/ingestions/{id}`. */
sealed interface IngestionState {
    data object Processing : IngestionState

    data object Ready : IngestionState

    data class Failed(
        val failure: Failure,
    ) : IngestionState
}

/** A file to upload. [open] is called once per attempt. */
class FileUpload(
    val filename: String,
    val contentType: String?,
    val length: Long,
    val open: () -> InputStream,
)

fun interface UploadProgress {
    fun onProgress(
        sentBytes: Long,
        totalBytes: Long,
    )
}

/**
 * The ingestion contract of lc-server, as an ingestion client sees it
 * (`apps/lc-server/src/http/ingest/`).
 */
class IngestClient(
    private val connectTimeoutMs: Int = 15_000,
    // The server gives a request 300 s before it answers 504.
    private val readTimeoutMs: Int = 310_000,
) {
    /** `POST /ingest/pair/consume`: trades a pairing code for an ingest token. */
    fun pair(
        server: String,
        code: String,
        deviceName: String,
    ): ApiResult<Pairing> {
        val body =
            buildJsonObject {
                put("code", JsonPrimitive(code))
                put("deviceName", JsonPrimitive(deviceName))
            }.toString()
        val response =
            try {
                val connection = open("$server/ingest/pair/consume", "POST", token = null)
                writeJson(connection, body)
                read(connection)
            } catch (_: IOException) {
                return ApiResult.Err(Failures.network())
            }
        if (response.status != 200) return ApiResult.Err(Failures.pairing(response.status, response.body))
        val json = Json.objectOrNull(response.body)
        val token = Json.string(json, "ingestApiToken") ?: return ApiResult.Err(Failures.unexpectedReply(response.status))
        // The server knows its public address better than the user; keep the typed one if it sends none we accept.
        val apiBaseUrl = PairingInput.server(Json.string(json, "apiBaseUrl")) ?: server
        return ApiResult.Ok(
            Pairing(
                credentials = Credentials(apiBaseUrl, token),
                deviceName = Json.string(json, "deviceName") ?: deviceName,
                authorName = Json.string(json, "authorName"),
            ),
        )
    }

    /** `POST /ingest` with a link. */
    fun sendLink(
        credentials: Credentials,
        url: String,
        saveToBoard: Boolean,
    ): ApiResult<Accepted> {
        val body =
            buildJsonObject {
                put("url", JsonPrimitive(url))
                put("saveToBoard", JsonPrimitive(saveToBoard))
            }.toString()
        val response =
            try {
                val connection = open("${credentials.apiBaseUrl}/ingest", "POST", credentials.token)
                writeJson(connection, body)
                read(connection)
            } catch (_: IOException) {
                return ApiResult.Err(Failures.network())
            }
        return accepted(response)
    }

    /** `POST /ingest/file`: the raw bytes of the file as the body. */
    fun sendFile(
        credentials: Credentials,
        file: FileUpload,
        saveToBoard: Boolean,
        progress: UploadProgress? = null,
    ): ApiResult<Accepted> {
        val query = "filename=${encode(file.filename)}&saveToBoard=$saveToBoard"
        val response =
            try {
                val connection = open("${credentials.apiBaseUrl}/ingest/file?$query", "POST", credentials.token)
                connection.doOutput = true
                connection.setRequestProperty("Content-Type", file.contentType ?: "application/octet-stream")
                if (file.length >= 0) {
                    connection.setFixedLengthStreamingMode(file.length)
                } else {
                    connection.setChunkedStreamingMode(BUFFER_SIZE)
                }
                try {
                    file.open().use { input -> connection.outputStream.use { copy(input, it, file.length, progress) } }
                } catch (_: IOException) {
                    // The server can refuse (413, 401) before the end of the upload: its answer says why.
                }
                read(connection)
            } catch (_: IOException) {
                return ApiResult.Err(Failures.network())
            }
        return accepted(response)
    }

    /** `GET /ingest/ingestions/{id}`. */
    fun status(
        credentials: Credentials,
        ingestionId: String,
    ): ApiResult<IngestionState> {
        val response =
            try {
                read(open("${credentials.apiBaseUrl}/ingest/ingestions/${encode(ingestionId)}", "GET", credentials.token))
            } catch (_: IOException) {
                return ApiResult.Err(Failures.network())
            }
        if (response.status == 404) return ApiResult.Err(Failures.trackingLost())
        if (response.status != 200) return ApiResult.Err(Failures.http(response.status, response.body))
        val json = Json.objectOrNull(response.body)
        return when (Json.string(json, "status")) {
            "processing" -> ApiResult.Ok(IngestionState.Processing)
            "ready" -> ApiResult.Ok(IngestionState.Ready)
            "failed" -> ApiResult.Ok(IngestionState.Failed(Failures.ingestion(Json.child(json, "error"))))
            else -> ApiResult.Err(Failures.unexpectedReply(response.status))
        }
    }

    private fun accepted(response: Response): ApiResult<Accepted> {
        if (response.status >= 400) return ApiResult.Err(Failures.http(response.status, response.body))
        val id = Json.string(Json.objectOrNull(response.body), "ingestionId")
        if (response.status != 202 || id == null) return ApiResult.Err(Failures.unexpectedReply(response.status))
        return ApiResult.Ok(Accepted(id))
    }

    private class Response(
        val status: Int,
        val body: String,
    )

    private fun open(
        url: String,
        method: String,
        token: String?,
    ): HttpURLConnection {
        val connection =
            try {
                URI(url).toURL().openConnection() as HttpURLConnection
            } catch (error: Exception) {
                throw IOException("unusable address", error)
            }
        connection.requestMethod = method
        connection.connectTimeout = connectTimeoutMs
        connection.readTimeout = readTimeoutMs
        // A redirect would carry the token to another host.
        connection.instanceFollowRedirects = false
        connection.setRequestProperty("Accept", "application/json")
        if (token != null) connection.setRequestProperty("Authorization", "Bearer $token")
        return connection
    }

    private fun writeJson(
        connection: HttpURLConnection,
        body: String,
    ) {
        val bytes = body.toByteArray(Charsets.UTF_8)
        connection.doOutput = true
        connection.setRequestProperty("Content-Type", "application/json")
        // Not in streaming mode: with it, the JDK hides the body of a 401 answer,
        // and the body says whether the pairing expired or was revoked.
        connection.outputStream.use { it.write(bytes) }
    }

    private fun read(connection: HttpURLConnection): Response =
        try {
            val status = connection.responseCode
            val stream = if (status >= 400) connection.errorStream else connection.inputStream
            Response(status, stream?.use { readBounded(it, MAX_RESPONSE_BYTES) } ?: "")
        } finally {
            connection.disconnect()
        }

    private fun copy(
        input: InputStream,
        output: java.io.OutputStream,
        total: Long,
        progress: UploadProgress?,
    ) {
        val buffer = ByteArray(BUFFER_SIZE)
        var sent = 0L
        while (true) {
            val read = input.read(buffer)
            if (read == -1) break
            output.write(buffer, 0, read)
            sent += read
            progress?.onProgress(sent, total)
        }
    }

    // Only APIs that exist on Android 8 (API 26): no Charset overloads of URLEncoder.
    private fun encode(value: String): String = URLEncoder.encode(value, "UTF-8").replace("+", "%20")

    companion object {
        private const val BUFFER_SIZE = 64 * 1024
        private const val MAX_RESPONSE_BYTES = 64 * 1024
    }
}

/** At most [maxBytes] of an answer: an error page must not fill the memory. */
fun readBounded(
    stream: InputStream,
    maxBytes: Int,
): String {
    val bytes = ByteArray(maxBytes)
    var size = 0
    while (size < maxBytes) {
        val read = stream.read(bytes, size, maxBytes - size)
        if (read == -1) break
        size += read
    }
    return String(bytes, 0, size, Charsets.UTF_8)
}
