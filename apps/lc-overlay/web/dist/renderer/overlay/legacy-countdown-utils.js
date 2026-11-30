function isFiniteNumber(value) {
    return typeof value === 'number' && Number.isFinite(value);
}
export function createOverlayLegacyCountdownUtils() {
    function getRemainingCountdownMs(params) {
        return params.normalizeRemainingCountdownMs(params.countdownState.remainingMs);
    }
    // The countdown can never run past the media it shows: the element ends at
    // its real duration (and at the point the board's start offset leaves),
    // while the `play` duration is an upper bound of it. Keeping the smallest
    // of both makes the last second last a full second and the counter reach
    // zero with the media, without taking away the job duration's own cap.
    function resolveRemainingMs(params, proposedMs) {
        if (typeof params.getMediaRemainingMs !== 'function') {
            return proposedMs;
        }
        const mediaRemainingMs = params.getMediaRemainingMs();
        if (!isFiniteNumber(mediaRemainingMs)) {
            return proposedMs;
        }
        return Math.min(proposedMs, Math.max(0, mediaRemainingMs));
    }
    function renderCountdown(params) {
        if (!(params.countdownLayer instanceof HTMLElement)) {
            return;
        }
        const remainingMs = getRemainingCountdownMs({
            countdownState: params.countdownState,
            normalizeRemainingCountdownMs: params.normalizeRemainingCountdownMs,
        });
        if (remainingMs === null) {
            params.countdownLayer.textContent = '';
            params.countdownLayer.style.display = 'none';
            params.scheduleMediaHeaderLayout();
            return;
        }
        const remainingDisplay = params.formatRemainingTime(remainingMs);
        params.countdownLayer.textContent = remainingDisplay;
        params.countdownLayer.style.display = 'flex';
        params.scheduleMediaHeaderLayout();
    }
    function updateCountdown(params) {
        if (!isFiniteNumber(params.countdownState.remainingMs)) {
            return;
        }
        const nextCountdownState = params.tickCountdown({
            countdownRemainingMs: params.countdownState.remainingMs,
            countdownLastTickAtMs: params.countdownState.lastTickAtMs,
            countdownPaused: params.countdownState.paused,
            nowMs: params.nowMs(),
        });
        params.countdownState.remainingMs = nextCountdownState.countdownRemainingMs;
        params.countdownState.lastTickAtMs = nextCountdownState.countdownLastTickAtMs;
        if (!params.countdownState.paused) {
            params.countdownState.remainingMs = resolveRemainingMs(params, params.countdownState.remainingMs);
        }
        params.renderCountdown();
        if (params.countdownState.remainingMs <= 0) {
            params.clearCountdownTimer();
            const isActiveMediaStillRunning = params.isActiveMediaStillRunning(params.activePlayableElement);
            if (params.shouldClearOverlayAfterCountdown({
                countdownAutoClear: params.countdownState.autoClear,
                isActiveMediaStillRunning,
            })) {
                params.clearOverlay();
            }
        }
    }
    function startCountdown(params) {
        if (!(params.countdownLayer instanceof HTMLElement) || !isFiniteNumber(params.durationSec) || params.durationSec <= 0) {
            return;
        }
        params.clearCountdownTimer();
        params.countdownState.remainingMs = resolveRemainingMs(params, params.durationSec * 1000);
        params.countdownState.lastTickAtMs = params.nowMs();
        params.countdownState.paused = false;
        params.countdownState.autoClear = params.options.autoClear === true;
        params.renderCountdown();
        params.countdownState.timer = params.setInterval(() => {
            params.updateCountdown();
        }, 200);
    }
    function pauseCountdown(params) {
        if (!isFiniteNumber(params.countdownState.remainingMs) || params.countdownState.paused) {
            return;
        }
        params.updateCountdown();
        params.countdownState.paused = true;
    }
    function resumeCountdown(params) {
        if (!isFiniteNumber(params.countdownState.remainingMs) || !params.countdownState.paused) {
            return;
        }
        params.countdownState.paused = false;
        params.countdownState.lastTickAtMs = params.nowMs();
    }
    // Shared seek: the server gives the remaining time of the job, which the
    // local countdown adopts without touching its paused state. The interval is
    // left untouched (it already exists while a countdown runs).
    function seekCountdown(params) {
        if (!isFiniteNumber(params.remainingMs)) {
            return;
        }
        params.countdownState.remainingMs = Math.max(0, params.remainingMs);
        params.countdownState.lastTickAtMs = params.nowMs();
        params.renderCountdown();
    }
    function clearCountdown(params) {
        params.clearCountdownTimer();
        params.countdownState.remainingMs = null;
        params.countdownState.lastTickAtMs = null;
        params.countdownState.paused = false;
        params.countdownState.autoClear = false;
        if (params.countdownLayer instanceof HTMLElement) {
            params.countdownLayer.textContent = '';
            params.countdownLayer.style.display = 'none';
        }
        params.scheduleMediaHeaderLayout();
    }
    return {
        getRemainingCountdownMs,
        renderCountdown,
        updateCountdown,
        startCountdown,
        pauseCountdown,
        resumeCountdown,
        seekCountdown,
        clearCountdown,
    };
}
