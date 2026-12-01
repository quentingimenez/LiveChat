//! Configuration de l'ordonnanceur.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lc_protocol::{DEFAULT_LIVE_MAX_DURATION_SEC, LIVE_MAX_DURATION_LIMIT_SEC};
use time::Duration as TimeDuration;

use crate::{
    DEFAULT_PLAYBACK_DURATION_SEC, DEFAULT_RETENTION_HOURS, GUILD_RUN_MAX_ITERATIONS,
    MIN_ACTIVE_PLAYBACK_BUSY_LOCK_MS, PLAYBACK_LOCK_PADDING_MS, PLAYBACK_STALE_RELEASE_GRACE_MS,
    PLAYBACK_STATE_MAX_AGE_MS,
};

/// Configuration complète d'un [`PlaybackEngine`](crate::PlaybackEngine).
///
/// Les valeurs par défaut reproduisent les constantes du scheduler legacy
/// (`server/src/services/playbackScheduler.ts`). L'URL de base des médias est
/// utilisée pour construire l'URL canonique du payload `play` ; le hub
/// WebSocket la remplace par une URL signée par client (cf.
/// `docs/rust/protocol-v2.md` §8).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaybackConfig {
    /// Période de la boucle [`PlaybackEngine::tick`](crate::PlaybackEngine::tick).
    pub tick_interval: Duration,
    /// Durée de lecture par défaut quand un job n'a ni durée ni média.
    pub default_duration_sec: i64,
    /// Rétention des jobs terminés avant purge.
    pub retention: TimeDuration,
    /// Base des URLs média (`{base}/overlay/media/{assetId}`).
    pub api_base_url: String,
    /// Débit minimal de persistance des checkpoints `playback.state`.
    pub state_persist_min_interval: Duration,
    /// Nombre maximal d'itérations par guilde et par passage.
    pub max_guild_iterations: usize,
    /// Marge ajoutée au verrou `busy_until`.
    pub lock_padding_ms: i64,
    /// Délai de grâce avant libération d'un job `PLAYING` dépassé.
    pub stale_release_grace_ms: i64,
    /// Verrou minimal après un `playback.state`.
    pub min_busy_lock_ms: i64,
    /// Âge maximal d'un keep-alive `playback.state` avant de le juger périmé.
    pub state_snapshot_max_age_ms: i64,
    /// Safety guard of a live: its longest play, changed while the engine
    /// runs (administration).
    pub live_guard: LiveGuard,
    /// Autorise la lecture d'un média encore `PROCESSING` (flux progressif).
    ///
    /// Réservé au hub : un job `playOnce` ou board progressif est créé pendant
    /// que le média se télécharge, et le serveur sert les octets au fil de
    /// l'eau. Laisser `false` ailleurs garde la garde « média non prêt ».
    pub allow_processing_assets: bool,
}

/// Longest play of a live, in seconds, shared between the engine and
/// whoever changes it while the engine runs.
///
/// A live has no length of its own: it ends on Stop, when the platform ends
/// it, or when this guard is reached. The value read at dispatch is the one
/// the job keeps. It stays within 1 s and [`LIVE_MAX_DURATION_LIMIT_SEC`].
#[derive(Clone, Debug)]
pub struct LiveGuard(Arc<AtomicU64>);

impl LiveGuard {
    /// Guard of `seconds`, bounded.
    pub fn new(seconds: u64) -> Self {
        Self(Arc::new(AtomicU64::new(Self::bounded(seconds))))
    }

    /// Current guard, in seconds.
    pub fn seconds(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    /// Changes the guard of every live dispatched from now on.
    pub fn set(&self, seconds: u64) {
        self.0.store(Self::bounded(seconds), Ordering::Relaxed);
    }

    fn bounded(seconds: u64) -> u64 {
        seconds.clamp(1, LIVE_MAX_DURATION_LIMIT_SEC)
    }
}

impl Default for LiveGuard {
    fn default() -> Self {
        Self::new(DEFAULT_LIVE_MAX_DURATION_SEC)
    }
}

impl PartialEq for LiveGuard {
    fn eq(&self, other: &Self) -> bool {
        self.seconds() == other.seconds()
    }
}

impl Eq for LiveGuard {}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self {
            tick_interval: Duration::from_millis(500),
            default_duration_sec: DEFAULT_PLAYBACK_DURATION_SEC,
            retention: TimeDuration::hours(DEFAULT_RETENTION_HOURS),
            api_base_url: "http://127.0.0.1:3000".to_owned(),
            state_persist_min_interval: Duration::from_secs(1),
            max_guild_iterations: GUILD_RUN_MAX_ITERATIONS,
            lock_padding_ms: PLAYBACK_LOCK_PADDING_MS,
            stale_release_grace_ms: PLAYBACK_STALE_RELEASE_GRACE_MS,
            min_busy_lock_ms: MIN_ACTIVE_PLAYBACK_BUSY_LOCK_MS,
            state_snapshot_max_age_ms: PLAYBACK_STATE_MAX_AGE_MS,
            live_guard: LiveGuard::default(),
            allow_processing_assets: false,
        }
    }
}

impl PlaybackConfig {
    /// Remplace l'URL de base des médias.
    pub fn with_api_base_url(mut self, api_base_url: impl Into<String>) -> Self {
        self.api_base_url = api_base_url.into();
        self
    }

    /// Remplace la période de la boucle de fond.
    pub fn with_tick_interval(mut self, tick_interval: Duration) -> Self {
        self.tick_interval = tick_interval;
        self
    }

    /// Remplace la rétention des jobs terminés.
    pub fn with_retention(mut self, retention: TimeDuration) -> Self {
        self.retention = retention;
        self
    }

    /// Shares the safety guard of lives with its owner.
    pub fn with_live_guard(mut self, live_guard: LiveGuard) -> Self {
        self.live_guard = live_guard;
        self
    }

    /// Remplace la durée de lecture par défaut.
    pub fn with_default_duration_sec(mut self, default_duration_sec: i64) -> Self {
        self.default_duration_sec = default_duration_sec.max(1);
        self
    }

    /// Autorise la lecture d'un média `PROCESSING` (flux progressif du hub).
    pub fn with_allow_processing_assets(mut self, allow: bool) -> Self {
        self.allow_processing_assets = allow;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_live_guard_is_bounded_and_shared() {
        let guard = LiveGuard::new(0);
        assert_eq!(guard.seconds(), 1);
        let shared = guard.clone();
        shared.set(LIVE_MAX_DURATION_LIMIT_SEC + 1);
        assert_eq!(guard.seconds(), LIVE_MAX_DURATION_LIMIT_SEC);
        guard.set(600);
        assert_eq!(shared.seconds(), 600);
        // The engine config holds the very guard it was given.
        let config = PlaybackConfig::default().with_live_guard(guard.clone());
        guard.set(700);
        assert_eq!(config.live_guard.seconds(), 700);
        // Configs compare their guards by value.
        assert_eq!(
            PlaybackConfig::default().with_live_guard(LiveGuard::new(700)),
            config
        );
        assert_ne!(
            PlaybackConfig::default().with_live_guard(LiveGuard::new(701)),
            config
        );
        assert_eq!(
            LiveGuard::default().seconds(),
            DEFAULT_LIVE_MAX_DURATION_SEC
        );
    }
}
