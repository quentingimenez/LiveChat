package livechat.share.core

/** Builds the `filename` query parameter of `POST /ingest/file`. */
object FileNames {
    const val DEFAULT = "upload"
    const val MAX_BYTES = 255

    /** A dot followed by at most 9 characters is an extension; a dot further from the end is not. */
    const val MAX_EXTENSION_LENGTH = 10

    private const val FORBIDDEN = ":*?\"<>|"
    private val dotRuns = Regex("\\.{2,}")

    private val extensions =
        mapOf(
            "image/jpeg" to "jpg",
            "image/png" to "png",
            "image/gif" to "gif",
            "image/webp" to "webp",
            "image/heic" to "heic",
            "video/mp4" to "mp4",
            "video/webm" to "webm",
            "video/quicktime" to "mov",
            "video/x-matroska" to "mkv",
            "audio/mpeg" to "mp3",
            "audio/mp4" to "m4a",
            "audio/ogg" to "ogg",
            "audio/wav" to "wav",
            "audio/x-wav" to "wav",
            "audio/flac" to "flac",
        )

    /**
     * A name the server accepts: last path component only, none of the
     * characters it refuses, at most 255 bytes, with an extension taken from
     * [mimeType] when the name has none.
     */
    fun sanitize(
        raw: String?,
        mimeType: String?,
    ): String {
        val leaf = (raw ?: "").replace('\\', '/').substringAfterLast('/')
        var name =
            leaf
                .filter { !it.isISOControl() && it !in FORBIDDEN }
                .replace(dotRuns, ".")
                .trim()
                .trim('.')
                .trim()
        if (name.isEmpty()) name = DEFAULT
        if ('.' !in name) {
            extensions[mimeType?.substringBefore(';')?.trim()?.lowercase()]?.let { name = "$name.$it" }
        }
        return truncate(name)
    }

    /** Cuts the stem, never the extension and never a character in half. */
    private fun truncate(name: String): String {
        val dot = name.lastIndexOf('.')
        val extension = if (dot != -1 && name.length - dot <= MAX_EXTENSION_LENGTH) name.substring(dot) else ""
        var stem = name.removeSuffix(extension)
        // Ends: an extension is far shorter than the limit.
        while ((stem + extension).toByteArray(Charsets.UTF_8).size > MAX_BYTES) {
            stem = stem.dropLast(if (stem.last().isLowSurrogate()) 2 else 1)
        }
        // A cut can leave "name." before ".ext": the server refuses "..".
        return stem.trimEnd('.') + extension
    }
}
