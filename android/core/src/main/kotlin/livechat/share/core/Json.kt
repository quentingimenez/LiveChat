package livechat.share.core

import kotlinx.serialization.SerializationException
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.Json as KotlinxJson

/** Lenient readers for server answers: a malformed body is "no value", never a crash. */
internal object Json {
    fun objectOrNull(text: String): JsonObject? =
        try {
            KotlinxJson.parseToJsonElement(text) as? JsonObject
        } catch (_: SerializationException) {
            null
        }

    /** A non-blank JSON string field, trimmed. Numbers and booleans are not strings. */
    fun string(
        json: JsonObject?,
        name: String,
    ): String? {
        val value = json?.get(name) as? JsonPrimitive ?: return null
        if (!value.isString) return null
        return value.content.trim().ifEmpty { null }
    }

    fun child(
        json: JsonObject?,
        name: String,
    ): JsonObject? = json?.get(name) as? JsonObject
}
