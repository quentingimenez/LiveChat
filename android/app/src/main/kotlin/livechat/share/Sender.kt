package livechat.share

import livechat.share.core.ApiResult
import livechat.share.core.Failure
import livechat.share.core.FileUpload
import livechat.share.core.IngestClient
import livechat.share.core.Outcome
import livechat.share.core.Tracker

/** What the user is told while and after a media is sent. */
interface SendFeedback {
    fun progress(
        job: SendJob,
        sentBytes: Long,
        totalBytes: Long,
    )

    /** The server took the media. */
    fun accepted(job: SendJob)

    /** The server works on the media; the phone waits for its verdict. */
    fun tracking(job: SendJob)

    fun failed(
        job: SendJob,
        failure: Failure,
    )
}

/** Sends one job to the paired server and follows it to its end. */
class Sender(
    private val store: PairingStore,
    private val outbox: Outbox,
    private val feedback: SendFeedback,
    private val notPairedMessage: String,
    private val client: IngestClient = IngestClient(),
    private val tracker: Tracker = Tracker(client),
) {
    fun run(job: SendJob) {
        val credentials = store.credentials()
        if (credentials == null) {
            finish(job, Failure(Failure.Kind.NOT_PAIRED_ANYMORE, notPairedMessage))
            return
        }
        val file = job.file
        val sent =
            if (file == null) {
                client.sendLink(credentials, job.url.orEmpty(), job.target.saveToBoard)
            } else {
                val upload = FileUpload(job.filename.orEmpty(), job.mimeType, file.length()) { file.inputStream() }
                client.sendFile(credentials, upload, job.target.saveToBoard) { sentBytes, totalBytes ->
                    feedback.progress(job, sentBytes, totalBytes)
                }
            }
        when (sent) {
            is ApiResult.Err -> {
                finish(job, sent.failure)
            }

            is ApiResult.Ok -> {
                feedback.accepted(job)
                feedback.tracking(job)
                when (val outcome = tracker.await(credentials, sent.value.ingestionId)) {
                    is Outcome.Failed -> finish(job, outcome.failure)
                    Outcome.Done, Outcome.StillProcessing -> file?.let(outbox::discard)
                }
            }
        }
    }

    private fun finish(
        job: SendJob,
        failure: Failure,
    ) {
        // The copy is kept only while "retry" can still use it.
        if (!failure.retryable) job.file?.let(outbox::discard)
        feedback.failed(job, failure)
    }
}
