//! `POST /ingest` : soumission d'une URL, d'un média ou d'un texte.
//!
//! Reproduit l'ordre exact du legacy (`ingestRoutes.ts`) pour que les statuts
//! et corps JSON restent identiques côté extension navigateur :
//!
//! 1. authentification (client d'ingestion uniquement) : 401 si l'ingestion est
//!    configurée mais le token absent/invalide, 503 si aucun client actif, puis
//!    relecture du membre propriétaire (droit `extension.send`) ;
//! 2. normalisation du corps ;
//! 3. `guildId` demandé différent de celui du client → 403 `guild_mismatch` ;
//! 4. `authorName`/`authorImage` → 400 (valeurs liées au token) ;
//! 5. corps vide / `saveToBoard` sans source → 400 `invalid_payload` ;
//! 6. une source média → `202 {accepted, ingestionId, guildId}` : le
//!    téléchargement (cache par `source_hash` sauf `forceRefresh`), puis
//!    l'élément de board (`saveToBoard`) ou le `PlaybackJob` et la
//!    notification du hook temps réel, sont faits en tâche de fond
//!    ([`super::task`]) ; le client lit le résultat sur
//!    `GET /ingest/ingestions/{id}` ;
//! 7. un texte seul crée son `PlaybackJob` tout de suite → `201 {jobId}`.
//!
//! L'auteur du job (`author_name`/`author_image`) est le profil **live** du
//! membre propriétaire du client, relu à chaque envoi : un client d'ingestion ne
//! choisit jamais son pseudo ni son avatar (cf. [`resolved_author`]).
//!
//! La branche « rich tweet card » du legacy (résolution oEmbed + carte riche)
//! est hors périmètre de la Phase 3c : elle sera traitée avec Phase 6b et est
//! documentée dans `docs/rust/server-ingest.md`.

use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use time::UtcDateTime;

use lc_domain::entities::{GuildMember, IngestClient, MediaAsset};
use lc_domain::enums::JobSource;
use lc_domain::ids::GuildMemberId;
use lc_domain::rights::{Action, Surface};
use lc_protocol::{BoardChange, BoardChangedPayload, ServerMessage};

use crate::app::AppState;
use crate::media::board;
use crate::media::errors::MediaServiceError;
use crate::media::hook;
use crate::media::jobs::{self, JobSpec};
use crate::media::MediaService;

use super::auth;
use super::body::NormalizedIngest;
use super::task::{self, IngestSource, IngestTask};
use super::{invalid_payload, media_service_error, simple_error, DEFAULT_INGEST_AUTHOR_NAME};

/// Author prefix of an ingest client paired from the overlay (`member:<id>`).
///
/// Mirrors `overlay::ingest_code::INGEST_CODE_CREATOR_PREFIX`: the pairing code
/// that created the client records the member id instead of a Discord
/// snowflake.
const MEMBER_AUTHOR_PREFIX: &str = "member:";

/// Member that owns an ingest client.
///
/// An ingest client has no foreign key to `guild_members`: the author recorded
/// at pairing time is the link. Overlay-issued codes store `member:<id>`; codes
/// issued from Discord store the Discord snowflake, resolved against
/// `guild_members.discord_user_id` (the same rule as `admin/ingest_authors.rs`
/// uses to list known authors). A removed member resolves to `None`.
pub(super) async fn owning_member(
    db: &lc_db::Db,
    client: &IngestClient,
) -> Result<Option<GuildMember>, lc_db::DbError> {
    let author = client.created_by_discord_user_id.trim();
    if let Some(raw_member_id) = author.strip_prefix(MEMBER_AUTHOR_PREFIX) {
        let Ok(member_id) = GuildMemberId::parse(raw_member_id) else {
            return Ok(None);
        };
        return Ok(db
            .guild_members()
            .get(member_id)
            .await?
            .filter(|member| member.is_active() && member.guild_id == client.guild_id));
    }
    if author.is_empty() {
        return Ok(None);
    }
    db.guild_members()
        .find_active_by_discord_user(&client.guild_id, author)
        .await
}

/// Live author of a job ingested through a client.
///
/// The member owning the client wins, re-read at every submission: its
/// `display_name` and its `avatar` (a `data:` image uploaded from the profile
/// page included). The values frozen on the client at pairing time are only a
/// fallback when the member has no avatar — the same rule as
/// `overlay::media_ingestion::play_once_author` and `ws::session::trigger_author`
/// — and the default name applies when the member has none. The client can
/// therefore never choose the author it posts under.
pub(super) fn resolved_author(
    client: &IngestClient,
    member: &GuildMember,
) -> (String, Option<String>) {
    let member_name = member.display_name.trim();
    let name = if member_name.is_empty() {
        let fallback = client.default_author_name.trim();
        if fallback.is_empty() {
            DEFAULT_INGEST_AUTHOR_NAME.to_owned()
        } else {
            fallback.to_owned()
        }
    } else {
        member_name.to_owned()
    };
    let image = member
        .avatar
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            client
                .default_author_image
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        });
    (name, image)
}

/// Handler de `POST /ingest`.
pub async fn submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    // 1. Authentification — toujours avant la validation du corps.
    let client = match auth::require_client(&state, &headers).await {
        Ok(client) => client,
        Err(response) => return response,
    };

    // 1b. The extension surface re-reads the member owning the ingest client at
    //     every submission: a removed member or a denied `extension.send` is
    //     `403 forbidden_role`. That same member is the live author of the job.
    let Some(db) = state.db.as_ref() else {
        tracing::error!("client d'ingestion authentifié sans base de données");
        return super::internal_error();
    };
    let member = match owning_member(db, &client).await {
        Ok(Some(member)) => member,
        Ok(None) => return simple_error(StatusCode::FORBIDDEN, "forbidden_role"),
        Err(error) => {
            tracing::error!(error = %error, "reading the member of an ingest client failed");
            return super::internal_error();
        }
    };
    if !state
        .rights
        .allowed(Surface::Extension, Action::Send, member.role.into())
    {
        return simple_error(StatusCode::FORBIDDEN, "forbidden_role");
    }

    // 2. Corps JSON : un JSON malformé est une erreur de payload dédiée, pas
    // un `request_error` générique (AUD-A2-009).
    let value = match body {
        Ok(Json(value)) => value,
        Err(rejection) => {
            tracing::debug!(error = ?rejection, "corps JSON invalide (ingest submit)");
            return invalid_payload(None);
        }
    };

    // 3. Normalisation du corps.
    let request = NormalizedIngest::from_value(&value);
    let now = state.clock.now();

    // 3. Cohérence de guilde.
    if let Some(requested) = request.requested_guild_id.as_deref() {
        if requested != client.guild_id.as_str() {
            return simple_error(StatusCode::FORBIDDEN, "guild_mismatch");
        }
    }

    // 4. Auteur lié au token : le client ne peut pas le surcharger.
    if request.author_name.is_some() || request.author_image.is_some() {
        return invalid_payload(Some(
            "Le nom et l'image de l'auteur sont imposés par le jeton d'ingestion.",
        ));
    }

    // 5. Contenu minimal.
    let has_source = request.url.is_some() || request.media.is_some();
    if !has_source && request.text.is_none() {
        return invalid_payload(None);
    }
    if request.save_to_board && !has_source {
        return invalid_payload(Some(
            "Enregistrer sur le board exige une source média résolvable.",
        ));
    }
    if request.duration_sec_unusable
        || request
            .duration_sec
            .is_some_and(|seconds| !lc_domain::entities::is_valid_display_duration(seconds))
    {
        return invalid_payload(Some("La durée doit être comprise entre 1 et 600 secondes."));
    }

    // 5b. Politique de source (garde SSRF/LFI) : une source refusée est
    //     rejetée AVANT toute création d'asset, avec le même format d'erreur
    //     que le pipeline (`media_ingestion_failed`).
    if has_source {
        if let Some(raw_source) = request.media.as_deref().or(request.url.as_deref()) {
            if let Err(error) = lc_media::source::validate_ingest_source(raw_source).await {
                return media_service_error(MediaServiceError::Media(error));
            }
        }
    }

    // 6. Texte enrichi (offset YouTube) et métadonnées du job.
    let offset = lc_discord::text::youtube_start_offset_sec(
        request.url.as_deref(),
        request.media.as_deref(),
    );
    let offset_cs =
        lc_discord::text::media_start_offset_cs(request.url.as_deref(), request.media.as_deref());
    let job_text =
        lc_discord::rich_payload::build_media_text_payload(request.text.as_deref(), offset);
    let job_show_text = request.show_text.unwrap_or(request.text.is_some());
    let (job_author_name, job_author_image) = resolved_author(&client, &member);

    // 7. Un média est traité en tâche de fond : la réponse `202` part avant le
    //    téléchargement, qu'une connexion fermée ne peut donc plus annuler.
    if has_source {
        let media_service = match MediaService::for_state(&state) {
            Ok(service) => service,
            Err(error) => return media_service_error(error),
        };
        let task = IngestTask {
            client,
            source: IngestSource::Link {
                url: request.url,
                media: request.media,
                force_refresh: request.force_refresh,
            },
            job_text,
            title: None,
            show_text: job_show_text,
            author_name: job_author_name,
            author_image: job_author_image,
            duration_sec: request.duration_sec,
            offset_cs,
            save_to_board: request.save_to_board,
        };
        return task::accept(&state, media_service, task);
    }

    // 8. Texte seul : le job est créé tout de suite (`201`).
    if job_text.is_none() {
        return invalid_payload(None);
    }
    let outcome = IngestOutcome {
        asset: None,
        service: None,
        job_text: job_text.as_deref(),
        title: None,
        show_text: job_show_text,
        author_name: job_author_name.as_str(),
        author_image: job_author_image.as_deref(),
        duration_sec: request.duration_sec,
        offset_cs: None,
        save_to_board: false,
    };
    match complete_ingest(&state, db, &client, outcome, now).await {
        Ok(Completed::Job {
            job_id,
            has_media,
            has_text,
        }) => {
            let payload = json!({
                "accepted": true,
                "jobId": job_id,
                "guildId": client.guild_id.as_str(),
                "hasMedia": has_media,
                "hasText": has_text,
            });
            (StatusCode::CREATED, Json(payload)).into_response()
        }
        Ok(Completed::Board { .. }) => {
            tracing::error!("un texte seul a produit un élément de board");
            super::internal_error()
        }
        Err(error) => media_service_error(error),
    }
}

/// Validated ingest result, shared by the text-only path and the background
/// task of the media submissions.
pub(super) struct IngestOutcome<'a> {
    /// Ingested media, if the request carried one.
    pub(super) asset: Option<&'a MediaAsset>,
    /// Media service that produced `asset` (required by the board branch).
    pub(super) service: Option<&'a MediaService>,
    /// Text already built for playback (rich payload included).
    pub(super) job_text: Option<&'a str>,
    /// Board title override (raw-file uploads only).
    pub(super) title: Option<&'a str>,
    /// Whether the overlay displays `job_text`.
    pub(super) show_text: bool,
    /// Live author display name (member profile, client fallback).
    pub(super) author_name: &'a str,
    /// Live author avatar (member profile, client fallback).
    pub(super) author_image: Option<&'a str>,
    /// Requested display duration in seconds.
    pub(super) duration_sec: Option<i64>,
    /// Default start offset read from the source URL, in centiseconds.
    pub(super) offset_cs: Option<i64>,
    /// Store the media on the board instead of creating a playback job.
    pub(super) save_to_board: bool,
}

/// What a finished ingestion produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Completed {
    /// The media is on the board (`created` is `false` when the guild already
    /// had it).
    Board {
        /// A new board item was created.
        created: bool,
        /// Board item holding the media.
        item_id: lc_domain::MediaBoardItemId,
    },
    /// A playback job was created.
    Job {
        /// Created playback job.
        job_id: String,
        /// The job plays a media.
        has_media: bool,
        /// The job carries a text.
        has_text: bool,
    },
}

/// Persists the board item or the playback job.
pub(super) async fn complete_ingest(
    state: &AppState,
    db: &lc_db::Db,
    client: &IngestClient,
    outcome: IngestOutcome<'_>,
    now: UtcDateTime,
) -> Result<Completed, MediaServiceError> {
    let guild_id = client.guild_id.clone();

    // Enregistrement sur le board média (pas de job, parité legacy).
    if outcome.save_to_board {
        let (Some(asset), Some(media_service)) = (outcome.asset, outcome.service) else {
            return Err(MediaServiceError::unavailable(
                "saveToBoard sans média ingéré",
            ));
        };

        // The item keeps the media's own title (falling back to the asset's
        // source title): the text sent with the media belongs to that play
        // only and is never stored on the board.
        let result = board::add_to_board_at(
            db,
            media_service.config(),
            &guild_id,
            asset,
            outcome.title,
            Some(client.created_by_discord_user_id.as_str()),
            Some(outcome.author_name),
            outcome.duration_sec,
            outcome.offset_cs,
            now,
        )
        .await?;
        if result.created {
            state.admin_hub.broadcast_to_guild(
                &guild_id,
                ServerMessage::BoardChanged(BoardChangedPayload {
                    change: BoardChange::Added,
                    item_id: result.item.id.to_canonical(),
                }),
            );
        }
        return Ok(Completed::Board {
            created: result.created,
            item_id: result.item.id,
        });
    }

    // Création du job de lecture puis notification du hook temps réel.
    let spec = JobSpec {
        guild_id,
        media: outcome.asset,
        text: outcome.job_text,
        show_text: outcome.show_text,
        author_name: Some(outcome.author_name),
        author_image: outcome.author_image,
        duration_sec: outcome.duration_sec,
        start_offset_cs: outcome.offset_cs,
        source: JobSource::Ingest,
        source_label: Some(client.label.as_str()),
    };
    let job = jobs::create_for_ingest(db, state.runtime().default_duration(), spec, now).await?;
    hook::notify_ingested(&job).await;
    Ok(Completed::Job {
        job_id: job.id.to_canonical(),
        has_media: outcome.asset.is_some(),
        has_text: outcome.job_text.is_some(),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::sync::Arc;

    use axum::body::{to_bytes, Body};
    use axum::http::Request as HttpRequest;
    use axum::http::StatusCode;
    use axum::Router;
    use lc_db::{Db, DbConfig};
    use lc_domain::entities::{GuildMember, IngestClient, PlaybackJob};
    use lc_domain::enums::JobSource;
    use lc_domain::ids::{GuildId, GuildMemberId, IngestClientId, PlaybackJobId};
    use lc_domain::GuildRole;
    use serde_json::{json, Value};
    use time::{Duration, UtcDateTime};
    use tower::ServiceExt;

    use crate::app::AppState;
    use crate::config::Config;
    use crate::media::tokens::hash_ingest_token;
    use crate::shutdown::Shutdown;

    use super::super::router;
    use super::super::test_support::{get_ingestion, wait_ingestion};

    const GUILD: &str = "123456789012345678";
    const TOKEN: &str = "token-de-test-ingestion";

    struct Fixture {
        _dir: tempfile::TempDir,
        app: Router,
        db: Db,
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("dossier temporaire");
        let db = Db::open(dir.path().join("test.db"), &DbConfig::default())
            .await
            .expect("base de test");
        let config =
            Config::from_pairs([("API_URL".to_owned(), "http://localhost:3000".to_owned())])
                .expect("configuration de test valide");
        let state = AppState::new(Arc::new(config), Some(db.clone()), Shutdown::detached());
        let app = router().with_state(state);
        Fixture { _dir: dir, app, db }
    }

    async fn insert_client(db: &Db) {
        insert_client_with(db, None).await;
    }

    /// Creates the member « Alice » and the ingest client paired on her
    /// behalf. `client_avatar` is the author image frozen on the client at
    /// pairing time (the live member avatar stays `None`).
    async fn insert_client_with(db: &Db, client_avatar: Option<&str>) {
        let now = UtcDateTime::now();
        let guild_id = GuildId::parse(GUILD).expect("guilde");
        // The ingest client is linked to its author, whose guild member owns
        // the `extension.send` right (the client has no member foreign key).
        let member = GuildMember {
            id: GuildMemberId::new_v4(),
            guild_id: guild_id.clone(),
            display_name: "Alice".into(),
            avatar: None,
            role: GuildRole::Member,
            created_at: now,
            removed_at: None,
            discord_user_id: Some("42".to_owned()),
            profile_custom: false,
            discord_synced_at: None,
        };
        db.guild_members().create(&member).await.expect("membre");
        let client = IngestClient {
            id: IngestClientId::new_v4(),
            guild_id,
            label: "Extension-Test".into(),
            token_hash: hash_ingest_token(TOKEN),
            default_author_name: "LiveChat Extension".into(),
            default_author_image: client_avatar.map(str::to_owned),
            created_by_discord_user_id: "42".into(),
            last_seen_at: None,
            created_at: now,
            revoked_at: None,
        };
        db.ingest_clients().create(&client).await.expect("client");
    }

    /// Reads back the playback job created by a 201 response.
    async fn read_job(fixture: &Fixture, body: &Value) -> PlaybackJob {
        let job_id = body["jobId"].as_str().expect("jobId");
        fixture
            .db
            .playback_jobs()
            .get(PlaybackJobId::parse(job_id).expect("uuid"))
            .await
            .expect("lecture")
            .expect("job persisté")
    }

    async fn post(app: Router, token: Option<&str>, body: Value) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder()
            .method("POST")
            .uri("/ingest")
            .header("content-type", "application/json");
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let request = builder.body(Body::from(body.to_string())).unwrap();
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn ingestion_disabled_returns_503_without_active_client() {
        let fixture = fixture().await;
        let (status, body) = post(fixture.app.clone(), None, json!({ "text": "bonjour" })).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["error"], "ingest_api_disabled");
    }

    #[tokio::test]
    async fn invalid_token_returns_401_when_ingestion_is_enabled() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let (status, body) = post(
            fixture.app.clone(),
            Some("mauvais-token"),
            json!({ "text": "bonjour" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "unauthorized");
    }

    #[tokio::test]
    async fn text_only_submission_creates_a_pending_job() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;

        let (status, body) = post(
            fixture.app.clone(),
            Some(TOKEN),
            json!({ "guildId": GUILD, "text": "bonjour" }),
        )
        .await;

        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["accepted"], true);
        assert_eq!(body["hasMedia"], false);
        assert_eq!(body["hasText"], true);
        assert_eq!(body["guildId"], GUILD);

        let job_id = body["jobId"].as_str().expect("jobId");
        let job = fixture
            .db
            .playback_jobs()
            .get(PlaybackJobId::parse(job_id).expect("uuid"))
            .await
            .expect("lecture")
            .expect("job persisté");
        assert_eq!(job.guild_id.as_str(), GUILD);
        assert_eq!(job.source, JobSource::Ingest);
    }

    #[tokio::test]
    async fn mismatched_guild_is_rejected() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let (status, body) = post(
            fixture.app.clone(),
            Some(TOKEN),
            json!({ "guildId": "999999999999999999", "text": "bonjour" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "guild_mismatch");
    }

    #[tokio::test]
    async fn token_bound_author_fields_are_rejected() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let (status, body) = post(
            fixture.app.clone(),
            Some(TOKEN),
            json!({ "text": "bonjour", "authorName": "Jack" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_payload");
        assert!(body["message"]
            .as_str()
            .expect("message")
            .contains("imposés par le jeton d'ingestion"));
    }

    #[tokio::test]
    async fn empty_body_is_rejected() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let (status, body) = post(fixture.app.clone(), Some(TOKEN), json!({})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_payload");
    }

    #[tokio::test]
    async fn ingest_rejects_duration_above_max() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let (status, body) = post(
            fixture.app.clone(),
            Some(TOKEN),
            json!({ "text": "bonjour", "durationSec": 601 }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_payload");
        assert!(body["message"]
            .as_str()
            .expect("message")
            .contains("durée doit être comprise entre 1 et 600 secondes"));
    }

    #[tokio::test]
    async fn ingest_rejects_unusable_duration_values() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        for duration in [json!(0), json!(-3), json!("8"), json!(true)] {
            let (status, body) = post(
                fixture.app.clone(),
                Some(TOKEN),
                json!({ "text": "bonjour", "durationSec": duration }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{duration}: {body}");
            assert_eq!(body["error"], "invalid_payload", "{duration}");
        }
    }

    #[tokio::test]
    async fn ingest_accepts_null_duration() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let (status, body) = post(
            fixture.app.clone(),
            Some(TOKEN),
            json!({ "text": "bonjour", "durationSec": null }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    #[tokio::test]
    async fn ingest_accepts_duration_at_max() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let (status, body) = post(
            fixture.app.clone(),
            Some(TOKEN),
            json!({ "text": "bonjour", "durationSec": 600 }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    /// Puts a ready image in the media cache for `url`, so `/ingest` reuses it
    /// without any download (an IP literal also skips the DNS lookup).
    async fn insert_cached_image(fixture: &Fixture, url: &str) {
        use lc_domain::{MediaAsset, MediaKind, MediaStatus};
        let path = fixture._dir.path().join("cached.png");
        tokio::fs::write(&path, b"png-body").await.unwrap();
        let now = UtcDateTime::now();
        let canonical = lc_media::source::canonicalize_source_url(url);
        let asset = MediaAsset {
            id: lc_domain::ids::MediaAssetId::new_v4(),
            source_hash: lc_media::source::source_hash(&canonical),
            source_url: url.to_owned(),
            source_title: None,
            kind: MediaKind::Image,
            mime: "image/png".to_owned(),
            duration_sec: None,
            duration_cs: None,
            width: Some(10),
            height: Some(10),
            is_vertical: false,
            crop: None,
            storage_path: path.to_string_lossy().into_owned(),
            size_bytes: 8,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: now,
            expires_at: now + Duration::days(1),
            created_at: now,
        };
        fixture.db.media_assets().insert(&asset).await.unwrap();
    }

    /// Puts a ready video in the media cache for `url`, so `/ingest` reuses it
    /// without any download.
    async fn insert_cached_video(fixture: &Fixture, url: &str) {
        use lc_domain::{MediaAsset, MediaKind, MediaStatus};
        let path = fixture._dir.path().join("cached.mp4");
        tokio::fs::write(&path, b"mp4-body").await.unwrap();
        let now = UtcDateTime::now();
        let canonical = lc_media::source::canonicalize_source_url(url);
        let asset = MediaAsset {
            id: lc_domain::ids::MediaAssetId::new_v4(),
            source_hash: lc_media::source::source_hash(&canonical),
            source_url: url.to_owned(),
            source_title: None,
            kind: MediaKind::Video,
            mime: "video/mp4".to_owned(),
            duration_sec: Some(30),
            duration_cs: Some(3000),
            width: Some(10),
            height: Some(10),
            is_vertical: false,
            crop: None,
            storage_path: path.to_string_lossy().into_owned(),
            size_bytes: 8,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: now,
            expires_at: now + Duration::days(1),
            created_at: now,
        };
        fixture.db.media_assets().insert(&asset).await.unwrap();
    }

    #[tokio::test]
    async fn save_to_board_stores_the_url_start_offset() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let url = "https://93.184.215.14/cached-video.mp4?start=12.5";
        insert_cached_video(&fixture, url).await;
        let (status, body) = post(
            fixture.app.clone(),
            Some(TOKEN),
            json!({ "url": url, "saveToBoard": true }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = wait_ingestion(&fixture.app, TOKEN, &body).await;
        assert_eq!(done["status"], "ready", "{done}");

        let guild = GuildId::parse(GUILD).unwrap();
        let items = fixture
            .db
            .media_board()
            .list_by_guild(&guild)
            .await
            .unwrap();
        assert_eq!(items.len(), 1, "{body}");
        assert_eq!(items[0].start_offset_cs, Some(1_250));
    }

    #[tokio::test]
    async fn ingest_job_starts_at_the_url_offset() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let url = "https://93.184.215.14/cached-play.mp4?start=12.5";
        insert_cached_video(&fixture, url).await;
        let (status, body) = post(fixture.app.clone(), Some(TOKEN), json!({ "url": url })).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = wait_ingestion(&fixture.app, TOKEN, &body).await;
        assert_eq!(done["status"], "ready", "{done}");

        let job_id = lc_domain::ids::PlaybackJobId::parse(done["jobId"].as_str().expect("jobId"))
            .expect("job id");
        let job = fixture
            .db
            .playback_jobs()
            .get(job_id)
            .await
            .unwrap()
            .expect("job");
        assert_eq!(job.start_offset_cs, Some(1_250));
        assert_eq!(job.resume_offset_sec, 12);
        assert_eq!(job.duration_sec, 30);
    }

    #[tokio::test]
    async fn save_to_board_keeps_the_requested_image_duration() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let url = "https://93.184.215.14/cached.png";
        insert_cached_image(&fixture, url).await;
        let (status, body) = post(
            fixture.app.clone(),
            Some(TOKEN),
            json!({ "url": url, "saveToBoard": true, "durationSec": 12 }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = wait_ingestion(&fixture.app, TOKEN, &body).await;
        assert_eq!(done["status"], "ready", "{done}");
        assert_eq!(done["created"], true, "{done}");
        let guild = GuildId::parse(GUILD).unwrap();
        let items = fixture
            .db
            .media_board()
            .list_by_guild(&guild)
            .await
            .unwrap();
        assert_eq!(items.len(), 1, "{body}");
        assert_eq!(items[0].display_duration_sec, Some(12));
    }

    #[tokio::test]
    async fn save_to_board_with_a_text_stores_no_message() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let url = "https://93.184.215.14/cached.png";
        insert_cached_image(&fixture, url).await;
        let (status, body) = post(
            fixture.app.clone(),
            Some(TOKEN),
            json!({ "url": url, "text": "bonjour", "saveToBoard": true }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = wait_ingestion(&fixture.app, TOKEN, &body).await;
        assert_eq!(done["status"], "ready", "{done}");
        assert!(done["itemId"].is_string(), "{done}");

        let guild = GuildId::parse(GUILD).unwrap();
        let items = fixture
            .db
            .media_board()
            .list_by_guild(&guild)
            .await
            .unwrap();
        assert_eq!(items.len(), 1, "{body}");
        // The text sent with a media belongs to that play only: it is neither
        // the item's message nor its title.
        assert_eq!(items[0].message, None);
        assert_eq!(items[0].title, None);
    }

    #[tokio::test]
    async fn sending_a_media_with_a_text_keeps_the_text_on_the_job() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let url = "https://93.184.215.14/cached.png";
        insert_cached_image(&fixture, url).await;
        let (status, body) = post(
            fixture.app.clone(),
            Some(TOKEN),
            json!({ "url": url, "text": "bonjour", "showText": true }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = wait_ingestion(&fixture.app, TOKEN, &body).await;
        assert_eq!(done["status"], "ready", "{done}");

        let job_id = done["jobId"].as_str().expect("jobId");
        let job = fixture
            .db
            .playback_jobs()
            .get(PlaybackJobId::parse(job_id).expect("uuid"))
            .await
            .expect("lecture")
            .expect("job persisté");
        assert_eq!(job.text.as_deref(), Some("bonjour"));
        assert!(job.show_text);

        // A play never writes the text on the board.
        let guild = GuildId::parse(GUILD).unwrap();
        assert!(fixture
            .db
            .media_board()
            .list_by_guild(&guild)
            .await
            .unwrap()
            .is_empty());
    }

    /// The author of an ingested job is the live profile of the member owning
    /// the client, re-read at every submission: a custom avatar uploaded later
    /// from the member's computer (a `data:` image) must reach the job, and the
    /// author frozen on the client at pairing time must not win.
    #[tokio::test]
    async fn ingest_uses_the_paired_members_live_profile() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let guild = GuildId::parse(GUILD).unwrap();
        let member = fixture
            .db
            .guild_members()
            .list_by_guild(&guild)
            .await
            .expect("membres")
            .into_iter()
            .next()
            .expect("membre");
        let avatar = "data:image/png;base64,\
                      iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8\
                      z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        fixture
            .db
            .guild_members()
            .update_profile(member.id, "Nhics_", Some(avatar))
            .await
            .expect("profil du membre");

        let (status, body) = post(
            fixture.app.clone(),
            Some(TOKEN),
            json!({ "guildId": GUILD, "text": "bonjour" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let job = read_job(&fixture, &body).await;
        assert_eq!(job.author_name.as_deref(), Some("Nhics_"));
        assert_eq!(job.author_image.as_deref(), Some(avatar));
    }

    /// Without a live avatar, the image frozen at pairing stays the fallback —
    /// the same rule as an overlay whose member has no live profile. The name
    /// still comes from the member.
    #[tokio::test]
    async fn ingest_falls_back_to_the_client_avatar_without_a_member_one() {
        let fixture = fixture().await;
        insert_client_with(&fixture.db, Some("https://cdn.example/pairing.png")).await;

        let (status, body) = post(
            fixture.app.clone(),
            Some(TOKEN),
            json!({ "guildId": GUILD, "text": "bonjour" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let job = read_job(&fixture, &body).await;
        assert_eq!(job.author_name.as_deref(), Some("Alice"));
        assert_eq!(
            job.author_image.as_deref(),
            Some("https://cdn.example/pairing.png")
        );
    }

    #[tokio::test]
    async fn save_to_board_requires_a_media_source() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let (status, body) = post(
            fixture.app.clone(),
            Some(TOKEN),
            json!({ "text": "bonjour", "saveToBoard": true }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["message"]
            .as_str()
            .expect("message")
            .contains("source média résolvable"));
    }

    async fn post_raw(app: Router, token: Option<&str>, raw: &str) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder()
            .method("POST")
            .uri("/ingest")
            .header("content-type", "application/json");
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let request = builder.body(Body::from(raw.to_owned())).unwrap();
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn malformed_json_is_a_payload_error() {
        // AUD-A2-009 : l'authentification passe d'abord, puis le corps JSON
        // illisible produit `invalid_payload` (pas `request_error`).
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let (status, body) = post_raw(fixture.app.clone(), Some(TOKEN), "{\"text\": ").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_payload", "{body}");
    }

    #[tokio::test]
    async fn idle_expired_client_returns_401_ingest_token_expired() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let client = fixture
            .db
            .ingest_clients()
            .list()
            .await
            .expect("clients")
            .into_iter()
            .next()
            .expect("client");
        // Force l'inactivité : last_seen_at et created_at trop anciens.
        let stale = UtcDateTime::now() - Duration::days(181);
        sqlx::query("UPDATE ingest_clients SET created_at = ?, last_seen_at = ? WHERE id = ?")
            .bind(lc_domain::datetime_to_ms(stale))
            .bind(lc_domain::datetime_to_ms(stale))
            .bind(client.id.to_canonical())
            .execute(fixture.db.pool())
            .await
            .expect("inactivité forcée");

        let (status, body) = post(
            fixture.app.clone(),
            Some(TOKEN),
            json!({ "text": "bonjour" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "ingest_token_expired");
        assert!(
            body["message"]
                .as_str()
                .unwrap_or_default()
                .contains("board"),
            "un message de ré-appairage est attendu"
        );

        // Aucune écriture de heartbeat sur un client expiré.
        let stored = fixture
            .db
            .ingest_clients()
            .get(client.id)
            .await
            .expect("lecture")
            .expect("client");
        // La precision SQLite est la milliseconde : comparer en ms tronqués.
        assert_eq!(
            stored.last_seen_at.map(lc_domain::datetime_to_ms),
            Some(lc_domain::datetime_to_ms(stale))
        );
    }

    #[tokio::test]
    async fn revoked_token_leaves_ingestion_disabled() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let client = fixture
            .db
            .ingest_clients()
            .list()
            .await
            .expect("clients")
            .into_iter()
            .next()
            .expect("client");
        fixture
            .db
            .ingest_clients()
            .revoke(client.id, UtcDateTime::now() + Duration::seconds(1))
            .await
            .expect("révocation");

        // Plus aucun client actif : l'ingestion est désactivée (503) et non
        // simplement non autorisée (401), comme `isIngestApiEnabled` legacy.
        let (status, body) = post(fixture.app.clone(), Some(TOKEN), json!({ "text": "x" })).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["error"], "ingest_api_disabled");
    }

    /// A media source is never processed inside the request: the client gets
    /// `202` with an ingestion id right away, so a slow download or render
    /// (a TikTok comment card takes about a minute) cannot hit the client's
    /// own timeout and get cancelled with the connection.
    #[tokio::test]
    async fn media_submission_is_accepted_before_processing() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let url = "https://93.184.215.14/cached.png";
        insert_cached_image(&fixture, url).await;

        let (status, body) = post(fixture.app.clone(), Some(TOKEN), json!({ "url": url })).await;

        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["accepted"], true);
        assert_eq!(body["guildId"], GUILD);
        assert!(body["ingestionId"].is_string(), "{body}");
        assert!(body.get("jobId").is_none(), "{body}");
        let done = wait_ingestion(&fixture.app, TOKEN, &body).await;
        assert_eq!(done["status"], "ready", "{done}");
        assert_eq!(done["ingestionId"], body["ingestionId"]);
        let job = read_job(&fixture, &done).await;
        assert_eq!(job.source, JobSource::Ingest);
        assert!(job.media_asset_id.is_some());
        assert_eq!(job.author_name.as_deref(), Some("Alice"));
    }

    /// An ingestion is only visible to the token that submitted it.
    #[tokio::test]
    async fn ingestion_status_is_private_to_its_client() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let other = IngestClient {
            id: IngestClientId::new_v4(),
            guild_id: GuildId::parse(GUILD).unwrap(),
            label: "Autre".into(),
            token_hash: hash_ingest_token("autre-token"),
            default_author_name: "LiveChat Extension".into(),
            default_author_image: None,
            created_by_discord_user_id: "42".into(),
            last_seen_at: None,
            created_at: UtcDateTime::now(),
            revoked_at: None,
        };
        fixture.db.ingest_clients().create(&other).await.unwrap();
        let url = "https://93.184.215.14/cached.png";
        insert_cached_image(&fixture, url).await;
        let (status, body) = post(fixture.app.clone(), Some(TOKEN), json!({ "url": url })).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["ingestionId"].as_str().unwrap();

        let (status, answer) = get_ingestion(&fixture.app, "autre-token", id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
        assert_eq!(answer["error"], "ingestion_not_found");
        let (status, answer) = get_ingestion(&fixture.app, "mauvais-token", id).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{answer}");
    }

    #[tokio::test]
    async fn unknown_ingestion_is_not_found() {
        let fixture = fixture().await;
        insert_client(&fixture.db).await;
        let (status, body) = get_ingestion(&fixture.app, TOKEN, "inconnue").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "ingestion_not_found");
    }
}
