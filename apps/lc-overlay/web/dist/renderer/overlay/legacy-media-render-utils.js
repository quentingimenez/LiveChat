import { fallbackSeekTarget, isPlayable, nextWindowRetry, progressiveBaseSec, windowUrl } from '../../../app/core/progressive-window.js';
/**
 * Box of a picture shown at `scalePercent` of its natural size, kept inside
 * `maxWidth` × `maxHeight` with its aspect ratio. `capped` tells whether the
 * display zone shrank it. Also loaded by the Node unit tests.
 */
export function computeDisplayedImageSize({ naturalWidth, naturalHeight, scalePercent, maxWidth, maxHeight }) {
    const natural = [Number(naturalWidth), Number(naturalHeight)];
    const percent = Number(scalePercent);
    if (!(natural[0] > 0) || !(natural[1] > 0) || !(percent > 0)) {
        return { width: 0, height: 0, capped: false };
    }
    const factor = percent / 100;
    let width = natural[0] * factor;
    let height = natural[1] * factor;
    const limitWidth = Number.isFinite(Number(maxWidth)) ? Math.max(0, Number(maxWidth)) : Number.POSITIVE_INFINITY;
    const limitHeight = Number.isFinite(Number(maxHeight)) ? Math.max(0, Number(maxHeight)) : Number.POSITIVE_INFINITY;
    const fit = Math.min(1, limitWidth / width, limitHeight / height);
    width *= fit;
    height *= fit;
    return {
        width: Math.max(1, Math.round(width)),
        height: Math.max(1, Math.round(height)),
        capped: fit < 1
    };
}
/** A whole side of a picture, in the unit of `media.crop`. */
const CROP_WHOLE = 10000;
/**
 * The four sides of a crop (`media.crop`: ten-thousandths of the height for
 * `top`/`bottom`, of the width for `left`/`right`), or `null` when it is
 * missing, malformed, hides nothing, or would leave no picture.
 */
function cropSides(crop) {
    if (!crop || typeof crop !== 'object') {
        return null;
    }
    const sides = [crop.top, crop.right, crop.bottom, crop.left];
    if (!sides.every((side) => Number.isInteger(side) && side >= 0)) {
        return null;
    }
    const [top, right, bottom, left] = sides;
    if (top + bottom >= CROP_WHOLE || left + right >= CROP_WHOLE || sides.every((side) => side === 0)) {
        return null;
    }
    return { top, right, bottom, left };
}
/**
 * CSS `object-view-box` showing only the picture of a video whose black
 * borders the server found, or `null` to show it whole. The view box also
 * becomes the natural size of the element: the frame takes the proportions of
 * the picture left, not of the black bands.
 */
export function cropViewBox(crop) {
    const sides = cropSides(crop);
    if (!sides) {
        return null;
    }
    const percent = (side) => `${side / 100}%`;
    return `inset(${percent(sides.top)} ${percent(sides.right)} ${percent(sides.bottom)} ${percent(sides.left)})`;
}
/** Size of the picture a crop leaves of a `width` × `height` frame. */
export function croppedSize(width, height, crop) {
    const sides = cropSides(crop);
    if (!sides) {
        return { width, height };
    }
    return {
        width: (width * (CROP_WHOLE - sides.left - sides.right)) / CROP_WHOLE,
        height: (height * (CROP_WHOLE - sides.top - sides.bottom)) / CROP_WHOLE,
    };
}
function resolveJobId(jobId) {
    if (typeof jobId !== 'string' || jobId.trim() === '') {
        return 'unknown-job';
    }
    return jobId;
}
// Positive `startCs` carried by the element source, or 0 when it has none.
// Only a refused window is retried, never a failure of the stream from its
// start (which the diagnostics keep handling as before).
function currentWindowStartCs(url) {
    if (typeof url !== 'string' || url === '') {
        return 0;
    }
    try {
        const value = Number(new URL(url).searchParams.get('startCs'));
        return Number.isInteger(value) && value > 0 ? value : 0;
    }
    catch {
        return 0;
    }
}
// Delay before a live reconnects to the server's relay after its stream broke
// (the relay restarts the platform stream and serves it again).
export const LIVE_RECONNECT_DELAY_MS = 1500;
// The fallback stream plays from 0 while the wanted position is not buffered
// yet. After a minute the overlay stops trying to seek it there: the countdown
// is driven by the guild, the play itself must not wait any longer.
const FALLBACK_TARGET_TIMEOUT_MS = 60000;
export function createOverlayLegacyMediaRenderUtils() {
    // Space left in the display zone for the media itself: the zone minus the
    // header (author chip + countdown) and the caption footer.
    function mediaZoneLimits(params, targetContainer) {
        const frame = targetContainer.parentElement;
        const header = frame ? frame.querySelector('.overlay-media-header') : null;
        let headerHeight = 0;
        if (header instanceof HTMLElement) {
            const style = window.getComputedStyle(header);
            headerHeight = header.getBoundingClientRect().height + (Number.parseFloat(style.marginBottom) || 0);
        }
        const footerHeight = frame instanceof HTMLElement
            ? Number.parseFloat(frame.style.getPropertyValue('--overlay-media-footer-height')) || 0
            : 0;
        const layer = params.mediaLayer;
        const width = layer instanceof HTMLElement ? layer.clientWidth : window.innerWidth;
        const height = layer instanceof HTMLElement ? layer.clientHeight : window.innerHeight;
        return { maxWidth: width, maxHeight: Math.max(0, height - headerHeight - footerHeight) };
    }
    // A media with a chosen scale takes natural size × scale / 100, still
    // capped by the zone. Without the field it keeps today's CSS fit.
    //
    // Every kind takes a scale: a still, the picture of a video, and the
    // artwork of a sound. An `audio` element has no size of its own, so its
    // artwork is the element to size. A cropped video counts the picture its
    // crop leaves: the black bands are not shown.
    function naturalSizeOf(element, crop) {
        if (element instanceof HTMLImageElement) {
            return { width: element.naturalWidth, height: element.naturalHeight };
        }
        if (element instanceof HTMLVideoElement) {
            return croppedSize(element.videoWidth, element.videoHeight, crop);
        }
        return null;
    }
    // Returns the closure that re-fits the element, or `null` for a media
    // without a chosen scale. The runtime replays it when the window changes
    // size (display resolution change), else the media keeps the pixel size
    // measured for the old zone.
    function applyDisplayScale(params, element, targetContainer, mediaPayload) {
        const percent = Number(mediaPayload.displayScalePercent);
        if (!Number.isFinite(percent) || percent <= 0) {
            return null;
        }
        const crop = mediaPayload.kind === 'video' ? mediaPayload.crop : null;
        const sized = () => {
            const natural = naturalSizeOf(element, crop);
            return Boolean(natural && natural.width > 0 && natural.height > 0);
        };
        const apply = () => {
            if (!element.isConnected) {
                return;
            }
            const natural = naturalSizeOf(element, crop);
            if (!natural || !(natural.width > 0) || !(natural.height > 0)) {
                return;
            }
            const limits = mediaZoneLimits(params, targetContainer);
            const size = computeDisplayedImageSize({
                naturalWidth: natural.width,
                naturalHeight: natural.height,
                scalePercent: percent,
                ...limits
            });
            if (size.width > 0 && size.height > 0) {
                element.style.width = `${size.width}px`;
                element.style.height = `${size.height}px`;
            }
            params.scheduleMediaHeaderLayout();
        };
        if (sized()) {
            // Let the caption footer be laid out before measuring the zone.
            if (typeof window.requestAnimationFrame === 'function') {
                window.requestAnimationFrame(apply);
            }
            else {
                setTimeout(apply, 0);
            }
            return apply;
        }
        // A video reports its size once its metadata is known, a picture once
        // it is loaded.
        element.addEventListener(element instanceof HTMLVideoElement ? 'loadedmetadata' : 'load', apply, { once: true });
        return apply;
    }
    // Returns the closure that re-fits a scaled media to the current zone, so
    // the runtime can replay it after a window resize; `null` when the media
    // has no chosen scale.
    async function renderMedia(params) {
        const mediaPayload = params.payload?.media;
        if (!mediaPayload) {
            return null;
        }
        const state = params.state && typeof params.state === 'object' ? params.state : {};
        // A new media render supersedes the progressive window of the previous
        // one; a play that renders no media resets it at the next render.
        state.progressive = null;
        const mediaUrl = params.buildAuthorizedMediaUrl(mediaPayload.url);
        params.setActiveObjectUrl(null);
        const element = params.createMediaElement(mediaPayload.kind);
        params.attachMediaDiagnostics(element, {
            mediaUrl,
            mediaKind: mediaPayload.kind,
            jobId: resolveJobId(params.payload?.jobId),
        });
        element.src = mediaUrl;
        // A video with black bands shows only its picture; the file keeps them.
        if (mediaPayload.kind === 'video') {
            const viewBox = cropViewBox(mediaPayload.crop);
            if (viewBox !== null) {
                element.style.objectViewBox = viewBox;
            }
        }
        const targetContainer = params.ensureMediaFrame() || params.mediaLayer;
        if (!(targetContainer instanceof HTMLElement)) {
            return null;
        }
        let relayout = null;
        // An audio with a picture shows it while it plays. It comes first so
        // the header layout measures it as the media.
        if (mediaPayload.kind === 'audio' && typeof mediaPayload.artworkUrl === 'string' && mediaPayload.artworkUrl !== '') {
            const artwork = document.createElement('img');
            artwork.className = 'overlay-media-artwork';
            artwork.alt = '';
            artwork.addEventListener('load', () => {
                params.scheduleMediaHeaderLayout();
            }, { once: true });
            artwork.addEventListener('error', () => {
                artwork.remove();
                params.scheduleMediaHeaderLayout();
            }, { once: true });
            artwork.src = params.buildAuthorizedMediaUrl(mediaPayload.artworkUrl);
            targetContainer.appendChild(artwork);
            // The artwork is what a scaled sound sizes: the audio element
            // itself stays invisible.
            relayout = applyDisplayScale(params, artwork, targetContainer, mediaPayload);
        }
        const attached = params.attachMediaElement({
            targetContainer,
            element,
            mediaKind: mediaPayload.kind,
            onMediaReady: params.scheduleMediaHeaderLayout,
        });
        if (!attached) {
            return relayout;
        }
        params.scheduleMediaHeaderLayout();
        params.applyVolume();
        if (mediaPayload.kind === 'image') {
            return applyDisplayScale(params, element, targetContainer, mediaPayload);
        }
        // A live is played from where its stream is now: it has no offset, no
        // end and no pause of its own (see docs/directs-live.md).
        const isLive = mediaPayload.kind === 'live';
        // A video takes the scale before it plays: its first frame already has
        // the size the overlay will show.
        if (mediaPayload.kind === 'video' || isLive) {
            relayout = applyDisplayScale(params, element, targetContainer, mediaPayload);
        }
        const playableElement = element;
        params.setActivePlayableElement(playableElement);
        if (!isLive) {
            const progressiveBase = progressiveBaseSec(mediaPayload);
            if (progressiveBase === null) {
                params.applyMediaStartOffset(playableElement, params.resolveStartOffsetSec(mediaPayload));
            }
            else {
                // The stream already begins at that position: seeking again
                // with the legacy offset would skip a second time inside it.
                state.progressive = {
                    url: mediaPayload.url,
                    baseSec: progressiveBase,
                    attempt: 0,
                    targetSec: progressiveBase
                };
            }
        }
        const requestGuildPause = typeof params.requestGuildPause === 'function' ? params.requestGuildPause : null;
        playableElement.addEventListener('playing', () => {
            params.resumeCountdown();
            params.setPlaybackState('playing');
            if (state.suppressPlayBroadcast === true) {
                state.suppressPlayBroadcast = false;
                return;
            }
            if (state.guildPaused === true && requestGuildPause) {
                state.guildPaused = false;
                requestGuildPause(false);
            }
        });
        playableElement.addEventListener('pause', () => {
            if (playableElement.ended) {
                return;
            }
            params.pauseCountdown();
            params.setPlaybackState('paused');
            if (state.suppressPauseBroadcast === true) {
                state.suppressPauseBroadcast = false;
                return;
            }
            // A stop released the element: do not turn the stop into a guild pause.
            if (state.releasingMedia === true || state.activePlayableElement !== playableElement) {
                return;
            }
            // A live cannot be paused: the server refuses it.
            if (isLive) {
                return;
            }
            if (state.guildPaused === true) {
                return;
            }
            if (requestGuildPause) {
                requestGuildPause(true);
            }
        });
        // A window can be refused for a while (HTTP 503, no free encoder). The
        // same window is retried a few times, then the stream falls back to its
        // start and seeks back once enough is buffered. This is not a media
        // failure: diagnostics keep logging, and the overlay keeps the play.
        const schedule = typeof params.setTimeout === 'function' ? params.setTimeout : setTimeout;
        const playAfterWindowReload = () => {
            if (state.guildPaused === true) {
                return;
            }
            Promise.resolve(playableElement.play()).catch((error) => {
                params.logAutoplayError('Progressive window play failed:', error);
            });
        };
        playableElement.addEventListener('error', () => {
            if (!state.progressive || state.progressive.fallback === true || state.progressive.retryTimer != null) {
                return;
            }
            if (state.activePlayableElement !== playableElement) {
                return;
            }
            const currentSrc = typeof playableElement.currentSrc === 'string' && playableElement.currentSrc !== ''
                ? playableElement.currentSrc
                : playableElement.src;
            const windowStartCs = currentWindowStartCs(currentSrc);
            const windowBaseCs = Math.round(Number(state.progressive.baseSec) * 100);
            // A failure of the stream from its start (no `startCs`) keeps the
            // existing diagnostics path; an error left over from another window
            // does not count against the current one.
            if (windowStartCs <= 0 || windowStartCs !== windowBaseCs) {
                return;
            }
            state.progressive.attempt += 1;
            const delay = nextWindowRetry(state.progressive.attempt);
            if (delay !== null) {
                const retryTimer = schedule(() => {
                    if (state.progressive?.retryTimer !== retryTimer || state.activePlayableElement !== playableElement) {
                        return;
                    }
                    state.progressive.retryTimer = null;
                    try {
                        if (typeof playableElement.load === 'function') {
                            playableElement.load();
                        }
                    }
                    catch (error) {
                        params.logAutoplayError('Progressive window reload failed:', error);
                        return;
                    }
                    playAfterWindowReload();
                }, delay);
                state.progressive.retryTimer = retryTimer;
                return;
            }
            // Every retry was refused (a server without an encoder refuses
            // every video window): play the stream from its start.
            state.progressive.attempt = 0;
            state.progressive.baseSec = 0;
            state.progressive.fallback = true;
            state.progressive.retryTimer = null;
            const fallbackProgressive = state.progressive;
            const cancelScheduled = typeof params.clearTimeout === 'function'
                ? params.clearTimeout
                : typeof clearTimeout === 'function' ? clearTimeout : () => { };
            let fallbackWatchTimer = null;
            const stopFallbackWatch = () => {
                if (typeof playableElement.removeEventListener === 'function') {
                    playableElement.removeEventListener('progress', onFallbackProgress);
                    playableElement.removeEventListener('timeupdate', onFallbackProgress);
                }
                if (fallbackWatchTimer !== null) {
                    cancelScheduled(fallbackWatchTimer);
                    fallbackWatchTimer = null;
                }
            };
            const seekFallbackTarget = () => {
                const targetSec = fallbackSeekTarget(state.progressive, playableElement);
                if (targetSec === null) {
                    return false;
                }
                try {
                    playableElement.currentTime = targetSec;
                }
                catch (error) {
                    params.logAutoplayError('Progressive fallback seek failed:', error);
                }
                stopFallbackWatch();
                return true;
            };
            const onFallbackProgress = () => {
                if (state.progressive !== fallbackProgressive || state.progressive.fallback !== true || state.activePlayableElement !== playableElement) {
                    stopFallbackWatch();
                    return;
                }
                seekFallbackTarget();
            };
            playableElement.addEventListener('canplay', () => {
                if (state.progressive !== fallbackProgressive || state.progressive.fallback !== true || state.activePlayableElement !== playableElement) {
                    return;
                }
                // The fallback listener may only apply the absolute target on
                // the fallback stream itself: a seek can have loaded a window
                // on this element while the fallback `canplay` was pending.
                const currentSrc = typeof playableElement.currentSrc === 'string' && playableElement.currentSrc !== ''
                    ? playableElement.currentSrc
                    : playableElement.src;
                if (currentWindowStartCs(currentSrc) > 0) {
                    return;
                }
                // First chance to reach the target; the `progress` listener
                // keeps waiting when the target is not buffered yet.
                const targetSec = Number(state.progressive.targetSec);
                if (Number.isFinite(targetSec) && isPlayable(playableElement, targetSec, 0)) {
                    try {
                        playableElement.currentTime = targetSec;
                    }
                    catch (error) {
                        params.logAutoplayError('Progressive fallback seek failed:', error);
                    }
                    stopFallbackWatch();
                    return;
                }
                console.warn('progressive window unavailable: playing from the start');
            }, { once: true });
            playableElement.addEventListener('progress', onFallbackProgress);
            playableElement.addEventListener('timeupdate', onFallbackProgress);
            fallbackWatchTimer = schedule(stopFallbackWatch, FALLBACK_TARGET_TIMEOUT_MS);
            try {
                playableElement.src = windowUrl(state.progressive.url, 0);
                if (typeof playableElement.load === 'function') {
                    playableElement.load();
                }
            }
            catch (error) {
                params.logAutoplayError('Progressive fallback failed:', error);
                return;
            }
            playAfterWindowReload();
        });
        const startPaused = params.payload?.paused === true || state.guildPaused === true;
        if (startPaused) {
            state.guildPaused = true;
            params.pauseCountdown();
            params.setPlaybackState('paused');
        }
        else {
            try {
                await playableElement.play();
            }
            catch (error) {
                params.logAutoplayError('Autoplay failed:', error);
                params.pauseCountdown();
                params.setPlaybackState('paused');
            }
        }
        if (isLive) {
            // The end of the stream is not the end of the live: the relay
            // restarts it, or the server stops the job (platform ended, Stop,
            // guard). Only that stop clears the overlay.
            const schedule = typeof params.setTimeout === 'function' ? params.setTimeout : setTimeout;
            let reconnecting = false;
            const reconnect = () => {
                if (reconnecting || state.activePlayableElement !== playableElement) {
                    return;
                }
                reconnecting = true;
                schedule(() => {
                    reconnecting = false;
                    if (state.activePlayableElement !== playableElement) {
                        return;
                    }
                    playableElement.src = mediaUrl;
                    if (typeof playableElement.load === 'function') {
                        playableElement.load();
                    }
                    Promise.resolve(playableElement.play()).catch((error) => {
                        params.logAutoplayError('Live reconnection failed:', error);
                    });
                }, LIVE_RECONNECT_DELAY_MS);
            };
            playableElement.addEventListener('ended', reconnect);
            playableElement.addEventListener('error', reconnect);
            return relayout;
        }
        // The playback ends with the media: the overlay leaves the screen as
        // soon as the video (or the sound) reaches its own end, whatever the
        // duration of the job.
        playableElement.addEventListener('ended', () => {
            params.clearOverlay();
        }, { once: true });
        return relayout;
    }
    return {
        renderMedia,
    };
}
