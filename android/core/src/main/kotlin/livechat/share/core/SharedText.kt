package livechat.share.core

/**
 * Finds the link inside the text an app hands to the share sheet.
 *
 * Apps rarely share a bare URL: TikTok sends a sentence followed by the link,
 * others wrap it in brackets or end it with a full stop.
 */
object SharedText {
    const val MAX_URL_LENGTH = 2048

    private val scheme = Regex("https?://", RegexOption.IGNORE_CASE)
    private const val TRAILING_PUNCTUATION = ".,;:!?]}>\"'»”’"

    /** The first `http(s)` link of [text] that names a host, or null. */
    fun firstHttpUrl(text: String?): String? {
        if (text == null) return null
        for (match in scheme.findAll(text)) {
            val start = match.range.first
            var end = start
            while (end < text.length && !isBoundary(text[end])) end++
            val candidate = trimTrailing(text.substring(start, end))
            if (candidate.length <= MAX_URL_LENGTH && hasHost(candidate, match.value.length)) {
                return candidate
            }
        }
        return null
    }

    private fun isBoundary(char: Char): Boolean = char.isWhitespace() || char.isISOControl()

    private fun trimTrailing(url: String): String {
        var end = url.length
        // Always stops: the candidate starts with "http://" or "https://", and '/' is never dropped.
        while (true) {
            val last = url[end - 1]
            val drop =
                if (last == ')') {
                    // Keep the bracket of ".../Rust_(langage)", drop the one of "(https://a.b)".
                    url.count(end, '(') < url.count(end, ')')
                } else {
                    last in TRAILING_PUNCTUATION
                }
            if (!drop) break
            end--
        }
        return url.substring(0, end)
    }

    private fun String.count(
        end: Int,
        char: Char,
    ): Int {
        var total = 0
        for (index in 0 until end) if (this[index] == char) total++
        return total
    }

    /** True when a letter or a digit comes before the end of the host part. */
    private fun hasHost(
        url: String,
        schemeLength: Int,
    ): Boolean {
        for (index in schemeLength until url.length) {
            val char = url[index]
            if (char == '/' || char == '?' || char == '#') return false
            if (char.isLetterOrDigit()) return true
        }
        return false
    }
}
