//! Adaptateurs entre [`crate::AppState`] et les traits [`lc_discord`].
//!
//! | trait | adaptateur |
//! |---|---|
//! | [`lc_discord::MediaBackend`] | [`ServerMediaBackend`] : progressive stream ([`ServerMediaStream`]) or [`MediaService`] (ingestion), and [`crate::media::tts`] (speech) |
//! | [`lc_discord::PlaybackBackend`] | [`ServerPlaybackBackend`] : `playback_jobs` + engine notification, admin stop |
//! | [`lc_discord::MediaBoardBackend`] | [`DbMediaBoardBackend`] : [`crate::media::board::add_to_board`] (quota, pin) |
//! | [`lc_discord::OverlayDirectory`] | [`DbOverlayDirectory`] : active `overlay_clients` with a live socket |

use std::sync::Arc;

use async_trait::async_trait;
use lc_db::Db;
use lc_discord::context::{
    BoardCard, BotConfigSource, ConnectedOverlay, IngestedMedia, MediaAddRequest, MediaBackend,
    MediaBoardBackend, MediaRequest, MediaStream, OverlayDirectory, PlaybackBackend,
    PlaybackJobRequest,
};
use lc_discord::error::MediaLimits;
use lc_discord::{BotConfig, BotError, Lang, MediaError, MediaErrorCode, SpeechFailure};
use lc_domain::entities::PlaybackJob;
use lc_domain::enums::{JobSource, JobStatus};
use lc_domain::ids::PlaybackJobId;
use lc_domain::{Clock, GuildId, MediaAsset, OverlayClient};
use lc_media::config::MediaConfig;
use lc_media::probe::seconds_from_cs;
use lc_protocol::{BoardChange, BoardChangedPayload, ServerMessage};

use crate::app::AppState;
use crate::http::admin::hub::{AdminHub, NoopAdminHub};
use crate::http::overlay::{follow_stream, leave_stream, Ingested, RunningStream};
use crate::media::errors::MediaServiceError;
use crate::media::progressive::WaitingItem;
use crate::media::service::MediaService;
use crate::runtime::Runtime;
use crate::Config;

/// Nombre maximal d'overlays listés par `/overlays` (borne défensive : la
/// réponse Discord est limitée à 4096 caractères par embed).
pub const MAX_OVERLAYS_LISTED: usize = 25;

/// Builds the [`BotConfig`] of the `lc-discord` crate: the frozen [`Config`]
/// fields plus the current values of the hot [`Runtime`] store.
pub fn bot_config_from(config: &Config, runtime: &Runtime) -> BotConfig {
    BotConfig {
        api_url: config.api_url.to_string(),
        lang: Lang::parse(&config.i18n),
        pairing_code_ttl_minutes: saturating_i64(config.pairing_code_ttl_minutes),
        default_duration_sec: saturating_i64(runtime.default_duration()),
        hide_commands_disabled: config.hide_commands_disabled,
        media: MediaLimits {
            max_size_mb: saturating_i64(runtime.media_max_size_mb()),
            max_cache_total_mb: saturating_i64(runtime.media_cache_max_total_mb()),
            max_board_total_mb: saturating_i64(runtime.media_board_max_total_mb()),
        },
    }
}

fn saturating_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Live [`BotConfigSource`] for the Discord runtime: the non-hot fields come
/// from the server [`Config`], the hot ones are read from the [`Runtime`] store
/// on every command.
pub struct ServerBotConfigSource {
    state: AppState,
}

impl ServerBotConfigSource {
    /// Builds the source over the application state's config and runtime store.
    pub fn new(state: AppState) -> Self {
        Self { state }
    }
}

impl BotConfigSource for ServerBotConfigSource {
    fn current(&self) -> BotConfig {
        bot_config_from(self.state.config.as_ref(), self.state.runtime())
    }
}

/// Adaptateurs [`lc_discord::BotContext`] du serveur.
#[derive(Clone)]
pub struct DiscordAdapters {
    media: Arc<dyn MediaBackend>,
    playback: Arc<dyn PlaybackBackend>,
    media_board: Arc<dyn MediaBoardBackend>,
    overlays: Arc<dyn OverlayDirectory>,
}

impl DiscordAdapters {
    /// Assemble des adaptateurs explicites.
    pub fn new(
        media: Arc<dyn MediaBackend>,
        playback: Arc<dyn PlaybackBackend>,
        media_board: Arc<dyn MediaBoardBackend>,
        overlays: Arc<dyn OverlayDirectory>,
    ) -> Self {
        Self {
            media,
            playback,
            media_board,
            overlays,
        }
    }

    /// The server's adapters: media service, playback queue and WebSocket hub
    /// of `state`.
    pub fn for_state(state: &AppState, db: Db) -> Self {
        let hub = Arc::clone(&state.admin_hub);
        Self {
            media: Arc::new(ServerMediaBackend::new(state.clone())),
            playback: Arc::new(ServerPlaybackBackend::new(state.clone(), db.clone())),
            media_board: Arc::new(
                DbMediaBoardBackend::new(db.clone(), Arc::clone(&state.clock))
                    .with_admin_hub(Arc::clone(&hub))
                    .with_runtime_state(state.clone()),
            ),
            overlays: Arc::new(DbOverlayDirectory::new(db).with_admin_hub(hub)),
        }
    }

    /// Adaptateur média courant.
    pub fn media(&self) -> Arc<dyn MediaBackend> {
        Arc::clone(&self.media)
    }

    /// Adaptateur playback courant.
    pub fn playback(&self) -> Arc<dyn PlaybackBackend> {
        Arc::clone(&self.playback)
    }

    /// Adaptateur board média courant.
    pub fn media_board(&self) -> Arc<dyn MediaBoardBackend> {
        Arc::clone(&self.media_board)
    }

    /// Annuaire des overlays connectés.
    pub fn overlays(&self) -> Arc<dyn OverlayDirectory> {
        Arc::clone(&self.overlays)
    }
}

/// Converts a media service error to the bot's localized error.
fn bot_media_error(error: &MediaServiceError) -> MediaError {
    match error.media_error() {
        Some(media_error) => {
            let wanted = media_error.code().as_str();
            let code = MediaErrorCode::ALL
                .iter()
                .copied()
                .find(|code| code.as_str() == wanted)
                .unwrap_or(MediaErrorCode::DownloadFailed);
            MediaError::with_detail(code, media_error.message())
        }
        None => MediaError::with_detail(MediaErrorCode::DownloadFailed, error.to_string()),
    }
}

/// Ingestion through the server's [`MediaService`].
pub struct ServerMediaBackend {
    state: AppState,
}

impl ServerMediaBackend {
    /// Builds the adapter.
    pub fn new(state: AppState) -> Self {
        Self { state }
    }
}

#[async_trait]
impl MediaBackend for ServerMediaBackend {
    async fn ingest_from_source(
        &self,
        request: MediaRequest,
    ) -> Result<Option<IngestedMedia>, MediaError> {
        if !request.has_source() {
            return Ok(None);
        }
        let service =
            MediaService::for_state(&self.state).map_err(|error| bot_media_error(&error))?;
        // A link plays while it is converted, as on the overlay board; a
        // refresh always goes through the full ingestion.
        let raw =
            crate::media::service::ingest_source(request.url.as_deref(), request.media.as_deref())
                .filter(|_| !request.force_refresh);
        if let Some(raw) = raw {
            match self
                .state
                .progressive
                .start(&service, raw, &request.guild_id, self.state.clock.now())
                .await
            {
                Ok(start) => {
                    let Ingested { asset, stream } = Ingested::from(start);
                    let stream = stream.map(|stream| {
                        Box::new(ServerMediaStream {
                            state: self.state.clone(),
                            guild_id: request.guild_id.clone(),
                            stream: Some(stream),
                        }) as Box<dyn MediaStream>
                    });
                    return Ok(Some(IngestedMedia { asset, stream }));
                }
                Err(error) => {
                    tracing::debug!(
                        error = %error,
                        url = %raw,
                        "flux progressif indisponible : ingestion classique"
                    );
                }
            }
        }
        match service
            .ingest(
                request.url.as_deref(),
                request.media.as_deref(),
                request.force_refresh,
            )
            .await
        {
            Ok(asset) => Ok(Some(IngestedMedia::ready(asset))),
            Err(error) => {
                tracing::warn!(%error, "ingestion d'un média Discord échouée");
                Err(bot_media_error(&error))
            }
        }
    }

    async fn ingest_speech(&self, lang: Lang, text: &str) -> Result<MediaAsset, SpeechFailure> {
        crate::media::tts::ingest_speech(&self.state, lang, text).await
    }
}

/// A progressive stream opened (or joined) by a Discord command.
pub struct ServerMediaStream {
    state: AppState,
    guild_id: GuildId,
    /// Taken by `placed`; still there on drop means nothing was placed.
    stream: Option<RunningStream>,
}

#[async_trait]
impl MediaStream for ServerMediaStream {
    async fn placed(mut self: Box<Self>, card: Option<BoardCard>) {
        let Some(stream) = self.stream.take() else {
            return;
        };
        let item = card.map(|card| WaitingItem {
            id: card.item_id,
            created: card.created,
        });
        follow_stream(&self.state, &self.guild_id, stream, item).await;
    }
}

impl Drop for ServerMediaStream {
    fn drop(&mut self) {
        let Some(stream) = self.stream.take() else {
            return;
        };
        // Nothing was placed: give the stream up unless another add joined it.
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let state = self.state.clone();
                drop(handle.spawn(async move { leave_stream(&state, stream).await }));
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    guild_id = self.guild_id.as_str(),
                    "flux progressif Discord lâché hors runtime : abandon impossible"
                );
            }
        }
    }
}

/// Playback queue of the server: the job is stored and the engine notified,
/// exactly like `POST /ingest`.
pub struct ServerPlaybackBackend {
    state: AppState,
    db: Db,
}

impl ServerPlaybackBackend {
    /// Builds the adapter.
    pub fn new(state: AppState, db: Db) -> Self {
        Self { state, db }
    }
}

#[async_trait]
impl PlaybackBackend for ServerPlaybackBackend {
    async fn enqueue(&self, request: PlaybackJobRequest) -> Result<(), BotError> {
        let now = self.state.clock.now();
        // The exact duration wins when the request carries it; a legacy
        // request without it keeps the whole-seconds behaviour, and
        // `duration_sec` is always its rounded-up display value.
        let duration_cs = request
            .duration_cs
            .filter(|centiseconds| *centiseconds > 0)
            .unwrap_or_else(|| request.duration_sec.max(1).saturating_mul(100));
        let duration_sec = seconds_from_cs(duration_cs);
        let job = PlaybackJob {
            id: PlaybackJobId::new_v4(),
            guild_id: request.guild_id,
            media_asset_id: request.media_asset_id,
            text: request.text,
            show_text: request.show_text,
            author_name: request.author_name,
            author_image: request.author_image,
            duration_sec,
            duration_cs: Some(duration_cs),
            source: JobSource::Discord,
            status: JobStatus::Pending,
            resume_offset_sec: request.resume_offset_sec.max(0),
            start_offset_cs: None,
            last_playback_state_at: None,
            submission_date: now,
            execution_date: now,
            scheduled_at: now,
            started_at: None,
            finished_at: None,
        };
        self.db.playback_jobs().create(&job).await?;
        crate::media::hook::notify_ingested(&job).await;
        tracing::info!(
            job_id = %job.id.to_canonical(),
            guild_id = job.guild_id.as_str(),
            source = %request.source,
            "job de lecture créé par une commande Discord"
        );
        Ok(())
    }

    async fn stop_guild(&self, guild_id: &GuildId) -> Result<u64, BotError> {
        let stop = crate::http::admin::stop_guild_playback(&self.state, &self.db, guild_id, false)
            .await
            .map_err(|error| BotError::Playback(format!("{error:?}")))?;
        Ok(stop.released_playing_jobs)
    }
}

/// Adaptateur board média (`/media-add`) : same rules as the board's HTTP
/// import (quota, pinned media, embedded cover).
pub struct DbMediaBoardBackend {
    db: Db,
    clock: Arc<dyn Clock>,
    hub: Arc<dyn AdminHub>,
    media_config: MediaConfig,
    /// Live application state; when set, the media config is rebuilt on every
    /// use so the hot limits apply without restarting the bot.
    state: Option<AppState>,
}

impl DbMediaBoardBackend {
    /// Construit l'adaptateur (hub inerte, configuration média par défaut).
    pub fn new(db: Db, clock: Arc<dyn Clock>) -> Self {
        Self {
            db,
            clock,
            hub: Arc::new(NoopAdminHub),
            media_config: MediaConfig::default(),
            state: None,
        }
    }

    /// Injects the real WebSocket hub used to broadcast `board.changed`.
    #[must_use]
    pub fn with_admin_hub(mut self, hub: Arc<dyn AdminHub>) -> Self {
        self.hub = hub;
        self
    }

    /// Media configuration (board quota).
    #[must_use]
    pub fn with_media_config(mut self, media_config: MediaConfig) -> Self {
        self.media_config = media_config;
        self
    }

    /// Rebuilds the media configuration from this live state on every use.
    #[must_use]
    pub fn with_runtime_state(mut self, state: AppState) -> Self {
        self.state = Some(state);
        self
    }

    fn current_media_config(&self) -> MediaConfig {
        self.state.as_ref().map_or_else(
            || self.media_config.clone(),
            crate::media::settings::media_config_for_state,
        )
    }
}

#[async_trait]
impl MediaBoardBackend for DbMediaBoardBackend {
    async fn add_to_board(&self, request: MediaAddRequest) -> Result<BoardCard, BotError> {
        let Some(asset) = self.db.media_assets().get(request.media_asset_id).await? else {
            return Err(BotError::Media(MediaError::new(
                MediaErrorCode::MediaNotFound,
            )));
        };
        let media_config = self.current_media_config();
        let result = crate::media::board::add_to_board_at(
            &self.db,
            &media_config,
            &request.guild_id,
            &asset,
            request.title.as_deref(),
            request.created_by_discord_user_id.as_deref(),
            request.created_by_name.as_deref(),
            request.display_duration_sec,
            request.start_offset_cs,
            self.clock.now(),
        )
        .await
        .map_err(|error| match error {
            MediaServiceError::Database(db_error) => BotError::Db(db_error),
            other => BotError::Media(bot_media_error(&other)),
        })?;
        if result.created {
            self.hub.broadcast_to_guild(
                &result.item.guild_id,
                ServerMessage::BoardChanged(BoardChangedPayload {
                    change: BoardChange::Added,
                    item_id: result.item.id.to_canonical(),
                }),
            );
        }
        Ok(BoardCard {
            item_id: result.item.id,
            created: result.created,
        })
    }
}

/// Adaptateur [`OverlayDirectory`] : active overlay clients of the guild that
/// have a live WebSocket on the hub. Without a hub (tests) every active client
/// is listed.
pub struct DbOverlayDirectory {
    db: Db,
    hub: Option<Arc<dyn AdminHub>>,
}

impl DbOverlayDirectory {
    /// Construit l'annuaire.
    pub fn new(db: Db) -> Self {
        Self { db, hub: None }
    }

    /// Lists only the clients connected to this hub.
    #[must_use]
    pub fn with_admin_hub(mut self, hub: Arc<dyn AdminHub>) -> Self {
        self.hub = Some(hub);
        self
    }
}

#[async_trait]
impl OverlayDirectory for DbOverlayDirectory {
    async fn list_connected(&self, guild_id: &GuildId) -> Result<Vec<ConnectedOverlay>, BotError> {
        let clients: Vec<OverlayClient> = self.db.overlay_clients().list_by_guild(guild_id).await?;

        Ok(clients
            .into_iter()
            .filter(OverlayClient::is_active)
            .filter(|client| {
                self.hub
                    .as_ref()
                    .is_none_or(|hub| hub.is_connected(&client.id.as_uuid()))
            })
            .take(MAX_OVERLAYS_LISTED)
            .map(|client| ConnectedOverlay {
                client_id: client.id.to_canonical(),
                label: client.label,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::future::Future;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::{Duration as StdDuration, Instant};

    use lc_db::{Db, DbConfig};
    use lc_discord::context::{
        BoardCard, IngestedMedia, MediaAddRequest, MediaBackend, MediaBoardBackend, MediaRequest,
        OverlayDirectory,
    };
    use lc_discord::{BotConfigSource, BotContext, BotError, DbBotContext, MediaErrorCode};
    use lc_domain::{
        FixedClock, Guild, GuildId, MediaAsset, MediaAssetId, MediaBoardItem, MediaBoardItemId,
        MediaKind, MediaStatus, OverlayClient, OverlayClientId, OverlaySessionMode,
    };
    use tempfile::TempDir;
    use time::UtcDateTime;
    use tokio::sync::Semaphore;

    use crate::media::progressive_fake::{ProgressivePlan, TestProgressiveOpener};
    use crate::runtime::{Runtime, RuntimeOverrides};
    use crate::Config;

    use super::{
        bot_config_from, DbMediaBoardBackend, DbOverlayDirectory, DiscordAdapters,
        ServerBotConfigSource,
    };

    fn config_with(pairs: &[(&str, &str)]) -> Config {
        let mut entries = vec![("API_URL".to_owned(), "http://localhost:3333".to_owned())];
        entries.extend(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
        );
        Config::from_pairs(entries).unwrap()
    }

    fn sample_now() -> UtcDateTime {
        time::macros::utc_datetime!(2024-01-02 3:04:05)
    }

    fn guild_id() -> GuildId {
        GuildId::parse("424242424242424242").unwrap()
    }

    async fn insert_guild(db: &Db) {
        db.guilds()
            .upsert(&Guild {
                id: guild_id(),
                name: Some("Guilde test".to_owned()),
                busy_until: None,
                default_media_time: None,
                max_media_time: None,
                display_media_full: false,
            })
            .await
            .unwrap();
    }

    async fn insert_asset(db: &Db, at: UtcDateTime) -> MediaAssetId {
        let id = MediaAssetId::new_v4();
        db.media_assets()
            .insert(&MediaAsset {
                id,
                source_hash: format!("hash-{id}"),
                source_url: "https://example.test/media.png".to_owned(),
                source_title: None,
                kind: MediaKind::Image,
                mime: "image/png".to_owned(),
                duration_sec: None,
                duration_cs: None,
                width: Some(640),
                height: Some(480),
                is_vertical: false,
                crop: None,
                storage_path: "media/media.png".to_owned(),
                size_bytes: 1024,
                status: MediaStatus::Ready,
                error: None,
                last_accessed_at: at,
                expires_at: at + time::Duration::days(1),
                created_at: at,
            })
            .await
            .unwrap();
        id
    }

    async fn insert_overlay(
        db: &Db,
        label: &str,
        mode: OverlaySessionMode,
        at: UtcDateTime,
    ) -> OverlayClientId {
        let client = OverlayClient {
            id: OverlayClientId::new_v4(),
            guild_id: guild_id(),
            label: label.to_owned(),
            token_hash: format!("hash-{label}"),
            session_mode: mode,
            default_author_name: Some("Overlay".to_owned()),
            default_author_image: None,
            created_by_discord_user_id: Some("424242424242424242".to_owned()),
            device_hash: None,
            last_seen_at: Some(at),
            created_at: at,
            revoked_at: None,
        };
        let id = client.id;
        db.overlay_clients().create(&client).await.unwrap();
        id
    }

    #[test]
    fn bot_config_reflete_les_variables_serveur() {
        let config = config_with(&[
            ("I18N", "en"),
            ("PAIRING_CODE_TTL_MINUTES", "12"),
            ("DEFAULT_DURATION", "9"),
            ("HIDE_COMMANDS_DISABLED", "true"),
            ("MEDIA_MAX_SIZE_MB", "143"),
            ("MEDIA_CACHE_MAX_TOTAL_MB", "2048"),
            ("MEDIA_BOARD_MAX_TOTAL_MB", "4096"),
        ]);
        let runtime = Runtime::new(Arc::new(config.clone()));
        let bot = bot_config_from(&config, &runtime);
        assert_eq!(bot.api_url, "http://localhost:3333/");
        assert_eq!(bot.lang, lc_discord::Lang::En);
        assert_eq!(bot.pairing_code_ttl_minutes, 12);
        assert_eq!(bot.default_duration_sec, 9);
        assert!(bot.hide_commands_disabled);
        assert_eq!(bot.media.max_size_mb, 143);
        assert_eq!(bot.media.max_cache_total_mb, 2048);
        assert_eq!(bot.media.max_board_total_mb, 4096);
    }

    #[test]
    fn bot_config_valeurs_par_defaut_legacy() {
        let config = config_with(&[]);
        let runtime = Runtime::new(Arc::new(config.clone()));
        let bot = bot_config_from(&config, &runtime);
        assert_eq!(bot.lang, lc_discord::Lang::Fr);
        assert_eq!(bot.pairing_code_ttl_minutes, 5);
        assert_eq!(bot.default_duration_sec, 5);
        assert!(!bot.hide_commands_disabled);
        assert_eq!(bot.media.max_size_mb, 2048);
        assert_eq!(bot.media.max_cache_total_mb, 5120);
        assert_eq!(bot.media.max_board_total_mb, 15360);
    }

    #[test]
    fn bot_config_follows_the_hot_runtime_values() {
        let config = config_with(&[]);
        let runtime = Runtime::new(Arc::new(config.clone()));
        runtime.apply(RuntimeOverrides {
            default_duration: Some(17),
            media_max_size_mb: Some(11),
            media_cache_max_total_mb: Some(22),
            media_board_max_total_mb: Some(33),
            ..RuntimeOverrides::default()
        });

        let bot = bot_config_from(&config, &runtime);
        assert_eq!(bot.default_duration_sec, 17);
        assert_eq!(bot.media.max_size_mb, 11);
        assert_eq!(bot.media.max_cache_total_mb, 22);
        assert_eq!(bot.media.max_board_total_mb, 33);
    }

    #[tokio::test]
    async fn server_bot_config_source_reads_the_hot_values_on_every_use() {
        let (shutdown, _signal) = crate::shutdown::Shutdown::new();
        let state = crate::app::AppState::new(Arc::new(config_with(&[])), None, shutdown);
        let source = ServerBotConfigSource::new(state.clone());
        assert_eq!(source.current().default_duration_sec, 5);

        state.runtime().apply(RuntimeOverrides {
            default_duration: Some(21),
            media_board_max_total_mb: Some(44),
            ..RuntimeOverrides::default()
        });
        let bot = source.current();
        assert_eq!(bot.default_duration_sec, 21);
        assert_eq!(bot.media.max_board_total_mb, 44);
    }

    #[tokio::test]
    async fn media_board_cree_puis_detecte_le_doublon() {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        insert_guild(&db).await;
        let asset = insert_asset(&db, sample_now()).await;
        let backend = DbMediaBoardBackend::new(db.clone(), Arc::new(FixedClock::new(sample_now())));
        let request = MediaAddRequest {
            guild_id: guild_id(),
            media_asset_id: asset,
            title: Some("Titre".to_owned()),
            created_by_discord_user_id: Some("424242424242424242".to_owned()),
            created_by_name: Some("Alice".to_owned()),
            display_duration_sec: None,
            start_offset_cs: None,
        };
        let first = backend.add_to_board(request.clone()).await.unwrap();
        let second = backend.add_to_board(request).await.unwrap();
        assert!(first.created);
        assert!(!second.created);
        assert_eq!(second.item_id, first.item_id);
        let items = db.media_board().list_by_guild(&guild_id()).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, first.item_id);
        assert_eq!(items[0].title.as_deref(), Some("Titre"));
        assert_eq!(items[0].created_by_name.as_deref(), Some("Alice"));
        assert_eq!(items[0].created_at, sample_now());
    }

    #[tokio::test]
    async fn media_board_backend_follows_the_hot_board_quota() {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        insert_guild(&db).await;
        let asset = insert_asset(&db, sample_now()).await;
        let state = test_state(&db);
        let adapters = DiscordAdapters::for_state(&state, db.clone());
        let backend = adapters.media_board();
        let request = MediaAddRequest {
            guild_id: guild_id(),
            media_asset_id: asset,
            title: None,
            created_by_discord_user_id: None,
            created_by_name: Some("Alice".to_owned()),
            display_duration_sec: None,
            start_offset_cs: None,
        };

        // No guild quota: the server-wide hot limit applies. Zero megabytes
        // leaves no room for the 1 KiB asset.
        state.runtime().apply(RuntimeOverrides {
            media_board_max_total_mb: Some(0),
            ..RuntimeOverrides::default()
        });
        let error = backend.add_to_board(request).await.unwrap_err();
        let BotError::Media(media) = error else {
            panic!("media error expected, got {error:?}");
        };
        assert_eq!(media.code, MediaErrorCode::BoardStorageLimitReached);
    }

    #[tokio::test]
    async fn overlay_directory_ignore_les_clients_revoques() {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        insert_guild(&db).await;
        let at = sample_now();
        let active = insert_overlay(&db, "Salon", OverlaySessionMode::Normal, at).await;
        let revoked = insert_overlay(&db, "Vieux", OverlaySessionMode::InviteReadOnly, at).await;
        db.overlay_clients().revoke(revoked, at).await.unwrap();

        let directory = DbOverlayDirectory::new(db.clone());
        let listed = directory.list_connected(&guild_id()).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].client_id, active.to_canonical());
        assert_eq!(listed[0].label, "Salon");
    }

    #[tokio::test]
    async fn db_bot_context_utilise_les_adaptateurs() {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        let (shutdown, _signal) = crate::shutdown::Shutdown::new();
        let state =
            crate::app::AppState::new(Arc::new(config_with(&[])), Some(db.clone()), shutdown)
                .with_clock(Arc::new(FixedClock::new(sample_now())));
        let adapters = DiscordAdapters::for_state(&state, db.clone());
        let source = Arc::new(ServerBotConfigSource::new(state));
        let context = DbBotContext::with_clock(
            db,
            FixedClock::new(sample_now()),
            source,
            adapters.media(),
            adapters.playback(),
            adapters.media_board(),
            adapters.overlays(),
            Arc::new(lc_domain::rights::RightsTable::new()),
        );
        assert_eq!(context.config().pairing_code_ttl_minutes, 5);
        assert_eq!(context.clock().now(), sample_now());
        assert_eq!(context.config().media.max_board_total_mb, 15360);
    }

    fn test_state(db: &Db) -> crate::app::AppState {
        let (shutdown, _signal) = crate::shutdown::Shutdown::new();
        crate::app::AppState::new(Arc::new(config_with(&[])), Some(db.clone()), shutdown)
            .with_clock(Arc::new(FixedClock::new(sample_now())))
    }

    #[tokio::test]
    async fn playback_backend_queues_a_pending_job() {
        use lc_discord::context::{PlaybackBackend, PlaybackJobRequest};

        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        insert_guild(&db).await;
        let backend = super::ServerPlaybackBackend::new(test_state(&db), db.clone());
        backend
            .enqueue(PlaybackJobRequest {
                guild_id: guild_id(),
                media_asset_id: None,
                text: Some("salut".to_owned()),
                show_text: true,
                author_name: Some("john".to_owned()),
                author_image: None,
                duration_sec: 7,
                duration_cs: None,
                resume_offset_sec: 0,
                source: "discord_send_command".to_owned(),
            })
            .await
            .unwrap();
        let pending = db
            .playback_jobs()
            .list_pending_by_guild(&guild_id())
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].text.as_deref(), Some("salut"));
        assert_eq!(pending[0].duration_sec, 7);
        assert_eq!(pending[0].duration_cs, Some(700));
        assert_eq!(pending[0].author_name.as_deref(), Some("john"));
        assert_eq!(backend.stop_guild(&guild_id()).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn playback_backend_keeps_the_exact_media_duration() {
        use lc_discord::context::{PlaybackBackend, PlaybackJobRequest};

        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        insert_guild(&db).await;
        let backend = super::ServerPlaybackBackend::new(test_state(&db), db.clone());
        backend
            .enqueue(PlaybackJobRequest {
                guild_id: guild_id(),
                media_asset_id: None,
                text: None,
                show_text: false,
                author_name: None,
                author_image: None,
                // A 6,4 s media announced as 7 s must stay 640 cs, not 700.
                duration_sec: 7,
                duration_cs: Some(640),
                resume_offset_sec: 0,
                source: "discord_send_command".to_owned(),
            })
            .await
            .unwrap();
        let pending = db
            .playback_jobs()
            .list_pending_by_guild(&guild_id())
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].duration_cs, Some(640));
        assert_eq!(pending[0].duration_sec, 7);
    }

    // -----------------------------------------------------------------------
    // Links played while they are converted (progressive stream)
    // -----------------------------------------------------------------------

    /// State with a temp media storage and a network-free stream opener.
    async fn stream_state(plan: &Arc<ProgressivePlan>) -> (crate::app::AppState, Db, TempDir) {
        let media = TempDir::new().unwrap();
        let media_dir = media.path().join("media");
        std::fs::create_dir_all(&media_dir).unwrap();
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        insert_guild(&db).await;
        let config = config_with(&[
            ("MEDIA_URL_SECRET", "secret-test-discord"),
            ("MEDIA_STORAGE_DIR", &media_dir.to_string_lossy()),
        ]);
        let state = crate::app::AppState::new(
            Arc::new(config),
            Some(db.clone()),
            crate::shutdown::Shutdown::detached(),
        )
        .with_clock(Arc::new(FixedClock::new(sample_now())))
        .with_progressive_opener(Arc::new(TestProgressiveOpener {
            plan: Arc::clone(plan),
        }));
        (state, db, media)
    }

    fn link_request(url: &str, force_refresh: bool) -> MediaRequest {
        MediaRequest::new(guild_id(), Some(url.to_owned()), None, force_refresh)
    }

    async fn ingest_link(state: &crate::app::AppState, url: &str) -> IngestedMedia {
        super::ServerMediaBackend::new(state.clone())
            .ingest_from_source(link_request(url, false))
            .await
            .unwrap()
            .expect("an ingested media")
    }

    /// Bounded wait for `check` to become true.
    async fn wait_for<F, Fut>(what: &str, mut check: F)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = bool>,
    {
        let deadline = Instant::now() + StdDuration::from_secs(10);
        while !check().await {
            assert!(Instant::now() < deadline, "timed out waiting for: {what}");
            tokio::time::sleep(StdDuration::from_millis(5)).await;
        }
    }

    async fn asset_status(db: &Db, id: MediaAssetId) -> MediaStatus {
        db.media_assets().get(id).await.unwrap().unwrap().status
    }

    async fn add_card(db: &Db, asset: MediaAssetId) -> BoardCard {
        let backend = DbMediaBoardBackend::new(db.clone(), Arc::new(FixedClock::new(sample_now())));
        backend
            .add_to_board(MediaAddRequest {
                guild_id: guild_id(),
                media_asset_id: asset,
                title: None,
                created_by_discord_user_id: None,
                created_by_name: Some("Alice".to_owned()),
                display_duration_sec: None,
                start_offset_cs: None,
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_link_streams_and_its_end_starts_once_placed_as_a_job() {
        let gate = Arc::new(Semaphore::new(0));
        let plan = Arc::new(ProgressivePlan::success().with_finish_gate(Arc::clone(&gate)));
        let (state, db, _media) = stream_state(&plan).await;

        let ingested = ingest_link(&state, "https://example.test/job.mp4").await;
        assert_eq!(ingested.asset.status, MediaStatus::Processing);
        assert_eq!(ingested.asset.kind, MediaKind::Video);
        assert_eq!(ingested.asset.duration_cs, Some(4_200));
        assert_eq!(ingested.asset.duration_sec, Some(42));
        let asset_id = ingested.asset.id;
        let stream = ingested.stream.expect("a running stream");
        assert!(!plan.finish_started(), "the end waits for the placement");

        stream.placed(None).await;
        wait_for("the end of the stream", || async { plan.finish_started() }).await;
        gate.add_permits(1);
        wait_for("a ready asset", || async {
            asset_status(&db, asset_id).await == MediaStatus::Ready
        })
        .await;
        assert_eq!(plan.opens(), 1);
    }

    #[tokio::test]
    async fn a_card_placed_on_a_stream_is_kept_and_its_media_pinned() {
        let plan = Arc::new(ProgressivePlan::success());
        let (state, db, _media) = stream_state(&plan).await;

        let ingested = ingest_link(&state, "https://example.test/card.mp4").await;
        let asset_id = ingested.asset.id;
        let card = add_card(&db, asset_id).await;
        assert!(card.created);
        ingested
            .stream
            .expect("a running stream")
            .placed(Some(card))
            .await;

        wait_for("a ready asset", || async {
            asset_status(&db, asset_id).await == MediaStatus::Ready
        })
        .await;
        // The pin comes right after the status, at the end of the stream.
        wait_for("a pinned asset", || async {
            let asset = db.media_assets().get(asset_id).await.unwrap().unwrap();
            asset.expires_at == crate::media::assets::pinned_expiry(sample_now())
        })
        .await;
        let item = db.media_board().get(card.item_id).await.unwrap();
        assert!(item.is_some(), "the card stays on the board");
    }

    /// Row left by an earlier failed ingestion of `url`, and its card.
    async fn insert_failed_asset_with_card(db: &Db, url: &str) -> (MediaAssetId, MediaBoardItemId) {
        let asset_id = MediaAssetId::new_v4();
        let source = lc_media::source::MediaSource::from_raw(url).unwrap();
        db.media_assets()
            .insert(&MediaAsset {
                id: asset_id,
                source_hash: source.source_hash,
                source_url: url.to_owned(),
                source_title: None,
                kind: MediaKind::Video,
                mime: "video/mp4".to_owned(),
                duration_sec: Some(10),
                duration_cs: Some(1_000),
                width: None,
                height: None,
                is_vertical: false,
                crop: None,
                storage_path: "media/older.mp4".to_owned(),
                size_bytes: 10,
                status: MediaStatus::Failed,
                error: None,
                last_accessed_at: sample_now(),
                expires_at: sample_now() + time::Duration::days(1),
                created_at: sample_now(),
            })
            .await
            .unwrap();
        let item_id = MediaBoardItemId::new_v4();
        db.media_board()
            .create(&MediaBoardItem {
                id: item_id,
                guild_id: guild_id(),
                media_asset_id: asset_id,
                title: Some("older".to_owned()),
                message: None,
                created_by_discord_user_id: None,
                created_by_name: Some("Alice".to_owned()),
                created_at: sample_now(),
                artwork_asset_id: None,
                artwork_on_overlay: false,
                display_duration_sec: None,
                display_scale_percent: None,
                start_offset_cs: None,
            })
            .await
            .unwrap();
        (asset_id, item_id)
    }

    /// Sending again a link whose card is already on the board: a failed
    /// stream leaves that card, as a failed download would.
    #[tokio::test]
    async fn an_older_card_survives_a_failed_stream() {
        let plan = Arc::new(ProgressivePlan::failing_finish("stream cut"));
        let (state, db, _media) = stream_state(&plan).await;
        let url = "https://example.test/older-card.mp4";
        let (older, item_id) = insert_failed_asset_with_card(&db, url).await;

        let ingested = ingest_link(&state, url).await;
        assert_eq!(ingested.asset.id, older, "the stream reuses the row");
        let card = add_card(&db, older).await;
        assert_eq!(
            card,
            BoardCard {
                item_id,
                created: false
            }
        );
        ingested
            .stream
            .expect("a running stream")
            .placed(Some(card))
            .await;

        // The registry lets the stream go once its cards are settled.
        wait_for("the end of the failed stream", || async {
            !state.progressive.is_active(&older).await
        })
        .await;
        assert_eq!(asset_status(&db, older).await, MediaStatus::Failed);
        let item = db.media_board().get(item_id).await.unwrap();
        assert!(item.is_some(), "the older card is gone");
    }

    /// A second command joins the running stream of the first; dropping it
    /// leaves the first one running.
    #[tokio::test]
    async fn a_dropped_joined_stream_leaves_the_first_one_running() {
        let gate = Arc::new(Semaphore::new(0));
        let plan = Arc::new(ProgressivePlan::success().with_finish_gate(Arc::clone(&gate)));
        let (state, db, _media) = stream_state(&plan).await;
        let url = "https://example.test/joined.mp4";

        let first = ingest_link(&state, url).await;
        let second = ingest_link(&state, url).await;
        assert_eq!(second.asset.id, first.asset.id);
        assert!(
            second.stream.is_some(),
            "the second command joins the stream"
        );
        drop(second);
        let asset_id = first.asset.id;
        first.stream.expect("a running stream").placed(None).await;

        wait_for("the end of the stream", || async { plan.finish_started() }).await;
        gate.add_permits(1);
        wait_for("a ready asset", || async {
            asset_status(&db, asset_id).await == MediaStatus::Ready
        })
        .await;
        assert_eq!(plan.opens(), 1);
        assert!(!plan.aborted_flags()[0].load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_card_placed_on_a_failing_stream_is_removed() {
        let plan = Arc::new(ProgressivePlan::failing_finish("stream cut"));
        let (state, db, _media) = stream_state(&plan).await;

        let ingested = ingest_link(&state, "https://example.test/failing.mp4").await;
        let asset_id = ingested.asset.id;
        let card = add_card(&db, asset_id).await;
        ingested
            .stream
            .expect("a running stream")
            .placed(Some(card))
            .await;

        wait_for("a failed asset", || async {
            asset_status(&db, asset_id).await == MediaStatus::Failed
        })
        .await;
        wait_for("the card removal", || async {
            db.media_board().get(card.item_id).await.unwrap().is_none()
        })
        .await;
    }

    #[tokio::test]
    async fn a_stream_dropped_without_placement_is_abandoned() {
        let plan = Arc::new(ProgressivePlan::success());
        let (state, db, _media) = stream_state(&plan).await;

        let ingested = ingest_link(&state, "https://example.test/dropped.mp4").await;
        let asset_id = ingested.asset.id;
        assert!(ingested.stream.is_some());
        drop(ingested);

        wait_for("the stream to leave the registry", || async {
            !state.progressive.is_active(&asset_id).await
        })
        .await;
        assert_eq!(asset_status(&db, asset_id).await, MediaStatus::Failed);
        assert!(
            plan.aborted_flags()
                .first()
                .expect("an opened source")
                .load(Ordering::SeqCst),
            "the source of the abandoned stream is still open"
        );
        assert!(!plan.finish_started());
    }

    #[tokio::test]
    async fn force_refresh_never_opens_a_stream() {
        let plan = Arc::new(ProgressivePlan::success());
        let (state, db, _media) = stream_state(&plan).await;
        let url = "https://example.invalid/refresh.mp4";

        let result = super::ServerMediaBackend::new(state)
            .ingest_from_source(link_request(url, true))
            .await;
        assert!(result.is_err(), "the full ingestion's error comes back");
        assert_eq!(plan.opens(), 0);
        assert_failed_full_ingestion(&db, url).await;
    }

    #[tokio::test]
    async fn a_refused_stream_falls_back_to_the_full_ingestion() {
        let plan = Arc::new(ProgressivePlan::failing_open());
        let (state, db, _media) = stream_state(&plan).await;
        let url = "https://example.invalid/refused.mp4";

        let result = super::ServerMediaBackend::new(state)
            .ingest_from_source(link_request(url, false))
            .await;
        assert!(result.is_err(), "the full ingestion's error comes back");
        assert_eq!(plan.opens(), 1);
        assert_failed_full_ingestion(&db, url).await;
    }

    /// The full ingestion ran: it wrote the row of the source, then failed it
    /// (a refused stream writes no row).
    async fn assert_failed_full_ingestion(db: &Db, url: &str) {
        let source = lc_media::source::MediaSource::from_raw(url).unwrap();
        let asset = db
            .media_assets()
            .get_by_source_hash(&source.source_hash)
            .await
            .unwrap()
            .expect("the full ingestion wrote the row");
        assert_eq!(asset.status, MediaStatus::Failed);
    }

    #[tokio::test]
    async fn overlay_directory_lists_only_connected_clients_with_a_hub() {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        insert_guild(&db).await;
        insert_overlay(&db, "Salon", OverlaySessionMode::Normal, sample_now()).await;
        let directory = DbOverlayDirectory::new(db.clone())
            .with_admin_hub(Arc::new(crate::http::admin::hub::NoopAdminHub));
        assert!(directory
            .list_connected(&guild_id())
            .await
            .unwrap()
            .is_empty());
    }
}
