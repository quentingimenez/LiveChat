function isFiniteNumber(value) {
    return typeof value === 'number' && Number.isFinite(value);
}
export function createOverlayLegacyPlaybackUtils() {
    function normalizeJobId(jobId) {
        if (typeof jobId !== 'string') {
            return null;
        }
        const normalized = jobId.trim();
        return normalized ? normalized : null;
    }
    function createActivePlayback(jobId) {
        return {
            jobId,
            state: 'playing'
        };
    }
    function normalizeRemainingCountdownMs(value) {
        if (!isFiniteNumber(value)) {
            return null;
        }
        return Math.max(0, Math.round(value));
    }
    function derivePlaybackState(params) {
        if (params.countdownPaused) {
            return 'paused';
        }
        if (params.playablePaused === true && params.playableEnded !== true) {
            return 'paused';
        }
        if (params.playablePaused === false && params.playableEnded !== true) {
            return 'playing';
        }
        return params.activePlaybackState;
    }
    function tickCountdown(params) {
        let countdownRemainingMs = Math.max(0, params.countdownRemainingMs);
        const nowMs = isFiniteNumber(params.nowMs) ? params.nowMs : Date.now();
        if (!params.countdownPaused && isFiniteNumber(params.countdownLastTickAtMs)) {
            const elapsedMs = Math.max(0, nowMs - params.countdownLastTickAtMs);
            countdownRemainingMs = Math.max(0, countdownRemainingMs - elapsedMs);
        }
        return {
            countdownRemainingMs,
            countdownLastTickAtMs: nowMs
        };
    }
    // Reason echoed in the playback-stop report for an `overlay://stop`:
    // only a stop on this device (`local`) is told apart, every other stop
    // is a plain end of playback.
    function stopReportReason(stopPayload) {
        return stopPayload && stopPayload.reason === 'local' ? 'local' : null;
    }
    function isActiveMediaStillRunning(playableElement) {
        if (!(playableElement instanceof HTMLMediaElement)) {
            return false;
        }
        return !playableElement.ended;
    }
    // Time left on the element the countdown is displayed with, in ms, or
    // `null` when its clock cannot be trusted. The `play` duration is the
    // asset duration rounded up, and a board start offset is rounded to the
    // whole second on the job side while the player seeks the exact
    // centisecond: the element's own `duration - currentTime` is the only
    // source that ends exactly with the media. An element that is not
    // playing (autoplay refused, guild pause) or whose duration is not known
    // yet (metadata pending, live stream) gives nothing: the wall-clock
    // countdown keeps running there. So does a media still being received
    // (`progressive`): its element plays a growing stream and only knows the
    // part received so far, so its `duration` is the end of that part, not
    // the end of the media.
    function getMediaRemainingMs(playableElement, progressive) {
        if (progressive) {
            return null;
        }
        if (!(playableElement instanceof HTMLMediaElement) || playableElement.ended || playableElement.paused) {
            return null;
        }
        const durationSec = playableElement.duration;
        const currentTimeSec = playableElement.currentTime;
        if (!isFiniteNumber(durationSec) || durationSec <= 0 || !isFiniteNumber(currentTimeSec) || currentTimeSec < 0) {
            return null;
        }
        return Math.max(0, Math.round((durationSec - currentTimeSec) * 1000));
    }
    function shouldClearOverlayAfterCountdown(params) {
        return params.countdownAutoClear || !params.isActiveMediaStillRunning;
    }
    return {
        normalizeJobId,
        createActivePlayback,
        normalizeRemainingCountdownMs,
        derivePlaybackState,
        tickCountdown,
        stopReportReason,
        isActiveMediaStillRunning,
        getMediaRemainingMs,
        shouldClearOverlayAfterCountdown
    };
}
