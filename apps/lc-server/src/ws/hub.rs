//! Registre des connexions WebSocket v2 et adaptation vers `lc-playback`.
//!
//! Un [`Hub`] unique est partagé par toutes les connexions `GET /ws` :
//!
//! - il maintient le registre `connexion -> guilde` (rooms
//!   `overlay-guild-{guildId}`) et le canal d'écriture de chaque socket ;
//! - il construit paresseusement le [`PlaybackEngine`] au premier `hello`
//!   réussi et implémente [`PlaybackSink`] pour relier le moteur aux sockets :
//!   `play` en unicast (URL signée par client), `stop` et `pause` en broadcast ;
//! - il expose l'API d'administration consommée par `http::admin::hub`.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use lc_db::Db;
use lc_domain::{
    now_ms, GuildId, OverlayClient, OverlayClientId, OverlaySessionMode, PlaybackJobId, SystemClock,
};
use lc_playback::{PlaybackConfig, PlaybackEngine, PlaybackSink};
use lc_protocol::{
    close_code, close_reason, format_offset_seconds, CurrentJobPayload, DeviceSettingsStatePayload,
    MediaKind as ProtocolMediaKind, MediaPayload, PausePayload, PeerInfo, PeersPayload,
    PlayPayload, ServerEnvelope, ServerMessage, SessionMode, SettingsPayload, StopPayload,
    StopReason,
};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch, OnceCell};
use tokio::time::{interval, MissedTickBehavior};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::app::AppState;
use crate::config::Config;
use crate::http::admin::AdminEvents;
use crate::media::live::{LiveRelays, LiveTarget};
use crate::media_url;
use crate::runtime::Runtime;

/// Nombre maximal de pairs renvoyés dans un payload `peers`.
pub const MAX_PEERS: usize = 8;

/// Nombre maximal de sockets simultanées pour un même client overlay.
///
/// Au-delà, la nouvelle connexion est fermée `4409` avec la raison
/// `too_many_connections` (cf. `docs/rust/server-ws.md` §6).
pub const MAX_SOCKETS_PER_CLIENT: usize = 3;

/// Nombre maximal de sockets simultanées pour une même guilde.
pub const MAX_SOCKETS_PER_GUILD: usize = 16;

/// Raison de fermeture `4409` lorsqu'un plafond de connexions est atteint.
pub(crate) const TOO_MANY_CONNECTIONS_REASON: &str = "too_many_connections";

/// Capacité de la file sortante d'une connexion WebSocket (B-01, T-00-02).
///
/// Le budget du harnais de charge est p95 ≤ 64 et max ≤ 256 trames : la borne
/// dure est donc fixée au maximum autorisé. Une valeur plus petite fermerait
/// des overlays légitimes sur une rafale de `board.changed` (chaque message est
/// une trame) ; 256 est une borne en **nombre de trames**, pas en octets : au
/// pire 256 × 64 Kio ≈ 16 Mio de texte par socket, ce n'est pas un budget
/// mémoire mesuré. Une socket qui n'absorbe plus est fermée `4408 slow_client`
/// au-delà.
pub(crate) const OUTBOUND_QUEUE_CAPACITY: usize = 256;

/// Code de fermeture d'un client qui ne draine plus sa file sortante.
///
/// `4408` est le code déjà documenté pour une trame trop volumineuse ; B-01
/// réutilise ce code de limite côté serveur avec une raison distincte
/// [`SLOW_CLIENT_REASON`], sans toucher au crate `lc-protocol` (hors périmètre).
pub(crate) const SLOW_CLIENT_CLOSE_CODE: u16 = close_code::FRAME_TOO_LARGE;

/// Raison de fermeture d'un client dont la file sortante est pleine.
pub(crate) const SLOW_CLIENT_REASON: &str = "slow_client";

/// Aucune fermeture demandée : la connexion accepte encore des trames.
const CLOSE_STATE_OPEN: u8 = 0;
/// Fermeture `4408 slow_client` demandée : le client ne draine plus sa file.
const CLOSE_STATE_SLOW: u8 = 1;
/// Fermeture explicite demandée (révocation, arrêt admin, fermeture client).
const CLOSE_STATE_EXPLICIT: u8 = 2;

/// Période de la purge de rétention exécutée par le hub.
const PURGE_INTERVAL: Duration = Duration::from_secs(3_600);

/// Moteur de lecture partagé par le hub (type concret pour les tests/API).
pub type HubEngine = PlaybackEngine<HubSink, SystemClock>;

/// Erreur d'initialisation ou d'utilisation du hub.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HubError {
    /// Le serveur tourne sans base de données : le hub ne peut pas démarrer.
    #[error("base de données indisponible pour le hub WebSocket")]
    DatabaseUnavailable,
}

/// Motif de refus d'une nouvelle connexion (plafonds anti-DoS, COR-06).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegisterError {
    /// Le client overlay a déjà [`MAX_SOCKETS_PER_CLIENT`] sockets.
    ClientLimit,
    /// La guilde a déjà [`MAX_SOCKETS_PER_GUILD`] sockets.
    GuildLimit,
}

/// Trame sortante en attente d'écriture sur un socket.
pub(crate) enum OutFrame {
    /// Texte JSON à envoyer tel quel.
    Text(String),
    /// Fermeture de la connexion (`code`, raison lisible).
    Close(u16, String),
}

/// Fermeture demandée hors de la file sortante, quand celle-ci est pleine.
///
/// Le hub ne peut pas déposer `OutFrame::Close` derrière une file saturée ; il
/// publie cette demande sur le canal `watch` de la connexion, que la session
/// surveille dans sa boucle. Un `watch` ne bloque jamais et n'a pas de capacité
/// à saturer : la livraison d'une fermeture ne dépend pas du client lent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OutboundClose {
    /// Code de fermeture à envoyer.
    pub(crate) code: u16,
    /// Raison de fermeture (ASCII, sans secret).
    pub(crate) reason: String,
    /// `true` pour une fermeture explicite (révocation, arrêt admin) : elle
    /// garde son code même si un `4408 slow_client` était déjà demandé.
    pub(crate) explicit: bool,
}

/// Connexion WebSocket authentifiée et enregistrée dans le hub.
struct Connection {
    guild_id: GuildId,
    client_id: OverlayClientId,
    client_id_str: String,
    client_uuid: Uuid,
    peer_label: String,
    session_mode: SessionMode,
    sender: mpsc::Sender<OutFrame>,
    /// Fermeture hors file, publiée quand la file ou une fermeture FIFO ne
    /// peut plus être déposée.
    close_tx: watch::Sender<Option<OutboundClose>>,
    /// État de fermeture ([`CLOSE_STATE_OPEN`], [`CLOSE_STATE_SLOW`] ou
    /// [`CLOSE_STATE_EXPLICIT`]). Dès qu'il n'est plus ouvert, plus aucune
    /// trame n'est acceptée pour cette connexion.
    close_state: AtomicU8,
    /// Une fermeture explicite est en cours de préparation (avant la
    /// diffusion `stop`) : un débordement pendant cette fenêtre ne doit pas
    /// publier de `4408` qui ferait fermer la socket avant le code explicite.
    explicit_requested: AtomicBool,
}

impl Connection {
    // Toutes ces méthodes sont appelées sous le verrou de `Hub::inner`, qui
    // sérialise les transitions d'état entre producteurs concurrents.
    //
    /// Dépose un texte sans jamais bloquer.
    ///
    /// Retourne `true` si la trame est dans la file. Si elle est pleine, une
    /// fermeture `4408 slow_client` est demandée pour cette connexion seule ;
    /// aucune publication n'a lieu si une fermeture explicite est déjà annoncée
    /// (`explicit_requested`), car elle doit garder son code.
    fn enqueue_text(&self, text: String) -> bool {
        if self.close_state.load(Ordering::Relaxed) != CLOSE_STATE_OPEN {
            return false;
        }
        match self.sender.try_send(OutFrame::Text(text)) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.request_slow_close();
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// Annonce qu'une fermeture explicite va suivre (avant le `stop` diffusé).
    ///
    /// Tant que la fermeture n'est pas déposée, les textes restent acceptés
    /// pour laisser passer le `stop` ; mais un débordement de file ne publie
    /// plus `4408`, ce qui garantit que la session verra le close explicite.
    fn begin_explicit_close(&self) {
        self.explicit_requested.store(true, Ordering::Relaxed);
    }

    /// Demande la fermeture explicite d'une connexion.
    ///
    /// Une fermeture explicite (révocation, arrêt admin) remplace une demande
    /// `4408 slow_client` déjà publiée par le hub, et la première fermeture
    /// explicite garde son code si plusieurs arrivent. Elle ne peut pas annuler
    /// un `4408` que la session aurait déjà lu et commencé à fermer. Elle
    /// emprunte la file quand elle a de la place, pour conserver l'ordre avec
    /// les trames déjà déposées ; si la file est pleine ou déjà marquée lente,
    /// elle est publiée hors file.
    fn enqueue_close(&self, code: u16, reason: String) -> bool {
        let Some(previous) = self.claim_explicit_close() else {
            // Une fermeture explicite est déjà en cours : la première gagne et
            // la socket va disparaître.
            return true;
        };
        if previous == CLOSE_STATE_SLOW {
            // Un `4408 slow_client` est déjà publié : l'explicite le remplace
            // hors file, sans dépendre d'une place dans la file saturée.
            self.publish_close(code, reason, true);
            return true;
        }
        match self.sender.try_send(OutFrame::Close(code, reason)) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(OutFrame::Close(code, reason))) => {
                self.publish_close(code, reason, true);
                true
            }
            Err(mpsc::error::TrySendError::Full(OutFrame::Text(_))) => false,
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// Revendique la première fermeture explicite.
    ///
    /// Retourne l'état précédent pour l'appelant qui gagne, ou `None` si une
    /// fermeture explicite est déjà en cours. Le `compare_exchange` sérialise
    /// l'arbitrage avec [`Self::request_slow_close`].
    fn claim_explicit_close(&self) -> Option<u8> {
        let mut current = self.close_state.load(Ordering::Relaxed);
        loop {
            match current {
                CLOSE_STATE_EXPLICIT => return None,
                CLOSE_STATE_OPEN | CLOSE_STATE_SLOW => {
                    match self.close_state.compare_exchange_weak(
                        current,
                        CLOSE_STATE_EXPLICIT,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => return Some(current),
                        Err(actual) => current = actual,
                    }
                }
                _ => return None,
            }
        }
    }

    /// Marque la connexion fermante à cause d'un client lent.
    ///
    /// N'a d'effet que si aucune fermeture n'a encore été demandée : une
    /// fermeture explicite ne doit jamais être remplacée par `4408`. Le log est
    /// émis une seule fois par connexion (pas de spam si la room continue de
    /// diffuser) et ne contient aucun secret.
    fn request_slow_close(&self) {
        // Une fermeture explicite prépare son `stop` puis son close : publier
        // `4408` ici laisserait la session fermer la socket avant le code
        // explicite. L'explicite publiera son propre close juste après.
        if self.explicit_requested.load(Ordering::Relaxed) {
            return;
        }
        if self
            .close_state
            .compare_exchange(
                CLOSE_STATE_OPEN,
                CLOSE_STATE_SLOW,
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .is_err()
        {
            return;
        }
        warn!(
            client = %self.client_id_str,
            guild = %self.guild_id,
            code = SLOW_CLIENT_CLOSE_CODE,
            reason = %SLOW_CLIENT_REASON,
            capacity = self.sender.max_capacity(),
            "file sortante pleine : fermeture de la connexion"
        );
        self.publish_close(SLOW_CLIENT_CLOSE_CODE, SLOW_CLIENT_REASON.to_owned(), false);
    }

    /// Publie une fermeture hors file, en remplaçant une éventuelle demande
    /// précédente (une fermeture explicite remplace le `4408 slow_client`).
    fn publish_close(&self, code: u16, reason: String, explicit: bool) {
        drop(self.close_tx.send_replace(Some(OutboundClose {
            code,
            reason,
            explicit,
        })));
    }

    /// Nombre de trames en attente dans la file sortante.
    #[cfg(test)]
    fn queue_depth(&self) -> usize {
        self.sender.max_capacity() - self.sender.capacity()
    }
}

/// Registre interne (verrou court, jamais tenu à travers un `await`).
#[derive(Default)]
struct HubInner {
    connections: HashMap<Uuid, Connection>,
    guilds: HashMap<GuildId, BTreeSet<Uuid>>,
    /// Last `device.settings.state` per connected overlay client.
    device_settings: HashMap<Uuid, DeviceSettingsStatePayload>,
}

/// Test-only checkpoint inside `ensure_runtime`, right after the engine is
/// built and before its background tasks start.
#[cfg(test)]
#[derive(Default)]
struct InitHook {
    reached: Option<tokio::sync::oneshot::Sender<()>>,
    release: Option<tokio::sync::oneshot::Receiver<()>>,
}

/// Hub WebSocket v2 : registre des overlays, diffusion et API admin.
pub struct Hub {
    inner: Mutex<HubInner>,
    engine: OnceCell<Arc<HubEngine>>,
    db: OnceCell<Db>,
    config: OnceCell<Arc<Config>>,
    events: OnceCell<AdminEvents>,
    runtime: OnceCell<Arc<Runtime>>,
    live: OnceCell<Arc<LiveRelays>>,
    ids: AtomicU64,
    #[cfg(test)]
    init_hook: Mutex<Option<InitHook>>,
    #[cfg(test)]
    broadcast_gate: Mutex<()>,
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

impl Hub {
    /// Crée un hub vide (le moteur est construit au premier `hello`).
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HubInner::default()),
            engine: OnceCell::new(),
            db: OnceCell::new(),
            config: OnceCell::new(),
            events: OnceCell::new(),
            runtime: OnceCell::new(),
            live: OnceCell::new(),
            ids: AtomicU64::new(0),
            #[cfg(test)]
            init_hook: Mutex::new(None),
            #[cfg(test)]
            broadcast_gate: Mutex::new(()),
        }
    }

    /// Blocks [`Self::broadcast_message`] while the guard lives.
    #[cfg(test)]
    pub(crate) fn hold_broadcasts(&self) -> MutexGuard<'_, ()> {
        self.broadcast_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Arms a checkpoint reached by the next `ensure_runtime`, once the engine
    /// is built but before its background tasks are spawned.
    ///
    /// Returns the receiver that fires when the checkpoint is reached and the
    /// sender that releases `ensure_runtime`. Test-only: it lets a regression
    /// test observe exactly what a concurrent `play` sees during the startup
    /// window.
    #[cfg(test)]
    pub(crate) fn arm_init_hook(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *self
            .init_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(InitHook {
            reached: Some(reached_tx),
            release: Some(release_rx),
        });
        (reached_rx, release_tx)
    }

    /// Blocks the runtime initializer at the armed checkpoint until the test
    /// releases it. A no-op when no checkpoint is armed.
    #[cfg(test)]
    async fn pass_init_hook(&self) {
        let hook = self
            .init_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mut hook) = hook {
            if let Some(reached) = hook.reached.take() {
                let _ = reached.send(());
            }
            if let Some(release) = hook.release.take() {
                let _ = release.await;
            }
        }
    }

    /// Installs the admin event channel used by the live SSE stream.
    ///
    /// Called by the router wiring before any overlay can connect.
    pub(crate) fn install_admin_events(&self, events: AdminEvents) {
        drop(self.events.set(events));
    }

    /// Installs the hot runtime settings (default media duration, …).
    pub(crate) fn install_runtime(&self, runtime: Arc<Runtime>) {
        drop(self.runtime.set(runtime));
    }

    /// Installs the relays of the lives played by the guilds.
    pub(crate) fn install_live(&self, live: Arc<LiveRelays>) {
        drop(self.live.set(live));
    }

    /// Starts the relay of a live job that is being dispatched.
    async fn start_live_relay(&self, guild_id: &GuildId, payload: &PlayPayload) {
        let Some(media) = payload
            .media
            .as_ref()
            .filter(|media| media.kind == ProtocolMediaKind::Live)
        else {
            return;
        };
        let (Some(live), Some(db)) = (self.live.get(), self.db.get()) else {
            return;
        };
        let (Ok(job_id), Ok(asset_id)) = (
            PlaybackJobId::parse(&payload.job_id),
            lc_domain::MediaAssetId::parse(&media.asset_id),
        ) else {
            return;
        };
        match db.media_assets().get(asset_id).await {
            Ok(Some(asset)) => {
                live.ensure(LiveTarget {
                    guild_id: guild_id.clone(),
                    job_id,
                    asset_id,
                    source_url: asset.source_url,
                });
            }
            Ok(None) => warn!(asset = %asset_id, "direct introuvable : relais non démarré"),
            Err(error) => {
                warn!(error = %error, "lecture du direct impossible : relais non démarré")
            }
        }
    }

    /// Stops the relays of the jobs a `stop` ends.
    fn stop_live_relays(&self, guild_id: &GuildId, payload: &StopPayload) {
        let Some(live) = self.live.get() else {
            return;
        };
        match payload.job_id.as_deref() {
            Some(job_id) => {
                if let Ok(job_id) = PlaybackJobId::parse(job_id) {
                    live.stop(guild_id, Some(job_id));
                }
            }
            None => live.stop(guild_id, None),
        }
    }

    /// Signals a change that the admin overview must reflect.
    fn overview_changed(&self) {
        if let Some(events) = self.events.get() {
            events.overview_changed();
        }
    }

    /// Verrouille le registre en tolérant un éventuel empoisonnement.
    fn lock_inner(&self) -> MutexGuard<'_, HubInner> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Génère un identifiant de trame serveur (`srv-{prefix}-{n}`).
    #[must_use]
    pub(crate) fn next_message_id(&self, prefix: &str) -> String {
        let sequence = self.ids.fetch_add(1, Ordering::Relaxed) + 1;
        format!("srv-{prefix}-{sequence:06}")
    }

    /// Enregistre une connexion authentifiée.
    ///
    /// Applique les plafonds anti-DoS [`MAX_SOCKETS_PER_CLIENT`] et
    /// [`MAX_SOCKETS_PER_GUILD`] sous le verrou du registre ; au-delà,
    /// [`RegisterError`] est renvoyé et l'appelant ferme la socket `4409`.
    ///
    /// Retourne l'identifiant de connexion et le récepteur de fermeture hors
    /// file que la session doit surveiller en parallèle de `sender`. Le canal
    /// de fermeture est créé ici pour rester apparié à la connexion.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register(
        &self,
        guild_id: GuildId,
        client_id: OverlayClientId,
        client_id_str: String,
        label: String,
        session_mode: SessionMode,
        author_name: Option<String>,
        _author_image: Option<String>,
        sender: mpsc::Sender<OutFrame>,
    ) -> Result<(Uuid, watch::Receiver<Option<OutboundClose>>), RegisterError> {
        let (close_tx, close_rx) = watch::channel(None);
        let mut inner = self.lock_inner();
        let client_sockets = inner
            .connections
            .values()
            .filter(|connection| connection.client_id == client_id)
            .count();
        if client_sockets >= MAX_SOCKETS_PER_CLIENT {
            return Err(RegisterError::ClientLimit);
        }
        let guild_sockets = inner.guilds.get(&guild_id).map_or(0, BTreeSet::len);
        if guild_sockets >= MAX_SOCKETS_PER_GUILD {
            return Err(RegisterError::GuildLimit);
        }
        let connection_id = Uuid::new_v4();
        let peer_label = peer_label(author_name.as_deref(), &label);
        let connection = Connection {
            guild_id: guild_id.clone(),
            client_id,
            client_id_str,
            client_uuid: client_id.as_uuid(),
            peer_label,
            session_mode,
            sender,
            close_tx,
            close_state: AtomicU8::new(CLOSE_STATE_OPEN),
            explicit_requested: AtomicBool::new(false),
        };
        // `_author_image` n'est pas stocké : il est déjà utilisé par la session
        // pour construire les jobs `media.trigger` (le hub n'en a pas besoin).
        inner
            .guilds
            .entry(guild_id)
            .or_default()
            .insert(connection_id);
        inner.connections.insert(connection_id, connection);
        drop(inner);
        // An overlay connects: the admin overview's connected counts change.
        self.overview_changed();
        Ok((connection_id, close_rx))
    }

    /// Retire une connexion du registre ; `true` si elle existait.
    pub(crate) fn unregister(&self, connection_id: Uuid) -> bool {
        let mut inner = self.lock_inner();
        let Some(connection) = inner.connections.remove(&connection_id) else {
            return false;
        };
        let mut empty_room = false;
        if let Some(room) = inner.guilds.get_mut(&connection.guild_id) {
            room.remove(&connection_id);
            empty_room = room.is_empty();
        }
        if empty_room {
            inner.guilds.remove(&connection.guild_id);
        }
        // The settings state is per client, not per socket: keep it while the
        // client still has another connected socket.
        let still_connected = inner
            .connections
            .values()
            .any(|other| other.client_uuid == connection.client_uuid);
        if !still_connected {
            inner.device_settings.remove(&connection.client_uuid);
        }
        drop(inner);
        // An overlay disconnects: the admin overview's connected counts change.
        self.overview_changed();
        true
    }

    /// Envoie une trame à une connexion sans bloquer ; `false` si elle n'a pas
    /// pu entrer dans la file (connexion absente, fermée ou client lent).
    pub(crate) fn send(&self, connection_id: Uuid, frame: OutFrame) -> bool {
        let inner = self.lock_inner();
        let Some(connection) = inner.connections.get(&connection_id) else {
            return false;
        };
        match frame {
            OutFrame::Text(text) => connection.enqueue_text(text),
            OutFrame::Close(code, reason) => connection.enqueue_close(code, reason),
        }
    }

    /// Profondeur courante de la file sortante d'une connexion.
    ///
    /// Réservé aux tests B-01 : le harnais de charge n'expose pas encore cette
    /// métrique, mais elle rend la borne de capacité vérifiable en unitaire.
    #[cfg(test)]
    pub(crate) fn outbound_queue_depth(&self, connection_id: Uuid) -> Option<usize> {
        self.lock_inner()
            .connections
            .get(&connection_id)
            .map(Connection::queue_depth)
    }

    /// Annonce une fermeture explicite sans encore déposer le close.
    ///
    /// Réservé aux tests B-01 : permet de vérifier qu'un débordement survenu
    /// pendant la fenêtre `stop` ne publie pas de `4408`.
    #[cfg(test)]
    pub(crate) fn prepare_explicit_close(&self, connection_id: Uuid) -> bool {
        let inner = self.lock_inner();
        let Some(connection) = inner.connections.get(&connection_id) else {
            return false;
        };
        connection.begin_explicit_close();
        true
    }

    /// Sends one protocol message to every socket of an overlay client.
    ///
    /// The lookup is by `client_uuid` (not connection id): a client may hold
    /// several sockets (up to [`MAX_SOCKETS_PER_CLIENT`]). Returns `true` when
    /// at least one socket accepted the frame.
    pub(crate) fn send_to_client(&self, client_id: &Uuid, message: ServerMessage) -> bool {
        let envelope = ServerEnvelope::new(
            self.next_message_id(message_prefix(&message)),
            now_ms(),
            message,
        );
        let text = match serde_json::to_string(&envelope) {
            Ok(text) => text,
            Err(error) => {
                warn!(error = %error, "sérialisation d'un message serveur impossible");
                return false;
            }
        };
        let inner = self.lock_inner();
        let mut delivered = false;
        for connection in inner.connections.values() {
            if connection.client_uuid == *client_id && connection.enqueue_text(text.clone()) {
                delivered = true;
            }
        }
        delivered
    }

    /// Sends one protocol message to every socket of the given overlay
    /// clients of a guild (`soundboard.changed` to a member's devices).
    ///
    /// Only the guild's room is searched: an id of another guild's client gets
    /// nothing. Returns the number of sockets that accepted the frame.
    pub(crate) fn send_to_overlay_clients(
        &self,
        guild_id: &GuildId,
        client_ids: &[Uuid],
        message: ServerMessage,
    ) -> usize {
        let envelope = ServerEnvelope::new(
            self.next_message_id(message_prefix(&message)),
            now_ms(),
            message,
        );
        let text = match serde_json::to_string(&envelope) {
            Ok(text) => text,
            Err(error) => {
                warn!(error = %error, "sérialisation d'un message serveur impossible");
                return 0;
            }
        };
        let inner = self.lock_inner();
        let Some(room) = inner.guilds.get(guild_id) else {
            return 0;
        };
        let mut delivered = 0;
        for connection_id in room {
            let Some(connection) = inner.connections.get(connection_id) else {
                continue;
            };
            if client_ids.contains(&connection.client_uuid) && connection.enqueue_text(text.clone())
            {
                delivered += 1;
            }
        }
        delivered
    }

    /// Construit la liste des pairs d'une guilde (dédupliquée par client,
    /// triée par libellé puis `clientId`, tronquée à [`MAX_PEERS`]).
    pub(crate) fn peer_list(&self, guild_id: &GuildId) -> Vec<PeerInfo> {
        let inner = self.lock_inner();
        let Some(room) = inner.guilds.get(guild_id) else {
            return Vec::new();
        };
        let mut by_client: HashMap<OverlayClientId, PeerInfo> = HashMap::new();
        for connection_id in room {
            let Some(connection) = inner.connections.get(connection_id) else {
                continue;
            };
            by_client
                .entry(connection.client_id)
                .or_insert_with(|| PeerInfo {
                    client_id: connection.client_id_str.clone(),
                    label: connection.peer_label.clone(),
                });
        }
        let mut peers: Vec<PeerInfo> = by_client.into_values().collect();
        peers.sort_by(|left, right| {
            left.label
                .cmp(&right.label)
                .then_with(|| left.client_id.cmp(&right.client_id))
        });
        peers.truncate(MAX_PEERS);
        peers
    }

    /// Diffuse un `peers` à toute la room d'une guilde ; retourne le nombre de
    /// sockets servis.
    pub(crate) fn broadcast_peers(&self, guild_id: &GuildId) -> usize {
        let peers = self.peer_list(guild_id);
        if peers.is_empty() {
            return 0;
        }
        let payload = PeersPayload {
            guild_id: guild_id.as_str().to_owned(),
            peers,
        };
        self.broadcast_message(guild_id, ServerMessage::Peers(payload))
    }

    /// Diffuse un message texte à la room d'une guilde.
    pub(crate) fn broadcast_message(&self, guild_id: &GuildId, message: ServerMessage) -> usize {
        #[cfg(test)]
        drop(self.hold_broadcasts());
        // The board ("board.changed") is part of the admin overview.
        if matches!(&message, ServerMessage::BoardChanged(_)) {
            self.overview_changed();
        }
        let envelope = ServerEnvelope::new(
            self.next_message_id(message_prefix(&message)),
            now_ms(),
            message,
        );
        let text = match serde_json::to_string(&envelope) {
            Ok(text) => text,
            Err(error) => {
                warn!(error = %error, "sérialisation d'un message serveur impossible");
                return 0;
            }
        };
        self.send_text_to_guild(guild_id, text)
    }

    /// Envoie un texte JSON déjà sérialisé à toutes les connexions d'une room.
    fn send_text_to_guild(&self, guild_id: &GuildId, text: String) -> usize {
        let inner = self.lock_inner();
        let Some(room) = inner.guilds.get(guild_id) else {
            return 0;
        };
        let mut delivered = 0;
        for connection_id in room {
            let Some(connection) = inner.connections.get(connection_id) else {
                continue;
            };
            if connection.enqueue_text(text.clone()) {
                delivered += 1;
            }
        }
        delivered
    }

    /// Broadcasts a server message to every connection, whichever guild it
    /// belongs to (`rights.changed`); returns the number of sockets served.
    pub(crate) fn broadcast_all(&self, message: ServerMessage) -> usize {
        let envelope = ServerEnvelope::new(
            self.next_message_id(message_prefix(&message)),
            now_ms(),
            message,
        );
        let text = match serde_json::to_string(&envelope) {
            Ok(text) => text,
            Err(error) => {
                warn!(error = %error, "sérialisation d'un message serveur impossible");
                return 0;
            }
        };
        self.send_text_to_all(text)
    }

    /// Sends an already serialized JSON text to every connection.
    fn send_text_to_all(&self, text: String) -> usize {
        let inner = self.lock_inner();
        let mut delivered = 0;
        for connection in inner.connections.values() {
            if connection.enqueue_text(text.clone()) {
                delivered += 1;
            }
        }
        delivered
    }

    /// Émet un `play` en unicast pour chaque socket de la guilde, avec une URL
    /// média signée pour le `clientId` de la connexion ; retourne le nombre de
    /// sockets servis.
    pub(crate) fn unicast_play(&self, guild_id: &GuildId, payload: &PlayPayload) -> usize {
        let config = self.config.get();
        let now_sec = current_unix_seconds();
        let inner = self.lock_inner();
        let Some(room) = inner.guilds.get(guild_id) else {
            return 0;
        };
        let mut delivered = 0;
        for connection_id in room {
            let Some(connection) = inner.connections.get(connection_id) else {
                continue;
            };
            // Job texte-seul (`media == null`) : aucun média à signer, le
            // payload est envoyé tel quel mais la socket est bien servie
            // (AUD-A1-001).
            let signed = if payload.media.is_none() {
                payload.clone()
            } else {
                let Some(config) = config else {
                    warn!("configuration absente : play média impossible");
                    return 0;
                };
                let Some(signed) =
                    signed_play_payload(payload, &connection.client_id_str, config, now_sec)
                else {
                    continue;
                };
                signed
            };
            let envelope = ServerEnvelope::new(
                self.next_message_id("play"),
                now_ms(),
                ServerMessage::Play(signed),
            );
            match serde_json::to_string(&envelope) {
                Ok(text) => {
                    if connection.enqueue_text(text) {
                        delivered += 1;
                    }
                }
                Err(error) => warn!(error = %error, "sérialisation d'un play impossible"),
            }
        }
        delivered
    }

    /// Diffuse un `stop` à la room ; retourne le nombre de sockets servis.
    pub(crate) fn broadcast_stop_frame(&self, guild_id: &GuildId, payload: StopPayload) -> usize {
        // Stopping a job changes the playback counters of the overview.
        self.overview_changed();
        self.broadcast_message(guild_id, ServerMessage::Stop(payload))
    }

    /// Construit le payload `welcome.currentJob` en re-signant l'URL média pour
    /// le client d'une connexion.
    pub(crate) fn signed_current_job(
        &self,
        current_job: &CurrentJobPayload,
        client_id: &str,
        now_sec: u64,
    ) -> Option<CurrentJobPayload> {
        // Job texte-seul : aucun média à signer, le payload part tel quel.
        if current_job.play.media.is_none() {
            return Some(current_job.clone());
        }
        let config = self.config.get()?;
        let play = signed_play_payload(&current_job.play, client_id, config, now_sec)?;
        Some(CurrentJobPayload {
            play,
            started_at: current_job.started_at,
            remaining_ms: current_job.remaining_ms,
        })
    }

    /// Valeurs de configuration de guilde utilisées par `welcome`/`settings`.
    pub(crate) async fn guild_defaults(&self, guild_id: &GuildId) -> (bool, u64, Option<u64>) {
        let fallback = self.runtime.get().map_or_else(
            || {
                self.config
                    .get()
                    .map_or(default_media_time_fallback(), |config| {
                        config.default_duration
                    })
            },
            |runtime| runtime.default_duration(),
        );
        let Some(db) = self.db.get() else {
            return (true, fallback, None);
        };
        match db.guilds().get(guild_id).await {
            Ok(Some(guild)) => (
                true,
                guild
                    .default_media_time
                    .and_then(|value| u64::try_from(value).ok())
                    .unwrap_or(fallback),
                guild
                    .max_media_time
                    .and_then(|value| u64::try_from(value).ok()),
            ),
            Ok(None) => (true, fallback, None),
            Err(error) => {
                warn!(error = %error, guild = %guild_id, "lecture de la guilde impossible");
                (true, fallback, None)
            }
        }
    }

    /// Diffuse un `settings` à la room avec les valeurs fournies.
    pub(crate) fn broadcast_settings_values(
        &self,
        guild_id: &GuildId,
        show_text_default: bool,
        default_media_time: u64,
        max_media_time: Option<u64>,
    ) -> usize {
        let inner = self.lock_inner();
        let Some(room) = inner.guilds.get(guild_id) else {
            return 0;
        };
        let mut delivered = 0;
        for connection_id in room {
            let Some(connection) = inner.connections.get(connection_id) else {
                continue;
            };
            let payload = SettingsPayload {
                guild_id: guild_id.as_str().to_owned(),
                session_mode: connection.session_mode,
                show_text_default,
                default_media_time,
                max_media_time,
            };
            let envelope = ServerEnvelope::new(
                self.next_message_id("settings"),
                now_ms(),
                ServerMessage::Settings(payload),
            );
            match serde_json::to_string(&envelope) {
                Ok(text) => {
                    if connection.enqueue_text(text) {
                        delivered += 1;
                    }
                }
                Err(error) => warn!(error = %error, "sérialisation d'un settings impossible"),
            }
        }
        delivered
    }

    /// Construit paresseusement le moteur de lecture partagé.
    ///
    /// Le moteur n'est créé qu'une fois (au premier `hello`) puis réutilisé ;
    /// ses tâches de fond (boucle `tick` et purge de rétention) sont arrêtées
    /// par `AppState::shutdown`.
    pub async fn ensure_runtime(
        self: &Arc<Self>,
        state: &AppState,
    ) -> Result<Arc<HubEngine>, HubError> {
        if let Some(engine) = self.engine.get() {
            return Ok(Arc::clone(engine));
        }
        let db = state.db.clone().ok_or(HubError::DatabaseUnavailable)?;
        let config = Arc::clone(&state.config);
        // AUD-A1-009: publish the hub's database and configuration *before*
        // the engine exists (`get_or_try_init` makes it visible to concurrent
        // sessions as soon as it returns), and therefore before its `run`
        // task can dispatch a `play`. Otherwise a session that arrives in
        // that window takes the early return above and a media `play` finds
        // `config` unset, delivering zero frames and failing the job.
        //
        // Both setters run before the fallible initialization; on error the
        // cells keep these immutable handles (same `AppState`, idempotent
        // `set`), so a retry is safe and publishes nothing partial.
        drop(self.db.set(db.clone()));
        drop(self.config.set(Arc::clone(&config)));
        let shutdown = state.shutdown.clone();
        let weak_hub = Arc::downgrade(self);
        let engine_db = db.clone();
        let engine_config = Arc::clone(&config);
        #[cfg(test)]
        let hook_hub = Arc::clone(self);
        // The engine config is frozen at creation, so seed it with the current
        // hot value. Jobs created afterwards carry their own resolved duration.
        let default_duration = self
            .runtime
            .get()
            .map_or(engine_config.default_duration, |runtime| {
                runtime.default_duration()
            });
        // The live guard, unlike the default duration, is shared: the admin
        // console changes it for the running engine.
        let live_guard = self.runtime.get().map_or_else(
            || lc_playback::LiveGuard::new(engine_config.media_live_max_duration_sec),
            |runtime| runtime.live_guard(),
        );
        let engine = self
            .engine
            .get_or_try_init(|| async move {
                let playback_config = PlaybackConfig::default()
                    .with_api_base_url(
                        engine_config
                            .api_url
                            .as_str()
                            .trim_end_matches('/')
                            .to_owned(),
                    )
                    .with_default_duration_sec(
                        i64::try_from(default_duration).unwrap_or(i64::MAX),
                    )
                    .with_retention(time::Duration::hours(
                        i64::try_from(engine_config.playback_job_retention_hours)
                            .unwrap_or(i64::MAX),
                    ))
                    // Le flux progressif crée le job pendant que le média se
                    // télécharge : le serveur sert les octets au fil de l'eau
                    // et complète l'asset à la fin (voir `media::progressive`).
                    .with_allow_processing_assets(true)
                    .with_live_guard(live_guard);
                let engine = Arc::new(HubEngine::new(
                    engine_db,
                    playback_config,
                    HubSink::new(weak_hub),
                    SystemClock,
                ));

                // Deterministic observation point for the startup-window
                // regression test: the runtime is built, its tasks are not
                // spawned yet, so nothing else can be observed here.
                #[cfg(test)]
                hook_hub.pass_init_hook().await;

                let run_engine = Arc::clone(&engine);
                let run_shutdown = shutdown.subscribe();
                tokio::spawn(async move {
                    if let Err(error) = run_engine.run(run_shutdown.wait()).await {
                        tracing::error!(error = %error, "moteur de lecture arrêté sur erreur");
                    }
                });

                let purge_engine = Arc::clone(&engine);
                let purge_shutdown = shutdown.subscribe();
                tokio::spawn(async move {
                    let shutdown = purge_shutdown.wait();
                    tokio::pin!(shutdown);
                    let mut ticker = interval(PURGE_INTERVAL);
                    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
                    ticker.tick().await;
                    loop {
                        tokio::select! {
                            () = &mut shutdown => break,
                            _ = ticker.tick() => {
                                let now = time::UtcDateTime::now();
                                match purge_engine.purge(now).await {
                                    Ok(report) => debug!(
                                        playback_jobs = report.playback_jobs,
                                        pairing_codes = report.pairing_codes,
                                        unused_ingest_tokens = report.unused_ingest_tokens,
                                        "purge de rétention effectuée"
                                    ),
                                    Err(error) => warn!(error = %error, "échec de la purge de rétention"),
                                }
                            }
                        }
                    }
                });

                Ok::<Arc<HubEngine>, HubError>(engine)
            })
            .await?
            .clone();
        info!("moteur de lecture initialisé par le hub WebSocket");
        Ok(engine)
    }

    /// Moteur de lecture, si le hub a déjà servi au moins un `hello`.
    #[must_use]
    pub fn engine(&self) -> Option<Arc<HubEngine>> {
        self.engine.get().cloned()
    }

    /// Base de données du hub, si le moteur a été initialisé.
    #[must_use]
    pub fn db(&self) -> Option<Db> {
        self.db.get().cloned()
    }

    /// Nombre de sockets actuellement enregistrés.
    #[must_use]
    pub fn connected_count(&self) -> usize {
        self.lock_inner().connections.len()
    }

    /// Nombre de sockets enregistrés pour une guilde.
    #[must_use]
    pub fn connected_for_guild(&self, guild_id: &GuildId) -> usize {
        self.lock_inner()
            .guilds
            .get(guild_id)
            .map_or(0, BTreeSet::len)
    }

    /// `true` si au moins un socket de ce client est connecté.
    #[must_use]
    pub fn is_connected(&self, client_id: &Uuid) -> bool {
        self.lock_inner()
            .connections
            .values()
            .any(|connection| connection.client_uuid == *client_id)
    }

    /// Last `device.settings.state` reported by a connected client.
    #[must_use]
    pub fn device_settings(&self, client_id: &Uuid) -> Option<DeviceSettingsStatePayload> {
        self.lock_inner().device_settings.get(client_id).copied()
    }

    /// Stores the state reported by a client socket.
    pub(crate) fn set_device_settings(&self, client_id: &Uuid, state: DeviceSettingsStatePayload) {
        self.lock_inner().device_settings.insert(*client_id, state);
    }

    /// Session mode of one live connection (authoritative for read-only
    /// checks), or `None` if the connection is unknown.
    #[must_use]
    pub(crate) fn connection_session_mode(&self, connection_id: Uuid) -> Option<SessionMode> {
        self.lock_inner()
            .connections
            .get(&connection_id)
            .map(|connection| connection.session_mode)
    }

    /// Applies a new session mode to every live socket of a client.
    ///
    /// The WS session reads this value for each command, so a mode change is
    /// effective immediately without reconnecting.
    pub(crate) fn set_session_mode(&self, client_id: &Uuid, mode: SessionMode) -> bool {
        let mut inner = self.lock_inner();
        let mut updated = false;
        for connection in inner.connections.values_mut() {
            if connection.client_uuid == *client_id {
                connection.session_mode = mode;
                updated = true;
            }
        }
        updated
    }

    /// Ferme toutes les connexions d'un client avec le code donné.
    ///
    /// Pour une révocation (`4402`), le hub diffuse d'abord
    /// `stop {reason:"revoked", jobId:null}` (protocole §6.3/§10) puis envoie
    /// les close. L'ordre `stop` puis close est garanti quand la file a encore
    /// de la place ; si le `stop` sature la file, le close explicite part hors
    /// file, gagne sur un éventuel `4408 slow_client`, mais l'ordre n'est plus
    /// garanti (le stop est best-effort).
    /// Retourne `true` si au moins un socket a été ciblé.
    pub fn close_client(&self, client_id: &Uuid, code: u16) -> bool {
        self.close_client_with_reason(client_id, code, close_reason_for_code(code))
    }

    /// Closes every connection of a client with an explicit reason.
    ///
    /// For a revocation (`4402`), the hub still broadcasts
    /// `stop {reason:"revoked", jobId:null}` first regardless of `reason`;
    /// revoking a membership and a voluntary leave use different close
    /// reasons for the same code.
    pub fn close_client_with_reason(&self, client_id: &Uuid, code: u16, reason: &str) -> bool {
        let reason = reason.to_owned();
        let revoked = code == close_code::REVOKED;
        let (connection_ids, guilds): (Vec<Uuid>, BTreeSet<GuildId>) = {
            let inner = self.lock_inner();
            let mut connection_ids = Vec::new();
            let mut guilds = BTreeSet::new();
            for (connection_id, connection) in &inner.connections {
                if connection.client_uuid == *client_id {
                    connection.begin_explicit_close();
                    connection_ids.push(*connection_id);
                    guilds.insert(connection.guild_id.clone());
                }
            }
            (connection_ids, guilds)
        };
        if connection_ids.is_empty() {
            return false;
        }
        if revoked {
            let payload = StopPayload {
                reason: StopReason::Revoked,
                job_id: None,
            };
            for guild_id in &guilds {
                self.broadcast_stop_frame(guild_id, payload.clone());
            }
        }
        let mut closed = false;
        for connection_id in connection_ids {
            if self.send(connection_id, OutFrame::Close(code, reason.clone())) {
                closed = true;
            }
        }
        if revoked {
            self.spawn_release_after_revocation(&guilds);
        }
        closed
    }

    /// Réconcilie l'état des jobs après révocation sans rediffuser de `stop`
    /// (le payload a déjà été diffusé en amont par [`Self::close_client`]).
    fn spawn_release_after_revocation(&self, guilds: &BTreeSet<GuildId>) {
        let Some(engine) = self.engine.get().cloned() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            warn!("révocation hors runtime Tokio : jobs PLAYING non réconciliés");
            return;
        };
        for guild_id in guilds {
            let engine = Arc::clone(&engine);
            let guild_id = guild_id.clone();
            handle.spawn(async move {
                if let Err(error) = engine
                    .release_playing_without_stop(&guild_id, None, StopReason::Revoked)
                    .await
                {
                    warn!(error = %error, guild = %guild_id, "libération des jobs après révocation impossible");
                }
            });
        }
    }

    /// Arrête tous les jobs de la guilde (reason `manual`) ; retourne le nombre
    /// de jobs effectivement arrêtés.
    pub async fn broadcast_stop(&self, guild_id: &GuildId) -> usize {
        self.broadcast_stop_with_reason(guild_id, None, StopReason::Manual)
            .await
    }

    /// Arrête des jobs avec une raison protocolaire explicite.
    ///
    /// `job_id` ciblé produit un `stop {jobId}` ; `None` arrête toute la file
    /// (le `jobId` du payload suit `lc-playback` : l'identifiant unique si un
    /// seul job est libéré, sinon `null`).
    pub async fn broadcast_stop_with_reason(
        &self,
        guild_id: &GuildId,
        job_id: Option<PlaybackJobId>,
        reason: StopReason,
    ) -> usize {
        let Some(engine) = self.engine.get().cloned() else {
            return 0;
        };
        match engine.stop_with_reason(guild_id, job_id, reason).await {
            Ok(outcome) => outcome.stopped.len(),
            Err(error) => {
                warn!(error = %error, guild = %guild_id, "arrêt de guilde impossible");
                0
            }
        }
    }

    /// Purge administrateur : `stop {reason:"purge", jobId:null}` dédié.
    pub async fn broadcast_purge(&self, guild_id: &GuildId) -> usize {
        let Some(engine) = self.engine.get().cloned() else {
            return 0;
        };
        match engine
            .stop_all_with_reason(guild_id, StopReason::Purge)
            .await
        {
            Ok(outcome) => outcome.stopped.len(),
            Err(error) => {
                warn!(error = %error, guild = %guild_id, "purge de guilde impossible");
                0
            }
        }
    }

    /// Diffuse un `settings` à jour à la room de la guilde ; retourne le nombre
    /// de sockets servis.
    pub async fn broadcast_settings(&self, guild_id: &GuildId) -> usize {
        let (show_text_default, default_media_time, max_media_time) =
            self.guild_defaults(guild_id).await;
        self.broadcast_settings_values(
            guild_id,
            show_text_default,
            default_media_time,
            max_media_time,
        )
    }
}

/// Stops, through the playback engine, the job of a live that ended on its
/// platform: every overlay gets `stop {reason: "live_ended"}`.
pub(crate) struct HubLiveEnder(pub(crate) Weak<Hub>);

impl crate::media::live::LiveEnder for HubLiveEnder {
    fn live_ended<'a>(
        &'a self,
        guild_id: &'a GuildId,
        job_id: PlaybackJobId,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let Some(engine) = self.0.upgrade().and_then(|hub| hub.engine()) else {
                return;
            };
            if let Err(error) = engine
                .stop_with_reason(guild_id, Some(job_id), StopReason::LiveEnded)
                .await
            {
                warn!(job = %job_id, error = %error, "arrêt d'un direct terminé impossible");
            }
        })
    }
}

/// Adaptateur entre `lc-playback` et le hub WebSocket.
pub struct HubSink {
    hub: Weak<Hub>,
}

impl HubSink {
    fn new(hub: Weak<Hub>) -> Self {
        Self { hub }
    }
}

impl PlaybackSink for HubSink {
    fn on_play(
        &self,
        guild_id: &GuildId,
        payload: PlayPayload,
    ) -> impl std::future::Future<Output = usize> + Send {
        let hub = self.hub.clone();
        let guild_id = guild_id.clone();
        async move {
            let Some(hub) = hub.upgrade() else {
                return 0;
            };
            // The relay starts with the job, before any overlay asks for it.
            hub.start_live_relay(&guild_id, &payload).await;
            let delivered = hub.unicast_play(&guild_id, &payload);
            // A job started playing: the admin playback counters changed.
            hub.overview_changed();
            if delivered == 0 && hub.connected_for_guild(&guild_id) > 0 {
                // Des sockets existent mais aucune n'a pu recevoir le média
                // (URL non signable, configuration absente…) : `lc-playback`
                // marque le job FAILED ; on prévient les clients via `error`
                // non fatal (P2, AUD-COR-12).
                let error = lc_protocol::ServerErrorPayload {
                    code: "dispatch_failed".to_owned(),
                    message: "aucun overlay connecté n'a pu recevoir le média".to_owned(),
                    job_id: Some(payload.job_id.clone()),
                };
                hub.broadcast_message(&guild_id, ServerMessage::Error(error));
            }
            delivered
        }
    }

    fn on_stop(
        &self,
        guild_id: &GuildId,
        payload: StopPayload,
    ) -> impl std::future::Future<Output = ()> + Send {
        let hub = self.hub.clone();
        let guild_id = guild_id.clone();
        async move {
            if let Some(hub) = hub.upgrade() {
                hub.stop_live_relays(&guild_id, &payload);
                hub.broadcast_stop_frame(&guild_id, payload);
            }
        }
    }

    fn on_pause(
        &self,
        guild_id: &GuildId,
        payload: PausePayload,
    ) -> impl std::future::Future<Output = ()> + Send {
        let hub = self.hub.clone();
        let guild_id = guild_id.clone();
        async move {
            if let Some(hub) = hub.upgrade() {
                hub.broadcast_message(&guild_id, ServerMessage::Pause(payload));
            }
        }
    }
}

/// Résultat de l'authentification d'un token d'appairage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AuthError {
    /// Token absent ou vide.
    MissingToken,
    /// Hash inconnu.
    InvalidToken,
    /// Client révoqué ou supprimé.
    Revoked,
    /// Erreur interne (base de données).
    Internal(String),
}

impl AuthError {
    /// Code de fermeture WebSocket associé.
    pub(crate) fn code(&self) -> u16 {
        match self {
            Self::MissingToken | Self::InvalidToken => close_code::UNAUTHORIZED,
            Self::Revoked => close_code::REVOKED,
            Self::Internal(_) => close_code::INTERNAL_ERROR,
        }
    }

    /// Raison de fermeture associée.
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::MissingToken => close_reason::MISSING_TOKEN,
            Self::InvalidToken => close_reason::INVALID_TOKEN,
            Self::Revoked => close_reason::REVOKED,
            Self::Internal(_) => close_reason::INTERNAL_ERROR,
        }
    }
}

/// Authentifie un token d'appairage en clair.
///
/// Le token est haché en SHA-256 puis comparé au `token_hash` stocké par
/// `lc-db`. En cas d'échec, un SELECT ciblé distingue « inconnu » de
/// « révoqué » pour émettre respectivement `4401 invalid_token` et
/// `4402 revoked` (cf. `docs/rust/protocol-v2.md`).
///
/// Un client banni est refusé comme révoqué (`4402`) : la garde partagée avec
/// HTTP relit le membre même retiré et vérifie l'empreinte matérielle, si bien
/// qu'un crash entre le ban et l'exclusion ne laisse pas de socket utilisable.
pub(crate) async fn authenticate(db: &Db, token: &str) -> Result<OverlayClient, AuthError> {
    let token = token.trim();
    if token.is_empty() {
        return Err(AuthError::MissingToken);
    }
    let token_hash = hash_token(token);
    match db.overlay_clients().get_by_token_hash(&token_hash).await {
        Ok(Some(client)) => match crate::http::overlay::client_banned(db, &client).await {
            Ok(true) => {
                warn!(
                    client_id = %client.id.to_canonical(),
                    "client banni : authentification WebSocket refusée"
                );
                Err(AuthError::Revoked)
            }
            Ok(false) => Ok(client),
            Err(error) => Err(AuthError::Internal(error.to_string())),
        },
        Ok(None) => {
            let row: Option<(Option<i64>,)> =
                sqlx::query_as("SELECT revoked_at FROM overlay_clients WHERE token_hash = ?")
                    .bind(token_hash.as_str())
                    .fetch_optional(db.pool())
                    .await
                    .map_err(|error| AuthError::Internal(error.to_string()))?;
            match row {
                Some((Some(_),)) => Err(AuthError::Revoked),
                Some((None,)) | None => Err(AuthError::InvalidToken),
            }
        }
        Err(error) => Err(AuthError::Internal(error.to_string())),
    }
}

/// Calcule l'empreinte SHA-256 hexadécimale d'un token d'appairage.
#[must_use]
pub(crate) fn hash_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    hex::encode(digest)
}

/// Convertit le mode de session du domaine vers le mode protocolaire.
#[must_use]
pub(crate) fn protocol_session_mode(mode: OverlaySessionMode) -> SessionMode {
    match mode {
        OverlaySessionMode::Normal => SessionMode::Normal,
        OverlaySessionMode::InviteReadOnly => SessionMode::InviteReadOnly,
    }
}

/// Préfixe d'identifiant de trame pour un message serveur.
#[must_use]
pub(crate) fn message_prefix(message: &ServerMessage) -> &'static str {
    match message {
        ServerMessage::Welcome(_) => "welcome",
        ServerMessage::Settings(_) => "settings",
        ServerMessage::Peers(_) => "peers",
        ServerMessage::Play(_) => "play",
        ServerMessage::Stop(_) => "stop",
        ServerMessage::Pause(_) => "pause",
        ServerMessage::Seek(_) => "seek",
        ServerMessage::Ack(_) => "ack",
        ServerMessage::Error(_) => "error",
        ServerMessage::MediaIngestion(_) => "ingestion",
        ServerMessage::BoardChanged(_) => "board",
        ServerMessage::AdminChanged(_) => "admin",
        ServerMessage::DeviceSettings(_) => "device-settings",
        ServerMessage::SessionChanged(_) => "session-changed",
        ServerMessage::RightsChanged(_) => "rights-changed",
        ServerMessage::SoundboardChanged(_) => "soundboard-changed",
    }
}

/// Raison de fermeture associée à un code utilisé par l'administration.
#[must_use]
pub(crate) fn close_reason_for_code(code: u16) -> &'static str {
    match code {
        close_code::NORMAL => close_reason::CLIENT_SHUTDOWN,
        close_code::GOING_AWAY => close_reason::SERVER_SHUTDOWN,
        close_code::UNAUTHORIZED => close_reason::INVALID_TOKEN,
        close_code::REVOKED => close_reason::REVOKED,
        close_code::OUTDATED_PROTOCOL => close_reason::OUTDATED_PROTOCOL,
        close_code::GUILD_DELETED => close_reason::GUILD_DELETED,
        close_code::FRAME_TOO_LARGE => close_reason::FRAME_TOO_LARGE,
        close_code::RATE_LIMITED => close_reason::RATE_LIMITED,
        _ => close_reason::INTERNAL_ERROR,
    }
}

/// Construit un payload `play` avec une URL média signée pour un client.
///
/// La signature est déléguée à `crate::media_url` (`HMAC-SHA256` sur
/// `assetId|clientId|exp`) et l'offset de reprise est conservé à l'identique
/// dans la query (`startOffsetSec`) et le fragment (`#t=`). Un média progressif
/// porte `startCs` à la place : l'URL demande une fenêtre qui démarre déjà à
/// cette position, sans second seek, et `startCs` n'entre pas dans la signature.
pub(crate) fn signed_play_payload(
    payload: &PlayPayload,
    client_id: &str,
    config: &Config,
    now_sec: u64,
) -> Option<PlayPayload> {
    // Job texte-seul (`media == null`) : il n'y a aucune URL à signer, le
    // payload `play` part tel quel (COR-07 / AUD-A1-001).
    if payload.media.is_none() {
        return Some(payload.clone());
    }
    let media = payload.media.as_ref()?;
    let secret = config.media_url_secret.expose_secret();
    if secret.is_empty() {
        warn!("MEDIA_URL_SECRET absent : impossible de signer l'URL média d'un play");
        return None;
    }
    // A live is read from the relay of its job, for as long as it may play,
    // and always from where the stream is now (no offset).
    if media.kind == ProtocolMediaKind::Live {
        let play_sec = payload
            .duration_cs
            .map_or(payload.duration_sec, |centiseconds| {
                centiseconds.div_ceil(100)
            });
        let expires_at = media_url::expiry_for(media.kind, Some(play_sec), now_sec);
        let url = media_url::sign_live_url(
            secret.as_bytes(),
            config.api_url.as_str(),
            &payload.job_id,
            client_id,
            expires_at,
        )
        .ok()?;
        let mut signed = payload.clone();
        signed.media = Some(MediaPayload {
            url,
            start_offset_sec: None,
            start_offset_cs: None,
            artwork_url: None,
            ..media.clone()
        });
        return Some(signed);
    }
    let expires_at = media_url::expiry_for(media.kind, media.duration_sec, now_sec);
    let signature = media_url::sign(
        secret.as_bytes(),
        media.asset_id.as_str(),
        client_id,
        expires_at,
    )
    .ok()?;
    let mut url = format!(
        "{}/overlay/media/{}?clientId={client_id}&exp={expires_at}&sig={signature}",
        config.api_url.as_str().trim_end_matches('/'),
        media.asset_id,
    );
    let seekable = matches!(
        media.kind,
        ProtocolMediaKind::Audio | ProtocolMediaKind::Video
    );
    let start_offset_cs = media
        .start_offset_cs
        .filter(|centiseconds| *centiseconds > 0);
    let start_offset = start_offset_cs
        .map(|centiseconds| centiseconds as f64 / 100.0)
        .or_else(|| {
            media
                .start_offset_sec
                .filter(|seconds| *seconds > 0)
                .map(|seconds| seconds as f64)
        });
    // A progressive window already starts at its position: the URL only names
    // that window (`startCs`, not signed) and must not ask the player to seek
    // again with `startOffsetSec`/`#t=`.
    if let Some(start_cs) = media.progressive_start_cs {
        if start_cs > 0 {
            url.push_str(&format!("&startCs={start_cs}"));
        }
    } else if let (true, Some(offset)) = (seekable, start_offset) {
        let offset = format_offset_seconds(offset);
        url.push_str(&format!("&startOffsetSec={offset}#t={offset}"));
    }
    // The picture of an audio shares the media's expiry.
    let artwork_url = media.artwork_asset_id.as_deref().and_then(|artwork_id| {
        let signature =
            media_url::sign(secret.as_bytes(), artwork_id, client_id, expires_at).ok()?;
        Some(format!(
            "{}/overlay/media/{artwork_id}?clientId={client_id}&exp={expires_at}&sig={signature}",
            config.api_url.as_str().trim_end_matches('/'),
        ))
    });
    let mut signed = payload.clone();
    signed.media = Some(MediaPayload {
        url,
        artwork_url,
        ..media.clone()
    });
    Some(signed)
}

/// Nombre maximal de pairs (voir [`MAX_PEERS`]).
/// Convertit un libellé d'auteur/appareil en libellé de pair.
fn peer_label(author_name: Option<&str>, device_label: &str) -> String {
    if let Some(author_name) = author_name {
        let trimmed = author_name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    let trimmed = device_label.trim();
    if trimmed.is_empty() {
        "unknown-device".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Valeur par défaut de `defaultMediaTime` (legacy `DEFAULT_DURATION=5`).
fn default_media_time_fallback() -> u64 {
    5
}

/// Heure murale en secondes Unix (signature des URLs média).
fn current_unix_seconds() -> u64 {
    u64::try_from(time::UtcDateTime::now().unix_timestamp()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use lc_protocol::{
        AdminChangeKind, AdminChangedPayload, RightsChangedPayload, SessionChangedPayload,
        SoundboardChangedPayload,
    };

    fn registered_hub() -> (Arc<Hub>, Uuid, Uuid) {
        let hub = Arc::new(Hub::new());
        let guild = GuildId::parse("123456789012345678").expect("guilde");
        let client = OverlayClientId::new_v4();
        let (sender, _receiver) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let (connection, _close_rx) = hub
            .register(
                guild,
                client,
                client.to_canonical(),
                "poste".to_owned(),
                SessionMode::Normal,
                Some("Auteur".to_owned()),
                None,
                sender,
            )
            .expect("connexion enregistrée");
        (hub, connection, client.as_uuid())
    }

    #[test]
    fn session_mode_is_live_and_device_settings_are_cleared_on_disconnect() {
        let (hub, connection, client) = registered_hub();
        assert_eq!(
            hub.connection_session_mode(connection),
            Some(SessionMode::Normal)
        );
        assert!(hub.set_session_mode(&client, SessionMode::InviteReadOnly));
        assert_eq!(
            hub.connection_session_mode(connection),
            Some(SessionMode::InviteReadOnly)
        );

        let state = DeviceSettingsStatePayload {
            volume: 0.5,
            media_muted: true,
            paused: false,
        };
        hub.set_device_settings(&client, state);
        assert_eq!(hub.device_settings(&client), Some(state));

        assert!(hub.unregister(connection));
        assert_eq!(hub.device_settings(&client), None);
        assert_eq!(hub.connection_session_mode(connection), None);
    }

    #[test]
    fn admin_changed_is_sent_to_the_guild_room() {
        let hub = Hub::new();
        let guild = GuildId::parse("123456789012345678").expect("guilde");
        let client = OverlayClientId::new_v4();
        let (sender, mut receiver) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        hub.register(
            guild.clone(),
            client,
            client.to_canonical(),
            "poste".to_owned(),
            SessionMode::Normal,
            Some("Auteur".to_owned()),
            None,
            sender,
        )
        .expect("connexion enregistrée");

        assert_eq!(
            hub.broadcast_message(
                &guild,
                ServerMessage::AdminChanged(AdminChangedPayload {
                    guild_id: guild.as_str().to_owned(),
                    kind: AdminChangeKind::PairingCodes,
                }),
            ),
            1
        );
        let Ok(OutFrame::Text(text)) = receiver.try_recv() else {
            panic!("admin.changed doit être diffusé");
        };
        let envelope: ServerEnvelope = serde_json::from_str(&text).expect("enveloppe");
        match envelope.message {
            ServerMessage::AdminChanged(payload) => {
                assert_eq!(payload.guild_id, guild.as_str());
                assert_eq!(payload.kind, AdminChangeKind::PairingCodes);
            }
            other => panic!("message inattendu : {other:?}"),
        }
    }

    /// Registers one socket of `client` in `guild` and returns its frames.
    fn connect(hub: &Hub, guild: &GuildId, client: OverlayClientId) -> mpsc::Receiver<OutFrame> {
        let (sender, receiver) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        hub.register(
            guild.clone(),
            client,
            client.to_canonical(),
            "poste".to_owned(),
            SessionMode::Normal,
            None,
            None,
            sender,
        )
        .expect("connexion enregistrée");
        receiver
    }

    /// The guild of the `soundboard.changed` frame waiting in `receiver`.
    fn soundboard_change(receiver: &mut mpsc::Receiver<OutFrame>) -> Option<String> {
        let Ok(OutFrame::Text(text)) = receiver.try_recv() else {
            return None;
        };
        let envelope: ServerEnvelope = serde_json::from_str(&text).expect("enveloppe");
        match envelope.message {
            ServerMessage::SoundboardChanged(payload) => Some(payload.guild_id),
            other => panic!("message inattendu : {other:?}"),
        }
    }

    #[test]
    fn soundboard_changes_reach_only_the_given_clients_of_the_guild() {
        let hub = Hub::new();
        let guild = GuildId::parse("123456789012345678").expect("guilde");
        let other_guild = GuildId::parse("987654321098765432").expect("guilde");
        let laptop = OverlayClientId::new_v4();
        let desktop = OverlayClientId::new_v4();
        let neighbour = OverlayClientId::new_v4();
        let elsewhere = OverlayClientId::new_v4();
        let mut laptop_first = connect(&hub, &guild, laptop);
        let mut laptop_second = connect(&hub, &guild, laptop);
        let mut desktop_socket = connect(&hub, &guild, desktop);
        let mut neighbour_socket = connect(&hub, &guild, neighbour);
        let mut elsewhere_socket = connect(&hub, &other_guild, elsewhere);

        let message = ServerMessage::SoundboardChanged(SoundboardChangedPayload {
            guild_id: guild.as_str().to_owned(),
        });
        let targets = [laptop.as_uuid(), desktop.as_uuid(), elsewhere.as_uuid()];
        assert_eq!(
            hub.send_to_overlay_clients(&guild, &targets, message.clone()),
            3,
            "both sockets of the laptop and the desktop's"
        );
        for receiver in [&mut laptop_first, &mut laptop_second, &mut desktop_socket] {
            assert_eq!(soundboard_change(receiver).as_deref(), Some(guild.as_str()));
        }
        assert_eq!(soundboard_change(&mut neighbour_socket), None);
        assert_eq!(
            soundboard_change(&mut elsewhere_socket),
            None,
            "a client of another guild is not reached through this guild"
        );
        assert_eq!(hub.send_to_overlay_clients(&guild, &[], message), 0);
        assert_eq!(soundboard_change(&mut laptop_first), None);
    }

    #[test]
    fn new_server_messages_have_a_stable_prefix() {
        assert_eq!(
            message_prefix(&ServerMessage::DeviceSettings(Default::default())),
            "device-settings"
        );
        assert_eq!(
            message_prefix(&ServerMessage::SessionChanged(SessionChangedPayload {
                session_mode: SessionMode::Normal,
            })),
            "session-changed"
        );
        assert_eq!(
            message_prefix(&ServerMessage::RightsChanged(RightsChangedPayload {})),
            "rights-changed"
        );
        assert_eq!(
            message_prefix(&ServerMessage::SoundboardChanged(
                SoundboardChangedPayload {
                    guild_id: "g".to_owned(),
                }
            )),
            "soundboard-changed"
        );
        assert_eq!(
            message_prefix(&ServerMessage::AdminChanged(AdminChangedPayload {
                guild_id: "g".to_owned(),
                kind: AdminChangeKind::Members,
            })),
            "admin"
        );
    }

    #[test]
    fn close_reason_for_code_is_total_and_non_empty() {
        // The mapping backs every `close_client_with_reason` call: each u16
        // code, documented or not, must resolve to a non-empty reason string.
        for code in 0..=u16::MAX {
            assert!(
                !close_reason_for_code(code).is_empty(),
                "close_reason_for_code({code}) returned an empty reason"
            );
        }
    }

    #[test]
    fn documented_close_codes_map_to_their_reason() {
        // The eight documented code-to-reason pairs of `close_reason_for_code`.
        let pairs = [
            (close_code::NORMAL, close_reason::CLIENT_SHUTDOWN),
            (close_code::GOING_AWAY, close_reason::SERVER_SHUTDOWN),
            (close_code::UNAUTHORIZED, close_reason::INVALID_TOKEN),
            (close_code::REVOKED, close_reason::REVOKED),
            (
                close_code::OUTDATED_PROTOCOL,
                close_reason::OUTDATED_PROTOCOL,
            ),
            (close_code::GUILD_DELETED, close_reason::GUILD_DELETED),
            (close_code::FRAME_TOO_LARGE, close_reason::FRAME_TOO_LARGE),
            (close_code::RATE_LIMITED, close_reason::RATE_LIMITED),
        ];
        for &(code, reason) in &pairs {
            assert_eq!(
                close_reason_for_code(code),
                reason,
                "close_reason_for_code({code})"
            );
        }
        // Every other u16 code — documented close codes without a dedicated
        // arm and all undocumented values — falls back to INTERNAL_ERROR.
        for code in 0..=u16::MAX {
            if !pairs.iter().any(|&(mapped, _)| mapped == code) {
                assert_eq!(
                    close_reason_for_code(code),
                    close_reason::INTERNAL_ERROR,
                    "close_reason_for_code({code}) should fall back to INTERNAL_ERROR"
                );
            }
        }
    }
}
