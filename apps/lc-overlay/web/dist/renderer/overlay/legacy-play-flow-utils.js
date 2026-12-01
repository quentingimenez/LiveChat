function resolveJobId(jobId) {
    if (typeof jobId !== 'string' || jobId.trim() === '') {
        return 'unknown-job';
    }
    return jobId;
}
function hasStandaloneMedia(payload) {
    return Boolean(payload?.media);
}
function shouldAutoClearByTimer(payload, hasMedia) {
    if (!hasMedia) {
        return true;
    }
    return payload?.media?.kind === 'image';
}
function isPositiveDuration(value) {
    return typeof value === 'number' && Number.isFinite(value) && value > 0;
}
// The server sends the played duration exactly, in centiseconds (`durationCs`,
// an integer), alongside the ceiling it keeps for older clients (`durationSec`
// = ceil(durationCs / 100)). A historical server only sends `durationSec`.
// Returns the countdown duration in seconds, or `null` when the payload carries
// no usable duration.
export function resolveCountdownDurationSec(payload) {
    const durationCs = payload?.durationCs;
    if (typeof durationCs === 'number' && Number.isInteger(durationCs) && durationCs > 0) {
        return durationCs / 100;
    }
    const durationSec = payload?.durationSec;
    if (isPositiveDuration(durationSec)) {
        return durationSec;
    }
    return null;
}
export function createOverlayLegacyPlayFlowUtils() {
    async function runPlayFlow(params) {
        params.clearOverlay();
        params.startPlaybackSession(params.payload?.jobId || null);
        const hasMedia = hasStandaloneMedia(params.payload);
        if (!hasMedia) {
            params.applyOverlayInfo(params.payload, {
                showAuthorInline: true,
                attachTextToMedia: false,
            });
        }
        const autoClearByTimer = shouldAutoClearByTimer(params.payload, hasMedia);
        try {
            if (!params.renderTweetCard(params.payload)) {
                await params.renderMedia(params.payload);
            }
            params.applyMediaHeaderAuthor(params.payload, {
                enabled: hasMedia,
            });
            params.applyMediaFooterText(params.payload, {
                enabled: hasMedia,
            });
            if (hasMedia) {
                params.applyOverlayInfo(params.payload, {
                    showAuthorInline: false,
                    attachTextToMedia: true,
                });
            }
        }
        catch (error) {
            params.logRenderError('Media render failed:', error);
            params.reportError({
                jobId: resolveJobId(params.payload?.jobId),
                code: 'render_failed',
                message: error instanceof Error && typeof error.message === 'string' ? error.message : 'unknown_render_error',
            });
            params.clearOverlay();
            return;
        }
        // A live has no known end: no countdown, no timer. Its duration is
        // only the server's safety guard, and the server's stop clears it.
        if (params.payload?.media?.kind === 'live') {
            params.clearCountdown();
            return;
        }
        // The exact played duration (`durationCs`, centiseconds) wins over the
        // rounded `durationSec` a historical server sends alone.
        const countdownDurationSec = resolveCountdownDurationSec(params.payload);
        if (countdownDurationSec !== null && params.payload?.hold === true) {
            // Layout preview template: the countdown is shown frozen and the
            // card stays until the shell sends overlay://stop.
            params.startCountdown(countdownDurationSec, { autoClear: false });
            params.pauseCountdown();
            return;
        }
        if (countdownDurationSec !== null) {
            params.startCountdown(countdownDurationSec, { autoClear: autoClearByTimer });
            if (params.payload?.paused === true) {
                params.pauseCountdown();
                return;
            }
            if (autoClearByTimer) {
                const resetTimer = params.setTimeout(() => {
                    // The shared pause freezes the countdown: the media must not
                    // disappear because the wall clock reached the duration.
                    if (typeof params.isCountdownPaused === 'function' && params.isCountdownPaused()) {
                        return;
                    }
                    params.clearOverlay();
                }, countdownDurationSec * 1000 + 100);
                params.setResetTimer(resetTimer);
            }
            return;
        }
        params.clearCountdown();
    }
    return {
        runPlayFlow,
    };
}
