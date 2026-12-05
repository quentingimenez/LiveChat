package livechat.share

import android.content.Context
import android.content.Intent
import android.net.Uri
import java.io.File
import java.util.UUID

/** One media to send: a link, or a file of the [Outbox]. */
data class SendJob(
    val id: String,
    val target: ShareTarget,
    val url: String? = null,
    val file: File? = null,
    val filename: String? = null,
    val mimeType: String? = null,
) {
    fun toIntent(context: Context): Intent =
        Intent(context, SendService::class.java)
            // A distinct data URI per job: two pending "retry" actions must not replace each other.
            .setData(Uri.parse("livechat-job:$id"))
            .putExtra(EXTRA_ID, id)
            .putExtra(EXTRA_TARGET, target.name)
            .putExtra(EXTRA_URL, url)
            .putExtra(EXTRA_FILE, file?.path)
            .putExtra(EXTRA_FILENAME, filename)
            .putExtra(EXTRA_MIME_TYPE, mimeType)

    companion object {
        private const val EXTRA_ID = "livechat.share.ID"
        private const val EXTRA_TARGET = "livechat.share.TARGET"
        private const val EXTRA_URL = "livechat.share.URL"
        private const val EXTRA_FILE = "livechat.share.FILE"
        private const val EXTRA_FILENAME = "livechat.share.FILENAME"
        private const val EXTRA_MIME_TYPE = "livechat.share.MIME_TYPE"

        fun link(
            url: String,
            target: ShareTarget,
        ) = SendJob(UUID.randomUUID().toString(), target, url = url)

        fun file(
            entry: Outbox.Entry,
            target: ShareTarget,
        ) = SendJob(UUID.randomUUID().toString(), target, file = entry.file, filename = entry.filename, mimeType = entry.mimeType)

        /** Reads a job back. A file outside the [outbox] is refused: nothing else may ever be uploaded. */
        fun from(
            intent: Intent,
            outbox: Outbox,
        ): SendJob? {
            val id = intent.getStringExtra(EXTRA_ID) ?: return null
            val target = ShareTarget.entries.firstOrNull { it.name == intent.getStringExtra(EXTRA_TARGET) } ?: return null
            val url = intent.getStringExtra(EXTRA_URL)
            val file = intent.getStringExtra(EXTRA_FILE)?.let(::File)
            val filename = intent.getStringExtra(EXTRA_FILENAME)
            return when {
                url != null && file == null -> {
                    SendJob(id, target, url = url)
                }

                url == null && file != null && filename != null && outbox.owns(file) && file.isFile -> {
                    SendJob(id, target, file = file, filename = filename, mimeType = intent.getStringExtra(EXTRA_MIME_TYPE))
                }

                else -> {
                    null
                }
            }
        }
    }
}
