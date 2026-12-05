package livechat.share

import android.content.ComponentName
import android.content.ContentResolver
import android.content.Intent
import android.net.Uri
import android.os.Build
import livechat.share.core.SharedText

/** The entry of the share sheet the user picked: one alias of [ShareActivity] each. */
enum class ShareTarget(
    val saveToBoard: Boolean,
) {
    PLAY(false),
    BOARD(true),
    ;

    companion object {
        fun of(component: ComponentName?): ShareTarget = if (component?.className?.endsWith(".ShareBoard") == true) BOARD else PLAY
    }
}

/** What another app handed over through the share sheet. */
sealed interface Shared {
    data class Link(
        val url: String,
    ) : Shared

    data class Files(
        val items: List<Item>,
    ) : Shared {
        data class Item(
            val uri: Uri,
            val mimeType: String?,
        )
    }

    /** Text was shared, with no link in it. */
    data object NoLink : Shared

    data object Nothing : Shared
}

object ShareIntents {
    /** One share never queues more than the server lets one device process at once. */
    const val MAX_FILES = 20

    fun read(intent: Intent): Shared =
        when (intent.action) {
            Intent.ACTION_SEND -> {
                val stream = intent.stream()
                if (stream != null) {
                    files(listOf(stream), intent.type)
                } else {
                    val text = intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString()
                    when {
                        text.isNullOrBlank() -> Shared.Nothing
                        else -> SharedText.firstHttpUrl(text)?.let(Shared::Link) ?: Shared.NoLink
                    }
                }
            }

            Intent.ACTION_SEND_MULTIPLE -> {
                files(intent.streams(), intent.type)
            }

            else -> {
                Shared.Nothing
            }
        }

    private fun files(
        uris: List<Uri>,
        type: String?,
    ): Shared {
        // Only content URIs: a file:// path could point into the private folder of this app.
        val items =
            uris
                .filter { it.scheme == ContentResolver.SCHEME_CONTENT }
                .take(MAX_FILES)
                .map { Shared.Files.Item(it, type) }
        return if (items.isEmpty()) Shared.Nothing else Shared.Files(items)
    }

    private fun Intent.stream(): Uri? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
        } else {
            @Suppress("DEPRECATION")
            getParcelableExtra(Intent.EXTRA_STREAM)
        }

    private fun Intent.streams(): List<Uri> =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
        } else {
            @Suppress("DEPRECATION")
            getParcelableArrayListExtra(Intent.EXTRA_STREAM)
        }.orEmpty()
}
