//! Câblage final des composants du serveur (propriété Lead).
//!
//! Ce module relie les briques qui ne doivent pas se connaître mutuellement :
//!
//! - le hub WebSocket est injecté dans l'état applicatif
//!   (`AppState::with_admin_hub`) et implémente le trait [`AdminHub`] de la lane
//!   admin (compteurs de connexions, fermeture ciblée, diffusions
//!   `stop`/`settings`) ;
//! - le hook d'ingestion média notifie le moteur de lecture **déjà démarré**
//!   (`PlaybackEngine::notify`), jamais `enqueue` : le service média a déjà
//!   persisté le job `PENDING` (cf. [`crate::media::hook`]).
//!
//! Aucun comportement métier ici : uniquement de la glue, testée unitairement.

#![forbid(unsafe_code)]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use lc_domain::entities::PlaybackJob;
use lc_domain::ids::GuildId;
use lc_protocol::{DeviceSettingsStatePayload, ServerMessage, SessionMode};
use uuid::Uuid;

use crate::app::AppState;
use crate::http::admin::hub::AdminHub;
use crate::http::admin::AdminEvents;
use crate::media::hook::{install_ingest_hook, IngestHook};
use crate::ws::Hub;

/// Implémentation du contrat admin au-dessus du hub WebSocket réel.
///
/// Le hub est créé au démarrage par `serve()` et partagé entre le routeur
/// (`router_with_hub`), l'admin (`install_admin_hub`) et le hook média.
#[async_trait]
impl AdminHub for Hub {
    fn connected_count(&self) -> usize {
        Hub::connected_count(self)
    }

    fn connected_for_guild(&self, guild_id: &GuildId) -> usize {
        Hub::connected_for_guild(self, guild_id)
    }

    fn is_connected(&self, client_id: &Uuid) -> bool {
        Hub::is_connected(self, client_id)
    }

    fn close_client(&self, client_id: &Uuid, code: u16) -> bool {
        Hub::close_client(self, client_id, code)
    }

    fn close_client_with_reason(&self, client_id: &Uuid, code: u16, reason: &str) -> bool {
        Hub::close_client_with_reason(self, client_id, code, reason)
    }

    fn send_to_client(&self, client_id: &Uuid, message: ServerMessage) -> bool {
        Hub::send_to_client(self, client_id, message)
    }

    fn broadcast_to_guild(&self, guild_id: &GuildId, message: ServerMessage) -> usize {
        Hub::broadcast_message(self, guild_id, message)
    }

    fn send_to_overlay_clients(
        &self,
        guild_id: &GuildId,
        client_ids: &[Uuid],
        message: ServerMessage,
    ) -> usize {
        Hub::send_to_overlay_clients(self, guild_id, client_ids, message)
    }

    fn device_settings(&self, client_id: &Uuid) -> Option<DeviceSettingsStatePayload> {
        Hub::device_settings(self, client_id)
    }

    fn playback_health(&self) -> Option<lc_playback::PlaybackHealth> {
        self.engine().map(|engine| engine.health())
    }

    fn set_session_mode(&self, client_id: &Uuid, mode: SessionMode) -> bool {
        Hub::set_session_mode(self, client_id, mode)
    }

    fn broadcast_all(&self, message: ServerMessage) -> usize {
        Hub::broadcast_all(self, message)
    }

    async fn broadcast_stop(&self, guild_id: &GuildId) -> usize {
        Hub::broadcast_stop(self, guild_id).await
    }

    async fn broadcast_purge(&self, guild_id: &GuildId) -> usize {
        Hub::broadcast_purge(self, guild_id).await
    }

    async fn broadcast_settings(&self, guild_id: &GuildId) -> usize {
        Hub::broadcast_settings(self, guild_id).await
    }
}

/// Hook média : réveille le moteur de lecture quand un job vient d'être créé.
///
/// Le moteur est créé paresseusement au premier `hello` : tant qu'aucun overlay
/// n'est connecté, le job reste `PENDING` en base et sera lu au `bootstrap`
/// suivant (aucune perte, comportement legacy équivalent).
pub struct IngestNotifier {
    hub: Arc<Hub>,
    events: AdminEvents,
}

impl IngestNotifier {
    /// Crée le hook pour le hub donné.
    #[must_use]
    pub fn new(hub: Arc<Hub>, events: AdminEvents) -> Self {
        Self { hub, events }
    }
}

impl IngestHook for IngestNotifier {
    fn on_ingested<'a>(
        &'a self,
        job: &'a PlaybackJob,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            match self.hub.engine() {
                Some(engine) => {
                    if let Err(error) = engine.notify(&job.guild_id).await {
                        tracing::warn!(
                            error = %error,
                            guild_id = %job.guild_id.as_str(),
                            "notification du moteur de lecture impossible"
                        );
                    }
                }
                None => tracing::debug!(
                    guild_id = %job.guild_id.as_str(),
                    "job mis en file ; moteur de lecture pas encore démarré"
                ),
            }
            // The queue changed: refresh the admin overview.
            self.events.overview_changed();
        })
    }
}

/// Installe le hub comme `AdminHub` dans l'état applicatif et branche le hook
/// d'ingestion.
///
/// AUD-COR-14 : le hub n'est plus un `OnceLock` global ; il est injecté dans
/// [`AppState::with_admin_hub`] par `serve()` avant la construction du routeur.
pub fn install(state: &AppState, hub: &Arc<Hub>) {
    install_ingest_hook(Arc::new(IngestNotifier::new(
        Arc::clone(hub),
        state.events.clone(),
    )));
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn hub() -> Arc<Hub> {
        Arc::new(Hub::new())
    }

    fn as_dyn(hub: &Arc<Hub>) -> Arc<dyn AdminHub> {
        let clone: Arc<Hub> = Arc::clone(hub);
        clone
    }

    #[test]
    fn admin_hub_contract_reflects_an_empty_hub() {
        let hub = hub();
        let admin = as_dyn(&hub);
        assert_eq!(admin.connected_count(), 0);
        let guild = GuildId::parse("123456789012345678").expect("guild id valide");
        assert_eq!(admin.connected_for_guild(&guild), 0);
        assert!(!admin.is_connected(&Uuid::new_v4()));
        assert!(!admin.close_client(&Uuid::new_v4(), 1000));
    }

    #[test]
    fn admin_hub_contract_reaches_the_given_clients() {
        let hub = hub();
        let guild = GuildId::parse("123456789012345678").expect("guild id valide");
        let client = lc_domain::ids::OverlayClientId::new_v4();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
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
        let message = ServerMessage::SoundboardChanged(lc_protocol::SoundboardChangedPayload {
            guild_id: guild.as_str().to_owned(),
        });
        assert_eq!(
            as_dyn(&hub).send_to_overlay_clients(&guild, &[client.as_uuid()], message),
            1
        );
        assert!(
            receiver.try_recv().is_ok(),
            "the client's socket got the frame"
        );
    }

    #[tokio::test]
    async fn broadcast_on_empty_hub_is_a_noop() {
        let hub = hub();
        let admin = as_dyn(&hub);
        let guild = GuildId::parse("123456789012345678").expect("guild id valide");
        assert_eq!(admin.broadcast_stop(&guild).await, 0);
        assert_eq!(admin.broadcast_settings(&guild).await, 0);
    }

    #[tokio::test]
    async fn ingest_notifier_without_engine_is_a_noop() {
        let notifier = IngestNotifier::new(hub(), AdminEvents::new());
        let now = time::UtcDateTime::now();
        let job = PlaybackJob {
            id: lc_domain::ids::PlaybackJobId::new_v4(),
            guild_id: GuildId::parse("123456789012345678").expect("guild id valide"),
            media_asset_id: None,
            text: Some("bonjour".into()),
            show_text: true,
            author_name: None,
            author_image: None,
            duration_sec: 5,
            duration_cs: Some(500),
            source: lc_domain::enums::JobSource::Board,
            status: lc_domain::enums::JobStatus::Pending,
            resume_offset_sec: 0,
            start_offset_cs: None,
            last_playback_state_at: None,
            submission_date: now,
            execution_date: now,
            scheduled_at: now,
            started_at: None,
            finished_at: None,
        };
        IngestHook::on_ingested(&notifier, &job).await;
    }
}
