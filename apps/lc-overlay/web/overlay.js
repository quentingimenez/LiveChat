(() => {
  const overlayLegacyUtils = window.__overlayLegacyUtils;
  const overlayLegacyMediaDomUtils = window.__overlayLegacyMediaDomUtils;
  const overlayLegacyMediaFrameUtils = window.__overlayLegacyMediaFrameUtils;
  const overlayLegacyMediaFrameLayoutUtils = window.__overlayLegacyMediaFrameLayoutUtils;
  const overlayLegacyMediaRenderUtils = window.__overlayLegacyMediaRenderUtils;
  const overlayLegacyPlayFlowUtils = window.__overlayLegacyPlayFlowUtils;
  const overlayLegacyCountdownUtils = window.__overlayLegacyCountdownUtils;
  const overlayLegacyPlaybackUtils = window.__overlayLegacyPlaybackUtils;
  const overlayLegacyPlaybackSessionUtils = window.__overlayLegacyPlaybackSessionUtils;
  const overlayLegacyBootstrapUtils = window.__overlayLegacyBootstrapUtils;
  const overlayLegacyOverlayResetUtils = window.__overlayLegacyOverlayResetUtils;
  const overlayLegacyDiagnosticsUtils = window.__overlayLegacyDiagnosticsUtils;
  const overlayLegacyMediaOffsetUtils = window.__overlayLegacyMediaOffsetUtils;
  const overlayLegacyInlineVideoUtils = window.__overlayLegacyInlineVideoUtils;
  const overlayLegacyTextUtils = window.__overlayLegacyTextUtils;
  const overlayLegacyTwitterWidgetsUtils = window.__overlayLegacyTwitterWidgetsUtils;
  const overlayLegacyTweetCardPlaybackUtils = window.__overlayLegacyTweetCardPlaybackUtils;
  const overlayLegacyTweetCardUtils = window.__overlayLegacyTweetCardUtils;
  const overlayLegacyTweetCardRendererUtils = window.__overlayLegacyTweetCardRendererUtils;
  const overlayLegacyRuntimeInputsUtils = window.__overlayLegacyRuntimeInputsUtils;
  const overlayLegacyRuntimeMediaFrameHandlersUtils = window.__overlayLegacyRuntimeMediaFrameHandlersUtils;
  const overlayLegacyRuntimePlaybackCountdownHandlersUtils = window.__overlayLegacyRuntimePlaybackCountdownHandlersUtils;
  const overlayLegacyRuntimeRenderHandlersUtils = window.__overlayLegacyRuntimeRenderHandlersUtils;

  const runtimeInputs = overlayLegacyRuntimeInputsUtils.createRuntimeInputs(document);
  const { nodes, state, constants } = runtimeInputs;

  const mediaFrameHandlers = overlayLegacyRuntimeMediaFrameHandlersUtils.createRuntimeMediaFrameHandlers({
    nodes,
    state,
    mediaFrameUtils: overlayLegacyMediaFrameUtils,
    mediaFrameLayoutUtils: overlayLegacyMediaFrameLayoutUtils,
    setTimeout: (callback, delayMs) => window.setTimeout(callback, delayMs),
    clearTimeout: (timeoutId) => window.clearTimeout(timeoutId),
    requestAnimationFrame:
      typeof window.requestAnimationFrame === 'function'
        ? (callback) => window.requestAnimationFrame(() => callback())
        : null,
    cancelAnimationFrame:
      typeof window.cancelAnimationFrame === 'function' ? (id) => window.cancelAnimationFrame(id) : null,
  });

  const playbackCountdownHandlers =
    overlayLegacyRuntimePlaybackCountdownHandlersUtils.createRuntimePlaybackCountdownHandlers({
      nodes,
      state,
      utils: overlayLegacyUtils,
      countdownUtils: overlayLegacyCountdownUtils,
      playbackUtils: overlayLegacyPlaybackUtils,
      playbackSessionUtils: overlayLegacyPlaybackSessionUtils,
      overlayResetUtils: overlayLegacyOverlayResetUtils,
      clearMediaHeaderLayoutRaf: mediaFrameHandlers.clearMediaHeaderLayoutRaf,
      resetMediaFrameState: mediaFrameHandlers.resetMediaFrameState,
      scheduleMediaHeaderLayout: mediaFrameHandlers.scheduleMediaHeaderLayout,
      reportPlaybackState: window.livechatOverlay?.reportPlaybackState || null,
      reportPlaybackStop: window.livechatOverlay?.reportPlaybackStop || null,
      setTimeout: (callback, delayMs) => window.setTimeout(callback, delayMs),
      clearTimeout: (timeoutId) => window.clearTimeout(timeoutId),
      setInterval: (callback, delayMs) => window.setInterval(callback, delayMs),
      clearInterval: (intervalId) => window.clearInterval(intervalId),
      nowMs: () => Date.now(),
      logDebug: (message) => {
        console.debug(message);
      },
    });

  const renderHandlers = overlayLegacyRuntimeRenderHandlersUtils.createRuntimeRenderHandlers({
    nodes,
    state,
    constants,
    textUtils: overlayLegacyTextUtils,
    mediaDomUtils: overlayLegacyMediaDomUtils,
    mediaRenderUtils: overlayLegacyMediaRenderUtils,
    inlineVideoUtils: overlayLegacyInlineVideoUtils,
    utils: overlayLegacyUtils,
    tweetCardPlaybackUtils: overlayLegacyTweetCardPlaybackUtils,
    tweetCardUtils: overlayLegacyTweetCardUtils,
    tweetCardRendererUtils: overlayLegacyTweetCardRendererUtils,
    twitterWidgetsUtils: overlayLegacyTwitterWidgetsUtils,
    diagnosticsUtils: overlayLegacyDiagnosticsUtils,
    mediaOffsetUtils: overlayLegacyMediaOffsetUtils,
    bootstrapUtils: overlayLegacyBootstrapUtils,
    playFlowUtils: overlayLegacyPlayFlowUtils,
    ensureMediaFrame: mediaFrameHandlers.ensureMediaFrame,
    scheduleMediaHeaderLayout: mediaFrameHandlers.scheduleMediaHeaderLayout,
    clearOverlay: playbackCountdownHandlers.clearOverlay,
    startPlaybackSession: playbackCountdownHandlers.startPlaybackSession,
    startCountdown: playbackCountdownHandlers.startCountdown,
    clearCountdown: playbackCountdownHandlers.clearCountdown,
    resumeCountdown: playbackCountdownHandlers.resumeCountdown,
    pauseCountdown: playbackCountdownHandlers.pauseCountdown,
    seekCountdown: playbackCountdownHandlers.seekCountdown,
    setPlaybackState: playbackCountdownHandlers.setPlaybackState,
    isCountdownPaused: () => state.countdownState.paused === true,
    setTimeout: (callback, delayMs) => setTimeout(() => callback(), delayMs),
    reportError: window.livechatOverlay?.reportError || null,
    requestGuildPause: (paused) => {
      const payload = { paused };
      if (typeof state.activeGuildId === 'string') {
        payload.guildId = state.activeGuildId;
      }
      const remainingMs = playbackCountdownHandlers.getRemainingCountdownMs();
      if (typeof remainingMs === 'number' && Number.isFinite(remainingMs)) {
        payload.remainingMs = Math.max(0, Math.round(remainingMs));
      }
      return window.livechatOverlay?.requestGuildPause?.(payload);
    },
    logWarning: (message, error) => {
      console.warn(message, error?.message || error);
    },
    logError: (message, error) => {
      console.error(message, error);
    },
  });

  // Publish the caption footer height on the media frame so the stylesheet can
  // shrink the media to the space left on screen (see --overlay-media-max-height
  // in styles/overlay/base.css). Only the caption box is resized-observed: its
  // size does not depend on the media size, so updating the variable can never
  // feed back into another observation (no ResizeObserver loop error).
  const watchMediaFooterHeight = () => {
    const mediaLayer = nodes.mediaLayer;
    if (
      !(mediaLayer instanceof HTMLElement) ||
      typeof ResizeObserver !== 'function' ||
      typeof MutationObserver !== 'function'
    ) {
      return;
    }

    let observedCaption = null;

    const syncFooterHeight = () => {
      const frame = mediaLayer.querySelector('.overlay-media-frame');
      if (!(frame instanceof HTMLElement)) {
        return;
      }
      const footer = frame.querySelector('.overlay-media-footer');
      let footerHeightPx = 0;
      if (footer instanceof HTMLElement && footer.style.display !== 'none') {
        const marginTopPx = Number.parseFloat(window.getComputedStyle(footer).marginTop) || 0;
        footerHeightPx = Math.ceil(footer.getBoundingClientRect().height + marginTopPx);
      }
      const nextValue = `${footerHeightPx}px`;
      if (frame.style.getPropertyValue('--overlay-media-footer-height') !== nextValue) {
        frame.style.setProperty('--overlay-media-footer-height', nextValue);
      }
    };

    const resizeObserver = new ResizeObserver(() => syncFooterHeight());

    const mutationObserver = new MutationObserver(() => {
      const caption = mediaLayer.querySelector('.overlay-media-footer-meta');
      if (caption !== observedCaption) {
        if (observedCaption) {
          resizeObserver.unobserve(observedCaption);
        }
        observedCaption = caption instanceof HTMLElement ? caption : null;
        if (observedCaption) {
          resizeObserver.observe(observedCaption);
        }
      }
      syncFooterHeight();
    });
    mutationObserver.observe(mediaLayer, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ['style'],
    });
  };

  watchMediaFooterHeight();

  // Zone placement: the shell turns this window into a clickable one and the
  // editor draws the zone over the screen (overlay://placement).
  const placementEditor = window.__overlayCreatePlacementEditor({
    document,
    window,
    applyLayout: (layout) => {
      overlayLegacyBootstrapUtils.applyOverlayLayout({ root: nodes.overlayRoot, layout });
      renderHandlers.relayoutActiveMedia();
      mediaFrameHandlers.scheduleMediaHeaderLayout();
    },
    finishPlacement: (payload) => window.livechatOverlay.finishPlacement(payload),
  });

  const onSettings = (nextSettings) => {
    renderHandlers.onSettings(nextSettings);
    placementEditor.syncLayout(state.overlayConfig?.layout);
  };

  // A shared frame names the job it was asked for. It can reach this overlay
  // once another job is on screen: that job must not be touched.
  const isForAnotherJob = (payload) => {
    const jobId = overlayLegacyPlaybackUtils.normalizeJobId(payload?.jobId);
    return jobId !== null && jobId !== (state.activePlayback?.jobId ?? null);
  };

  // A stop names the media it was asked for (`jobId`), or at least its guild
  // (purge, revocation). An overlay showing another media keeps it: it may be
  // one media late, or already on the next one. The shell's own stops (overlay
  // disabled, preview ended, guild disconnected) name nothing and remove
  // whatever is shown.
  const isStopForAnotherMedia = (payload) => {
    if (overlayLegacyPlaybackUtils.normalizeJobId(payload?.jobId) !== null) {
      return isForAnotherJob(payload);
    }
    const guildId = typeof payload?.guildId === 'string' && payload.guildId !== '' ? payload.guildId : null;
    return guildId !== null && guildId !== state.activeGuildId;
  };

  // Shared pause/resume: the server sends the same state to every overlay of
  // the guild. The media element is paused/resumed without echoing the event
  // back as a new pause request (see the suppress flags in the media render).
  const onPause = (payload) => {
    const paused = payload?.paused === true;
    const guildId = typeof payload?.guildId === 'string' ? payload.guildId : null;
    if (guildId && typeof state.activeGuildId === 'string' && guildId !== state.activeGuildId) {
      return;
    }
    if (isForAnotherJob(payload)) {
      return;
    }
    state.guildPaused = paused;
    if (paused) {
      playbackCountdownHandlers.pauseCountdown();
      playbackCountdownHandlers.setPlaybackState('paused');
      const element = state.activePlayableElement;
      if (element && element.paused !== true && typeof element.pause === 'function') {
        state.suppressPauseBroadcast = true;
        try {
          element.pause();
        } catch (error) {
          state.suppressPauseBroadcast = false;
          console.warn('Overlay pause failed:', error);
        }
      }
      return;
    }
    playbackCountdownHandlers.resumeCountdown();
    playbackCountdownHandlers.setPlaybackState('playing');
    const element = state.activePlayableElement;
    if (element && typeof element.play === 'function') {
      state.suppressPlayBroadcast = true;
      Promise.resolve(element.play()).catch((error) => {
        state.suppressPlayBroadcast = false;
        console.warn('Overlay resume failed:', error);
      });
    }
  };

  // Shared seek: the server moved the guild playback. Apply the absolute
  // position to the media element and adopt the remaining time; a paused seek
  // stays frozen (the pause itself is applied immediately, without echoing a
  // new pause request back to the server).
  const onSeek = (payload) => {
    const guildId = typeof payload?.guildId === 'string' ? payload.guildId : null;
    if (guildId && typeof state.activeGuildId === 'string' && guildId !== state.activeGuildId) {
      return;
    }
    if (isForAnotherJob(payload)) {
      return;
    }
    const element = state.activePlayableElement;
    const positionMs = Number(payload?.positionMs);
    if (element && Number.isFinite(positionMs) && positionMs >= 0) {
      const targetSec = positionMs / 1000;
      try {
        if (state.progressive) {
          // A media still being received: its player plays what it already
          // holds at once, and fetches the rest while the picture stays. A
          // stream without that player cannot seek.
          state.progressive.player?.seek(targetSec);
        } else {
          element.currentTime = targetSec;
        }
      } catch (error) {
        console.warn('Overlay seek failed:', error);
      }
    }
    const remainingMs = Number(payload?.remainingMs);
    if (Number.isFinite(remainingMs)) {
      playbackCountdownHandlers.seekCountdown(Math.max(0, remainingMs));
    }
    if (payload?.paused !== true) {
      state.guildPaused = false;
      playbackCountdownHandlers.resumeCountdown();
      playbackCountdownHandlers.setPlaybackState('playing');
      // A shared seek is authoritative: if this overlay had drifted to paused
      // (autoplay refusal, missed resume), align it on the shared playback.
      if (element && element.paused === true && typeof element.play === 'function') {
        state.suppressPlayBroadcast = true;
        Promise.resolve(element.play()).catch((error) => {
          state.suppressPlayBroadcast = false;
          console.warn('Overlay seek resume failed:', error);
        });
      }
      return;
    }
    state.guildPaused = true;
    playbackCountdownHandlers.pauseCountdown();
    playbackCountdownHandlers.setPlaybackState('paused');
    if (element && element.paused !== true && typeof element.pause === 'function') {
      state.suppressPauseBroadcast = true;
      try {
        element.pause();
      } catch (error) {
        state.suppressPauseBroadcast = false;
        console.warn('Overlay seek pause failed:', error);
      }
    }
  };

  const onPlacement = (payload) => {
    if (payload && payload.active === true) {
      placementEditor.start(payload.layout || state.overlayConfig?.layout);
    } else {
      placementEditor.stop();
    }
  };
  // Before rendererReady: the shell only starts a placement once it is ready.
  window.livechatOverlay.onPlacement(onPlacement);

  // Once the shell has destroyed a board left closed, WebView2's GPU process
  // gives the board's memory back only when it draws, and an idle overlay
  // draws nothing (windows.rs, overlay://repaint). Two frames of one pixel,
  // almost fully transparent, are enough (one was, when measured); each frame
  // must change it, or there is nothing to draw.
  const REPAINT_FRAMES = 2;
  let repainting = false;
  const repaint = () => {
    if (repainting || !document.body) {
      return;
    }
    repainting = true;
    const pixel = document.createElement('div');
    pixel.style.cssText =
      'position: fixed; left: 0; top: 0; width: 2px; height: 2px; pointer-events: none; z-index: 2147483647';
    document.body.appendChild(pixel);
    let frame = 0;
    const step = () => {
      if (frame === REPAINT_FRAMES) {
        pixel.remove();
        repainting = false;
        return;
      }
      pixel.style.background = frame % 2 === 0 ? 'rgba(1, 1, 1, 0.01)' : 'rgba(2, 2, 2, 0.01)';
      frame += 1;
      window.requestAnimationFrame(step);
    };
    window.requestAnimationFrame(step);
  };
  if (typeof window.livechatOverlay.onRepaint === 'function') {
    window.livechatOverlay.onRepaint(repaint);
  }

  const bootstrap = async () => {
    await overlayLegacyBootstrapUtils.bootstrapOverlay({
      getConfig: () => window.livechatOverlay.getConfig(),
      getCurrentConfig: () => state.overlayConfig,
      overlayRoot: nodes.overlayRoot,
      setConfig: (nextConfig) => {
        state.overlayConfig = nextConfig;
      },
      registerOnPlay: (handler) => {
        window.livechatOverlay.onPlay(handler);
      },
      registerOnStop: (handler) => {
        window.livechatOverlay.onStop(handler);
      },
      registerOnSettings: (handler) => {
        window.livechatOverlay.onSettings(handler);
      },
      registerOnPause: (handler) => {
        window.livechatOverlay.onPause(handler);
      },
      registerOnSeek: (handler) => {
        window.livechatOverlay.onSeek(handler);
      },
      onPlay: async (payload) => {
        await renderHandlers.onPlay(payload);
        // A welcome (or a queued play) while the guild is paused renders the
        // media but keeps it frozen until the resume reaches this overlay.
        if (payload?.paused === true || state.guildPaused === true) {
          state.guildPaused = true;
          playbackCountdownHandlers.pauseCountdown();
          playbackCountdownHandlers.setPlaybackState('paused');
        }
      },
      onStop: (payload) => {
        if (isStopForAnotherMedia(payload)) {
          return;
        }
        playbackCountdownHandlers.clearOverlay({
          reason: overlayLegacyPlaybackUtils.stopReportReason(payload),
        });
      },
      onSettings,
      onPause,
      onSeek,
      addWindowResizeListener: (handler) => {
        window.addEventListener('resize', handler);
      },
      scheduleMediaHeaderLayout: mediaFrameHandlers.scheduleMediaHeaderLayout,
      relayoutActiveMedia: renderHandlers.relayoutActiveMedia,
      ensureTwitterWidgets: renderHandlers.ensureTwitterWidgets,
      rendererReady: () => {
        window.livechatOverlay.rendererReady();
      },
    });
  };

  bootstrap().catch((error) => {
    console.error('Overlay bootstrap failed:', error);
  });
})();
