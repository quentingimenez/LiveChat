//! Création des jobs de lecture déclenchés par l'ingestion.
//!
//! Reproduit `createPlaybackJob` du legacy : la durée est résolue dans l'ordre
//! - video/audio: the media length, else `DEFAULT_DURATION` (a requested
//!   `durationSec` is ignored);
//! - image or text only: the requested `durationSec`, else the guild
//!   `defaultMediaTime`, else `DEFAULT_DURATION`;
//! - tweet card image sans durée demandée : durée calculée à partir de la
//!   quantité de texte (voir [`super::display_duration`]) ;
//!
//! then the guild cap (`maxMediaTime`) applies. L'offset de départ (URL YouTube
//! ou board) n'est pas soustrait de la durée : `resumeOffsetSec` porte l'offset
//! et le dispatch retire l'offset une seule fois de la durée jouée.
//!
//! La durée est stockée en centièmes dans `PlaybackJob::duration_cs` (durée
//! exacte du média quand elle est connue, sinon les secondes demandées ou
//! résolues converties) ; `duration_sec` reste son arrondi supérieur pour
//! l'affichage et la compatibilité.
//!
//! Le job est persisté par ce module ; la notification de lecture est faite par
//! la route via [`crate::media::hook::notify_ingested`] (contrat Phase 4b :
//! `PlaybackEngine::notify`, jamais `enqueue` qui réinsère le job).

use lc_db::Db;
use lc_domain::entities::{MediaAsset, PlaybackJob};
use lc_domain::enums::{JobSource, JobStatus, MediaKind};
use lc_domain::ids::{GuildId, PlaybackJobId};
use lc_media::probe::seconds_from_cs;
use time::UtcDateTime;

use crate::media::display_duration::card_duration_sec;
use crate::media::errors::MediaServiceResult;

/// Plancher d'une durée de job, en centièmes (une seconde).
const MIN_JOB_DURATION_CS: i64 = 100;

/// Spécification d'un job de lecture issu d'une requête d'ingestion.
#[derive(Debug, Clone)]
pub struct JobSpec<'a> {
    /// Guilde qui recevra le job.
    pub guild_id: GuildId,
    /// Média ingéré, si la requête en contient un.
    pub media: Option<&'a MediaAsset>,
    /// Texte à afficher (déjà construit par la route, payload riche compris).
    pub text: Option<&'a str>,
    /// Affichage du texte dans l'overlay.
    pub show_text: bool,
    /// Auteur affiché (défaut token-bound fourni par la route).
    pub author_name: Option<&'a str>,
    /// Image d'auteur affichée.
    pub author_image: Option<&'a str>,
    /// Durée explicite demandée par le client, en secondes.
    pub duration_sec: Option<i64>,
    /// Offset de départ explicite en centièmes (URL source ou champ du board).
    /// Prioritaire sur l'offset encodé dans le payload riche ; la durée du job
    /// n'est pas raccourcie, le dispatch applique l'offset.
    pub start_offset_cs: Option<i64>,
    /// Origine du job (board, ingestion, overlay, Discord).
    pub source: JobSource,
    /// Libellé du client d'ingestion (extension, iOS…), journalisé avec le
    /// job pour identifier la source exacte.
    pub source_label: Option<&'a str>,
}

/// Crée et persiste un job `PENDING` pour la prochaine lecture de la guilde.
pub async fn create_for_ingest(
    db: &Db,
    default_duration: u64,
    spec: JobSpec<'_>,
    now: UtcDateTime,
) -> MediaServiceResult<PlaybackJob> {
    let guild = db.guilds().get(&spec.guild_id).await?;
    let default_duration = i64::try_from(default_duration).unwrap_or(i64::MAX);
    let is_image = spec
        .media
        .is_some_and(|asset| asset.kind == MediaKind::Image);

    // Offset explicite (URL source ou board) prioritaire sur l'offset encodé
    // dans un payload riche `media` (route /ingest). Dans les deux cas la durée
    // du job reste la durée pleine : le dispatch retire l'offset une seule fois
    // de la durée jouée, via `resumeOffsetSec`.
    let explicit_offset = spec
        .start_offset_cs
        .filter(|centiseconds| *centiseconds > 0)
        .filter(|_| spec.media.is_some() && !is_image);
    let embedded_offset = if spec.media.is_some() && !is_image && explicit_offset.is_none() {
        spec.text
            .and_then(lc_discord::rich_payload::media_start_offset_sec)
            .unwrap_or(0)
    } else {
        0
    };

    let duration_cs = resolve_duration_cs(&spec, is_image, default_duration, guild.as_ref());
    let duration = seconds_from_cs(duration_cs);

    let resume_offset_sec = explicit_offset
        .map(|centiseconds| centiseconds.div_euclid(100))
        .unwrap_or(embedded_offset);

    let spec = &spec;
    let source = spec.source;
    let source_label = spec.source_label;
    let job = PlaybackJob {
        id: PlaybackJobId::new_v4(),
        guild_id: spec.guild_id.clone(),
        media_asset_id: spec.media.map(|asset| asset.id),
        text: spec.text.map(str::to_owned),
        show_text: spec.show_text,
        author_name: spec.author_name.map(str::to_owned),
        author_image: spec.author_image.map(str::to_owned),
        duration_sec: duration,
        source,
        status: JobStatus::Pending,
        resume_offset_sec,
        start_offset_cs: explicit_offset,
        duration_cs: Some(duration_cs),
        last_playback_state_at: None,
        submission_date: now,
        execution_date: now,
        scheduled_at: now,
        started_at: None,
        finished_at: None,
    };

    db.playback_jobs().create(&job).await?;

    tracing::info!(
        job_id = %job.id.to_canonical(),
        guild_id = job.guild_id.as_str(),
        source = source.as_db_str(),
        source_label = source_label.unwrap_or(""),
        media_asset_id = job.media_asset_id.map(|id| id.to_canonical()).unwrap_or_default(),
        duration_sec = job.duration_sec,
        duration_cs = duration_cs,
        "job de lecture créé"
    );

    Ok(job)
}

/// Resolves the job duration in centiseconds (see the module doc), then applies
/// the guild cap.
///
/// The exact duration is the reference: a media keeps its `duration_cs` and
/// only falls back to `duration_sec * 100` (legacy rows) when it has none. A
/// requested duration is in whole seconds, so it becomes `seconds * 100`; the
/// guild cap is applied on centiseconds so the readable second never exceeds it.
fn resolve_duration_cs(
    spec: &JobSpec<'_>,
    is_image: bool,
    default_duration: i64,
    guild: Option<&lc_domain::entities::Guild>,
) -> i64 {
    let guild_default = guild
        .and_then(|guild| guild.default_media_time)
        .unwrap_or(default_duration);
    let mut duration_cs = match spec.media {
        Some(asset) if !is_image => asset
            .duration_cs
            .or_else(|| asset.duration_sec.map(seconds_to_cs))
            .unwrap_or_else(|| seconds_to_cs(default_duration)),
        Some(asset) => seconds_to_cs(
            spec.duration_sec
                .or_else(|| card_duration_sec(asset, guild_default))
                .unwrap_or(guild_default),
        ),
        None => seconds_to_cs(spec.duration_sec.unwrap_or(guild_default)),
    };

    if let Some(max) = guild.and_then(|guild| guild.max_media_time) {
        duration_cs = duration_cs.min(seconds_to_cs(max));
    }

    duration_cs.max(MIN_JOB_DURATION_CS)
}

/// A duration requested in whole seconds, in centiseconds.
fn seconds_to_cs(duration_sec: i64) -> i64 {
    duration_sec.saturating_mul(100)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use lc_db::DbConfig;
    use lc_domain::entities::Guild;
    use lc_domain::enums::{JobStatus, MediaKind, MediaStatus};
    use lc_domain::ids::MediaAssetId;
    use time::Duration;

    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        db: Db,
        guild_id: GuildId,
        now: UtcDateTime,
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("dossier temporaire");
        let db = Db::open(dir.path().join("test.db"), &DbConfig::default())
            .await
            .expect("base de test");
        Fixture {
            _dir: dir,
            db,
            guild_id: GuildId::parse("123456789012345678").expect("guilde"),
            now: UtcDateTime::now(),
        }
    }

    async fn insert_guild(
        fixture: &Fixture,
        default_media_time: Option<i64>,
        max_media_time: Option<i64>,
    ) {
        let guild = Guild {
            id: fixture.guild_id.clone(),
            name: Some("guilde de test".into()),
            busy_until: None,
            default_media_time,
            max_media_time,
            display_media_full: false,
        };
        fixture
            .db
            .guilds()
            .upsert(&guild)
            .await
            .expect("guilde insérée");
    }

    async fn insert_media(
        fixture: &Fixture,
        kind: MediaKind,
        duration_sec: Option<i64>,
    ) -> MediaAsset {
        insert_media_with_cs(fixture, kind, duration_sec, duration_sec.map(seconds_to_cs)).await
    }

    async fn insert_media_with_cs(
        fixture: &Fixture,
        kind: MediaKind,
        duration_sec: Option<i64>,
        duration_cs: Option<i64>,
    ) -> MediaAsset {
        insert_asset(
            fixture,
            kind,
            duration_sec,
            duration_cs,
            "https://example.com/video",
            None,
        )
        .await
    }

    async fn insert_asset(
        fixture: &Fixture,
        kind: MediaKind,
        duration_sec: Option<i64>,
        duration_cs: Option<i64>,
        source_url: &str,
        source_title: Option<&str>,
    ) -> MediaAsset {
        let asset = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: format!("hash-{}", MediaAssetId::new_v4().to_canonical()),
            source_url: source_url.into(),
            source_title: source_title.map(str::to_owned),
            kind,
            mime: "video/mp4".into(),
            duration_sec,
            duration_cs,
            width: None,
            height: None,
            is_vertical: false,
            crop: None,
            storage_path: "/tmp/media.mp4".into(),
            size_bytes: 10,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: fixture.now,
            expires_at: fixture.now + Duration::hours(1),
            created_at: fixture.now,
        };
        fixture
            .db
            .media_assets()
            .insert(&asset)
            .await
            .expect("asset inséré");
        asset
    }

    #[tokio::test]
    async fn text_only_job_uses_default_duration() {
        let fixture = fixture().await;
        insert_guild(&fixture, None, None).await;

        let job = create_for_ingest(
            &fixture.db,
            30,
            JobSpec {
                guild_id: fixture.guild_id.clone(),
                media: None,
                text: Some("bonjour"),
                show_text: true,
                author_name: Some("auteur"),
                author_image: None,
                duration_sec: None,
                start_offset_cs: None,
                source: JobSource::Board,
                source_label: None,
            },
            fixture.now,
        )
        .await
        .expect("job");

        assert_eq!(job.duration_sec, 30);
        assert_eq!(job.status, JobStatus::Pending);
        assert_eq!(job.resume_offset_sec, 0);
        assert_eq!(job.execution_date, fixture.now);
    }

    #[tokio::test]
    async fn media_duration_is_clamped_by_guild_max() {
        let fixture = fixture().await;
        insert_guild(&fixture, Some(10), Some(8)).await;
        let media = insert_media(&fixture, MediaKind::Video, Some(20)).await;

        let job = create_for_ingest(
            &fixture.db,
            30,
            JobSpec {
                guild_id: fixture.guild_id.clone(),
                media: Some(&media),
                text: None,
                show_text: false,
                author_name: None,
                author_image: None,
                duration_sec: None,
                start_offset_cs: None,
                source: JobSource::Board,
                source_label: None,
            },
            fixture.now,
        )
        .await
        .expect("job");

        assert_eq!(job.duration_sec, 8);
        assert_eq!(job.media_asset_id, Some(media.id));
    }

    /// Job duration for `media` (or text only) with `explicit` requested.
    async fn duration_for(
        fixture: &Fixture,
        media: Option<&MediaAsset>,
        explicit: Option<i64>,
    ) -> i64 {
        duration_for_with_default(fixture, media, explicit, 30).await
    }

    async fn duration_for_with_default(
        fixture: &Fixture,
        media: Option<&MediaAsset>,
        explicit: Option<i64>,
        default_duration: u64,
    ) -> i64 {
        job_for_with_default(fixture, media, explicit, default_duration)
            .await
            .duration_sec
    }

    async fn job_for_with_default(
        fixture: &Fixture,
        media: Option<&MediaAsset>,
        explicit: Option<i64>,
        default_duration: u64,
    ) -> PlaybackJob {
        create_for_ingest(
            &fixture.db,
            default_duration,
            JobSpec {
                guild_id: fixture.guild_id.clone(),
                media,
                text: media.is_none().then_some("bonjour"),
                show_text: media.is_none(),
                author_name: None,
                author_image: None,
                duration_sec: explicit,
                start_offset_cs: None,
                source: JobSource::Board,
                source_label: None,
            },
            fixture.now,
        )
        .await
        .expect("job")
    }

    #[tokio::test]
    async fn video_ignores_explicit_duration() {
        let fixture = fixture().await;
        insert_guild(&fixture, None, None).await;
        let media = insert_media(&fixture, MediaKind::Video, Some(20)).await;
        assert_eq!(duration_for(&fixture, Some(&media), Some(5)).await, 20);
    }

    // Ce que protège ce test : la durée exacte du média pilote le job (plus
    // d'arrondi à la seconde près), et `duration_sec` en reste le plafond.
    #[tokio::test]
    async fn media_duration_keeps_its_exact_centiseconds() {
        let fixture = fixture().await;
        insert_guild(&fixture, None, None).await;
        let media = insert_media_with_cs(&fixture, MediaKind::Video, Some(7), Some(640)).await;

        let job = job_for_with_default(&fixture, Some(&media), None, 30).await;
        assert_eq!(job.duration_cs, Some(640));
        assert_eq!(job.duration_sec, 7);
    }

    #[tokio::test]
    async fn media_duration_falls_back_to_its_whole_seconds() {
        let fixture = fixture().await;
        insert_guild(&fixture, None, None).await;
        let media = insert_media_with_cs(&fixture, MediaKind::Audio, Some(20), None).await;

        let job = job_for_with_default(&fixture, Some(&media), None, 30).await;
        assert_eq!(job.duration_cs, Some(2000));
        assert_eq!(job.duration_sec, 20);
    }

    #[tokio::test]
    async fn requested_duration_is_stored_in_centiseconds() {
        let fixture = fixture().await;
        insert_guild(&fixture, None, None).await;

        let text = job_for_with_default(&fixture, None, Some(30), 10).await;
        assert_eq!(text.duration_cs, Some(3000));
        assert_eq!(text.duration_sec, 30);

        let image = insert_media(&fixture, MediaKind::Image, None).await;
        let image_job = job_for_with_default(&fixture, Some(&image), Some(7), 10).await;
        assert_eq!(image_job.duration_cs, Some(700));
        assert_eq!(image_job.duration_sec, 7);
    }

    #[tokio::test]
    async fn guild_cap_applies_in_centiseconds() {
        let fixture = fixture().await;
        insert_guild(&fixture, Some(10), Some(5)).await;
        let media = insert_media_with_cs(&fixture, MediaKind::Video, Some(7), Some(640)).await;

        let job = job_for_with_default(&fixture, Some(&media), None, 30).await;
        assert_eq!(job.duration_cs, Some(500));
        assert_eq!(job.duration_sec, 5);
    }

    #[tokio::test]
    async fn image_job_duration_comes_from_whole_seconds() {
        let fixture = fixture().await;
        insert_guild(&fixture, None, None).await;
        let image = insert_media(&fixture, MediaKind::Image, None).await;

        let job = job_for_with_default(&fixture, Some(&image), None, 30).await;
        assert_eq!(job.duration_cs, Some(3000));
        assert_eq!(job.duration_sec, 30);
    }

    #[tokio::test]
    async fn image_uses_explicit_then_guild_default() {
        let fixture = fixture().await;
        insert_guild(&fixture, Some(12), None).await;
        let media = insert_media(&fixture, MediaKind::Image, None).await;
        assert_eq!(duration_for(&fixture, Some(&media), Some(7)).await, 7);
        assert_eq!(duration_for(&fixture, Some(&media), None).await, 12);
    }

    #[tokio::test]
    async fn text_only_keeps_explicit_duration() {
        let fixture = fixture().await;
        insert_guild(&fixture, None, None).await;
        assert_eq!(duration_for(&fixture, None, Some(9)).await, 9);
    }

    #[tokio::test]
    async fn images_ignore_the_asset_duration() {
        let fixture = fixture().await;
        insert_guild(&fixture, None, None).await;
        let media = insert_media(&fixture, MediaKind::Image, Some(20)).await;

        let job = create_for_ingest(
            &fixture.db,
            30,
            JobSpec {
                guild_id: fixture.guild_id.clone(),
                media: Some(&media),
                text: None,
                show_text: false,
                author_name: None,
                author_image: None,
                duration_sec: None,
                start_offset_cs: None,
                source: JobSource::Board,
                source_label: None,
            },
            fixture.now,
        )
        .await
        .expect("job");

        assert_eq!(job.duration_sec, 30);
    }

    #[tokio::test]
    async fn tweet_card_duration_follows_its_text_length() {
        let fixture = fixture().await;
        insert_guild(&fixture, None, None).await;
        let tweet_url = "https://x.com/jeanne/status/1234567890";
        let short = insert_asset(
            &fixture,
            MediaKind::Image,
            None,
            None,
            tweet_url,
            Some("Bonjour"),
        )
        .await;
        let long_text = "a".repeat(120);
        let long = insert_asset(
            &fixture,
            MediaKind::Image,
            None,
            None,
            "https://x.com/jeanne/status/9876543210",
            Some(&long_text),
        )
        .await;

        assert_eq!(
            duration_for_with_default(&fixture, Some(&short), None, 5).await,
            6
        );
        assert_eq!(
            duration_for_with_default(&fixture, Some(&long), None, 5).await,
            15
        );
        // A requested duration still has priority over the text-based one.
        assert_eq!(duration_for(&fixture, Some(&long), Some(9)).await, 9);
    }

    #[tokio::test]
    async fn tweet_card_duration_respects_the_guild_default_and_cap() {
        let fixture = fixture().await;
        insert_guild(&fixture, Some(12), Some(18)).await;
        let tweet_url = "https://x.com/jeanne/status/1234567890";
        let short = insert_asset(
            &fixture,
            MediaKind::Image,
            None,
            None,
            tweet_url,
            Some("Bonjour"),
        )
        .await;
        let long_text = "a".repeat(240);
        let long = insert_asset(
            &fixture,
            MediaKind::Image,
            None,
            None,
            "https://x.com/jeanne/status/9876543210",
            Some(&long_text),
        )
        .await;

        // The guild default is a floor: 6 s computed, but 12 s configured.
        assert_eq!(
            duration_for_with_default(&fixture, Some(&short), None, 5).await,
            12
        );
        // The guild cap still wins over the text-based duration (30 s > 18 s).
        assert_eq!(
            duration_for_with_default(&fixture, Some(&long), None, 5).await,
            18
        );
    }

    #[tokio::test]
    async fn rich_payload_offset_is_not_subtracted_from_the_job_duration() {
        let fixture = fixture().await;
        insert_guild(&fixture, None, None).await;
        let media = insert_media(&fixture, MediaKind::Video, Some(20)).await;
        let text = lc_discord::rich_payload::build_media_text_payload(Some("caption"), Some(5))
            .expect("payload riche");

        let job = create_for_ingest(
            &fixture.db,
            30,
            JobSpec {
                guild_id: fixture.guild_id.clone(),
                media: Some(&media),
                text: Some(&text),
                show_text: true,
                author_name: None,
                author_image: None,
                duration_sec: None,
                start_offset_cs: None,
                source: JobSource::Board,
                source_label: None,
            },
            fixture.now,
        )
        .await
        .expect("job");

        // The job keeps the full media duration: `resumeOffsetSec` carries the
        // offset and the dispatch subtracts it exactly once (20 s − 5 s = 15 s
        // played from 0:05). The subtraction is pinned at the dispatch seam by
        // `dispatch_timing_applies_the_resume_offset_to_the_remaining_duration`
        // (crates/lc-playback/src/payload.rs:421).
        assert_eq!(job.duration_sec, 20);
        assert_eq!(job.duration_cs, Some(2000));
        assert_eq!(job.resume_offset_sec, 5);
        assert_eq!(job.start_offset_cs, None);
    }

    #[tokio::test]
    async fn explicit_offset_keeps_the_full_duration_and_centiseconds() {
        let fixture = fixture().await;
        insert_guild(&fixture, None, None).await;
        let media = insert_media(&fixture, MediaKind::Video, Some(20)).await;

        let job = create_for_ingest(
            &fixture.db,
            30,
            JobSpec {
                guild_id: fixture.guild_id.clone(),
                media: Some(&media),
                text: None,
                show_text: false,
                author_name: None,
                author_image: None,
                duration_sec: None,
                start_offset_cs: Some(1_250),
                source: JobSource::Ingest,
                source_label: None,
            },
            fixture.now,
        )
        .await
        .expect("job");

        // The dispatcher subtracts the offset; the job keeps the media length.
        assert_eq!(job.duration_sec, 20);
        assert_eq!(job.duration_cs, Some(2000));
        assert_eq!(job.resume_offset_sec, 12);
        assert_eq!(job.start_offset_cs, Some(1_250));

        let image = insert_media(&fixture, MediaKind::Image, None).await;
        let image_job = create_for_ingest(
            &fixture.db,
            30,
            JobSpec {
                guild_id: fixture.guild_id.clone(),
                media: Some(&image),
                text: None,
                show_text: false,
                author_name: None,
                author_image: None,
                duration_sec: None,
                start_offset_cs: Some(1_250),
                source: JobSource::Ingest,
                source_label: None,
            },
            fixture.now,
        )
        .await
        .expect("job");

        assert_eq!(image_job.start_offset_cs, None);
        assert_eq!(image_job.resume_offset_sec, 0);
    }
}
