package livechat.share

import android.app.Activity
import android.os.Bundle
import android.view.WindowManager
import livechat.share.core.Failure
import java.io.IOException
import kotlin.concurrent.thread

/**
 * The target of the share sheet. It draws nothing: the app the user shares
 * from stays on screen, and the media leaves in the background.
 */
class ShareActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // Invisible and never in the way: touches go to the app below.
        window.addFlags(WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE or WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE)

        val notifier = Notifier(this)
        val target = ShareTarget.of(intent.component)
        if (PairingStore(this).credentials() == null) {
            notifier.toast(R.string.toast_not_paired, long = true)
            finish()
            return
        }
        when (val shared = ShareIntents.read(intent)) {
            is Shared.Link -> {
                notifier.toast(R.string.toast_sending)
                startSend(SendJob.link(shared.url, target), notifier)
                finish()
            }

            is Shared.Files -> {
                notifier.toast(R.string.toast_sending)
                copyThenSend(shared, target, notifier)
            }

            Shared.NoLink -> {
                notifier.toast(R.string.toast_no_link, long = true)
                finish()
            }

            Shared.Nothing -> {
                notifier.toast(R.string.toast_nothing, long = true)
                finish()
            }
        }
    }

    /**
     * The right to read the shared files ends when this activity does: it
     * stays (invisible) for the time of the local copy, then leaves.
     */
    private fun copyThenSend(
        shared: Shared.Files,
        target: ShareTarget,
        notifier: Notifier,
    ) {
        val outbox = Outbox(this)
        thread(name = "livechat-outbox") {
            for (item in shared.items) {
                try {
                    val entry = outbox.copy(item.uri, item.mimeType)
                    startSend(SendJob.file(entry, target), notifier)
                } catch (_: NoSpaceException) {
                    notifier.toast(R.string.error_no_space, long = true)
                } catch (_: IOException) {
                    notifier.toast(R.string.error_unreadable_file, long = true)
                }
            }
            runOnUiThread { finish() }
        }
    }

    /**
     * Android refuses to start the service once the user has left the app they
     * shared from, which a long copy gives them time to do. The copy is kept:
     * the notification offers to send it, and a tap is allowed to start the service.
     */
    private fun startSend(
        job: SendJob,
        notifier: Notifier,
    ) {
        try {
            Dependencies.startSend(this, job.toIntent(this))
        } catch (_: IllegalStateException) {
            notifier.failed(job, Failure(Failure.Kind.UNAVAILABLE, getString(R.string.error_send_not_started)))
        }
    }
}
