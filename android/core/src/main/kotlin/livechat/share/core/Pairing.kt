package livechat.share.core

import java.net.URI
import java.net.URISyntaxException
import java.net.URLDecoder
import java.net.URLEncoder

/** What the user types, or what the QR code carries, checked before any request. */
object PairingInput {
    const val MAX_CODE_LENGTH = 32
    const val MAX_SERVER_LENGTH = 2048

    /**
     * The server address in its canonical form, or null when it cannot be used.
     *
     * Only `https://` is accepted: the ingest token travels in a header.
     */
    fun server(raw: String?): String? {
        val text = raw?.trim() ?: return null
        if (text.length > MAX_SERVER_LENGTH || !text.startsWith("https://", ignoreCase = true)) return null
        val uri =
            try {
                URI(text)
            } catch (_: URISyntaxException) {
                return null
            }
        val host = uri.host
        if (host.isNullOrEmpty()) return null
        if (uri.rawUserInfo != null || uri.rawQuery != null || uri.rawFragment != null) return null
        val port = if (uri.port == -1) "" else ":${uri.port}"
        val path = (uri.rawPath ?: "").trimEnd('/')
        return "https://${host.lowercase()}$port$path"
    }

    /** The pairing code as the server expects it (A-Z and 0-9, upper case), or null. */
    fun code(raw: String?): String? {
        val text = raw?.trim() ?: return null
        if (text.isEmpty() || text.length > MAX_CODE_LENGTH) return null
        if (!text.all { it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' }) return null
        return text.uppercase()
    }
}

/** The content of the pairing QR code shown by the board: `livechat://pair?server=…&code=…`. */
data class PairingLink(
    val server: String,
    val code: String,
) {
    fun format(): String = PREFIX + "server=${encode(server)}&code=${encode(code)}"

    companion object {
        const val PREFIX = "livechat://pair?"

        fun parse(raw: String?): PairingLink? {
            val text = raw?.trim() ?: return null
            if (!text.startsWith(PREFIX, ignoreCase = true)) return null
            var server: String? = null
            var code: String? = null
            for (pair in text.substring(PREFIX.length).substringBefore('#').split('&')) {
                val name = pair.substringBefore('=')
                val value = decode(pair.substringAfter('=', "")) ?: return null
                when (name) {
                    "server" -> if (server == null) server = value
                    "code" -> if (code == null) code = value
                }
            }
            return PairingLink(
                server = PairingInput.server(server) ?: return null,
                code = PairingInput.code(code) ?: return null,
            )
        }

        // Only APIs that exist on Android 8 (API 26): no Charset overloads here.
        private fun decode(value: String): String? =
            try {
                URLDecoder.decode(value, "UTF-8")
            } catch (_: IllegalArgumentException) {
                null
            }

        private fun encode(value: String): String = URLEncoder.encode(value, "UTF-8")
    }
}

/** The name the server stores for this phone. */
object DeviceNames {
    const val PREFIX = "Android - "
    const val MAX_MODEL_LENGTH = 60

    /**
     * `Android - <model> - <install id>`.
     *
     * The server revokes any client of the guild that carries the same name:
     * the install id keeps two phones of the same model apart, and lets one
     * phone replace its own earlier pairing.
     */
    fun build(
        model: String?,
        installId: String,
    ): String {
        val cleaned =
            (model ?: "")
                .filter { !it.isISOControl() }
                .trim()
                .take(MAX_MODEL_LENGTH)
                .trim()
        return PREFIX + cleaned.ifEmpty { "appareil" } + " - " + installId
    }
}
