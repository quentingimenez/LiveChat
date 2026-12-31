//! Bibliothèque du serveur LiveChat (Phase 3a).
//!
//! Le binaire [`main`] est volontairement mince : tout vit ici, pour que les
//! lanes suivantes (routes overlay/ingest, hub WebSocket, adaptateur
//! `lc-playback`) puissent tester et greffer leurs modules sans se disputer
//! `main.rs`.
//!
//! ## Modules
//!
//! - [`config`] : configuration d'environnement typée et validée (mêmes noms et
//!   valeurs par défaut que le serveur WebSocket legacy) ;
//! - [`app`] : état partagé [`AppState`], assemblage du routeur axum et
//!   ouverture de la base SQLite ;
//! - [`http`] : sous-routeurs et middlewares transverses (sécurité, CORS, rate
//!   limit, normalisation d'erreurs, `/health`) ;
//! - [`shutdown`] : signal d'arrêt partagé, handlers de signaux et délai de
//!   drainage.
//!
//! ## Cycle de vie
//!
//! [`run`] initialise la journalisation, ouvre la base si elle est configurée,
//! lie la socket TCP, puis sert le routeur jusqu'à un signal d'arrêt (`Ctrl+C`
//! ou `SIGTERM`). Le serveur ne dépend d'aucune intégration externe pour
//! démarrer : Discord et SQLite sont facultatifs, et `/health` publie leur état
//! réel (`ok` / `down` / `disabled`).
//!
//! Aucun endpoint de *shutdown* ou de debug n'est exposé : l'arrêt gracieux
//! passe uniquement par les signaux du processus (recommandation du POC).

#![forbid(unsafe_code)]

pub mod app;
pub mod backup;
pub mod config;
pub mod discord;
pub mod http;
pub mod ingestions;
pub mod media;
pub mod media_url;
pub mod rights;
pub mod runtime;
pub mod shutdown;
#[cfg(all(test, unix))]
pub(crate) mod test_script;
#[cfg(test)]
pub(crate) mod test_sql;
pub mod wiring;
pub mod ws;

use std::future::IntoFuture as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context as _;
use tokio::net::TcpListener;
use tokio::time::sleep;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

pub use app::{router, AppState};
pub use config::{Config, ConfigError};
pub use shutdown::{Shutdown, ShutdownSignal, DRAIN_TIMEOUT};

/// Initialise la journalisation globale (`tracing`).
///
/// Priorité à `RUST_LOG` (format `EnvFilter`) ; à défaut, la variable historique
/// `LOG` (`info` par défaut) est traduite en directive `tracing`
/// (`warning` → `warn`, `silent` → `off`). Une valeur invalide ne fait jamais
/// échouer le démarrage : on retombe sur `info` en le signalant sur `stderr`.
pub fn init_tracing(config: &Config) {
    let filter = match config.rust_log.as_deref() {
        Some(value) => filter_from_directive(value),
        None => filter_from_directive(config.log_level.directive()),
    };

    if let Err(error) = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .try_init()
    {
        eprintln!("initialisation de la journalisation impossible : {error}");
    }
}

/// Construit un [`EnvFilter`] sans panique, avec repli `info` tracé sur `stderr`.
fn filter_from_directive(directive: &str) -> EnvFilter {
    match EnvFilter::try_new(directive) {
        Ok(filter) => filter,
        Err(error) => {
            eprintln!(
                "directive de journalisation invalide ({directive}) : {error} — utilisation de info"
            );
            // « info » est une directive statique valide, ce chemin ne peut pas
            // échouer ; `try_new` évite néanmoins tout panic théorique.
            EnvFilter::try_new("info").unwrap_or_default()
        }
    }
}

/// Démarre le serveur puis attend son arrêt gracieux.
///
/// Retourne une erreur si la configuration d'exécution est inutilisable (base
/// configurée mais inaccessible, port déjà pris…) ; `main` la convertit en code
/// de sortie 1. Aucun `timeout` global n'enveloppe le service : un serveur lent à
/// drainer doit pouvoir terminer ses connexions (recommandation du POC).
pub async fn run(config: Config) -> anyhow::Result<()> {
    init_tracing(&config);
    serve(config).await
}

/// Cœur du démarrage : ouverture des dépendances, bind, service, drainage.
async fn serve(config: Config) -> anyhow::Result<()> {
    let started = Instant::now();
    let config = Arc::new(config);

    info!(
        version = env!("CARGO_PKG_VERSION"),
        protocol_version = lc_protocol::PROTOCOL_VERSION,
        node_env = %config.node_env,
        port = config.port,
        "démarrage du serveur LiveChat"
    );

    let (shutdown, signal) = Shutdown::new();
    shutdown::install_signal_handlers(shutdown.clone());

    // AUD-A2-003/A4-014 : refuser de démarrer si la racine média n'est pas
    // exploitable. Le handler média redevient ainsi strictement fail-closed :
    // sans racine canonicalisable au démarrage, aucun fichier n'est servi.
    let media_storage_root = media::ensure_storage_root(&config.media_storage_dir)
        .context("racine de stockage média invalide (MEDIA_STORAGE_DIR)")?;
    info!(
        directory = %media_storage_root.display(),
        "racine de stockage média canonicalisée"
    );

    // Base facultative : `open_database` ne renvoie une erreur que si
    // `DATABASE_URL` est fournie et inutilisable (échec explicite, pas de perte
    // silencieuse).
    let database = app::open_database(&config).await?;
    if let Some(db) = database.as_ref() {
        // Expired cookie sessions are deleted on read and once at startup.
        match http::admin::purge_expired_sessions(db).await {
            Ok(removed) if removed > 0 => {
                info!(removed, "sessions admin expirées supprimées au démarrage");
            }
            Ok(_) => {}
            Err(error) => {
                warn!(error = %error, "nettoyage des sessions admin expirées impossible");
            }
        }
        // The persistent admin audit keeps 90 days of rows.
        match http::admin::purge_old_audit(db, time::UtcDateTime::now()).await {
            Ok(removed) if removed > 0 => {
                info!(
                    removed,
                    "lignes d'audit admin expirées supprimées au démarrage"
                );
            }
            Ok(_) => {}
            Err(error) => {
                warn!(error = %error, "nettoyage de l'audit admin impossible");
            }
        }
    }
    let database_for_shutdown = database.clone();
    let mut state = AppState::new(Arc::clone(&config), database, shutdown.clone());

    // Load the configurable rights: the database may contain `role_rights`
    // overrides. A failure never blocks startup: the built-in defaults (the
    // historical hard-coded rules) stay in force.
    if let Some(db) = state.db.as_ref() {
        match state.rights.reload(db).await {
            Ok(()) => info!("configurable rights loaded"),
            Err(error) => warn!(
                error = %error,
                "configurable rights could not be loaded: using defaults"
            ),
        }
    }

    // Hub WebSocket partagé : routeur `/ws`, adaptateur `AdminHub` (injecté dans
    // l'état applicatif, AUD-COR-14) et hook média.
    let hub = Arc::new(ws::Hub::new());
    let hub_handle: Arc<ws::Hub> = Arc::clone(&hub);
    let admin_hub: Arc<dyn crate::http::admin::hub::AdminHub> = hub_handle;
    state = state.with_admin_hub(admin_hub);
    // A crash between the ban commit and the exclusion can leave an active
    // member with an active ban. The startup reconciliation completes the
    // exclusion and never lifts the ban: a security decision is not undone by
    // a restart. Authentication refuses a banned member even while active.
    http::overlay::reconcile_member_bans(&state).await;
    if let Some(token) = config.discord_token.as_ref() {
        state = state.with_discord_leaver(Arc::new(discord::guild_leave::SerenityLeaver::new(
            token.expose_secret(),
        )));
        state = state.with_discord_profiles(Arc::new(discord::profiles::SerenityProfiles::new(
            token.expose_secret(),
        )));
    }
    wiring::install(&state, &hub);

    // AUD-A4-008/A4-014 : purge immédiate au démarrage puis périodique. Le
    // handle est délibérément détaché : le worker s'arrête avec le runtime.
    if backup::spawn_backup_worker(&state).is_some() {
        info!("database backup worker started");
    }
    if media::spawn_purge_worker(&state).is_some() {
        info!("worker de purge média démarré");
    } else {
        info!("worker de purge média désactivé (aucune base configurée)");
    }
    // Upload directories and unused montage sources left on disk by a crash are
    // cleaned once at startup, then every hour. The handle is deliberately
    // detached: the worker stops with the runtime.
    let _upload_cleanup = http::overlay::spawn_upload_cleanup();
    // A concurrent re-ingestion of the same link could shorten a board asset's
    // expiry after its pin: re-pin the board before serving, so restarting the
    // server heals a board whose cards point at an asset the cache considers
    // expired.
    if let Some(db) = state.db.as_ref() {
        match media::repin_board_assets(db, state.clock.now()).await {
            Ok(0) => {}
            Ok(repaired) => info!(repaired, "échéances de board réparées au démarrage"),
            Err(error) => warn!(error = %error, "réparation des échéances de board impossible"),
        }
    }
    // Board videos without a picture get their cover (platform thumbnail, else
    // one of their own frames), including a cover row whose file disappeared.
    media::spawn_cover_backfill(&state);
    // Assets stored before `duration_cs` keep only whole seconds: probe their
    // files once, in the background, so playback gets the exact duration.
    media::spawn_duration_backfill(&state);
    // The GPU encoder check takes about a second: run it now, in the
    // background, rather than during the first media of a restarted server.
    let _encoder_check = media::spawn_encoder_check(&state);

    // Runtime Discord facultatif : `Disabled` (token absent) et l'absence de base
    // ne bloquent jamais le démarrage. La sonde `/health` est branchée avant la
    // construction du routeur pour publier l'état réel dès la première requête.
    let discord = match discord::DiscordRuntime::start(Arc::clone(&config), state.clone()).await {
        Ok(handle) => {
            state = state.with_discord_probe(handle.probe());
            info!("runtime Discord démarré");
            Some(handle)
        }
        Err(error) if error.is_disabled() => {
            info!("runtime Discord désactivé (DISCORD_TOKEN absent)");
            None
        }
        Err(error) => {
            warn!(error = %error, "démarrage du runtime Discord impossible");
            None
        }
    };

    let router = app::router_with_hub(state, Arc::clone(&hub));

    let listener = bind_listener(SocketAddr::new(config.listen_address, config.port)).await?;
    let local_address = listener
        .local_addr()
        .context("adresse d'écoute locale illisible")?;

    // Mesure réelle du démarrage : de l'entrée dans `serve` jusqu'à l'écoute
    // effective (ouverture SQLite incluse). Affichée en millisecondes.
    info!(
        address = %local_address,
        startup_ms = started.elapsed().as_millis(),
        "serveur HTTP à l'écoute"
    );

    let server = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(signal.wait())
    .into_future();
    tokio::pin!(server);

    let drain = wait_for_drain(shutdown.clone());
    tokio::pin!(drain);

    let server_result = tokio::select! {
        result = &mut server => Some(result),
        () = &mut drain => None,
    };
    shutdown.trigger();

    // Arrêt Discord avant la fermeture SQLite : le runtime peut encore écrire
    // (statuts, upserts de guildes) pendant son drainage.
    if let Some(discord) = discord {
        if let Err(error) = discord.shutdown().await {
            warn!(error = %error, "arrêt du runtime Discord incomplet");
        }
    }

    if let Some(database) = database_for_shutdown {
        database.close().await;
        info!("base SQLite fermée");
    }

    match server_result {
        Some(result) => {
            result.context("erreur du serveur HTTP")?;
            info!(
                uptime_ms = started.elapsed().as_millis(),
                "serveur HTTP arrêté proprement"
            );
        }
        None => warn!(
            drain_timeout_ms = shutdown::DRAIN_TIMEOUT.as_millis(),
            "délai de drainage des connexions dépassé : arrêt forcé"
        ),
    }

    Ok(())
}

/// Lie la socket d'écoute (`LISTEN_ADDRESS`, `PORT`).
///
/// Un port occupé ou une adresse absente de la machine est remonté
/// explicitement à `run()` (code de sortie 1), avec l'adresse demandée.
async fn bind_listener(address: SocketAddr) -> anyhow::Result<TcpListener> {
    TcpListener::bind(address)
        .await
        .with_context(|| format!("écoute HTTP impossible sur {address}"))
}

/// Attend le signal d'arrêt puis laisse au serveur le temps de drainer.
async fn wait_for_drain(shutdown: Shutdown) {
    shutdown.subscribe().wait().await;
    sleep(DRAIN_TIMEOUT).await;
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::Duration;

    use tokio::net::TcpListener;

    use super::*;

    fn test_config() -> Config {
        let pairs = [("API_URL".to_owned(), "http://localhost:3000".to_owned())];
        Config::from_pairs(pairs).expect("configuration de test valide")
    }

    #[tokio::test]
    async fn the_listener_is_bound_to_the_requested_address() {
        let listener = bind_listener(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("listener");
        let address = listener.local_addr().expect("local address");
        assert_eq!(address.ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(address.port(), 0);
    }

    #[tokio::test]
    async fn a_port_already_taken_is_reported_with_its_address() {
        let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("test socket");
        let address = taken.local_addr().expect("local address");
        let error = bind_listener(address)
            .await
            .expect_err("the port is already taken");
        assert!(error.to_string().contains(&address.to_string()));
    }

    #[tokio::test]
    async fn shutdown_signal_stops_the_http_server_cleanly() {
        let (shutdown, signal) = Shutdown::new();
        let state = AppState::new(Arc::new(test_config()), None, shutdown.clone());
        let router = app::router(state);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("socket de test");
        let server = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(signal.wait())
        .into_future();
        let handle = tokio::spawn(server);
        tokio::task::yield_now().await;

        shutdown.trigger();

        let result = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("le serveur doit s'arrêter dans les délais")
            .expect("la tâche de service ne doit pas paniquer");
        result.expect("arrêt gracieux sans erreur");
    }
}
