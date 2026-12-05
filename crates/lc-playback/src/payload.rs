//! Construction des payloads `play` et calcul des durées.
//!
//! Toutes les décisions de planification se font en centièmes de seconde
//! (`cs`) : [`PlaybackTiming`] et `PlayPayload.durationCs` portent la valeur
//! exacte, tandis que `duration_sec` / `startOffsetSec` restent des arrondis
//! pour les clients historiques (`duration_sec = ceil(duration_cs / 100)`).
//! Les règles reproduisent `buildOverlayPlayPayload` du legacy
//! (`server/src/components/messages/messagesWorker.ts:44-113`) et le calcul de
//! durée effective du scheduler : pour un média non-image repris après une
//! préemption, `startOffsetSec` est renseigné et `durationSec` vaut la durée
//! restante.

use lc_domain::{Guild, MediaAsset, MediaKind as DomainMediaKind, PlaybackJob};
use lc_protocol::{
    format_offset_seconds, AuthorPayload, CropPayload, MediaKind as ProtocolMediaKind,
    MediaPayload, PlayPayload, TextPayload,
};

use crate::config::PlaybackConfig;

/// Nombre de centièmes de seconde dans une seconde.
const CS_PER_SEC: i64 = 100;

/// Durées d'un job au moment du dispatch (ou de la reprise), en centièmes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlaybackTiming {
    /// Durée totale demandée par le job (après borne `max_media_time`), en cs.
    pub(crate) total_cs: i64,
    /// Offset de départ dans le média (cs, 0 = début).
    pub(crate) start_offset_cs: i64,
    /// Durée réellement jouée à partir du dispatch, en cs.
    pub(crate) play_duration_cs: i64,
}

/// Arrondi supérieur d'une durée en centièmes vers les secondes.
///
/// C'est la valeur historique publiée dans `duration_sec` : un média de 6,4 s
/// reste annoncé 7 s aux clients qui ne lisent pas `durationCs`.
pub(crate) fn ceil_seconds_from_cs(duration_cs: i64) -> i64 {
    duration_cs.max(1).saturating_add(CS_PER_SEC - 1) / CS_PER_SEC
}

/// Durée du média en centièmes, si elle est connue et positive.
///
/// Les médias probés avant l'arrivée des cs n'ont qu'une durée en secondes :
/// elle sert alors de repli, exactement comme l'ancien calcul.
fn media_duration_cs(media: Option<&MediaAsset>) -> Option<i64> {
    media.and_then(|asset| {
        asset
            .duration_cs
            .filter(|duration| *duration > 0)
            .or_else(|| {
                asset
                    .duration_sec
                    .filter(|duration| *duration > 0)
                    .map(|duration| duration.saturating_mul(CS_PER_SEC))
            })
    })
}

/// Calcule les durées d'un job au moment de son dispatch.
///
/// Base : `job.duration_cs` s'il est positif, sinon `job.duration_sec * 100`,
/// sinon la durée du média (`duration_cs`, avec repli `duration_sec * 100`),
/// sinon la durée par défaut de la configuration. Le total est borné par
/// `guild.max_media_time * 100` (s'il est positif), puis l'offset exact (`cs`)
/// est appliqué pour obtenir la durée jouée. L'offset est borné à
/// `total_cs - 1` pour qu'il reste toujours au moins un centième à jouer.
pub(crate) fn dispatch_timing(
    job: &PlaybackJob,
    media: Option<&MediaAsset>,
    guild: Option<&Guild>,
    config: &PlaybackConfig,
) -> PlaybackTiming {
    // A live has no length: it plays for the safety guard, whatever its job
    // says, and the guild's media cap does not shorten it (only Stop, the
    // platform or the guard end it).
    let live = media.is_some_and(|asset| asset.kind == DomainMediaKind::Live);
    let mut total_cs = if live {
        i64::try_from(config.live_guard.seconds())
            .unwrap_or(i64::MAX)
            .saturating_mul(CS_PER_SEC)
    } else {
        job.duration_cs
            .filter(|duration| *duration > 0)
            .or_else(|| (job.duration_sec > 0).then(|| job.duration_sec.saturating_mul(CS_PER_SEC)))
            .or_else(|| media_duration_cs(media))
            .unwrap_or_else(|| {
                config
                    .default_duration_sec
                    .max(1)
                    .saturating_mul(CS_PER_SEC)
            })
    };
    if let Some(max_media_time) = guild
        .and_then(|guild| guild.max_media_time)
        .filter(|max| *max > 0 && !live)
    {
        total_cs = total_cs.min(max_media_time.saturating_mul(CS_PER_SEC));
    }
    let total_cs = total_cs.max(1);
    let raw_offset_cs = job
        .start_offset_cs
        .filter(|cs| *cs > 0)
        .unwrap_or_else(|| job.resume_offset_sec.max(0).saturating_mul(CS_PER_SEC));
    let start_offset_cs = raw_offset_cs.max(0).min(total_cs - 1);
    PlaybackTiming {
        total_cs,
        start_offset_cs,
        play_duration_cs: (total_cs - start_offset_cs).max(1),
    }
}

/// Durées d'un job déjà dispatché, reconstruites depuis les colonnes persistées.
///
/// Après dispatch, `duration_cs` contient la durée réellement jouée et
/// `start_offset_cs` l'offset cumulé dans le média (repli sur les colonnes en
/// secondes pour les jobs historiques) : ces deux valeurs suffisent à
/// reconstruire le payload `currentJob`. La durée jouée n'est pas re-soustraite
/// de l'offset, elle est déjà la durée restante.
pub(crate) fn persisted_timing(job: &PlaybackJob) -> PlaybackTiming {
    let play_duration_cs = job
        .duration_cs
        .filter(|duration| *duration > 0)
        .unwrap_or_else(|| job.duration_sec.max(1).saturating_mul(CS_PER_SEC));
    let start_offset_cs = job
        .start_offset_cs
        .filter(|cs| *cs > 0)
        .unwrap_or_else(|| job.resume_offset_sec.max(0).saturating_mul(CS_PER_SEC));
    PlaybackTiming {
        total_cs: play_duration_cs,
        start_offset_cs,
        play_duration_cs,
    }
}

/// Construit le payload `play` v2 (spec `docs/rust/protocol-v2.md` §6.2).
///
/// L'URL média est **canonique et non signée** ; le hub la remplace par une URL
/// signée par client avant émission (§8). `media.startOffsetSec` n'est émis
/// que pour un média seekable (audio/vidéo) avec un offset d'au moins une
/// seconde ; `startOffsetCs` et l'URL portent l'offset exact en centièmes.
///
/// A seekable asset that is not `READY` is still served by a progressive
/// source: the server starts a new window of that stream at the requested
/// position, so the URL carries `startCs` instead of `startOffsetSec`/`#t=`
/// (a second seek inside the window would replay from its beginning) and
/// `progressive_start_cs` tells the player not to seek again.
/// `display_scale_percent` rides every kind's payload: the overlay sizes a
/// picture, the picture of a video, and the artwork of a sound alike.
pub(crate) fn build_play_payload(
    job: &PlaybackJob,
    media: Option<&MediaAsset>,
    artwork: Option<&MediaAsset>,
    display_scale_percent: Option<i64>,
    timing: PlaybackTiming,
    config: &PlaybackConfig,
) -> PlayPayload {
    let media_payload = media.map(|asset| {
        let seekable = matches!(asset.kind, DomainMediaKind::Audio | DomainMediaKind::Video);
        // Le board audio/vidéo porte un offset en centièmes, prioritaire sur
        // les secondes entières du planificateur. Les jobs historiques gardent
        // leur payload en secondes inchangé.
        let offset_cs = if seekable {
            u64::try_from(timing.start_offset_cs)
                .ok()
                .filter(|cs| *cs > 0)
        } else {
            None
        };
        // Without a positive offset the URL carries none (`offset_sec` 0).
        let offset_sec = offset_cs.map_or(0.0, |cs| cs as f64 / 100.0);
        let legacy_offset_sec = timing.start_offset_cs / CS_PER_SEC;
        // A processing seekable asset is served by a progressive source: the
        // media itself starts at the requested position, so the URL advertises
        // that window instead of asking the player to seek inside it.
        let progressive_start_cs = if seekable && !asset.is_ready() {
            Some(offset_cs.unwrap_or(0))
        } else {
            None
        };
        MediaPayload {
            asset_id: asset.id.to_canonical(),
            url: canonical_media_url(config, asset, offset_sec, progressive_start_cs),
            mime: asset.mime.clone(),
            kind: protocol_media_kind(asset.kind),
            duration_sec: asset
                .duration_sec
                .and_then(|duration| u64::try_from(duration).ok())
                .filter(|duration| *duration > 0),
            is_vertical: asset.is_vertical,
            // Only a video picture is cropped: an image is shown as chosen
            // and a sound has no picture of its own.
            crop: asset
                .crop
                .filter(|_| asset.kind == DomainMediaKind::Video)
                .map(|crop| CropPayload {
                    top: crop.top,
                    right: crop.right,
                    bottom: crop.bottom,
                    left: crop.left,
                }),
            start_offset_sec: if seekable && legacy_offset_sec > 0 {
                u64::try_from(legacy_offset_sec).ok()
            } else {
                None
            },
            start_offset_cs: offset_cs,
            progressive_start_cs,
            artwork_asset_id: artwork
                .filter(|_| asset.kind == DomainMediaKind::Audio)
                .map(|picture| picture.id.to_canonical()),
            artwork_url: None,
            display_scale_percent,
        }
    });

    PlayPayload {
        job_id: job.id.to_canonical(),
        media: media_payload,
        text: TextPayload {
            value: job.text.clone().unwrap_or_default(),
            enabled: job.show_text,
        },
        author: AuthorPayload {
            name: job.author_name.clone().unwrap_or_default(),
            image: job.author_image.clone(),
            enabled: job.author_name.is_some(),
        },
        duration_sec: u64::try_from(ceil_seconds_from_cs(timing.play_duration_cs))
            .unwrap_or_default(),
        duration_cs: Some(u64::try_from(timing.play_duration_cs).unwrap_or_default()),
        ..Default::default()
    }
}

/// URL canonique du média, non signée.
///
/// A progressive window names its start position in the URL (`startCs`); the
/// server then serves a stream that already begins there, so no
/// `startOffsetSec` and no `#t=` fragment are added (they would seek a second
/// time inside the window).
fn canonical_media_url(
    config: &PlaybackConfig,
    asset: &MediaAsset,
    offset_sec: f64,
    progressive_start_cs: Option<u64>,
) -> String {
    let base = config.api_base_url.trim_end_matches('/');
    let asset_id = asset.id.to_canonical();
    if let Some(start_cs) = progressive_start_cs {
        return if start_cs > 0 {
            format!("{base}/overlay/media/{asset_id}?startCs={start_cs}")
        } else {
            format!("{base}/overlay/media/{asset_id}")
        };
    }
    if offset_sec > 0.0 {
        let offset = format_offset_seconds(offset_sec);
        format!("{base}/overlay/media/{asset_id}?startOffsetSec={offset}#t={offset}")
    } else {
        format!("{base}/overlay/media/{asset_id}")
    }
}

/// Conversion `MediaKind` domaine → protocole.
fn protocol_media_kind(kind: DomainMediaKind) -> ProtocolMediaKind {
    match kind {
        DomainMediaKind::Image => ProtocolMediaKind::Image,
        DomainMediaKind::Audio => ProtocolMediaKind::Audio,
        DomainMediaKind::Video => ProtocolMediaKind::Video,
        DomainMediaKind::Live => ProtocolMediaKind::Live,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use lc_domain::{GuildId, JobSource, JobStatus, MediaAssetId, MediaStatus, PlaybackJobId};
    use lc_protocol::{MediaPayload, PlayPayload};
    use serde_json::json;
    use time::UtcDateTime;

    use super::*;

    fn playback_job(duration_sec: i64, resume_offset_sec: i64) -> PlaybackJob {
        let now = UtcDateTime::now();
        PlaybackJob {
            id: PlaybackJobId::new_v4(),
            guild_id: GuildId::parse("123456789012345678").unwrap(),
            media_asset_id: None,
            text: Some("média de test".to_owned()),
            show_text: true,
            author_name: Some("Auteur".to_owned()),
            author_image: None,
            duration_sec,
            source: JobSource::Board,
            status: JobStatus::Pending,
            resume_offset_sec,
            start_offset_cs: None,
            duration_cs: None,
            last_playback_state_at: None,
            submission_date: now,
            execution_date: now,
            scheduled_at: now,
            started_at: None,
            finished_at: None,
        }
    }

    fn media_asset(kind: DomainMediaKind, duration_sec: Option<i64>) -> MediaAsset {
        let id = MediaAssetId::new_v4();
        let now = UtcDateTime::now();
        MediaAsset {
            id,
            source_hash: format!("hash-{}", id.to_canonical()),
            source_url: "https://example.test/media".to_owned(),
            source_title: None,
            kind,
            mime: "application/octet-stream".to_owned(),
            duration_sec,
            duration_cs: None,
            width: Some(1280),
            height: Some(720),
            is_vertical: false,
            crop: None,
            storage_path: format!("media/{}", id.to_canonical()),
            size_bytes: 1_024,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: now,
            expires_at: now + time::Duration::hours(1),
            created_at: now,
        }
    }

    fn guild_with_max(max_media_time: Option<i64>) -> Guild {
        Guild {
            id: GuildId::parse("123456789012345678").unwrap(),
            name: None,
            busy_until: None,
            default_media_time: None,
            max_media_time,
            display_media_full: false,
        }
    }

    fn playback_timing(
        total_cs: i64,
        start_offset_cs: i64,
        play_duration_cs: i64,
    ) -> PlaybackTiming {
        PlaybackTiming {
            total_cs,
            start_offset_cs,
            play_duration_cs,
        }
    }

    #[test]
    fn dispatch_timing_ignores_a_zero_media_duration() {
        let config = PlaybackConfig::default();
        let job = playback_job(0, 0);
        let zero_duration_video = media_asset(DomainMediaKind::Video, Some(0));
        assert_eq!(
            dispatch_timing(&job, Some(&zero_duration_video), None, &config),
            playback_timing(3_000, 0, 3_000),
            "sans durée de job ni de média, la durée par défaut s'applique"
        );
    }

    #[test]
    fn dispatch_timing_keeps_a_video_at_its_own_duration() {
        let config = PlaybackConfig::default();
        let short_video = media_asset(DomainMediaKind::Video, Some(1));
        assert_eq!(
            dispatch_timing(&playback_job(1, 0), Some(&short_video), None, &config),
            playback_timing(100, 0, 100),
            "un job d'une seconde joue une seconde"
        );
        let unset_job = playback_job(0, 0);
        let two_seconds = media_asset(DomainMediaKind::Video, Some(2));
        assert_eq!(
            dispatch_timing(&unset_job, Some(&two_seconds), None, &config),
            playback_timing(200, 0, 200),
            "sans durée de job, celle du média s'applique"
        );
    }

    #[test]
    fn dispatch_timing_uses_the_asset_centisecond_duration() {
        let config = PlaybackConfig::default();
        let mut asset = media_asset(DomainMediaKind::Video, Some(7));
        asset.duration_cs = Some(640);
        assert_eq!(
            dispatch_timing(&playback_job(0, 0), Some(&asset), None, &config),
            playback_timing(640, 0, 640),
            "6,4 s en cs priment sur l'arrondi en secondes"
        );
    }

    #[test]
    fn dispatch_timing_subtracts_the_centisecond_board_offset() {
        let config = PlaybackConfig::default();
        let mut job = playback_job(0, 2);
        job.duration_cs = Some(640);
        job.start_offset_cs = Some(250);
        let asset = media_asset(DomainMediaKind::Video, Some(7));
        assert_eq!(
            dispatch_timing(&job, Some(&asset), None, &config),
            playback_timing(640, 250, 390),
            "l'offset board exact en cs réduit la durée jouée"
        );
    }

    #[test]
    fn dispatch_timing_caps_a_centisecond_duration_at_the_guild_max() {
        let config = PlaybackConfig::default();
        let guild = guild_with_max(Some(5));
        assert_eq!(
            dispatch_timing(&playback_job(64, 0), None, Some(&guild), &config),
            playback_timing(500, 0, 500),
            "le plafond de guilde s'applique en cs"
        );
    }

    #[test]
    fn dispatch_timing_ignores_a_zero_duration_in_centiseconds() {
        let config = PlaybackConfig::default();
        let mut job = playback_job(7, 0);
        job.duration_cs = Some(0);
        assert_eq!(
            dispatch_timing(&job, None, None, &config).total_cs,
            700,
            "0 cs is no duration: the seconds take over"
        );
    }

    #[test]
    fn dispatch_timing_gives_a_live_its_guard_whatever_the_job_or_guild_says() {
        let config = PlaybackConfig::default();
        config.live_guard.set(3_600);
        let guild = guild_with_max(Some(5));
        let live = media_asset(DomainMediaKind::Live, None);
        let mut job = playback_job(30, 0);
        job.duration_cs = Some(3_000);
        assert_eq!(
            dispatch_timing(&job, Some(&live), Some(&guild), &config),
            playback_timing(360_000, 0, 360_000),
            "le garde-fou du direct remplace la durée du job et le plafond de guilde"
        );
        let video = media_asset(DomainMediaKind::Video, Some(60));
        assert_eq!(
            dispatch_timing(&playback_job(0, 0), Some(&video), Some(&guild), &config).total_cs,
            500,
            "une vidéo reste plafonnée par la guilde"
        );
    }

    #[test]
    fn dispatch_timing_ignores_a_non_positive_max_media_time() {
        let config = PlaybackConfig::default();
        let job = playback_job(30, 0);
        let uncapped = guild_with_max(Some(0));
        assert_eq!(
            dispatch_timing(&job, None, Some(&uncapped), &config),
            playback_timing(3_000, 0, 3_000)
        );
        let capped = guild_with_max(Some(10));
        assert_eq!(
            dispatch_timing(&job, None, Some(&capped), &config),
            playback_timing(1_000, 0, 1_000)
        );
    }

    #[test]
    fn dispatch_timing_uses_the_job_duration_in_centiseconds() {
        let config = PlaybackConfig::default();
        // Job explicite de 30 s sans durée exacte : 3 000 cs.
        assert_eq!(
            dispatch_timing(&playback_job(30, 0), None, None, &config),
            playback_timing(3_000, 0, 3_000)
        );
        // Job historique de 108 s : 10 800 cs.
        assert_eq!(
            dispatch_timing(&playback_job(108, 0), None, None, &config),
            playback_timing(10_800, 0, 10_800)
        );
        // Job déjà planifié en cs : la valeur exacte prime sur l'arrondi.
        let mut precise = playback_job(7, 0);
        precise.duration_cs = Some(640);
        assert_eq!(
            dispatch_timing(&precise, None, None, &config),
            playback_timing(640, 0, 640)
        );
    }

    #[test]
    fn dispatch_timing_applies_the_resume_offset_to_the_remaining_duration() {
        let config = PlaybackConfig::default();
        let resumed = playback_job(30, 10);
        assert_eq!(
            dispatch_timing(&resumed, None, None, &config),
            playback_timing(3_000, 1_000, 2_000),
            "la reprise conserve l'offset et ne rejoue pas le début"
        );

        let at_end = playback_job(30, 100);
        assert_eq!(
            dispatch_timing(&at_end, None, None, &config),
            playback_timing(3_000, 2_999, 1),
            "un offset au-delà de la fin laisse un centième jouable"
        );
    }

    #[test]
    fn persisted_timing_uses_the_persisted_centiseconds() {
        let mut job = playback_job(13, 2);
        job.duration_cs = Some(1_250);
        job.start_offset_cs = Some(250);
        assert_eq!(
            persisted_timing(&job),
            playback_timing(1_250, 250, 1_250),
            "la durée persistée est déjà la durée jouée, offset compris"
        );
    }

    #[test]
    fn persisted_timing_falls_back_to_the_legacy_seconds() {
        assert_eq!(
            persisted_timing(&playback_job(108, 12)),
            playback_timing(10_800, 1_200, 10_800),
            "un job historique reste interprété en secondes exactes"
        );
    }

    #[test]
    fn dispatch_timing_treats_zero_centisecond_columns_as_absent() {
        let config = PlaybackConfig::default();

        let mut job = playback_job(4, 0);
        job.duration_cs = Some(0);
        assert_eq!(
            dispatch_timing(&job, None, None, &config),
            playback_timing(400, 0, 400),
            "a zero job duration_cs falls back to duration_sec"
        );

        let mut asset = media_asset(DomainMediaKind::Video, Some(5));
        asset.duration_cs = Some(0);
        assert_eq!(
            dispatch_timing(&playback_job(0, 0), Some(&asset), None, &config),
            playback_timing(500, 0, 500),
            "a zero media duration_cs falls back to the media duration_sec"
        );

        let mut resumed = playback_job(10, 3);
        resumed.start_offset_cs = Some(0);
        assert_eq!(
            dispatch_timing(&resumed, None, None, &config),
            playback_timing(1_000, 300, 700),
            "a zero start_offset_cs falls back to resume_offset_sec"
        );
    }

    #[test]
    fn persisted_timing_treats_zero_centisecond_columns_as_absent() {
        let mut job = playback_job(4, 3);
        job.duration_cs = Some(0);
        job.start_offset_cs = Some(0);
        assert_eq!(
            persisted_timing(&job),
            playback_timing(400, 300, 400),
            "zero centisecond columns fall back to the legacy seconds"
        );
    }

    #[test]
    fn build_play_payload_keeps_a_sub_second_offset_out_of_the_legacy_field() {
        let config = PlaybackConfig::default();
        let asset = media_asset(DomainMediaKind::Video, Some(20));
        let payload = build_play_payload(
            &playback_job(20, 0),
            Some(&asset),
            None,
            None,
            playback_timing(2_000, 50, 1_950),
            &config,
        );
        let media = payload.media.expect("média présent");
        assert_eq!(media.start_offset_cs, Some(50));
        assert_eq!(
            media.start_offset_sec, None,
            "0,5 s has no whole second for the legacy field"
        );
        assert!(
            media.url.ends_with("?startOffsetSec=0.5#t=0.5"),
            "{}",
            media.url
        );
    }

    #[test]
    fn build_play_payload_leaves_the_url_bare_without_an_offset() {
        let config = PlaybackConfig::default();
        let asset = media_asset(DomainMediaKind::Video, Some(20));
        let payload = build_play_payload(
            &playback_job(20, 0),
            Some(&asset),
            None,
            None,
            playback_timing(2_000, 0, 2_000),
            &config,
        );
        let media = payload.media.expect("média présent");
        assert_eq!(media.start_offset_cs, None);
        assert_eq!(media.start_offset_sec, None);
        assert!(
            media
                .url
                .ends_with(&format!("/overlay/media/{}", asset.id.to_canonical())),
            "{}",
            media.url
        );
    }

    #[test]
    fn build_play_payload_pins_the_protocol_fields() {
        let config = PlaybackConfig::default();
        let job = playback_job(10, 0);
        let payload = build_play_payload(
            &job,
            None,
            None,
            None,
            playback_timing(1_000, 0, 1_000),
            &config,
        );
        assert_eq!(payload.job_id, job.id.to_canonical());
        assert_eq!(payload.media, None);
        assert_eq!(payload.text.value, "média de test");
        assert_eq!(payload.author.name, "Auteur");
        assert_eq!(payload.duration_sec, 10);
        assert_eq!(payload.duration_cs, Some(1_000));
    }

    #[test]
    fn build_play_payload_carries_the_crop_of_a_video_only() {
        let config = PlaybackConfig::default();
        let job = playback_job(10, 0);
        let crop = lc_domain::VideoCrop::new(3_406, 0, 3_406, 0);
        let payload_of = |kind| {
            let mut asset = media_asset(kind, Some(10));
            asset.crop = crop;
            build_play_payload(
                &job,
                Some(&asset),
                None,
                None,
                playback_timing(1_000, 0, 1_000),
                &config,
            )
            .media
            .unwrap()
        };
        assert_eq!(
            payload_of(DomainMediaKind::Video).crop,
            Some(CropPayload {
                top: 3_406,
                right: 0,
                bottom: 3_406,
                left: 0
            })
        );
        assert_eq!(payload_of(DomainMediaKind::Image).crop, None);
        assert_eq!(payload_of(DomainMediaKind::Audio).crop, None);
        // A video without borders carries no field at all.
        let plain = build_play_payload(
            &job,
            Some(&media_asset(DomainMediaKind::Video, Some(10))),
            None,
            None,
            playback_timing(1_000, 0, 1_000),
            &config,
        );
        let json = serde_json::to_value(plain.media.unwrap()).unwrap();
        assert!(json.get("crop").is_none(), "{json}");
    }

    #[test]
    fn build_play_payload_carries_the_centisecond_play_duration() {
        let config = PlaybackConfig::default();
        let mut job = playback_job(0, 2);
        job.duration_cs = Some(640);
        job.start_offset_cs = Some(250);
        let audio = media_asset(DomainMediaKind::Audio, Some(7));
        let payload = build_play_payload(
            &job,
            Some(&audio),
            None,
            None,
            playback_timing(640, 250, 390),
            &config,
        );
        assert_eq!(payload.duration_cs, Some(390));
        assert_eq!(payload.duration_sec, 4, "3,9 s s'arrondissent à 4 s");
        assert_eq!(payload.media.as_ref().unwrap().start_offset_cs, Some(250));
        assert_eq!(payload.media.as_ref().unwrap().start_offset_sec, Some(2));

        let serialized = serde_json::to_value(&payload).expect("payload sérialisé");
        assert_eq!(serialized["durationCs"], json!(390));
        assert_eq!(serialized["durationSec"], json!(4));

        // Un client d'avant les cs reçoit un payload sans `durationCs` : le
        // champ optionnel doit se désérialiser en `None`.
        let mut historical = serialized;
        historical
            .as_object_mut()
            .expect("objet JSON")
            .remove("durationCs");
        let decoded: PlayPayload =
            serde_json::from_value(historical).expect("payload historique décodé");
        assert_eq!(decoded.duration_cs, None);
    }

    #[test]
    fn build_play_payload_omits_a_non_positive_media_duration() {
        let config = PlaybackConfig::default();
        let job = playback_job(30, 0);
        let asset = media_asset(DomainMediaKind::Audio, Some(0));
        let payload = build_play_payload(
            &job,
            Some(&asset),
            None,
            None,
            playback_timing(3_000, 0, 3_000),
            &config,
        );
        let media = payload.media.expect("média présent");
        assert_eq!(media.duration_sec, None);
        assert_eq!(payload.duration_sec, 30);
        assert_eq!(payload.duration_cs, Some(3_000));
    }

    #[test]
    fn build_play_payload_prefers_the_centisecond_board_offset() {
        let config = PlaybackConfig::default();
        let mut job = playback_job(20, 12);
        job.start_offset_cs = Some(1_234);
        let asset = media_asset(DomainMediaKind::Video, Some(20));
        let payload = build_play_payload(
            &job,
            Some(&asset),
            None,
            None,
            playback_timing(2_000, 1_234, 766),
            &config,
        );
        let media = payload.media.expect("le média du job est relu");
        assert_eq!(media.start_offset_cs, Some(1_234));
        assert_eq!(
            media.start_offset_sec,
            Some(12),
            "le champ historique reste en secondes entières"
        );
        assert!(media.url.contains("startOffsetSec=12.34#t=12.34"));
    }

    #[test]
    fn build_play_payload_borne_l_offset_media_a_la_duree_restante() {
        let config = PlaybackConfig::default();
        // Offset brut au-delà de la fin (65 s sur un média de 6,01 s) : le
        // timing l'a déjà ramené à 600 cs, l'URL et `startOffsetCs` doivent
        // suivre cette borne et non l'offset brut du job.
        let mut job = playback_job(7, 65);
        job.start_offset_cs = Some(6_500);
        let asset = media_asset(DomainMediaKind::Video, Some(7));
        let payload = build_play_payload(
            &job,
            Some(&asset),
            None,
            None,
            playback_timing(601, 600, 1),
            &config,
        );
        let media = payload.media.expect("média présent");
        assert_eq!(payload.duration_cs, Some(1));
        assert_eq!(media.start_offset_cs, Some(600));
        assert_eq!(media.start_offset_sec, Some(6));
        assert!(
            media.url.contains("startOffsetSec=6#t=6"),
            "l'URL doit rester bornée : {}",
            media.url
        );
        // L'id du média est un UUID aléatoire : ne pas chercher « 65 » n'importe
        // où dans l'URL (un UUID peut en contenir), seulement dans les offsets.
        assert!(!media.url.contains("startOffsetSec=65"));
        assert!(!media.url.contains("#t=65"));
    }

    #[test]
    fn build_play_payload_emits_the_offset_only_for_seekable_media() {
        let config = PlaybackConfig::default();
        let mut job = playback_job(20, 5);
        job.start_offset_cs = Some(500);
        for (kind, expected) in [
            (DomainMediaKind::Audio, Some(5)),
            (DomainMediaKind::Image, None),
        ] {
            let asset = media_asset(kind, Some(20));
            let payload = build_play_payload(
                &job,
                Some(&asset),
                None,
                None,
                playback_timing(2_000, 500, 1_500),
                &config,
            );
            let media = payload.media.expect("média présent");
            assert_eq!(media.start_offset_sec, expected);
            assert_eq!(payload.duration_sec, 15);
        }
    }

    #[test]
    fn build_play_payload_marks_a_processing_media_as_progressive() {
        let config = PlaybackConfig::default();
        let mut asset = media_asset(DomainMediaKind::Video, Some(20));
        asset.status = MediaStatus::Processing;
        let payload = build_play_payload(
            &playback_job(20, 0),
            Some(&asset),
            None,
            None,
            playback_timing(2_000, 1_234, 766),
            &config,
        );
        let media = payload.media.expect("média présent");
        assert_eq!(media.progressive_start_cs, Some(1_234));
        assert!(media.url.contains("startCs=1234"), "{}", media.url);
        assert!(!media.url.contains("#t="), "{}", media.url);
        assert!(!media.url.contains("startOffsetSec"), "{}", media.url);
        // The offsets stay informational for clients that still read them.
        assert_eq!(media.start_offset_cs, Some(1_234));
        assert_eq!(media.start_offset_sec, Some(12));
    }

    #[test]
    fn build_play_payload_marks_a_processing_media_without_offset() {
        let config = PlaybackConfig::default();
        let mut asset = media_asset(DomainMediaKind::Video, Some(20));
        asset.status = MediaStatus::Processing;
        let payload = build_play_payload(
            &playback_job(20, 0),
            Some(&asset),
            None,
            None,
            playback_timing(2_000, 0, 2_000),
            &config,
        );
        let media = payload.media.expect("média présent");
        assert_eq!(media.progressive_start_cs, Some(0));
        assert!(!media.url.contains("startCs"), "{}", media.url);
        assert!(!media.url.contains("#t="), "{}", media.url);
        assert!(!media.url.contains("startOffsetSec"), "{}", media.url);
        assert!(
            media
                .url
                .ends_with(&format!("/overlay/media/{}", asset.id.to_canonical())),
            "{}",
            media.url
        );
    }

    #[test]
    fn build_play_payload_leaves_a_ready_media_unchanged() {
        let config = PlaybackConfig::default();
        let asset = media_asset(DomainMediaKind::Video, Some(20));
        let payload = build_play_payload(
            &playback_job(20, 0),
            Some(&asset),
            None,
            None,
            playback_timing(2_000, 1_234, 766),
            &config,
        );
        let media = payload.media.expect("média présent");
        assert_eq!(media.progressive_start_cs, None);
        assert!(
            media.url.contains("startOffsetSec=12.34#t=12.34"),
            "{}",
            media.url
        );
        assert!(!media.url.contains("startCs"), "{}", media.url);
    }

    /// The wire field is present (0 and a positive value) only for a
    /// progressive media, and a payload without it decodes to `None`.
    #[test]
    fn play_payload_marks_a_progressive_media() {
        let config = PlaybackConfig::default();
        let mut processing = media_asset(DomainMediaKind::Video, Some(20));
        processing.status = MediaStatus::Processing;

        for (offset_cs, expected) in [(0_i64, 0_u64), (1_234, 1_234)] {
            let payload = build_play_payload(
                &playback_job(20, 0),
                Some(&processing),
                None,
                None,
                playback_timing(2_000, offset_cs, 2_000 - offset_cs),
                &config,
            );
            let media = payload.media.expect("média présent");
            let json = serde_json::to_value(&media).expect("média sérialisé");
            assert_eq!(json["progressiveStartCs"], json!(expected));
            let decoded: MediaPayload =
                serde_json::from_value(json).expect("média progressif décodé");
            assert_eq!(decoded.progressive_start_cs, Some(expected));
        }

        let ready = media_asset(DomainMediaKind::Video, Some(20));
        let payload = build_play_payload(
            &playback_job(20, 0),
            Some(&ready),
            None,
            None,
            playback_timing(2_000, 1_234, 766),
            &config,
        );
        let media = payload.media.expect("média présent");
        let json = serde_json::to_value(&media).expect("média sérialisé");
        assert!(
            json.get("progressiveStartCs").is_none(),
            "un média READY ne porte pas le marqueur progressif : {json}"
        );
        let decoded: MediaPayload = serde_json::from_value(json).expect("média READY décodé");
        assert_eq!(decoded.progressive_start_cs, None);
    }
}
