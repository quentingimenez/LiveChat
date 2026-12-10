import { attachLoadingIndicator } from '../../../app/core/media-loading.js';
import { createProgressivePlayer } from '../../../app/core/progressive-player.js';
import { progressiveBaseSec } from '../../../app/core/progressive-window.js';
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
// Delay before a live reconnects to the server's relay after its stream broke
// (the relay restarts the platform stream and serves it again).
export const LIVE_RECONNECT_DELAY_MS = 1500;
// A copy of the picture on screen, as an image URL, or `null` for a media
// without one (a sound) or one the page may not read.
function copyOfPicture(params, element) {
    const page = params.document ?? globalThis.document;
    const width = element.videoWidth;
    const height = element.videoHeight;
    if (!page || !(width > 0) || !(height > 0)) {
        return null;
    }
    try {
        const canvas = page.createElement('canvas');
        canvas.width = width;
        canvas.height = height;
        canvas.getContext('2d').drawImage(element, 0, 0, width, height);
        return canvas.toDataURL('image/jpeg');
    }
    catch {
        return null;
    }
}
// The server served the complete file of a progressive media (its ingestion
// ended): the element plays it as any ready media, from `positionSec`, and a
// later seek moves inside it.
//
// A new source blanks the element until it shows a picture of its own: the
// last picture stays on screen meanwhile, as the poster of the element.
function playDirect(params, state, element, srcUrl, positionSec) {
    if (state.activePlayableElement !== element) {
        return;
    }
    state.progressive = null;
    const poster = copyOfPicture(params, element);
    if (poster !== null) {
        element.poster = poster;
    }
    // The picture of the file, at the position, is on screen: once sought,
    // else once loaded (a seek shows the start of the file first).
    const shown = () => element.removeAttribute('poster');
    element.addEventListener('loadedmetadata', () => {
        if (element.currentTime !== positionSec) {
            element.currentTime = positionSec;
            element.addEventListener('seeked', shown, { once: true });
        }
        else {
            element.addEventListener('loadeddata', shown, { once: true });
        }
    }, { once: true });
    element.src = srcUrl;
    if (state.guildPaused === true) {
        return;
    }
    Promise.resolve(element.play()).catch((error) => {
        params.logAutoplayError('Complete media play failed:', error);
    });
}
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
        // A new media render supersedes the progressive player of the previous
        // one; a play that renders no media resets it at the next render.
        state.progressive?.player?.destroy();
        state.progressive = null;
        const mediaUrl = params.buildAuthorizedMediaUrl(mediaPayload.url);
        params.setActiveObjectUrl(null);
        const element = params.createMediaElement(mediaPayload.kind);
        params.attachMediaDiagnostics(element, {
            mediaUrl,
            mediaKind: mediaPayload.kind,
            jobId: resolveJobId(params.payload?.jobId),
        });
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
        // A live is played from where its stream is now: it has no offset, no
        // end and no pause of its own (see docs/directs-live.md).
        const isLive = mediaPayload.kind === 'live';
        const schedule = typeof params.setTimeout === 'function' ? params.setTimeout : setTimeout;
        const cancelScheduled = typeof params.clearTimeout === 'function' ? params.clearTimeout : clearTimeout;
        // A media still being received plays through its own player, which
        // keeps every window it fetched: the element never changes source.
        const progressiveBase = isLive ? null : progressiveBaseSec(mediaPayload);
        if (progressiveBase !== null) {
            const player = createProgressivePlayer({
                element,
                url: mediaUrl,
                baseSec: progressiveBase,
                durationSec: mediaPayload.durationSec,
                // The page itself provides Media Source, `fetch` and timers.
                env: params.progressiveEnv || globalThis,
                onDirect: (srcUrl, positionSec) => {
                    playDirect(params, state, element, srcUrl, positionSec);
                },
                log: params.logMediaWarning,
            });
            // Without Media Source Extensions the stream plays as it comes,
            // without seeking.
            if (player === null) {
                element.src = mediaUrl;
            }
            state.progressive = { url: mediaUrl, baseSec: progressiveBase, player };
        }
        else {
            element.src = mediaUrl;
        }
        let relayout = null;
        let loading = null;
        // What the media shows on screen: a sound shows its picture, if any.
        let shown = mediaPayload.kind !== 'audio';
        // An audio with a picture shows it while it plays. It comes first so
        // the header layout measures it as the media.
        if (mediaPayload.kind === 'audio' && typeof mediaPayload.artworkUrl === 'string' && mediaPayload.artworkUrl !== '') {
            shown = true;
            const artwork = document.createElement('img');
            artwork.className = 'overlay-media-artwork';
            artwork.alt = '';
            artwork.addEventListener('load', () => {
                params.scheduleMediaHeaderLayout();
            }, { once: true });
            artwork.addEventListener('error', () => {
                artwork.remove();
                // Nothing of the sound is left on screen for the spinner.
                loading?.node.remove();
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
            state.progressive?.player?.destroy();
            state.progressive = null;
            return relayout;
        }
        params.scheduleMediaHeaderLayout();
        params.applyVolume();
        if (mediaPayload.kind === 'image') {
            return applyDisplayScale(params, element, targetContainer, mediaPayload);
        }
        // Every played media that shows a picture has a spinner over it while
        // it waits for data; it comes after the media, which the header layout
        // measures as the first child.
        const loadingDocument = params.document ?? globalThis.document;
        loading = loadingDocument && shown
            ? attachLoadingIndicator({
                element,
                container: targetContainer,
                document: loadingDocument,
                setTimeout: schedule,
                clearTimeout: cancelScheduled,
            })
            : null;
        // A video takes the scale before it plays: its first frame already has
        // the size the overlay will show.
        if (mediaPayload.kind === 'video' || isLive) {
            relayout = applyDisplayScale(params, element, targetContainer, mediaPayload);
        }
        const playableElement = element;
        params.setActivePlayableElement(playableElement);
        // A progressive stream already begins at its position: seeking again
        // with the legacy offset would skip a second time inside it.
        if (!isLive && progressiveBase === null) {
            params.applyMediaStartOffset(playableElement, params.resolveStartOffsetSec(mediaPayload));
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
            let reconnecting = false;
            const reconnect = () => {
                if (reconnecting || state.activePlayableElement !== playableElement) {
                    return;
                }
                reconnecting = true;
                // The element reports nothing during the delay: the spinner is
                // held until the stream plays again.
                loading?.hold();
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
