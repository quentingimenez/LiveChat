//! Départ du bot d'un serveur Discord, déclenché par le panneau admin.
//!
//! La purge d'une guilde et le détachement d'une guilde indépendante peuvent
//! demander au bot de quitter le serveur Discord associé. Ce module isole cet
//! effet de bord derrière [`DiscordGuildLeaver`] afin que les handlers admin
//! restent testables sans réseau :
//!
//! - [`DisabledLeaver`] est l'implémentation par défaut (aucun token Discord) ;
//! - [`SerenityLeaver`] appelle `DELETE /users/@me/guilds/{guild_id}`.

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serenity::http::Http;
use serenity::model::id::GuildId;

/// How long Discord has to answer. The serenity client sets no limit and waits
/// as long as a rate limit asks: past this, the bot would leave long after the
/// admin gave up. Below the 30 s of a request, so that they get the answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(20);

/// Résultat d'une demande de départ d'un serveur Discord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaveOutcome {
    /// Le bot a quitté le serveur.
    Left,
    /// Le bot n'était pas membre du serveur (déjà absent).
    NotMember,
}

/// Erreur d'une demande de départ.
#[derive(Debug, thiserror::Error)]
pub enum LeaveError {
    /// Aucun token Discord n'est configuré.
    #[error("Discord n'est pas configuré (DISCORD_TOKEN absent)")]
    Disabled,
    /// L'identifiant du serveur Discord n'est pas un snowflake numérique.
    #[error("identifiant de serveur Discord invalide")]
    InvalidId,
    /// Échec de l'appel à l'API Discord.
    #[error("Discord : {0}")]
    Api(String),
}

/// Fait quitter le bot d'un serveur Discord.
#[async_trait]
pub trait DiscordGuildLeaver: Send + Sync + std::fmt::Debug {
    /// Makes the bot leave the Discord server `discord_guild_id`.
    async fn leave(&self, discord_guild_id: &str) -> Result<LeaveOutcome, LeaveError>;
}

/// Implémentation sans Discord configuré : refuse toujours la demande.
#[derive(Debug, Clone, Copy, Default)]
pub struct DisabledLeaver;

#[async_trait]
impl DiscordGuildLeaver for DisabledLeaver {
    async fn leave(&self, _discord_guild_id: &str) -> Result<LeaveOutcome, LeaveError> {
        Err(LeaveError::Disabled)
    }
}

/// Implémentation réelle au-dessus du client HTTP serenity.
#[derive(Debug, Clone)]
pub struct SerenityLeaver {
    http: Arc<Http>,
}

impl SerenityLeaver {
    /// Construit un client HTTP à partir du token du bot.
    #[must_use]
    pub fn new(token: &str) -> Self {
        Self {
            http: Arc::new(Http::new(token)),
        }
    }
}

#[async_trait]
impl DiscordGuildLeaver for SerenityLeaver {
    async fn leave(&self, discord_guild_id: &str) -> Result<LeaveOutcome, LeaveError> {
        let id = discord_guild_id
            .parse::<u64>()
            .map_err(|_| LeaveError::InvalidId)?;

        let departure = self.http.leave_guild(GuildId::new(id));
        match tokio::time::timeout(ANSWER_WITHIN, departure).await {
            Ok(Ok(())) => Ok(LeaveOutcome::Left),
            Ok(Err(error)) if is_unknown_guild(&error) => Ok(LeaveOutcome::NotMember),
            Ok(Err(error)) => Err(LeaveError::Api(error.to_string())),
            Err(_) => Err(LeaveError::Api(format!(
                "pas de réponse en {} s",
                ANSWER_WITHIN.as_secs()
            ))),
        }
    }
}

/// `true` si Discord signale que le bot n'est pas membre du serveur.
///
/// L'API répond `10004 Unknown Guild` (souvent avec un statut 404) quand le bot
/// a déjà quitté le serveur ou n'y a jamais été invité.
fn is_unknown_guild(error: &serenity::Error) -> bool {
    match error {
        serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response)) => {
            response.status_code.as_u16() == 404 || response.error.code == 10004
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[tokio::test]
    async fn disabled_leaver_returns_disabled() {
        let result = DisabledLeaver.leave("123456789012345678").await;

        assert!(matches!(result, Err(LeaveError::Disabled)));
    }

    #[tokio::test]
    async fn serenity_leaver_rejects_an_invalid_id_without_network() {
        let leaver = SerenityLeaver::new("test-token");

        let result = leaver.leave("abc").await;

        assert!(matches!(result, Err(LeaveError::InvalidId)));
    }

    /// A leaver that takes `listener` for Discord.
    fn leaver_to(listener: &tokio::net::TcpListener) -> SerenityLeaver {
        let address = listener.local_addr().unwrap();
        SerenityLeaver {
            http: Arc::new(
                serenity::http::HttpBuilder::new("test-token")
                    .proxy(format!("http://{address}"))
                    .ratelimiter_disabled(true)
                    .build(),
            ),
        }
    }

    /// What `leave` says when Discord answers `status` with the error `code`.
    async fn answered(status: u16, code: u32) -> Result<LeaveOutcome, LeaveError> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let leaver = leaver_to(&listener);
        let app = axum::Router::new().fallback(move || async move {
            (
                axum::http::StatusCode::from_u16(status).unwrap(),
                axum::Json(serde_json::json!({"code": code, "message": "test"})),
            )
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let result = leaver.leave("123456789012345678").await;
        server.abort();
        result
    }

    #[tokio::test]
    async fn the_answer_of_discord_decides_the_outcome() {
        assert!(matches!(answered(204, 0).await, Ok(LeaveOutcome::Left)));
        for (status, code) in [(404, 0), (400, 10004)] {
            let result = answered(status, code).await;
            assert!(
                matches!(result, Ok(LeaveOutcome::NotMember)),
                "{status} {code}: {result:?}"
            );
        }
        let refused = answered(403, 50001).await;
        assert!(matches!(refused, Err(LeaveError::Api(_))), "{refused:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_discord_does_not_hold_the_departure() {
        // The system accepts the connection, nobody ever answers it.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let leaver = leaver_to(&silent);

        // Less than the 30 s after which the request itself is given up.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(29),
            leaver.leave("123456789012345678"),
        )
        .await
        .expect("the departure is still waiting for Discord");

        assert!(
            matches!(&result, Err(LeaveError::Api(reason)) if reason.contains("20 s")),
            "{result:?}"
        );
    }
}
