package livechat.share

import android.app.Application
import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.ComponentName
import android.content.Context
import livechat.share.core.UpdateManifest
import livechat.share.core.Version
import livechat.share.core.readBounded
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import kotlin.concurrent.thread

class App : Application() {
    override fun onCreate() {
        super.onCreate()
        Notifier(this).createChannels()
        UpdateJobService.schedule(this)
    }
}

/** Looks for a newer APK on the releases of the project. No account, no token: a public file. */
class UpdateChecker(
    private val manifestUrl: String = BuildConfig.UPDATE_MANIFEST_URL,
    private val trustedPrefix: String = BuildConfig.RELEASES_PREFIX,
    private val installed: Version? = Version.parse(BuildConfig.VERSION_NAME),
) {
    /** The published version when it is newer than this one, else null. Never throws. */
    fun check(): UpdateManifest? {
        val installed = installed ?: return null
        val text =
            try {
                val connection = URL(manifestUrl).openConnection() as HttpURLConnection
                connection.connectTimeout = TIMEOUT_MS
                connection.readTimeout = TIMEOUT_MS
                try {
                    if (connection.responseCode != HttpURLConnection.HTTP_OK) return null
                    connection.inputStream.use { readBounded(it, MAX_BYTES) }
                } finally {
                    connection.disconnect()
                }
            } catch (_: IOException) {
                return null
            }
        return UpdateManifest.parse(text, trustedPrefix)?.takeIf { it.isNewerThan(installed) }
    }

    private companion object {
        const val TIMEOUT_MS = 15_000
        const val MAX_BYTES = 16 * 1024
    }
}

/** Once a day, on any network: tells the user when a newer version is out. */
class UpdateJobService : JobService() {
    override fun onStartJob(params: JobParameters): Boolean {
        thread(name = "livechat-update") {
            UpdateChecker().check()?.let(Notifier(this)::updateAvailable)
            jobFinished(params, false)
        }
        return true
    }

    override fun onStopJob(params: JobParameters): Boolean = false

    companion object {
        private const val JOB_ID = 1
        private const val PERIOD_MS = 24L * 60 * 60 * 1000

        fun schedule(context: Context) {
            val scheduler = context.getSystemService(JobScheduler::class.java)
            if (scheduler.getPendingJob(JOB_ID) != null) return
            scheduler.schedule(
                JobInfo
                    .Builder(JOB_ID, ComponentName(context, UpdateJobService::class.java))
                    .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY)
                    .setPeriodic(PERIOD_MS)
                    .build(),
            )
        }
    }
}
