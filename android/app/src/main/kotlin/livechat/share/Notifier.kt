package livechat.share

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.graphics.drawable.Icon
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.widget.Toast
import livechat.share.core.Failure
import livechat.share.core.UpdateManifest

/** Everything the app tells the user outside its own screen: toasts and notifications. */
class Notifier(
    context: Context,
) : SendFeedback {
    private val context = context.applicationContext
    private val manager = this.context.getSystemService(NotificationManager::class.java)
    private val main = Handler(Looper.getMainLooper())
    private var lastProgressAt = 0L

    fun createChannels() {
        manager.createNotificationChannels(
            listOf(
                NotificationChannel(CHANNEL_PROGRESS, context.getString(R.string.channel_progress), NotificationManager.IMPORTANCE_LOW),
                NotificationChannel(CHANNEL_RESULT, context.getString(R.string.channel_result), NotificationManager.IMPORTANCE_DEFAULT),
                NotificationChannel(CHANNEL_UPDATES, context.getString(R.string.channel_updates), NotificationManager.IMPORTANCE_LOW),
            ),
        )
    }

    fun toast(
        resId: Int,
        long: Boolean = false,
    ) = toast(context.getString(resId), long)

    private fun toast(
        text: String,
        long: Boolean,
    ) {
        main.post { Toast.makeText(context, text, if (long) Toast.LENGTH_LONG else Toast.LENGTH_SHORT).show() }
    }

    /** The notification of the foreground service. */
    fun ongoing(
        title: String = context.getString(R.string.notification_preparing),
        sentBytes: Long = 0,
        totalBytes: Long = 0,
    ): Notification {
        val known = totalBytes > 0
        val permille = if (known) (sentBytes * PROGRESS_MAX / totalBytes).toInt() else 0
        return Notification
            .Builder(context, CHANNEL_PROGRESS)
            .setSmallIcon(R.drawable.ic_stat_livechat)
            .setContentTitle(title)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setProgress(PROGRESS_MAX, permille, !known)
            .build()
    }

    override fun progress(
        job: SendJob,
        sentBytes: Long,
        totalBytes: Long,
    ) {
        val now = SystemClock.elapsedRealtime()
        if (sentBytes < totalBytes && now - lastProgressAt < PROGRESS_INTERVAL_MS) return
        lastProgressAt = now
        val title = context.getString(R.string.notification_sending_file, job.filename.orEmpty())
        manager.notify(ONGOING_ID, ongoing(title, sentBytes, totalBytes))
    }

    override fun accepted(job: SendJob) {
        toast(if (job.target.saveToBoard) R.string.toast_sent_board else R.string.toast_sent_play)
    }

    override fun tracking(job: SendJob) {
        manager.notify(ONGOING_ID, ongoing(context.getString(R.string.notification_tracking)))
    }

    override fun failed(
        job: SendJob,
        failure: Failure,
    ) {
        val builder =
            Notification
                .Builder(context, CHANNEL_RESULT)
                .setSmallIcon(R.drawable.ic_stat_livechat)
                .setContentTitle(context.getString(R.string.notification_failed_title))
                .setContentText(failure.message)
                .setStyle(Notification.BigTextStyle().bigText(failure.message))
                .setAutoCancel(true)
                .setContentIntent(openApp())
        if (failure.retryable) {
            val retry =
                PendingIntent.getForegroundService(
                    context,
                    0,
                    job.toIntent(context),
                    PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
                )
            builder.addAction(Notification.Action.Builder(null as Icon?, context.getString(R.string.notification_retry), retry).build())
        }
        manager.notify(job.id, RESULT_ID, builder.build())
        // Without the notification permission the reason would be lost: say it in a toast.
        if (!manager.areNotificationsEnabled()) toast(failure.message, long = true)
    }

    fun cancelResult(jobId: String) = manager.cancel(jobId, RESULT_ID)

    fun updateAvailable(manifest: UpdateManifest) {
        val download =
            PendingIntent.getActivity(
                context,
                0,
                Intent(Intent.ACTION_VIEW, Uri.parse(manifest.apkUrl)),
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
            )
        val notification =
            Notification
                .Builder(context, CHANNEL_UPDATES)
                .setSmallIcon(R.drawable.ic_stat_livechat)
                .setContentTitle(context.getString(R.string.notification_update_title))
                .setContentText(context.getString(R.string.notification_update_text, manifest.version.toString()))
                .setAutoCancel(true)
                .setContentIntent(download)
                .build()
        manager.notify(UPDATE_ID, notification)
    }

    private fun openApp(): PendingIntent =
        PendingIntent.getActivity(
            context,
            0,
            Intent(context, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )

    companion object {
        const val CHANNEL_PROGRESS = "progress"
        const val CHANNEL_RESULT = "result"
        const val CHANNEL_UPDATES = "updates"
        const val ONGOING_ID = 1
        const val RESULT_ID = 2
        const val UPDATE_ID = 3
        private const val PROGRESS_MAX = 1000
        private const val PROGRESS_INTERVAL_MS = 500L
    }
}
