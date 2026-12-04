// Exponent of the perceptual volume curve: a volume setting (0 to 1) becomes
// the media element gain `setting ^ gamma`. Shared by the overlay and by the
// board's previews (web/app/core/sound.js) so both sound the same.
export const VOLUME_CURVE_GAMMA = 2.2;
export function createOverlayLegacyUtils() {
    function formatRemainingTime(remainingMs) {
        const remainingSec = Math.max(0, Math.ceil(remainingMs / 1000));
        const hours = Math.floor(remainingSec / 3600);
        const minutes = Math.floor((remainingSec % 3600) / 60);
        const seconds = remainingSec % 60;
        // Past an hour the counter leaves the MM:SS format: the hours stay
        // unpadded, the minutes and seconds keep two digits ("1:30:00").
        if (hours > 0) {
            return `${hours}:${minutes.toString().padStart(2, '0')}:${seconds.toString().padStart(2, '0')}`;
        }
        return `${minutes.toString().padStart(2, '0')}:${seconds.toString().padStart(2, '0')}`;
    }
    function getDurationSec(value) {
        if (typeof value !== 'number' || !Number.isFinite(value) || value <= 0) {
            return null;
        }
        return value;
    }
    function getStartOffsetSec(value) {
        if (typeof value !== 'number' || !Number.isFinite(value)) {
            return null;
        }
        const normalized = Math.round(value * 100) / 100;
        return normalized > 0 ? normalized : null;
    }
    function parseStartOffsetValue(value) {
        if (typeof value !== 'string' || !/^\d+(?:\.\d+)?$/.test(value)) {
            return null;
        }
        const parsed = Math.round(Number.parseFloat(value) * 100) / 100;
        return Number.isFinite(parsed) && parsed > 0 ? parsed : null;
    }
    function parseStartOffsetFromMediaUrl(rawUrl) {
        if (typeof rawUrl !== 'string' || !rawUrl.trim()) {
            return null;
        }
        try {
            const parsed = new URL(rawUrl);
            const queryValue = parseStartOffsetValue(parsed.searchParams.get('startOffsetSec'));
            if (queryValue !== null) {
                return queryValue;
            }
            const hash = parsed.hash.replace(/^#/, '').trim().toLowerCase();
            if (!hash) {
                return null;
            }
            const directHashValue = parseStartOffsetValue(hash);
            if (directHashValue !== null) {
                return directHashValue;
            }
            const hashParams = new URLSearchParams(hash);
            return parseStartOffsetValue(hashParams.get('t') || hashParams.get('start'));
        }
        catch {
            return null;
        }
    }
    function resolveStartOffsetSec(mediaPayload) {
        const payload = typeof mediaPayload === 'object' && mediaPayload !== null ? mediaPayload : {};
        const centiseconds = payload.startOffsetCs;
        if (typeof centiseconds === 'number' && Number.isFinite(centiseconds)) {
            const precise = Math.round(centiseconds) / 100;
            if (precise > 0) {
                return precise;
            }
        }
        const directOffset = getStartOffsetSec(payload.startOffsetSec);
        if (directOffset !== null) {
            return directOffset;
        }
        return parseStartOffsetFromMediaUrl(payload.url);
    }
    function clamp01(value) {
        if (typeof value !== 'number' || !Number.isFinite(value)) {
            return 1;
        }
        return Math.min(1, Math.max(0, value));
    }
    function toPerceptualGain(linearVolume, gamma = VOLUME_CURVE_GAMMA) {
        const normalized = clamp01(linearVolume);
        return Math.pow(normalized, gamma);
    }
    function toRedactedMediaUrl(value) {
        if (typeof value !== 'string' || value.trim() === '') {
            return 'unknown-url';
        }
        try {
            const parsed = new URL(value);
            // `token` is the legacy query, `sig` the signature of a signed media URL.
            for (const secret of ['token', 'sig']) {
                if (parsed.searchParams.has(secret)) {
                    parsed.searchParams.set(secret, '***');
                }
            }
            return parsed.toString();
        }
        catch {
            return value;
        }
    }
    function hasTokenInMediaUrl(value) {
        if (typeof value !== 'string' || value.trim() === '') {
            return false;
        }
        try {
            const parsed = new URL(value);
            const token = parsed.searchParams.get('token');
            return typeof token === 'string' && token.trim() !== '';
        }
        catch {
            return false;
        }
    }
    function getHtmlMediaErrorLabel(code) {
        switch (code) {
            case 1:
                return 'MEDIA_ERR_ABORTED';
            case 2:
                return 'MEDIA_ERR_NETWORK';
            case 3:
                return 'MEDIA_ERR_DECODE';
            case 4:
                return 'MEDIA_ERR_SRC_NOT_SUPPORTED';
            default:
                return 'MEDIA_ERR_UNKNOWN';
        }
    }
    return {
        formatRemainingTime,
        getDurationSec,
        getStartOffsetSec,
        parseStartOffsetFromMediaUrl,
        resolveStartOffsetSec,
        clamp01,
        toPerceptualGain,
        toRedactedMediaUrl,
        hasTokenInMediaUrl,
        getHtmlMediaErrorLabel
    };
}
