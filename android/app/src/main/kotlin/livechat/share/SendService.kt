package livechat.share

import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors

/**
 * Sends the shared media in the background, one at a time, while the user
 * stays in the app they shared from.
 */
class SendService : Service() {
    private val executor: ExecutorService = Executors.newSingleThreadExecutor()
    private lateinit var notifier: Notifier
    private lateinit var outbox: Outbox
    private lateinit var sender: Sender

    override fun onCreate() {
        super.onCreate()
        notifier = Notifier(this)
        outbox = Outbox(this)
        outbox.sweep()
        sender = Sender(PairingStore(this), outbox, notifier, getString(R.string.toast_not_paired))
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(
        intent: Intent?,
        flags: Int,
        startId: Int,
    ): Int {
        // Always first: a service started in the foreground must show its notification at once.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(Notifier.ONGOING_ID, notifier.ongoing(), ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        } else {
            startForeground(Notifier.ONGOING_ID, notifier.ongoing())
        }
        val job = intent?.let { SendJob.from(it, outbox) }
        if (job == null) {
            stopSelf(startId)
            return START_NOT_STICKY
        }
        notifier.cancelResult(job.id)
        executor.execute {
            try {
                sender.run(job)
            } finally {
                // Stops only when this was the last job asked for.
                stopSelf(startId)
            }
        }
        return START_NOT_STICKY
    }

    /** Android 15 ends a data-sync service after a daily budget: stop cleanly instead of crashing. */
    override fun onTimeout(
        startId: Int,
        fgsType: Int,
    ) {
        stopSelf()
    }

    override fun onDestroy() {
        executor.shutdown()
        super.onDestroy()
    }
}
