package livechat.share.core

/** How an accepted media ended, as far as the phone could follow it. */
sealed interface Outcome {
    /** Played, or added to the board. */
    data object Done : Outcome

    /** The server still works on it after the whole budget: not a failure. */
    data object StillProcessing : Outcome

    data class Failed(
        val failure: Failure,
    ) : Outcome
}

/** Follows an accepted media until the server says how it ended. */
class Tracker(
    private val client: IngestClient,
    private val now: () -> Long = System::currentTimeMillis,
    private val sleep: (Long) -> Unit = Thread::sleep,
) {
    fun await(
        credentials: Credentials,
        ingestionId: String,
        budgetMs: Long = BUDGET_MS,
        intervalMs: Long = INTERVAL_MS,
    ): Outcome {
        val deadline = now() + budgetMs
        while (true) {
            when (val result = client.status(credentials, ingestionId)) {
                is ApiResult.Ok -> {
                    when (val state = result.value) {
                        IngestionState.Ready -> return Outcome.Done
                        is IngestionState.Failed -> return Outcome.Failed(state.failure)
                        IngestionState.Processing -> Unit
                    }
                }

                is ApiResult.Err -> {
                    // A network hiccup or a busy server says nothing about the media: ask again.
                    if (!result.failure.retryable) return Outcome.Failed(result.failure)
                }
            }
            if (now() + intervalMs > deadline) return Outcome.StillProcessing
            sleep(intervalMs)
        }
    }

    companion object {
        /** Same budget and pace as the browser extension. */
        const val BUDGET_MS = 300_000L
        const val INTERVAL_MS = 1_500L
    }
}
