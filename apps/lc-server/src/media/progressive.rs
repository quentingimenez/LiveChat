//! Progressive streams: every supported link is read while it is downloaded
//! and normalized on the fly.
//!
//! For each asset the registry keeps the source being streamed and the
//! metadata read from its header. That lets the server create the playback job
//! — and send the `play` frame to the overlay — as soon as it can start the
//! media, then serve the bytes already received. A file being uploaded is
//! streamed the same way ([`ProgressiveRegistry::start_upload`]), under a
//! temporary key until its content hash is known. The source is acquired and
//! normalized live ([`NormalizingSource`]): the overlay reads its normalized
//! output from the first fragment without waiting for the download to finish.
//! Once the stream ends, the output is finalized into the cache without a
//! second normalization ([`MediaService::finalize_progressive`]): a `faststart`
//! remux for an exact level, or audio re-rendered at the measured level for an
//! estimated one. [`MediaService::finish_progressive`] remains only for a
//! source that exposes no finalize inputs.
//!
//! Every link whose acquisition is plannable is supported (YouTube with two
//! tracks, TikTok, direct files, known `yt-dlp` pages). A source that
//! [`lc_media::acquire::plan_acquisition`] refuses (TikTok music, photo
//! carousel or shared comment, tweet, HLS manifest, unknown source) makes
//! `start` fail: the classic ingestion resumes. Tweets and shared TikTok
//! comments are played as cards, which only the classic ingestion renders.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use lc_domain::{GuildId, MediaAsset, MediaAssetId, MediaBoardItemId, MediaKind, MediaStatus};
use lc_media::acquire::{plan_acquisition, AcquirePlan, BorrowedFile};
use lc_media::card_overlay::CARD_DIR_PREFIX;
use lc_media::config::MediaConfig;
use lc_media::error::{MediaError, MediaErrorCode, MediaResult};
use lc_media::growing::GrowingFile;
use lc_media::live::live_page;
use lc_media::loudness_live::GainPolicy;
use lc_media::progressive_head::ProgressiveHead;
use lc_media::resolve::{resolve_media, ResolvedMedia};
use lc_media::source::MediaSource;
use lc_media::title::source_title;
use lc_media::web::allows_ytdlp_fallback;
use time::UtcDateTime;
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use super::assets;
use super::errors::MediaServiceError;
use super::normalizing::{
    FfmpegProcesses, MediaProcesses, NormalizedOutcome, NormalizingSource, PermitProcesses,
};
use super::service::MediaService;
use super::MediaServiceResult;

/// Nombre maximal de flux simultanés. Un flux occupe un spool disque et une
/// connexion : au-delà, on refuse poliment plutôt que de laisser la machine
/// saturer.
pub const MAX_PROGRESSIVE_STREAMS: usize = 32;

/// Sous-répertoire du stockage média où vivent les spools progressifs.
pub const PROGRESSIVE_SPOOL_DIR: &str = "progressive";

/// Délai d'inactivité après lequel une source terminée peut être retirée.
///
/// Le spool reste servi tant qu'un corps HTTP le tient ; toute nouvelle requête
/// lit le fichier final dès que l'asset est `READY`.
pub const PROGRESSIVE_DRAIN_IDLE: Duration = Duration::from_secs(30);

/// Période de scrutation du retrait (tests et production).
pub const PROGRESSIVE_DRAIN_POLL: Duration = Duration::from_secs(1);

/// Attente maximale d'un flux déjà réservé par un autre `start` : de quoi
/// couvrir une ouverture lente (téléchargement de la piste audio compris). Au-
/// delà, le second ajout télécharge le média une deuxième fois.
const RESERVATION_WAIT: Duration = Duration::from_secs(240);

/// Longest wait of an add for a failed stream to leave its place.
const ENDING_WAIT: Duration = Duration::from_secs(3);

/// Période de scrutation pendant cette attente.
const RESERVATION_POLL: Duration = Duration::from_millis(20);

/// Paths needed to finalize a normalized stream into the cache.
pub struct FinalizeInputs {
    /// Normalized output file of this generation.
    pub output: PathBuf,
    /// Main acquisition file.
    pub main: PathBuf,
    /// Separate audio acquisition file, when the source was split.
    pub audio: Option<PathBuf>,
}

/// Source d'un flux déjà ouvert, réduite à ce dont le serveur a besoin.
///
/// Le trait existe pour que les tests puissent fournir une source en mémoire
/// sans réseau (le garde SSRF de `lc-media` refuse loopback).
#[async_trait]
pub trait ProgressiveSource: Send + Sync {
    /// Métadonnées lues dans l'en-tête du média.
    fn head(&self) -> &ProgressiveHead;
    /// Fichier spool où le flux écrit les octets reçus.
    fn spool_path(&self) -> &Path;
    /// Octets déjà écrits dans le spool.
    fn received_bytes(&self) -> u64;
    /// Vrai quand la source a fini d'écrire (succès ou échec).
    fn is_finished(&self) -> bool;
    /// Lit au plus `max` octets à `offset`, en attendant qu'ils arrivent.
    async fn read_at(&self, offset: u64, max: usize) -> MediaResult<Vec<u8>>;
    /// Attend la fin du flux et renvoie la taille totale.
    async fn finish(&self) -> MediaResult<u64>;
    /// Coupe la pompe et supprime le spool au mieux.
    fn abort(&self);
    /// Stops this stream's own output, leaving the source running.
    fn stop_output(&self) {
        self.abort();
    }
    /// A new output of the same source starting at `start_cs`.
    async fn window(&self, start_cs: u64) -> MediaResult<Arc<dyn ProgressiveSource>> {
        let _ = start_cs;
        Err(MediaError::new(
            MediaErrorCode::UnsupportedSource,
            "ce flux ne peut pas être relancé à une position",
        ))
    }
    /// How the level of this stream was decided, once decided.
    fn outcome(&self) -> Option<NormalizedOutcome> {
        None
    }
    /// Paths needed to finalize the stream into the cache.
    fn finalize_inputs(&self) -> Option<FinalizeInputs> {
        None
    }
    /// The upload this stream reads, once received whole: if the stream fails,
    /// the file can still be converted the ordinary way.
    fn whole_upload(&self) -> Option<BorrowedFile> {
        None
    }
}

/// Ouvre un flux ; remplaçable en test pour ne pas toucher au réseau.
#[async_trait]
pub trait ProgressiveOpener: Send + Sync {
    /// Plans the acquisition of `source`, writes its spools under `spool_dir`
    /// and returns the normalized live output.
    async fn open(
        &self,
        config: &MediaConfig,
        source: &MediaSource,
        resolved: Option<&ResolvedMedia>,
        spool_dir: &Path,
    ) -> MediaResult<Arc<dyn ProgressiveSource>>;

    /// Opens a file this server is receiving; its pipeline never deletes it.
    async fn open_file(
        &self,
        _config: &MediaConfig,
        _input: BorrowedFile,
        _spool_dir: &Path,
    ) -> MediaResult<Arc<dyn ProgressiveSource>> {
        Err(uploads_not_supported())
    }

    /// Duration stated by a file being received, as soon as it can be read:
    /// `None` when the file states none, an error when it cannot be read from
    /// its start.
    async fn declared_duration(
        &self,
        _config: &MediaConfig,
        _file: &GrowingFile,
    ) -> MediaResult<Option<f64>> {
        Err(uploads_not_supported())
    }

    /// Title of the link, looked up while its stream plays.
    async fn title(&self, _config: &MediaConfig, _source: &MediaSource) -> Option<String> {
        None
    }
}

/// Answer of an opener that only knows links.
fn uploads_not_supported() -> MediaError {
    MediaError::new(
        MediaErrorCode::UnsupportedSource,
        "ce flux ne lit pas les fichiers envoyés",
    )
}

/// Concurrency limits shared by the progressive pipelines.
#[derive(Clone)]
pub struct ProgressiveLimits {
    /// Normalized pipelines running at once.
    pub pipelines: Arc<Semaphore>,
    /// NVENC encodes running at once (see [`PermitProcesses`]).
    pub nvenc: Arc<Semaphore>,
}

impl ProgressiveLimits {
    /// Builds both semaphores from the media configuration.
    ///
    /// Values are clamped to [`Semaphore::MAX_PERMITS`]: `Semaphore::new`
    /// panics above it, and a hostile or mistaken configuration must not take
    /// the server down at startup.
    #[must_use]
    pub fn from_config(config: &MediaConfig) -> Self {
        let pipelines = config
            .download
            .progressive_max_pipelines
            .min(Semaphore::MAX_PERMITS);
        let nvenc = config
            .download
            .progressive_max_nvenc
            .min(Semaphore::MAX_PERMITS);
        Self {
            pipelines: Arc::new(Semaphore::new(pipelines)),
            nvenc: Arc::new(Semaphore::new(nvenc)),
        }
    }
}

/// Real opener: plans the acquisition of a source and returns its normalized
/// live output.
pub struct NormalizingOpener {
    /// Processes of the pipeline, already bounded by the NVENC permit.
    processes: Arc<dyn MediaProcesses>,
}

impl NormalizingOpener {
    /// Wraps the processes the normalized outputs run on.
    #[must_use]
    pub fn new(processes: Arc<dyn MediaProcesses>) -> Self {
        Self { processes }
    }
}

#[async_trait]
impl ProgressiveOpener for NormalizingOpener {
    async fn open(
        &self,
        config: &MediaConfig,
        source: &MediaSource,
        resolved: Option<&ResolvedMedia>,
        spool_dir: &Path,
    ) -> MediaResult<Arc<dyn ProgressiveSource>> {
        let plan = plan_acquisition(source, config).await?;
        let source: Arc<NormalizingSource> = NormalizingSource::open(
            Arc::clone(&self.processes),
            config,
            plan,
            spool_dir,
            GainPolicy::DEFAULT,
            resolved.and_then(|resolved| resolved.duration_sec),
        )
        .await?;
        Ok(source)
    }

    async fn open_file(
        &self,
        config: &MediaConfig,
        input: BorrowedFile,
        spool_dir: &Path,
    ) -> MediaResult<Arc<dyn ProgressiveSource>> {
        let source: Arc<NormalizingSource> = NormalizingSource::open(
            Arc::clone(&self.processes),
            config,
            AcquirePlan::Borrowed(input).into(),
            spool_dir,
            GainPolicy::DEFAULT,
            None,
        )
        .await?;
        Ok(source)
    }

    async fn declared_duration(
        &self,
        config: &MediaConfig,
        file: &GrowingFile,
    ) -> MediaResult<Option<f64>> {
        let probed = self.processes.probe_growing(config, file).await?;
        Ok(probed.duration_sec)
    }

    async fn title(&self, config: &MediaConfig, source: &MediaSource) -> Option<String> {
        // Only `yt-dlp` knows the title of these pages: their URL would give a
        // number instead.
        if allows_ytdlp_fallback(&source.canonical_url) {
            return None;
        }
        let resolved = match resolve_media(config, source).await {
            Ok(resolved) => Some(resolved),
            Err(error) => {
                tracing::debug!(error = %error, "titre du flux introuvable");
                None
            }
        };
        source_title(source, resolved.as_ref(), None)
    }
}

/// Résultat du démarrage d'un flux pour une ingestion.
pub enum ProgressiveStart {
    /// Le média est déjà dans le cache : rien à diffuser, l'asset `READY` est
    /// rendu pour que l'ingestion classique le présente sans le retélécharger.
    Cached(MediaAsset),
    /// Un flux est ouvert : `asset` est la ligne `PROCESSING` à faire jouer.
    Streaming {
        asset: MediaAsset,
        head: ProgressiveHead,
    },
    /// Un flux existe déjà pour la même source : `asset` est sa ligne
    /// `PROCESSING`, à rattacher au board (item ou job) sans ouvrir un second
    /// téléchargement. La fin du flux préviendra tous ses lecteurs.
    Joined { asset: MediaAsset },
}

/// Board item waiting for the end of a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitingItem {
    pub id: MediaBoardItemId,
    /// The add that waits created it: it goes with a failed stream. A card that
    /// was already on the board stays, whatever becomes of its media.
    pub created: bool,
}

/// Guilde, et son item de board, à prévenir quand un flux se termine.
pub type ProgressiveWaiter = (GuildId, Option<WaitingItem>);

/// Entrée du registre pour un asset en cours de flux.
struct Entry {
    /// Empreinte de la source, pour reconnaître un second `start`.
    source_hash: String,
    /// Board items (et guildes) qui attendent la fin de ce flux.
    waiters: Vec<ProgressiveWaiter>,
    source: Arc<dyn ProgressiveSource>,
    duration_cs: Option<i64>,
    kind: MediaKind,
    /// Dernière fois que la source a été remise à un lecteur (`source` /
    /// `read_at`). Horloge Tokio : les tests peuvent la faire avancer.
    last_access: Instant,
    /// Vrai quand la fin du flux a été décidée : plus aucun lecteur ne peut
    /// s'enregistrer, la source ne sert plus qu'à finir de drainer.
    finished: bool,
    /// Permit of the progressive pipeline, held as long as this entry lives.
    /// `None` only for an entry inserted by a test.
    _pipeline: Option<OwnedSemaphorePermit>,
}

/// Flux sorti du registre, prêt pour la phase de fin.
pub struct Taken {
    pub waiters: Vec<ProgressiveWaiter>,
    pub source: Arc<dyn ProgressiveSource>,
    pub kind: MediaKind,
    pub duration_cs: Option<i64>,
}

/// État du registre sous un seul verrou : entrées et réservations.
#[derive(Default)]
struct RegistryState {
    entries: HashMap<MediaAssetId, Entry>,
    /// Empreintes dont un `start` tient la place avant d'avoir une entrée.
    reserved: HashSet<String>,
}

/// What a stream reads.
enum StreamInput {
    /// The link of its source, acquired by the server.
    Link,
    /// A file this server is receiving.
    File(BorrowedFile),
}

/// Ce que réserve un `start` avant d'ouvrir le réseau.
enum Reservation {
    /// La place est prise : à l'appelant d'ouvrir puis d'insérer son entrée.
    Reserved,
    /// Un flux actif existe déjà : l'asset `PROCESSING` est rendu.
    Joined(MediaAssetId),
    /// Le flux existe mais sa fin est déjà décidée.
    Finished(MediaAssetId),
    /// Un autre `start` ouvre la même source.
    Busy,
    /// Toutes les places (entrées + réservations) sont prises.
    Full,
}

/// Registre des flux progressifs en cours (un par asset).
pub struct ProgressiveRegistry {
    /// Verrou court : jamais tenu à travers un `await` (d'où le `std`).
    state: StdMutex<RegistryState>,
    opener: Arc<dyn ProgressiveOpener>,
    /// Pipeline and NVENC permits shared by every stream.
    limits: ProgressiveLimits,
    stale_cleanup: OnceCell<()>,
    /// See [`ProgressiveRegistry::settling`].
    settling: tokio::sync::Mutex<()>,
}

/// Libère une réservation à tout retour de `start`, annulation comprise.
struct ReservationGuard<'a> {
    registry: &'a ProgressiveRegistry,
    source_hash: String,
}

impl Drop for ReservationGuard<'_> {
    fn drop(&mut self) {
        self.registry
            .lock_state()
            .reserved
            .remove(&self.source_hash);
    }
}

impl Default for ProgressiveRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ProgressiveRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::from_config(&MediaConfig::default())
    }

    /// Builds the production registry from a media configuration: the limits
    /// come from it and the opener runs the real normalized pipeline.
    #[must_use]
    pub fn from_config(config: &MediaConfig) -> Self {
        let limits = ProgressiveLimits::from_config(config);
        let processes: Arc<dyn MediaProcesses> = Arc::new(PermitProcesses::new(
            Arc::new(FfmpegProcesses::default()),
            Arc::clone(&limits.nvenc),
        ));
        Self::with_limits(Arc::new(NormalizingOpener::new(processes)), limits)
    }

    /// Construit un registre avec un opener et des limites injectables.
    #[must_use]
    pub fn with_limits(opener: Arc<dyn ProgressiveOpener>, limits: ProgressiveLimits) -> Self {
        Self {
            state: StdMutex::new(RegistryState::default()),
            opener,
            limits,
            stale_cleanup: OnceCell::new(),
            settling: tokio::sync::Mutex::new(()),
        }
    }

    /// Limits of this registry, to keep them when the opener is replaced.
    #[must_use]
    pub fn limits(&self) -> ProgressiveLimits {
        self.limits.clone()
    }

    /// Verrou court de l'état, tolérant au poison (aucun invariant n'est cassé
    /// par un panic : les entrées restent cohérentes et le nettoyage reprend).
    fn lock_state(&self) -> std::sync::MutexGuard<'_, RegistryState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Nombre de flux ouverts (tests et diagnostic).
    // `is_empty` n'a aucun appelant et a été retiré ; `len` reste une mesure,
    // pas un conteneur standard.
    #[allow(clippy::len_without_is_empty)]
    pub async fn len(&self) -> usize {
        self.lock_state().entries.len()
    }

    /// Nombre de réservations (tests).
    #[cfg(test)]
    pub(crate) async fn reserved_len(&self) -> usize {
        self.lock_state().reserved.len()
    }

    /// Démarre un flux pour `raw` si la source s'y prête.
    ///
    /// Un asset déjà en cache est rendu tel quel ([`ProgressiveStart::Cached`]) :
    /// le chemin classique s'en occupe sans retélécharger. Une source qui ne se
    /// prête pas au flux (direct, page sans média, durée inconnue, vidéo trop
    /// longue) renvoie une erreur : à l'appelant de retomber sur l'ingestion
    /// complète.
    ///
    /// Un second `start` pour la même source ne rouvre jamais un flux : s'il
    /// arrive pendant l'ouverture du premier, il attend que l'entrée existe
    /// (borne [`RESERVATION_WAIT`]) puis rejoint le flux ; s'il arrive une fois
    /// le flux installé, il le rejoint immédiatement. Once the end of the stream
    /// is decided, it uses the media, or waits for a failed stream to leave.
    pub async fn start(
        &self,
        service: &MediaService,
        raw: &str,
        guild_id: &GuildId,
        now: UtcDateTime,
    ) -> MediaServiceResult<ProgressiveStart> {
        // A live has no end: it is relayed, never downloaded.
        if live_page(raw).is_some() {
            return Err(stream_unavailable("un direct passe par le relais"));
        }
        let source = service.resolve_ingest_source(raw).await?;
        self.start_source(service, source, StreamInput::Link, guild_id, now)
            .await
    }

    /// Starts the stream of a file this server is receiving, under the key of
    /// `source` (see [`Self::start`]: same cache, same limits).
    pub async fn start_upload(
        &self,
        service: &MediaService,
        source: MediaSource,
        input: BorrowedFile,
        guild_id: &GuildId,
        now: UtcDateTime,
    ) -> MediaServiceResult<ProgressiveStart> {
        self.start_source(service, source, StreamInput::File(input), guild_id, now)
            .await
    }

    /// Shared body of [`Self::start`] and [`Self::start_upload`].
    async fn start_source(
        &self,
        service: &MediaService,
        source: MediaSource,
        input: StreamInput,
        guild_id: &GuildId,
        now: UtcDateTime,
    ) -> MediaServiceResult<ProgressiveStart> {
        let config = service.config();
        let ttl = assets::cache_ttl(config);
        let spool_dir = service.storage().root().join(PROGRESSIVE_SPOOL_DIR);
        self.cleanup_stale_spools(&spool_dir).await;

        if let Some(cached) =
            assets::find_reusable(service.db(), config, &source.source_hash, now).await?
        {
            // As on the full ingestion: a cached video still without a cover
            // gets one, from its platform for a link, from its frames for a file.
            let platform = matches!(input, StreamInput::Link).then_some(source);
            service.fetch_missing_cover(&cached, platform);
            return Ok(ProgressiveStart::Cached(cached));
        }

        let deadline = Instant::now() + RESERVATION_WAIT;
        let mut ending = None;
        loop {
            match self.reserve_or_join(&source.source_hash, guild_id).await {
                Reservation::Reserved => break,
                Reservation::Joined(asset_id) => {
                    return self.joined(service, asset_id).await;
                }
                Reservation::Finished(asset_id) => {
                    let asset = service.db().media_assets().get(asset_id).await?;
                    let Some(asset) = asset else {
                        return Err(stream_unavailable("flux terminé sans asset"));
                    };
                    if asset.is_ready() {
                        return Ok(ProgressiveStart::Cached(asset));
                    }
                    // A failed stream is about to leave its place. One that ended
                    // well stays for its readers, whatever became of its media.
                    let until = *ending.get_or_insert_with(|| Instant::now() + ENDING_WAIT);
                    if Instant::now() >= until {
                        return Err(stream_unavailable("le flux terminé est encore lu"));
                    }
                }
                Reservation::Busy => {}
                Reservation::Full => {
                    return Err(stream_unavailable("trop de flux progressifs simultanés"));
                }
            }
            if Instant::now() >= deadline {
                return Err(stream_unavailable("un autre flux ouvre déjà cette source"));
            }
            tokio::time::sleep(RESERVATION_POLL).await;
        }

        // À partir d'ici la réservation est tenue : le garde la rend à tout
        // retour, succès comme erreur (B3) ou annulation de la future.
        let _reservation = ReservationGuard {
            registry: self,
            source_hash: source.source_hash.clone(),
        };
        self.open_stream(service, &source, input, &spool_dir, guild_id, now, ttl)
            .await
    }

    /// Prend la place de cette source, ou rejoint le flux déjà installé.
    async fn reserve_or_join(&self, source_hash: &str, guild_id: &GuildId) -> Reservation {
        let mut state = self.lock_state();
        if let Some((asset_id, entry)) = state
            .entries
            .iter_mut()
            .find(|(_, entry)| entry.source_hash == source_hash)
        {
            if entry.finished {
                return Reservation::Finished(*asset_id);
            }
            entry.waiters.push((guild_id.clone(), None));
            return Reservation::Joined(*asset_id);
        }
        if state.reserved.contains(source_hash) {
            return Reservation::Busy;
        }
        // B4 : les réservations comptent comme les entrées, sous le même verrou
        // que l'insertion, sinon la limite de 32 peut être dépassée par des
        // ouvertures concurrentes.
        if state.entries.len() + state.reserved.len() >= MAX_PROGRESSIVE_STREAMS {
            return Reservation::Full;
        }
        state.reserved.insert(source_hash.to_owned());
        Reservation::Reserved
    }

    /// Charge l'asset d'un flux déjà existant.
    async fn joined(
        &self,
        service: &MediaService,
        asset_id: MediaAssetId,
    ) -> MediaServiceResult<ProgressiveStart> {
        let asset = service
            .db()
            .media_assets()
            .get(asset_id)
            .await?
            .ok_or_else(|| stream_unavailable("flux progressif sans asset"))?;
        if asset.is_ready() {
            return Ok(ProgressiveStart::Cached(asset));
        }
        if asset.status != MediaStatus::Processing {
            return Err(stream_unavailable(
                "le flux existant n'est plus en cours d'ingestion",
            ));
        }
        Ok(ProgressiveStart::Joined { asset })
    }

    /// Ouvre la source (ouverture réseau incluse) puis installe son entrée.
    ///
    /// L'appelant tient la réservation de `source.source_hash` ; son garde la
    /// libère après ce retour. Le permit du pipeline est pris ici, après le
    /// contrôle B5 et juste avant l'ouverture : il vit dans l'entrée jusqu'à
    /// son retrait, et un refus précoce (B5, opener en échec) ne le consomme
    /// pas pour autant.
    async fn open_stream(
        &self,
        service: &MediaService,
        source: &MediaSource,
        input: StreamInput,
        spool_dir: &Path,
        guild_id: &GuildId,
        now: UtcDateTime,
        ttl: time::Duration,
    ) -> MediaServiceResult<ProgressiveStart> {
        // B5 : une ligne `PROCESSING` alors que ce `start` tient la réservation
        // de l'empreinte (aucune entrée active) vient forcément de l'ingestion
        // classique, déjà en cours. Ouvrir un flux en parallèle téléchargerait
        // le média une deuxième fois.
        if let Some(existing) = service
            .db()
            .media_assets()
            .get_by_source_hash(&source.source_hash)
            .await?
        {
            if existing.status == MediaStatus::Processing {
                return Err(stream_unavailable(
                    "une ingestion classique est déjà en cours pour cette source",
                ));
            }
        }

        // B5 passé : le permit est pris juste avant l'ouverture, sinon un flux
        // refusé par le contrôle ci-dessus garderait une place du pipeline.
        // Il vit dans l'entrée jusqu'à son retrait ; toute erreur d'ouverture
        // le rend en détruisant la variable locale.
        let pipeline = match self.limits.pipelines.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                return Err(stream_unavailable(
                    "trop de pipelines progressifs simultanés",
                ));
            }
        };

        // Registry start passes no resolved media for now: plan_acquisition
        // fetches what it needs, and the resolver duration is a later
        // improvement.
        let config = service.config();
        let stream = match input {
            StreamInput::Link => self.opener.open(config, source, None, spool_dir).await?,
            StreamInput::File(file) => self.opener.open_file(config, file, spool_dir).await?,
        };
        let head = stream.head().clone();

        // Opening can take minutes: another ingestion may own the row by now.
        match taken_meanwhile(service, source, now).await {
            Ok(None) => {}
            Ok(Some(cached)) => {
                stream.abort();
                return Ok(ProgressiveStart::Cached(cached));
            }
            Err(error) => {
                stream.abort();
                return Err(error);
            }
        }

        // B3 : après l'ouverture réseau, tout échec d'écriture de la ligne doit
        // couper la pompe — sinon le téléchargement continue et le spool fuit.
        let asset = match assets::begin_processing(service.db(), source, now, ttl).await {
            Ok(asset) => asset,
            Err(error) => {
                stream.abort();
                return Err(error);
            }
        };
        if let Err(error) =
            assets::update_progressive_metadata(service.db(), asset.id, &head, now).await
        {
            stream.abort();
            return Err(error);
        }
        // La ligne relue porte la durée : la trame `play` peut partir sans
        // attendre la normalisation.
        let asset = match service.db().media_assets().get(asset.id).await {
            Ok(Some(fresh)) => fresh,
            Ok(None) => asset,
            Err(error) => {
                stream.abort();
                return Err(MediaServiceError::Database(error));
            }
        };

        let kind = asset.kind;
        let duration_cs = head.duration_cs.filter(|value| *value > 0);
        self.lock_state().entries.insert(
            asset.id,
            Entry {
                source_hash: source.source_hash.clone(),
                waiters: vec![(guild_id.clone(), None)],
                source: stream,
                duration_cs,
                kind,
                last_access: Instant::now(),
                finished: false,
                _pipeline: Some(pipeline),
            },
        );

        Ok(ProgressiveStart::Streaming { asset, head })
    }

    /// Gives the stream of an upload the key of its content, now known, and
    /// returns whether it did.
    ///
    /// The key may belong to another media, or to a stream being opened: both
    /// keep it, and this stream keeps its temporary one (see [`assets::rekey`]).
    pub async fn rekey_upload(
        &self,
        service: &MediaService,
        asset_id: MediaAssetId,
        source_hash: &str,
        now: UtcDateTime,
    ) -> MediaServiceResult<bool> {
        // The entry first: the same file sent meanwhile joins this stream.
        let Some(pending) = self.take_key(asset_id, source_hash) else {
            return Ok(false);
        };
        let rekeyed = assets::rekey(service.db(), asset_id, source_hash, now).await;
        if !matches!(rekeyed, Ok(true)) {
            if let Some(entry) = self.lock_state().entries.get_mut(&asset_id) {
                entry.source_hash = pending;
            }
        }
        rekeyed
    }

    /// Writes the key of a stream unless it is in use; returns the old one.
    fn take_key(&self, asset_id: MediaAssetId, source_hash: &str) -> Option<String> {
        let mut state = self.lock_state();
        let taken = state.reserved.contains(source_hash)
            || state
                .entries
                .values()
                .any(|entry| entry.source_hash == source_hash);
        if taken {
            return None;
        }
        let entry = state.entries.get_mut(&asset_id)?;
        Some(std::mem::replace(
            &mut entry.source_hash,
            source_hash.to_owned(),
        ))
    }

    /// Duration of a file being received (see
    /// [`ProgressiveOpener::declared_duration`]).
    pub async fn declared_duration(
        &self,
        config: &MediaConfig,
        file: &GrowingFile,
    ) -> MediaResult<Option<f64>> {
        self.opener.declared_duration(config, file).await
    }

    /// Source d'un flux actif (clone du `Arc`) pour le servir.
    ///
    /// Met à jour l'heure d'accès : c'est elle qui autorise le retrait d'une
    /// source terminée (voir [`Self::retire_when_idle`]).
    pub async fn source(&self, asset_id: &MediaAssetId) -> Option<Arc<dyn ProgressiveSource>> {
        let mut state = self.lock_state();
        let entry = state.entries.get_mut(asset_id)?;
        entry.last_access = Instant::now();
        Some(Arc::clone(&entry.source))
    }

    /// Vrai tant qu'un flux existe pour cet asset.
    pub async fn is_active(&self, asset_id: &MediaAssetId) -> bool {
        self.lock_state().entries.contains_key(asset_id)
    }

    /// Durée lue dans l'en-tête du flux, si elle est connue.
    pub async fn duration_cs(&self, asset_id: &MediaAssetId) -> Option<i64> {
        self.lock_state()
            .entries
            .get(asset_id)
            .and_then(|entry| entry.duration_cs)
    }

    /// Enregistre l'item de board créé pour un flux (premier comme joint).
    ///
    /// Rend `false` quand l'entrée a déjà disparu ou a déjà décidé sa fin : à
    /// l'appelant de lire le statut de l'asset (READY → `board.changed
    /// updated`, sinon supprimer l'item).
    pub async fn register_waiter(
        &self,
        asset_id: &MediaAssetId,
        guild_id: &GuildId,
        item: Option<WaitingItem>,
    ) -> bool {
        let mut state = self.lock_state();
        let Some(entry) = state.entries.get_mut(asset_id) else {
            return false;
        };
        if entry.finished {
            return false;
        }
        // Le `start` a posé un waiter sans item pour cette guilde : il devient
        // le waiter de l'item réellement créé. Deux ajouts simultanés de la
        // même guilde remplissent chacun un waiter distinct, dans l'ordre.
        if let Some(waiter) = entry
            .waiters
            .iter_mut()
            .find(|(guild, item)| guild == guild_id && item.is_none())
        {
            waiter.1 = item;
        } else {
            entry.waiters.push((guild_id.clone(), item));
        }
        true
    }

    /// Held while the cards of a finished stream are checked against the quota:
    /// two streams ending together must not both give up their card.
    pub async fn settling(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.settling.lock().await
    }

    /// Title of the link of a stream (see [`ProgressiveOpener::title`]).
    pub async fn title(&self, config: &MediaConfig, source: &MediaSource) -> Option<String> {
        self.opener.title(config, source).await
    }

    /// Items currently waiting on a stream, without closing the list.
    pub async fn waiters(&self, asset_id: &MediaAssetId) -> Vec<ProgressiveWaiter> {
        self.lock_state()
            .entries
            .get(asset_id)
            .map(|entry| entry.waiters.clone())
            .unwrap_or_default()
    }

    /// Closes the waiting list of a stream if nobody joined the add that opened
    /// it, and returns whether it did.
    ///
    /// Both at once: nobody can join a stream whose end is decided.
    pub async fn give_up_if_alone(&self, asset_id: &MediaAssetId) -> bool {
        let mut state = self.lock_state();
        let Some(entry) = state.entries.get_mut(asset_id) else {
            return true;
        };
        let alone = entry.waiters.len() <= 1;
        entry.finished |= alone;
        alone
    }

    /// Ferme la liste des lecteurs d'un flux et rend leurs items.
    ///
    /// Marque l'entrée terminée sous le verrou : un `register_waiter` arrivé
    /// ensuite reçoit `false` et traite le statut de l'asset, au lieu de
    /// manquer la notification de fin.
    pub async fn finish_waiters(&self, asset_id: &MediaAssetId) -> Vec<ProgressiveWaiter> {
        let mut state = self.lock_state();
        let Some(entry) = state.entries.get_mut(asset_id) else {
            return Vec::new();
        };
        entry.finished = true;
        std::mem::take(&mut entry.waiters)
    }

    /// Lit des octets d'un flux actif, sans bloquer s'il a déjà disparu.
    pub async fn read_at(
        &self,
        asset_id: &MediaAssetId,
        offset: u64,
        max: usize,
    ) -> Option<MediaResult<Vec<u8>>> {
        let source = self.source(asset_id).await?;
        Some(source.read_at(offset, max).await)
    }

    /// Retire le flux du registre et le rend à la phase de fin.
    pub async fn take(&self, asset_id: &MediaAssetId) -> Option<Taken> {
        let entry = self.lock_state().entries.remove(asset_id)?;
        Some(Taken {
            waiters: entry.waiters,
            source: entry.source,
            kind: entry.kind,
            duration_cs: entry.duration_cs,
        })
    }

    /// Abandonne un flux et supprime son spool.
    pub async fn close(&self, asset_id: &MediaAssetId) {
        if let Some(taken) = self.take(asset_id).await {
            taken.source.abort();
        }
    }

    /// Attend que plus personne ne lise un flux terminé, puis l'abandonne.
    ///
    /// La source n'est libérée que lorsque le registre en est le dernier
    /// détenteur (`Arc::strong_count == 1`, le clone de la tâche de fin ayant
    /// été lâché avant l'appel) et qu'aucun lecteur ne l'a demandée pendant
    /// `idle`. Supprimer le spool plus tôt tronquerait un corps HTTP en cours.
    pub async fn retire_when_idle(&self, asset_id: &MediaAssetId, idle: Duration, poll: Duration) {
        loop {
            let retired = {
                let mut state = self.lock_state();
                let retire = match state.entries.get(asset_id) {
                    Some(entry) => {
                        Arc::strong_count(&entry.source) == 1 && entry.last_access.elapsed() >= idle
                    }
                    None => return,
                };
                if retire {
                    state.entries.remove(asset_id)
                } else {
                    None
                }
            };
            if let Some(entry) = retired {
                entry.source.abort();
                return;
            }
            tokio::time::sleep(poll).await;
        }
    }

    /// Supprime les spools laissés par un processus précédent (B7).
    ///
    /// Une fois par processus, au premier `start` : aucune entrée n'existe
    /// encore, donc tout fichier `progressive-*`, `acquire-*`, `normalized-*`
    /// ou `cookies.txt` est un résidu de crash.
    async fn cleanup_stale_spools(&self, spool_dir: &Path) {
        self.stale_cleanup
            .get_or_init(|| cleanup_stale_spools(spool_dir))
            .await;
    }

    /// Insère un flux de test, sans base ni réseau.
    #[cfg(test)]
    pub(crate) async fn insert_for_test(
        &self,
        asset_id: MediaAssetId,
        guild_id: GuildId,
        source: Arc<dyn ProgressiveSource>,
        duration_cs: Option<i64>,
    ) {
        self.lock_state().entries.insert(
            asset_id,
            Entry {
                source_hash: String::new(),
                waiters: vec![(guild_id, None)],
                source,
                duration_cs,
                kind: MediaKind::Video,
                last_access: Instant::now(),
                finished: false,
                _pipeline: None,
            },
        );
    }
}

/// What another ingestion did of a row while its stream was opening.
///
/// Returns the media it made usable; fails while it is still working on it. A
/// row that is `READY` but unusable (expired, file gone) is left to the stream.
async fn taken_meanwhile(
    service: &MediaService,
    source: &MediaSource,
    now: UtcDateTime,
) -> MediaServiceResult<Option<MediaAsset>> {
    let db = service.db();
    let cached = assets::find_reusable(db, service.config(), &source.source_hash, now).await?;
    if cached.is_some() {
        return Ok(cached);
    }
    let row = db
        .media_assets()
        .get_by_source_hash(&source.source_hash)
        .await?;
    if row.is_some_and(|row| row.status == MediaStatus::Processing) {
        return Err(stream_unavailable(
            "une autre ingestion a commencé pendant l'ouverture du flux",
        ));
    }
    Ok(None)
}

/// Erreur d'un flux indisponible : l'appelant retombe sur l'ingestion classique.
fn stream_unavailable(message: &str) -> MediaServiceError {
    MediaServiceError::Media(MediaError::new(MediaErrorCode::UnsupportedSource, message))
}

/// File names a previous progressive pipeline may leave in the spool directory.
const STALE_SPOOL_PREFIXES: &[&str] = &["progressive-", ACQUIRE_PREFIX, "normalized-"];

/// Prefix of what an acquisition writes: its files and its `yt-dlp` directories.
const ACQUIRE_PREFIX: &str = "acquire-";

/// Suffix of the directory of a `yt-dlp` process.
const WORK_SUFFIX: &str = "-work";

/// The cookie file `yt-dlp` may have written in the spool directory.
const STALE_COOKIE_FILE: &str = "cookies.txt";

/// Supprime les fichiers de spool progressif d'un dossier, au mieux.
async fn cleanup_stale_spools(spool_dir: &Path) {
    let mut entries = match tokio::fs::read_dir(spool_dir).await {
        Ok(entries) => entries,
        Err(error) => {
            // Absent au premier démarrage : il sera créé à la première ouverture.
            tracing::debug!(
                dir = %spool_dir.display(),
                error = %error,
                "nettoyage des spools progressifs ignoré"
            );
            return;
        }
    };
    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => return,
            Err(error) => {
                tracing::debug!(error = %error, "lecture du dossier de spools interrompue");
                return;
            }
        };
        let Ok(kind) = entry.file_type().await else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let stale = name == STALE_COOKIE_FILE
            || STALE_SPOOL_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix));
        // A `yt-dlp` process (see `lc_media::acquire`) and a card (see
        // `lc_media::card_overlay`) leave a directory.
        let work = name.starts_with(ACQUIRE_PREFIX) && name.ends_with(WORK_SUFFIX);
        let card = name.starts_with(CARD_DIR_PREFIX);
        let removed = if kind.is_dir() && (work || card) {
            tokio::fs::remove_dir_all(entry.path()).await
        } else if kind.is_file() && stale {
            tokio::fs::remove_file(entry.path()).await
        } else {
            continue;
        };
        if let Err(error) = removed {
            tracing::debug!(
                path = %entry.path().display(),
                error = %error,
                "spool progressif résiduel non supprimé"
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use lc_db::{Db, DbConfig};
    use lc_domain::SystemClock;
    use lc_media::progressive_head::ProgressiveHead;
    use lc_media::resolve::ResolvedMedia;
    use tempfile::TempDir;
    use time::macros::utc_datetime;

    use super::*;

    /// Source minimale : le registre ne fait que la garder et lire son en-tête.
    struct FakeSource {
        head: ProgressiveHead,
    }

    #[async_trait]
    impl ProgressiveSource for FakeSource {
        fn head(&self) -> &ProgressiveHead {
            &self.head
        }

        fn spool_path(&self) -> &Path {
            Path::new("progressive-permit-test.mp4")
        }

        fn received_bytes(&self) -> u64 {
            0
        }

        fn is_finished(&self) -> bool {
            true
        }

        async fn read_at(&self, _offset: u64, _max: usize) -> MediaResult<Vec<u8>> {
            Ok(Vec::new())
        }

        async fn finish(&self) -> MediaResult<u64> {
            Ok(0)
        }

        fn abort(&self) {}
    }

    /// Opener qui échoue au premier appel, puis rend un flux en mémoire.
    struct FailingOnceOpener {
        opens: AtomicUsize,
    }

    #[async_trait]
    impl ProgressiveOpener for FailingOnceOpener {
        async fn open(
            &self,
            _config: &MediaConfig,
            _source: &MediaSource,
            _resolved: Option<&ResolvedMedia>,
            _spool_dir: &Path,
        ) -> MediaResult<Arc<dyn ProgressiveSource>> {
            if self.opens.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(MediaError::new(
                    MediaErrorCode::DownloadFailed,
                    "opener en échec",
                ));
            }
            Ok(Arc::new(FakeSource {
                head: ProgressiveHead {
                    content_type: "video/mp4".to_owned(),
                    total_bytes: Some(6),
                    duration_cs: Some(4_200),
                    width: Some(1_280),
                    height: Some(720),
                    crop: None,
                },
            }))
        }
    }

    async fn fixture() -> (
        TempDir,
        Arc<MediaService>,
        ProgressiveRegistry,
        Arc<FailingOnceOpener>,
    ) {
        let dir = TempDir::new().expect("dossier temporaire");
        let mut config = MediaConfig::default();
        config.storage.directory = dir.path().join("media");
        std::fs::create_dir_all(&config.storage.directory).expect("stockage temporaire");
        let db = Db::open_in_memory(&DbConfig::default())
            .await
            .expect("base en mémoire");
        let service = MediaService::new(config, db, Arc::new(SystemClock)).expect("service média");
        let opener = Arc::new(FailingOnceOpener {
            opens: AtomicUsize::new(0),
        });
        let registry = ProgressiveRegistry::with_limits(
            opener.clone(),
            ProgressiveLimits {
                pipelines: Arc::new(Semaphore::new(1)),
                nvenc: Arc::new(Semaphore::new(3)),
            },
        );
        (dir, Arc::new(service), registry, opener)
    }

    #[test]
    fn registry_limits_come_from_the_configuration() {
        let mut config = MediaConfig::default();
        config.download.progressive_max_pipelines = 2;
        config.download.progressive_max_nvenc = 5;

        let limits = ProgressiveRegistry::from_config(&config).limits();

        assert_eq!(limits.pipelines.available_permits(), 2);
        assert_eq!(limits.nvenc.available_permits(), 5);
    }

    #[test]
    fn absurd_limits_are_clamped_instead_of_panicking() {
        let mut config = MediaConfig::default();
        config.download.progressive_max_pipelines = usize::MAX;
        config.download.progressive_max_nvenc = usize::MAX;

        let limits = ProgressiveLimits::from_config(&config);

        assert_eq!(limits.pipelines.available_permits(), Semaphore::MAX_PERMITS);
        assert_eq!(limits.nvenc.available_permits(), Semaphore::MAX_PERMITS);
    }

    /// Un opener en échec doit rendre son permit de pipeline : sans cela, un
    /// échec transitoire rétrécirait définitivement la réserve de pipelines.
    #[tokio::test]
    async fn a_pipeline_permit_comes_back_after_an_opener_error() {
        let (_dir, service, registry, opener) = fixture().await;
        let now = utc_datetime!(2026-11-10 12:00:00);
        let guild = GuildId::generate();

        let error = registry
            .start(
                &service,
                "https://example.test/permit-error.mp4",
                &guild,
                now,
            )
            .await
            .err()
            .expect("le premier opener doit échouer");
        assert!(
            matches!(error, MediaServiceError::Media(ref error) if error.is(MediaErrorCode::DownloadFailed)),
            "{error:?}"
        );
        assert_eq!(
            registry.limits().pipelines.available_permits(),
            1,
            "l'échec de l'opener a fui son permit"
        );
        assert_eq!(registry.reserved_len().await, 0);

        let second = registry
            .start(
                &service,
                "https://example.test/permit-error.mp4",
                &guild,
                now,
            )
            .await
            .expect("le second start doit streamer");
        assert!(matches!(second, ProgressiveStart::Streaming { .. }));
        assert_eq!(opener.opens.load(Ordering::SeqCst), 2);
        assert_eq!(
            registry.limits().pipelines.available_permits(),
            0,
            "l'entrée en streaming doit garder son permit"
        );
    }
}
