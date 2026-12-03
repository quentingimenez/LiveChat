//! Authentification des routes `/overlay/media-board/*`.
//!
//! ## Contrat v2
//!
//! Le legacy (`server/src/services/overlayAuth.ts:116-143`) acceptait le token
//! en en-tête **ou** dans `?token=`. Le protocole v2 supprime le passage par
//! query string : les routes REST du board exigent
//! `Authorization: Bearer <token>`, et le flux binaire
//! `GET /overlay/media-board/media/{assetId}` est authentifié par une URL
//! signée (`clientId`, `exp`, `sig`, cf. [`super::media_board::get_media`]).
//! Aucune route overlay n'accepte plus de jeton en query string.
//!
//! Le token brut n'est jamais stocké : seule son empreinte `SHA-256` hexadécimale
//! est persistée dans `overlay_clients.token_hash` (parité legacy
//! `hashOverlayToken`, `server/src/services/overlayAuth.ts:36-38`). Les jetons
//! sont générés par [`generate_token`] : 32 octets aléatoires encodés en hex
//! (64 caractères), équivalent de `crypto.randomBytes(32).toString('hex')`.
//!
//! ## Extracteur d'authentification
//!
//! L'authentification est portée par l'extracteur [`AuthedOverlayClient`]
//! (`FromRequestParts<AppState>`) : il s'exécute avant le handler de chaque route
//! protégée, vérifie le Bearer, charge le client non révoqué et rafraîchit
//! `last_seen_at` de façon best-effort (`OverlayClientsRepository::touch_last_seen`,
//! un échec est journalisé mais ne fait pas échouer la requête).
//!
//! Historiquement un middleware `from_fn` posait le client dans les extensions
//! de requête ; l'extracteur est strictement équivalent ici et évite de dépendre
//! de l'état du routeur parent (le sous-routeur `/overlay` est complété par
//! `crate::app::router`, qui seul détient l'instance `AppState`).
//!
//! Un client banni est refusé (`401`) même si sa ligne `guild_members` est
//! encore active, et même si elle a déjà été retirée : un crash entre le ban et
//! l'exclusion ne doit pas laisser une session utilisable. Le garde partagé
//! (`super::client_banned`) relit le membre propriétaire du client sans filtre
//! `removed_at`, couvre un ban importé sans `member_id` via le compte Discord
//! lié, et refuse aussi un client dont l'empreinte matérielle est bannie.

use std::future::Future;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{header, HeaderMap};
use axum::response::Response;
use rand::RngCore as _;
use sha2::{Digest as _, Sha256};
use time::UtcDateTime;
use tracing::{debug, warn};

use crate::app::AppState;

use super::{database_unavailable, db_failure, unauthorized};

/// Client overlay authentifié, produit par l'extracteur du même nom.
#[derive(Clone, Debug)]
pub struct AuthedOverlayClient {
    /// Client tel que persisté (`overlay_clients`), forcément non révoqué.
    pub client: lc_domain::OverlayClient,
    /// Membre de guilde propriétaire de l'overlay (migration 0003).
    ///
    /// `None` pour un overlay sans membre rattaché : son rôle se déduit alors
    /// du mode de session persisté (cf. [`AuthedOverlayClient::role`]).
    pub member: Option<lc_domain::GuildMember>,
    /// Instant d'authentification (horloge injectée).
    /// Horodatage de la résolution du client (conservé pour l'audit et les
    /// handlers qui voudront borner la fraîcheur d'un token).
    #[allow(dead_code)]
    pub authenticated_at: UtcDateTime,
}

impl AuthedOverlayClient {
    /// Raccourci pratique pour les handlers.
    pub fn guild_id(&self) -> &lc_domain::GuildId {
        &self.client.guild_id
    }

    /// Rôle du client dans sa guilde.
    ///
    /// A session mode forced to `invite_read_only` by the admin console wins
    /// over the attached member's role: the device is then a guest for the
    /// rights matrix, without waiting for a reconnection. Otherwise the
    /// member's role is authoritative, and an overlay without a member falls
    /// back to the persisted session mode (`normal` → member role).
    pub fn role(&self) -> lc_domain::GuildRole {
        if self.client.session_mode == lc_domain::OverlaySessionMode::InviteReadOnly {
            return lc_domain::GuildRole::Guest;
        }
        match &self.member {
            Some(member) => member.role,
            None => lc_domain::GuildRole::Member,
        }
    }

    /// Identifiant du membre rattaché, s'il existe.
    pub fn member_id(&self) -> Option<lc_domain::GuildMemberId> {
        self.member.as_ref().map(|member| member.id)
    }

    /// `true` si la session est en lecture seule (rôle invité).
    ///
    /// Les écritures du board média (`POST`, `PATCH`, `DELETE` items, uploads,
    /// import, compose, édition, couverture, artwork, `say`) refusent la requête
    /// avec `403 {"error":"read_only_session"}` lorsque cette méthode renvoie
    /// `true` (cf. `media_board.rs`, `ensure_writable`). Les autres routes
    /// (queue, administration, réglages, purge) suivent la matrice de droits :
    /// un invité y accède quand la colonne `guest` accorde l'action, et les
    /// routes de lecture (`GET`) restent autorisées.
    pub fn is_read_only(&self) -> bool {
        self.role() == lc_domain::GuildRole::Guest
    }
}

/// Génère un token overlay : 32 octets aléatoires en hexadécimal minuscule.
pub fn generate_token() -> String {
    let mut bytes = [0_u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Empreinte stockée en base pour un token brut (`SHA-256` hex minuscule).
pub fn hash_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    hex::encode(digest)
}

/// Extrait le token d'un en-tête `Authorization: Bearer <token>`.
///
/// Le nom du schéma est comparé sans tenir compte de la casse (parité legacy
/// `getBearerTokenFromRequest`). Un token vide est refusé.
pub fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let mut parts = raw.split_whitespace();
    let scheme = parts.next()?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = parts.next()?;
    if token.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(token.to_owned())
}

impl FromRequestParts<AppState> for AuthedOverlayClient {
    type Rejection = Response;

    fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        // Un seul mécanisme : l'en-tête `Authorization: Bearer`. Aucun repli
        // `?token=` (supprimé avec AUD-COR-05).
        // The overlay admin audit middleware authenticates once and inserts the
        // client in the request extensions: reuse it instead of a second
        // database round-trip (and a second `last_seen_at` touch).
        let cached = parts.extensions.get::<AuthedOverlayClient>().cloned();
        let token = bearer_token(&parts.headers);
        let db = state.db.clone();
        let now = state.clock.now();
        async move {
            if let Some(authed) = cached {
                return Ok(authed);
            }
            let Some(token) = token else {
                return Err(unauthorized());
            };
            let Some(db) = db else {
                return Err(database_unavailable());
            };
            match authenticate_token(&db, &token, now).await? {
                Some(authed) => Ok(authed),
                None => Err(unauthorized()),
            }
        }
    }
}

/// Authenticates an overlay client token (bearer or any other header).
///
/// `Ok(None)` when the token is unknown or revoked; `Err` only for a database
/// failure (`500 internal_error`). Refreshes `last_seen_at` best-effort.
pub(crate) async fn authenticate_token(
    db: &lc_db::Db,
    token: &str,
    now: UtcDateTime,
) -> Result<Option<AuthedOverlayClient>, Response> {
    let token_hash = hash_token(token);
    let client = match db.overlay_clients().get_by_token_hash(&token_hash).await {
        Ok(Some(client)) => client,
        Ok(None) => {
            debug!("jeton overlay inconnu : authentification refusée");
            return Ok(None);
        }
        Err(error) => return Err(db_failure("overlay_auth.client_lookup", &error)),
    };
    let client_id = client.id;

    // Mise à jour best-effort : ne doit jamais faire échouer la requête.
    if let Err(error) = db.overlay_clients().touch_last_seen(client_id, now).await {
        warn!(error = %error, "mise à jour de last_seen_at impossible");
    }

    let member = match db.guild_members().get_for_overlay_client(client_id).await {
        Ok(member) => member,
        Err(error) => return Err(db_failure("overlay_auth.member_lookup", &error)),
    };

    // Fail-closed ban guard, shared with the WebSocket handshake: the ban wins
    // over the member row. `client_banned` also resolves a member whose row was
    // already removed (crash between the revocation and the exclusion) and
    // checks the client's device fingerprint.
    match super::client_banned(db, &client).await {
        Ok(true) => {
            warn!(
                client_id = %client.id.to_canonical(),
                "client banni : authentification overlay refusée"
            );
            return Ok(None);
        }
        Ok(false) => {}
        Err(error) => return Err(db_failure("overlay_auth.ban_lookup", &error)),
    }

    Ok(Some(AuthedOverlayClient {
        client,
        member,
        authenticated_at: now,
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn client(session_mode: lc_domain::OverlaySessionMode) -> AuthedOverlayClient {
        AuthedOverlayClient {
            client: lc_domain::OverlayClient {
                id: lc_domain::OverlayClientId::new_v4(),
                guild_id: lc_domain::GuildId::parse("123456789012345678").expect("guilde"),
                label: "poste".to_owned(),
                token_hash: "hash".to_owned(),
                session_mode,
                default_author_name: None,
                default_author_image: None,
                created_by_discord_user_id: None,
                device_hash: None,
                last_seen_at: None,
                created_at: time::UtcDateTime::now(),
                revoked_at: None,
            },
            member: None,
            authenticated_at: time::UtcDateTime::now(),
        }
    }

    fn member(role: lc_domain::GuildRole) -> lc_domain::GuildMember {
        lc_domain::GuildMember {
            id: lc_domain::GuildMemberId::new_v4(),
            guild_id: lc_domain::GuildId::parse("123456789012345678").expect("guilde"),
            display_name: "Alice".to_owned(),
            avatar: None,
            role,
            created_at: time::UtcDateTime::now(),
            removed_at: None,
            discord_user_id: None,
            profile_custom: true,
            discord_synced_at: None,
        }
    }

    #[test]
    fn a_forced_read_only_session_overrides_the_member_role() {
        let mut auth = client(lc_domain::OverlaySessionMode::InviteReadOnly);
        auth.member = Some(member(lc_domain::GuildRole::Admin));
        assert_eq!(auth.role(), lc_domain::GuildRole::Guest);
        assert!(auth.is_read_only());

        auth.client.session_mode = lc_domain::OverlaySessionMode::Normal;
        assert_eq!(auth.role(), lc_domain::GuildRole::Admin);
        assert!(!auth.is_read_only());

        auth.member = Some(member(lc_domain::GuildRole::Guest));
        assert_eq!(auth.role(), lc_domain::GuildRole::Guest);
    }
}
