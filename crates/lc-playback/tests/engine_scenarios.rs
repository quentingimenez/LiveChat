//! Scénarios d'intégration du moteur de lecture, sur base SQLite en mémoire.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use lc_domain::{datetime_to_ms, Clock, GuildId, JobStatus, MediaStatus};
use lc_playback::{
    PauseResult, PlaybackConfig, PlaybackEndedEvent, PlaybackStateEvent, PlaybackStateOutcome,
    SeekResult, SeekTarget,
};
use lc_protocol::{PlaybackEndedReason, PlaybackState, StopReason, StopRequestSource};
use time::Duration as TimeDuration;

use support::{
    harness, harness_with_config, sample_guild, sample_job, sample_media_asset, sample_media_job,
    NOW_MS,
};

#[tokio::test]
async fn tick_sans_job_ne_fait_rien() {
    let h = harness(1).await;
    let report = h.engine.tick().await.unwrap();
    assert_eq!(report.processed_guilds, 0);
    assert_eq!(report.active_guilds, 0);
    assert!(h.sink.calls().is_empty());
}

#[tokio::test]
async fn dispatch_texte_puis_watchdog_passe_au_suivant() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();

    let first = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&first).await.unwrap();

    let plays = h.sink.play_calls();
    assert_eq!(plays.len(), 1);
    assert_eq!(plays[0].job_id, first.id.to_canonical());
    assert_eq!(plays[0].text.value, "média de test");
    assert!(plays[0].text.enabled);
    assert_eq!(plays[0].author.name, "Auteur");
    assert!(plays[0].author.enabled);
    assert_eq!(plays[0].duration_sec, 5);
    assert!(plays[0].media.is_none());

    let stored = h.stored_job(first.id).await;
    assert_eq!(stored.status, JobStatus::Playing);

    let busy = h.db.guilds().get(&guild).await.unwrap().unwrap();
    let busy_until = busy.busy_until.unwrap();
    assert_eq!(datetime_to_ms(busy_until), NOW_MS + 5_250);

    let second = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&second).await.unwrap();
    assert_eq!(
        h.sink.play_calls().len(),
        1,
        "un seul job PLAYING par guilde"
    );
    assert_eq!(h.stored_job(second.id).await.status, JobStatus::Pending);

    // Watchdog : fin attendue + padding (5 250 ms) + grâce de libération (10 s).
    h.advance(5_000 + 250 + 10_000);
    let report = h.engine.tick().await.unwrap();
    assert_eq!(report.processed_guilds, 1);
    assert_eq!(h.stored_job(first.id).await.status, JobStatus::Done);
    assert_eq!(h.stored_job(second.id).await.status, JobStatus::Playing);
    assert_eq!(h.sink.play_calls().len(), 2);
}

#[tokio::test]
async fn media_processing_est_refuse_sans_autorisation() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let mut asset = sample_media_asset(h.clock.now());
    asset.status = MediaStatus::Processing;
    h.db.media_assets().insert(&asset).await.unwrap();

    let job = sample_media_job(guild, h.clock.now(), asset.id, 12);
    h.engine.enqueue(&job).await.unwrap();

    assert!(
        h.sink.play_calls().is_empty(),
        "un média PROCESSING ne doit pas être joué sans autorisation"
    );
    assert_eq!(h.stored_job(job.id).await.status, JobStatus::Failed);
}

#[tokio::test]
async fn media_processing_est_joue_quand_le_hub_l_autorise() {
    let config = PlaybackConfig::default().with_allow_processing_assets(true);
    let h = harness_with_config(1, config).await;
    let guild = h.guild_id.clone();
    let mut asset = sample_media_asset(h.clock.now());
    asset.status = MediaStatus::Processing;
    h.db.media_assets().insert(&asset).await.unwrap();

    let job = sample_media_job(guild, h.clock.now(), asset.id, 12);
    h.engine.enqueue(&job).await.unwrap();

    let plays = h.sink.play_calls();
    assert_eq!(plays.len(), 1, "le flux progressif doit émettre play");
    let media = plays[0].media.as_ref().expect("payload média attendu");
    assert_eq!(media.asset_id, asset.id.to_canonical());
    assert_eq!(media.mime, "video/mp4");
    assert_eq!(h.stored_job(job.id).await.status, JobStatus::Playing);
}

#[tokio::test]
async fn watchdog_ne_libere_pas_un_job_confirme_recemment() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let job = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&job).await.unwrap();
    assert_eq!(h.sink.play_calls().len(), 1);

    // Keep-alive de file locale 10 s après le dispatch.
    h.advance(10_000);
    let outcome = h
        .engine
        .handle_playback_state(PlaybackStateEvent::new(
            guild.clone(),
            Some(job.id),
            PlaybackState::Paused,
            Some(5_000),
        ))
        .await
        .unwrap();
    assert_eq!(outcome, PlaybackStateOutcome::Persisted);

    // 5,5 s plus tard le seuil du watchdog est dépassé, mais le dernier
    // checkpoint a moins de 15 s : le job n'est pas libéré.
    h.advance(5_500);
    let report = h.engine.tick().await.unwrap();
    assert_eq!(report.processed_guilds, 1);
    assert_eq!(h.stored_job(job.id).await.status, JobStatus::Playing);
    assert_eq!(h.sink.play_calls().len(), 1);
}

#[tokio::test]
async fn watchdog_libere_un_job_sans_keepalive_depuis_quinze_secondes() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();

    let job = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&job).await.unwrap();

    h.advance(10_000);
    h.engine
        .handle_playback_state(PlaybackStateEvent::new(
            guild.clone(),
            Some(job.id),
            PlaybackState::Paused,
            Some(5_000),
        ))
        .await
        .unwrap();
    h.advance(5_500);
    h.engine.tick().await.unwrap();
    assert_eq!(h.stored_job(job.id).await.status, JobStatus::Playing);

    // Dernier checkpoint vieux de plus de 15 s : le watchdog reprend la main.
    h.advance(10_000);
    h.engine.tick().await.unwrap();
    assert_eq!(h.stored_job(job.id).await.status, JobStatus::Done);
}

#[tokio::test]
async fn etat_de_lecture_apres_liberation_ne_rearme_pas_le_verrou() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();

    let stopped = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&stopped).await.unwrap();
    assert_eq!(h.sink.play_calls().len(), 1);

    // Arrêt utilisateur : le job est libéré et le verrou de guilde effacé.
    h.advance(1_000);
    h.engine
        .stop(&guild, Some(stopped.id), StopRequestSource::User)
        .await
        .unwrap();
    assert_eq!(h.stored_job(stopped.id).await.status, JobStatus::Done);
    assert!(
        h.db.guilds()
            .get(&guild)
            .await
            .unwrap()
            .unwrap()
            .busy_until
            .is_none(),
        "l'arrêt libère le verrou de guilde"
    );

    // Trame partie pendant la lecture et arrivée après l'arrêt : le média ne
    // joue plus, elle ne doit donc réarmer aucun verrou.
    let late = h
        .engine
        .handle_playback_state(PlaybackStateEvent::new(
            guild.clone(),
            Some(stopped.id),
            PlaybackState::Playing,
            Some(4_000),
        ))
        .await
        .unwrap();
    assert_eq!(late, PlaybackStateOutcome::Ignored);
    assert!(
        h.db.guilds()
            .get(&guild)
            .await
            .unwrap()
            .unwrap()
            .busy_until
            .is_none(),
        "un état de lecture arrivé après la libération ne réarme pas busy_until"
    );

    // Le média suivant démarre au tick suivant, pas à la fin théorique du
    // média stoppé (ici 4 s plus tard).
    let next = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&next).await.unwrap();
    assert_eq!(h.stored_job(next.id).await.status, JobStatus::Playing);
    assert_eq!(h.sink.play_calls().len(), 2);

    // Contrepartie : pour un job réellement en lecture, la trame arme le verrou
    // sur `max(restant, 5 s) + 250 ms`.
    let outcome = h
        .engine
        .handle_playback_state(PlaybackStateEvent::new(
            guild.clone(),
            Some(next.id),
            PlaybackState::Playing,
            Some(4_000),
        ))
        .await
        .unwrap();
    assert_eq!(outcome, PlaybackStateOutcome::Persisted);
    let busy =
        h.db.guilds()
            .get(&guild)
            .await
            .unwrap()
            .unwrap()
            .busy_until
            .unwrap();
    assert_eq!(datetime_to_ms(busy), datetime_to_ms(h.clock.now()) + 5_250);
}

#[tokio::test]
async fn ordre_de_soumission() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let now = h.clock.now();

    let low = sample_job(guild.clone(), now - TimeDuration::milliseconds(1));
    let mut high = sample_job(guild.clone(), now);
    high.duration_sec = 1;

    h.db.playback_jobs().create(&low).await.unwrap();
    h.db.playback_jobs().create(&high).await.unwrap();

    h.engine.tick().await.unwrap();
    let plays = h.sink.play_calls();
    assert_eq!(plays.len(), 1);
    assert_eq!(plays[0].job_id, low.id.to_canonical());

    h.engine
        .handle_playback_ended(PlaybackEndedEvent::new(
            guild.clone(),
            low.id,
            PlaybackEndedReason::Completed,
        ))
        .await
        .unwrap();

    let plays = h.sink.play_calls();
    assert_eq!(plays.len(), 2);
    assert_eq!(plays[1].job_id, high.id.to_canonical());
}

#[tokio::test]
async fn un_media_du_board_attend_la_fin_du_job_en_cours() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();

    let parent = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&parent).await.unwrap();
    assert_eq!(h.sink.play_calls().len(), 1);

    h.advance(5_000);

    // Média du board prioritaire dans l'ancien modèle : il ne coupe plus rien,
    // il attend son tour.
    let mut item = sample_job(guild.clone(), h.clock.now());
    item.duration_sec = 2;
    h.engine.enqueue(&item).await.unwrap();

    assert!(
        h.sink.stop_calls().is_empty(),
        "un média en file ne doit pas émettre de stop"
    );
    assert_eq!(h.sink.play_calls().len(), 1, "le job en cours continue");
    assert_eq!(h.stored_job(parent.id).await.status, JobStatus::Playing);

    h.engine
        .handle_playback_ended(PlaybackEndedEvent::new(
            guild.clone(),
            parent.id,
            PlaybackEndedReason::Completed,
        ))
        .await
        .unwrap();

    let plays = h.sink.play_calls();
    assert_eq!(plays.len(), 2);
    assert_eq!(plays[1].job_id, item.id.to_canonical());
    assert!(h.sink.stop_calls().is_empty());
}

#[tokio::test]
async fn stop_cible_puis_global() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();

    let first = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&first).await.unwrap();
    let second = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&second).await.unwrap();
    assert_eq!(h.sink.play_calls().len(), 1);

    let outcome = h
        .engine
        .stop(&guild, Some(first.id), StopRequestSource::User)
        .await
        .unwrap();
    assert_eq!(outcome.stopped.len(), 1);
    assert_eq!(outcome.payload.reason, StopReason::Manual);
    let first_id = first.id.to_canonical();
    assert_eq!(outcome.payload.job_id.as_deref(), Some(first_id.as_str()));
    assert_eq!(h.stored_job(first.id).await.status, JobStatus::Done);
    assert_eq!(h.sink.stop_calls().len(), 1);
    // Le job suivant démarre après la libération du verrou.
    assert_eq!(h.sink.play_calls().len(), 2);

    let outcome = h
        .engine
        .stop(&guild, None, StopRequestSource::Hotkey)
        .await
        .unwrap();
    let second_id = second.id.to_canonical();
    assert_eq!(outcome.payload.job_id.as_deref(), Some(second_id.as_str()));
    assert_eq!(h.stored_job(second.id).await.status, JobStatus::Done);
    assert_eq!(h.sink.stop_calls().len(), 2);
}

#[tokio::test]
async fn un_stop_en_retard_ne_touche_pas_au_media_suivant() {
    // Un overlay en retard d'un média demande l'arrêt de celui qu'il affiche
    // encore, alors que la guilde joue déjà le suivant.
    let h = harness(1).await;
    let guild = h.guild_id.clone();

    let first = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&first).await.unwrap();
    let second = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&second).await.unwrap();
    let third = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&third).await.unwrap();
    h.engine
        .stop(&guild, Some(first.id), StopRequestSource::User)
        .await
        .unwrap();
    assert_eq!(h.stored_job(second.id).await.status, JobStatus::Playing);
    assert_eq!(h.sink.play_calls().len(), 2);

    let late = h
        .engine
        .stop(&guild, Some(first.id), StopRequestSource::User)
        .await
        .unwrap();

    // Rien n'est arrêté : le deuxième joue toujours, le troisième attend.
    assert!(late.stopped.is_empty());
    assert_eq!(h.stored_job(second.id).await.status, JobStatus::Playing);
    assert_eq!(h.stored_job(third.id).await.status, JobStatus::Pending);
    assert_eq!(h.sink.play_calls().len(), 2);
    // Le `stop` diffusé nomme le média demandé : seuls les overlays qui
    // l'affichent encore le retirent.
    let first_id = first.id.to_canonical();
    assert_eq!(late.payload.job_id.as_deref(), Some(first_id.as_str()));
    let stops = h.sink.stop_calls();
    assert_eq!(stops.len(), 2);
    assert_eq!(stops[1].job_id.as_deref(), Some(first_id.as_str()));
}

#[tokio::test]
async fn un_stop_en_retard_garde_la_pause_du_media_suivant() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();

    let first = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&first).await.unwrap();
    let second = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&second).await.unwrap();
    h.engine
        .stop(&guild, Some(first.id), StopRequestSource::User)
        .await
        .unwrap();
    h.engine.pause(&guild, None, |_| {}).await.unwrap();
    let paused = h.engine.paused_state(&guild).await.expect("pause posée");
    assert_eq!(paused.job_id, Some(second.id));

    h.engine
        .stop(&guild, Some(first.id), StopRequestSource::User)
        .await
        .unwrap();

    assert_eq!(h.engine.paused_state(&guild).await, Some(paused));
    assert_eq!(h.stored_job(second.id).await.status, JobStatus::Playing);
}

#[tokio::test]
async fn stop_avec_raison_revoked() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let job = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&job).await.unwrap();

    let outcome = h
        .engine
        .stop_with_reason(&guild, Some(job.id), StopReason::Revoked)
        .await
        .unwrap();
    assert_eq!(outcome.payload.reason, StopReason::Revoked);
    assert_eq!(h.stored_job(job.id).await.status, JobStatus::Done);
}

#[tokio::test]
async fn busy_until_futur_bloque_puis_expire() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let now = h.clock.now();
    h.db.guilds()
        .set_busy_until(&guild, Some(now + TimeDuration::seconds(10)))
        .await
        .unwrap();

    let job = sample_job(guild.clone(), now);
    h.engine.enqueue(&job).await.unwrap();
    assert!(h.sink.play_calls().is_empty());
    assert_eq!(h.stored_job(job.id).await.status, JobStatus::Pending);

    h.advance(10_001);
    h.engine.tick().await.unwrap();
    assert_eq!(h.sink.play_calls().len(), 1);
    assert_eq!(h.stored_job(job.id).await.status, JobStatus::Playing);
}

#[tokio::test]
async fn aucun_overlay_connecte_fait_echouer_le_job() {
    let h = harness(0).await;
    let guild = h.guild_id.clone();
    let job = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&job).await.unwrap();
    assert_eq!(h.sink.play_calls().len(), 1);
    assert_eq!(h.stored_job(job.id).await.status, JobStatus::Failed);

    h.sink.set_recipients(1);
    let next = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&next).await.unwrap();
    assert_eq!(h.stored_job(next.id).await.status, JobStatus::Playing);
    assert_eq!(h.sink.play_calls().len(), 2);
}

#[tokio::test]
async fn purge_respecte_la_retention() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let now = h.clock.now();

    let old = sample_job(guild.clone(), now);
    h.db.playback_jobs().create(&old).await.unwrap();
    h.db.playback_jobs()
        .finish(old.id, JobStatus::Done, now - TimeDuration::hours(48))
        .await
        .unwrap();

    let recent = sample_job(guild.clone(), now);
    h.db.playback_jobs().create(&recent).await.unwrap();
    h.db.playback_jobs()
        .finish(recent.id, JobStatus::Done, now - TimeDuration::hours(1))
        .await
        .unwrap();

    let report = h.engine.purge(now).await.unwrap();
    assert_eq!(report.playback_jobs, 1);
    assert!(h.db.playback_jobs().get(old.id).await.unwrap().is_none());
    assert!(h.db.playback_jobs().get(recent.id).await.unwrap().is_some());
}

/// The retention purge deletes an iOS shortcut token nobody used within the
/// first-use delay, and nothing else: a younger token, a used one and a client
/// paired with a code all stay.
#[tokio::test]
async fn purge_deletes_ios_tokens_never_used_in_time() {
    use lc_domain::{IngestClient, IngestClientId, INGEST_CLIENT_FIRST_USE_EXPIRY_MS};

    let h = harness(1).await;
    let now = h.clock.now();
    let deadline = now - TimeDuration::milliseconds(INGEST_CLIENT_FIRST_USE_EXPIRY_MS);
    let client = |hash: &str, label: &str, created_at| IngestClient {
        id: IngestClientId::new_v4(),
        guild_id: h.guild_id.clone(),
        label: label.to_owned(),
        token_hash: hash.to_owned(),
        default_author_name: "Alice".to_owned(),
        default_author_image: None,
        created_by_discord_user_id: "member:1".to_owned(),
        last_seen_at: None,
        created_at,
        revoked_at: None,
    };
    let stale = client("stale", "Raccourci iOS - Alice - a1b2c3", deadline);
    let young = client(
        "young",
        "Raccourci iOS - Alice - d4e5f6",
        deadline + TimeDuration::milliseconds(1),
    );
    let used = client("used", "Raccourci iOS - Alice - 111111", deadline);
    let phone = client("phone", "Android - Pixel 8 - a1b2c3", deadline);
    let repo = h.db.ingest_clients();
    for entry in [&stale, &young, &used, &phone] {
        repo.create(entry).await.unwrap();
    }
    repo.touch_last_seen(used.id, deadline).await.unwrap();

    let report = h.engine.purge(now).await.unwrap();
    assert_eq!(report.unused_ingest_tokens, 1);
    assert!(repo.get(stale.id).await.unwrap().is_none());
    for kept in [&young, &used, &phone] {
        assert!(
            repo.get(kept.id).await.unwrap().is_some(),
            "{} must be kept",
            kept.label
        );
    }
}

#[tokio::test]
async fn current_job_reprend_la_position_et_est_throttle() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let asset = sample_media_asset(h.clock.now());
    h.db.media_assets().insert(&asset).await.unwrap();
    let job = sample_media_job(guild.clone(), h.clock.now(), asset.id, 20);
    h.engine.enqueue(&job).await.unwrap();

    h.advance(3_000);
    let outcome = h
        .engine
        .handle_playback_state(PlaybackStateEvent::new(
            guild.clone(),
            Some(job.id),
            PlaybackState::Playing,
            Some(17_000),
        ))
        .await
        .unwrap();
    assert_eq!(outcome, PlaybackStateOutcome::Persisted);

    let current = h.engine.current_job(&guild).await.unwrap().unwrap();
    assert_eq!(current.play.job_id, job.id.to_canonical());
    assert_eq!(current.started_at, NOW_MS);
    assert_eq!(current.remaining_ms, 17_000);
    assert_eq!(current.play.duration_sec, 20);

    let outcome = h
        .engine
        .handle_playback_state(PlaybackStateEvent::new(
            guild.clone(),
            Some(job.id),
            PlaybackState::Playing,
            Some(17_000),
        ))
        .await
        .unwrap();
    assert_eq!(outcome, PlaybackStateOutcome::Throttled);

    h.advance(1_000);
    let current = h.engine.current_job(&guild).await.unwrap().unwrap();
    assert_eq!(current.remaining_ms, 16_000);
}

#[tokio::test]
async fn job_texte_sans_duree_utilise_la_duree_par_defaut() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let mut job = sample_job(guild.clone(), h.clock.now());
    job.duration_sec = 0;
    h.engine.enqueue(&job).await.unwrap();

    let plays = h.sink.play_calls();
    assert_eq!(plays.len(), 1);
    assert_eq!(plays[0].duration_sec, 30);
    let busy = h.db.guilds().get(&guild).await.unwrap().unwrap();
    assert_eq!(datetime_to_ms(busy.busy_until.unwrap()), NOW_MS + 30_250);
}

#[tokio::test]
async fn watchdog_recupere_un_job_stale_apres_crash() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let now = h.clock.now();

    let mut job = sample_job(guild.clone(), now);
    job.status = JobStatus::Playing;
    job.started_at = Some(now - TimeDuration::seconds(60));
    job.execution_date = now - TimeDuration::seconds(60);
    job.scheduled_at = now - TimeDuration::seconds(60);
    h.db.playback_jobs().create(&job).await.unwrap();

    h.engine.tick().await.unwrap();
    assert_eq!(h.stored_job(job.id).await.status, JobStatus::Done);
}

#[tokio::test]
async fn max_media_time_borne_la_duree_et_le_verrou() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let now = h.clock.now();

    let mut guild_row = sample_guild(guild.clone());
    guild_row.max_media_time = Some(2);
    h.db.guilds().upsert(&guild_row).await.unwrap();

    let asset = sample_media_asset(now);
    h.db.media_assets().insert(&asset).await.unwrap();
    let job = sample_media_job(guild.clone(), now, asset.id, 10);
    h.engine.enqueue(&job).await.unwrap();

    let plays = h.sink.play_calls();
    assert_eq!(plays.len(), 1);
    assert_eq!(plays[0].duration_sec, 2);
    let busy = h.db.guilds().get(&guild).await.unwrap().unwrap();
    assert_eq!(datetime_to_ms(busy.busy_until.unwrap()), NOW_MS + 2_250);
}

/// An audio whose board item shows its picture on overlays carries it in the
/// `play`; unticking the box drops it.
#[tokio::test]
async fn un_audio_porte_l_image_de_son_element_du_board() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();

    let mut audio = sample_media_asset(h.clock.now());
    audio.kind = lc_domain::MediaKind::Audio;
    audio.mime = "audio/mpeg".to_owned();
    h.db.media_assets().insert(&audio).await.unwrap();
    let mut picture = sample_media_asset(h.clock.now());
    picture.kind = lc_domain::MediaKind::Image;
    picture.mime = "image/jpeg".to_owned();
    picture.duration_sec = None;
    h.db.media_assets().insert(&picture).await.unwrap();
    let item = lc_domain::MediaBoardItem {
        id: lc_domain::MediaBoardItemId::new_v4(),
        guild_id: guild.clone(),
        media_asset_id: audio.id,
        title: None,
        message: None,
        created_by_discord_user_id: None,
        created_by_name: None,
        created_at: h.clock.now(),
        artwork_asset_id: Some(picture.id),
        artwork_on_overlay: true,
        display_duration_sec: None,
        display_scale_percent: None,
        start_offset_cs: None,
    };
    h.db.media_board().create(&item).await.unwrap();

    let first = sample_media_job(guild.clone(), h.clock.now(), audio.id, 3);
    h.engine.enqueue(&first).await.unwrap();
    let media = h.sink.play_calls()[0].media.clone().unwrap();
    assert_eq!(media.artwork_asset_id, Some(picture.id.to_canonical()));

    h.engine
        .handle_playback_ended(PlaybackEndedEvent::new(
            guild.clone(),
            first.id,
            PlaybackEndedReason::Completed,
        ))
        .await
        .unwrap();
    h.db.media_board()
        .set_artwork_on_overlay(item.id, false)
        .await
        .unwrap();
    let second = sample_media_job(guild.clone(), h.clock.now(), audio.id, 3);
    h.engine.enqueue(&second).await.unwrap();
    let plays = h.sink.play_calls();
    assert_eq!(plays.len(), 2);
    assert_eq!(plays[1].media.as_ref().unwrap().artwork_asset_id, None);
}

/// An image's board item carries the scale chosen for it in the `play`; a
/// media played outside the board keeps its natural size.
#[tokio::test]
async fn une_image_porte_l_echelle_choisie_sur_le_board() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();

    let mut image = sample_media_asset(h.clock.now());
    image.kind = lc_domain::MediaKind::Image;
    image.mime = "image/png".to_owned();
    image.duration_sec = None;
    h.db.media_assets().insert(&image).await.unwrap();
    let item = lc_domain::MediaBoardItem {
        id: lc_domain::MediaBoardItemId::new_v4(),
        guild_id: guild.clone(),
        media_asset_id: image.id,
        title: None,
        message: None,
        created_by_discord_user_id: None,
        created_by_name: None,
        created_at: h.clock.now(),
        artwork_asset_id: None,
        artwork_on_overlay: false,
        display_duration_sec: None,
        display_scale_percent: Some(250),
        start_offset_cs: None,
    };
    h.db.media_board().create(&item).await.unwrap();

    let first = sample_media_job(guild.clone(), h.clock.now(), image.id, 5);
    h.engine.enqueue(&first).await.unwrap();
    assert_eq!(
        h.sink.play_calls()[0]
            .media
            .as_ref()
            .unwrap()
            .display_scale_percent,
        Some(250)
    );

    h.engine
        .handle_playback_ended(PlaybackEndedEvent::new(
            guild.clone(),
            first.id,
            PlaybackEndedReason::Completed,
        ))
        .await
        .unwrap();
    h.db.media_board()
        .set_display_scale(item.id, None)
        .await
        .unwrap();
    let second = sample_media_job(guild.clone(), h.clock.now(), image.id, 5);
    h.engine.enqueue(&second).await.unwrap();
    let plays = h.sink.play_calls();
    assert_eq!(plays.len(), 2);
    assert_eq!(plays[1].media.as_ref().unwrap().display_scale_percent, None);
}

/// A video's board item carries its scale too: the overlay sizes the picture
/// of a video like a still.
#[tokio::test]
async fn une_video_porte_l_echelle_choisie_sur_le_board() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();

    let mut video = sample_media_asset(h.clock.now());
    video.kind = lc_domain::MediaKind::Video;
    video.mime = "video/mp4".to_owned();
    video.duration_sec = Some(10);
    h.db.media_assets().insert(&video).await.unwrap();
    let item = lc_domain::MediaBoardItem {
        id: lc_domain::MediaBoardItemId::new_v4(),
        guild_id: guild.clone(),
        media_asset_id: video.id,
        title: None,
        message: None,
        created_by_discord_user_id: None,
        created_by_name: None,
        created_at: h.clock.now(),
        artwork_asset_id: None,
        artwork_on_overlay: false,
        display_duration_sec: None,
        display_scale_percent: Some(300),
        start_offset_cs: None,
    };
    h.db.media_board().create(&item).await.unwrap();

    let job = sample_media_job(guild, h.clock.now(), video.id, 10);
    h.engine.enqueue(&job).await.unwrap();
    assert_eq!(
        h.sink.play_calls()[0]
            .media
            .as_ref()
            .unwrap()
            .display_scale_percent,
        Some(300)
    );
}

/// A one-second clip (an animated GIF converted to MP4) triggered from the
/// board: the job carries the clip's own duration.
async fn dispatch_video(asset_duration_sec: i64, job_duration_sec: i64) -> (u64, Option<u64>, i64) {
    let h = harness(1).await;
    let mut asset = sample_media_asset(h.clock.now());
    asset.duration_sec = Some(asset_duration_sec);
    h.db.media_assets().insert(&asset).await.unwrap();
    let job = sample_media_job(
        h.guild_id.clone(),
        h.clock.now(),
        asset.id,
        job_duration_sec,
    );
    h.engine.enqueue(&job).await.unwrap();
    let plays = h.sink.play_calls();
    assert_eq!(plays.len(), 1);
    let media_duration = plays[0].media.as_ref().and_then(|media| media.duration_sec);
    (
        plays[0].duration_sec,
        media_duration,
        h.stored_job(job.id).await.duration_sec,
    )
}

#[tokio::test]
async fn a_very_short_video_keeps_its_own_duration() {
    // The play lasts exactly the clip's duration: no minimum display time is
    // added, so the overlay stops the playback when the clip ends.
    let (play, media, stored) = dispatch_video(1, 1).await;
    assert_eq!(play, 1);
    assert_eq!(media, Some(1));
    assert_eq!(stored, 1);
    // Unset job duration: the media duration applies as-is.
    assert_eq!(dispatch_video(2, 0).await.0, 2);
}

#[tokio::test]
async fn a_video_plays_for_the_duration_it_is_given() {
    // A video plays for its own duration, without any floor.
    assert_eq!(dispatch_video(3, 3).await.0, 3);
    assert_eq!(dispatch_video(12, 12).await.0, 12);
    // An explicit duration is kept: shorter on a long video, longer on a clip.
    assert_eq!(dispatch_video(12, 2).await.0, 2);
    assert_eq!(dispatch_video(1, 10).await.0, 10);
}

/// Un job à durée exacte (centièmes) publie cette durée et pose un verrou de
/// guilde calculé dessus : 250 cs = 2 500 ms, plus 250 ms de padding.
#[tokio::test]
async fn le_dispatch_en_centiemes_publie_et_verrouille_la_duree_exacte() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let mut job = sample_job(guild.clone(), h.clock.now());
    job.duration_cs = Some(250);
    h.engine.enqueue(&job).await.unwrap();

    let play = &h.sink.play_calls()[0];
    assert_eq!(play.duration_cs, Some(250));
    assert_eq!(play.duration_sec, 3, "2,5 s s'arrondissent à 3 s");

    let stored = h.stored_job(job.id).await;
    assert_eq!(stored.duration_cs, Some(250));
    assert_eq!(stored.duration_sec, 3);

    let busy = h.db.guilds().get(&guild).await.unwrap().unwrap();
    assert_eq!(
        datetime_to_ms(busy.busy_until.unwrap()),
        NOW_MS + 2_500 + 250,
        "busy_until doit couvrir la durée exacte plus le padding, pas 3 s"
    );
}

/// Le watchdog libère le job à sa durée exacte : 2 500 ms de lecture, 250 ms de
/// padding puis 10 s de grâce.
#[tokio::test]
async fn le_watchdog_libere_a_la_duree_exacte_en_centiemes() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let mut job = sample_job(guild.clone(), h.clock.now());
    job.duration_cs = Some(250);
    h.engine.enqueue(&job).await.unwrap();

    h.advance(2_500 + 250 + 10_000 - 1);
    assert_eq!(h.engine.tick().await.unwrap().processed_guilds, 1);
    assert_eq!(
        h.stored_job(job.id).await.status,
        JobStatus::Playing,
        "la grâce de libération court encore d'une milliseconde"
    );

    h.advance(1);
    assert_eq!(h.engine.tick().await.unwrap().processed_guilds, 1);
    assert_eq!(
        h.stored_job(job.id).await.status,
        JobStatus::Done,
        "le watchdog doit utiliser 2,5 s, pas l'arrondi de 3 s"
    );
}

/// Le seek et le temps restant utilisent aussi les centièmes : la fenêtre du
/// job fait 2 500 ms, pas 3 000 ms (il doit rester une seconde à jouer).
#[tokio::test]
async fn le_seek_et_le_restant_utilisent_les_centiemes() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let asset = sample_media_asset(h.clock.now());
    h.db.media_assets().insert(&asset).await.unwrap();
    let mut job = sample_media_job(guild.clone(), h.clock.now(), asset.id, 3);
    job.duration_cs = Some(250);
    h.engine.enqueue(&job).await.unwrap();

    h.advance(1_000);
    let current = h.engine.current_job(&guild).await.unwrap().unwrap();
    assert_eq!(current.remaining_ms, 1_500);

    let SeekResult::Seeked(seeked) = h
        .engine
        .seek(&guild, SeekTarget::DeltaSec(1.0), |_| {})
        .await
        .unwrap()
    else {
        panic!("le seek doit déplacer le job en cours");
    };
    assert_eq!(
        seeked.position_ms, 1_500,
        "la cible est bornée à 2 500 ms moins la seconde restante, pas 2 000 ms"
    );
    assert_eq!(seeked.remaining_ms, 1_000);
}

/// `requeue` remet un job en file comme neuf : la durée exacte déjà jouée et
/// ses offsets sont effacés, sinon un re-dispatch soustrairait deux fois
/// l'offset (3,9 s - 2,5 s au lieu des 7 s d'origine).
#[tokio::test]
async fn requeue_puis_dispatch_ne_soustrait_pas_deux_fois_l_offset() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let mut asset = sample_media_asset(h.clock.now());
    asset.duration_sec = Some(7);
    asset.duration_cs = Some(640);
    h.db.media_assets().insert(&asset).await.unwrap();
    let mut job = sample_media_job(guild.clone(), h.clock.now(), asset.id, 7);
    job.duration_cs = Some(390);
    job.start_offset_cs = Some(250);
    job.resume_offset_sec = 2;
    h.db.playback_jobs().create(&job).await.unwrap();
    assert!(h
        .db
        .playback_jobs()
        .requeue(job.id, h.clock.now())
        .await
        .unwrap());

    h.engine.notify(&guild).await.unwrap();
    let plays = h.sink.play_calls();
    assert_eq!(plays.len(), 1);
    assert_eq!(
        plays[0].duration_cs,
        Some(700),
        "le re-dispatch repart de la durée legacy (7 s), sans re-soustraire l'offset"
    );
    assert_eq!(plays[0].duration_sec, 7);
    assert!(plays[0].media.as_ref().unwrap().start_offset_cs.is_none());
    let stored = h.stored_job(job.id).await;
    assert_eq!(stored.duration_cs, Some(700));
    assert_eq!(stored.start_offset_cs, None);
}

#[tokio::test]
async fn the_guild_cap_still_bounds_a_video() {
    let h = harness(1).await;
    let mut guild = sample_guild(h.guild_id.clone());
    guild.max_media_time = Some(2);
    h.db.guilds().upsert(&guild).await.unwrap();
    let mut asset = sample_media_asset(h.clock.now());
    asset.duration_sec = Some(5);
    h.db.media_assets().insert(&asset).await.unwrap();
    let job = sample_media_job(h.guild_id.clone(), h.clock.now(), asset.id, 5);
    h.engine.enqueue(&job).await.unwrap();
    assert_eq!(h.sink.play_calls()[0].duration_sec, 2);
}

#[tokio::test]
async fn a_short_audio_or_image_is_not_extended() {
    for kind in [lc_domain::MediaKind::Audio, lc_domain::MediaKind::Image] {
        let h = harness(1).await;
        let mut asset = sample_media_asset(h.clock.now());
        asset.kind = kind;
        asset.duration_sec = Some(1);
        h.db.media_assets().insert(&asset).await.unwrap();
        let job = sample_media_job(h.guild_id.clone(), h.clock.now(), asset.id, 1);
        h.engine.enqueue(&job).await.unwrap();
        assert_eq!(h.sink.play_calls()[0].duration_sec, 1);
    }
}

/// Un `playback.ended` routé vers la session d'une autre guilde est refusé :
/// il ne termine pas le job et ne touche pas au verrou de la guilde qui le
/// possède.
#[tokio::test]
async fn playback_ended_from_another_guild_is_ignored() {
    let h = harness(2).await;
    let guild_a = h.guild_id.clone();
    let guild_b = GuildId::parse("223456789012345678").unwrap();
    h.db.guilds()
        .upsert(&sample_guild(guild_b.clone()))
        .await
        .unwrap();

    let first = sample_job(guild_a.clone(), h.clock.now());
    let second = sample_job(guild_a.clone(), h.clock.now());
    h.engine.enqueue(&first).await.unwrap();
    h.engine.enqueue(&second).await.unwrap();
    assert_eq!(h.stored_job(first.id).await.status, JobStatus::Playing);
    assert_eq!(h.stored_job(second.id).await.status, JobStatus::Pending);

    let other = sample_job(guild_b.clone(), h.clock.now());
    h.engine.enqueue(&other).await.unwrap();
    assert_eq!(h.stored_job(other.id).await.status, JobStatus::Playing);
    let busy_b =
        h.db.guilds()
            .get(&guild_b)
            .await
            .unwrap()
            .unwrap()
            .busy_until;

    // La fin du média de A arrive par la session de B (trame mal routée).
    let outcome = h
        .engine
        .handle_playback_ended(PlaybackEndedEvent::new(
            guild_b.clone(),
            first.id,
            PlaybackEndedReason::Completed,
        ))
        .await
        .unwrap();
    assert!(!outcome.released);

    // Le job de A reste en lecture, donc son média suivant reste en attente ;
    // le verrou de B ne bouge pas.
    assert_eq!(h.stored_job(first.id).await.status, JobStatus::Playing);
    assert_eq!(h.stored_job(second.id).await.status, JobStatus::Pending);
    assert_eq!(h.stored_job(other.id).await.status, JobStatus::Playing);
    assert_eq!(
        h.db.guilds()
            .get(&guild_b)
            .await
            .unwrap()
            .unwrap()
            .busy_until,
        busy_b
    );
}

/// Une erreur de rendu signalée par une guilde ne doit pas faire échouer le
/// média d'une autre guilde, ni libérer son verrou de lecture.
#[tokio::test]
async fn erreur_d_une_autre_guilde_n_echoue_pas_le_job() {
    let h = harness(2).await;
    let guild_a = h.guild_id.clone();
    let guild_b = GuildId::parse("223456789012345678").unwrap();
    h.db.guilds()
        .upsert(&sample_guild(guild_b.clone()))
        .await
        .unwrap();

    let job = sample_job(guild_a.clone(), h.clock.now());
    h.engine.enqueue(&job).await.unwrap();
    let busy_a =
        h.db.guilds()
            .get(&guild_a)
            .await
            .unwrap()
            .unwrap()
            .busy_until;

    let outcome = h.engine.handle_error(&guild_b, job.id).await.unwrap();
    assert!(!outcome.released);
    assert_eq!(h.stored_job(job.id).await.status, JobStatus::Playing);
    assert_eq!(
        h.db.guilds()
            .get(&guild_a)
            .await
            .unwrap()
            .unwrap()
            .busy_until,
        busy_a
    );
}

/// Une pause partagée fige le job PLAYING : le watchdog ne le libère plus et
/// le job suivant reste en attente.
#[tokio::test]
async fn pause_suspend_le_watchdog_et_le_dispatch() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();

    let first = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&first).await.unwrap();
    h.advance(2_000);

    let pause = h
        .engine
        .pause(&guild, None, |_| {})
        .await
        .unwrap()
        .paused()
        .unwrap();
    assert_eq!(pause.job_id, Some(first.id));
    assert_eq!(pause.remaining_ms, 3_000);
    assert_eq!(h.stored_job(first.id).await.status, JobStatus::Playing);

    // Sans pause, le watchdog aurait libéré le job après 5,25 s + 10 s.
    h.advance(60_000);
    h.engine.tick().await.unwrap();
    assert_eq!(h.stored_job(first.id).await.status, JobStatus::Playing);
    assert!(h.sink.stop_calls().is_empty());

    let second = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&second).await.unwrap();
    assert_eq!(h.stored_job(second.id).await.status, JobStatus::Pending);
    assert_eq!(h.sink.play_calls().len(), 1);
}

/// La reprise exclut le temps passé en pause du temps restant : un overlay qui
/// rejoint après la reprise ne doit pas recevoir un remaining amputé.
#[tokio::test]
async fn la_reprise_exclut_le_temps_de_pause_du_temps_restant() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();

    let job = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&job).await.unwrap();
    h.advance(2_000);
    let pause = h
        .engine
        .pause(&guild, None, |_| {})
        .await
        .unwrap()
        .paused()
        .unwrap();
    assert_eq!(pause.remaining_ms, 3_000);

    h.advance(10_000);
    let resumed = h.engine.resume(&guild, |_| {}).await.unwrap().unwrap();
    assert_eq!(resumed.remaining_ms, 3_000);

    let stored = h.stored_job(job.id).await;
    assert_eq!(
        stored.started_at.map(datetime_to_ms),
        Some(NOW_MS + 10_000),
        "started_at doit être décalé du temps de pause"
    );
    let current = h.engine.current_job(&guild).await.unwrap().unwrap();
    assert_eq!(current.remaining_ms, 3_000);
}

/// Un arrêt libère le job et efface la pause : la file repart normalement.
#[tokio::test]
async fn un_arret_efface_la_pause() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();

    let first = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&first).await.unwrap();
    h.advance(1_000);
    h.engine.pause(&guild, None, |_| {}).await.unwrap();

    h.engine
        .stop(&guild, None, StopRequestSource::User)
        .await
        .unwrap();
    assert!(h.engine.paused_state(&guild).await.is_none());

    let second = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&second).await.unwrap();
    assert_eq!(h.stored_job(second.id).await.status, JobStatus::Playing);
}

/// Sans job en cours, la pause et la reprise sont sans effet.
#[tokio::test]
async fn pause_et_reprise_sans_job_sont_sans_effet() {
    let h = harness(1).await;
    assert_eq!(
        h.engine.pause(&h.guild_id, None, |_| {}).await.unwrap(),
        PauseResult::NoJob
    );
    assert!(h
        .engine
        .resume(&h.guild_id, |_| {})
        .await
        .unwrap()
        .is_none());
}

/// Un seek partagé déplace l'ancre du job PLAYING : la position absolue et le
/// restant suivent, et le watchdog est repoussé avec eux.
#[tokio::test]
async fn seek_avance_et_recule_sur_la_fenetre_du_job() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let asset = sample_media_asset(h.clock.now());
    h.db.media_assets().insert(&asset).await.unwrap();
    let job = sample_media_job(guild.clone(), h.clock.now(), asset.id, 12);
    h.engine.enqueue(&job).await.unwrap();
    h.advance(2_000);

    let SeekResult::Seeked(forward) = h
        .engine
        .seek(&guild, SeekTarget::DeltaSec(10.0), |_| {})
        .await
        .unwrap()
    else {
        panic!("le seek doit déplacer le job en cours");
    };
    assert_eq!(forward.job_id, job.id);
    assert_eq!(forward.position_ms, 11_000);
    assert_eq!(forward.remaining_ms, 1_000);
    assert!(!forward.paused);

    let SeekResult::Seeked(back) = h
        .engine
        .seek(&guild, SeekTarget::DeltaSec(-5.0), |_| {})
        .await
        .unwrap()
    else {
        panic!("le seek doit déplacer le job en cours");
    };
    assert_eq!(back.position_ms, 6_000);
    assert_eq!(back.remaining_ms, 6_000);
    assert_eq!(
        h.stored_job(job.id).await.started_at.map(datetime_to_ms),
        Some(NOW_MS - 4_000),
        "l'ancre du job doit être déplacée de la même quantité"
    );
    let current = h.engine.current_job(&guild).await.unwrap().unwrap();
    assert_eq!(current.remaining_ms, 6_000);
}

/// Les bornes sont celles du job, pas du média : ratio 1 vise la dernière
/// seconde jouable et un ratio hors [0, 1] est refusé.
#[tokio::test]
async fn seek_borne_la_cible_et_refuse_les_ratios_invalides() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let asset = sample_media_asset(h.clock.now());
    h.db.media_assets().insert(&asset).await.unwrap();
    let job = sample_media_job(guild.clone(), h.clock.now(), asset.id, 12);
    h.engine.enqueue(&job).await.unwrap();

    let SeekResult::Seeked(start) = h
        .engine
        .seek(&guild, SeekTarget::Ratio(0.0), |_| {})
        .await
        .unwrap()
    else {
        panic!("le seek doit déplacer le job en cours");
    };
    assert_eq!((start.position_ms, start.remaining_ms), (0, 12_000));

    let SeekResult::Seeked(end) = h
        .engine
        .seek(&guild, SeekTarget::Ratio(1.0), |_| {})
        .await
        .unwrap()
    else {
        panic!("le seek doit déplacer le job en cours");
    };
    assert_eq!((end.position_ms, end.remaining_ms), (11_000, 1_000));

    assert_eq!(
        h.engine
            .seek(&guild, SeekTarget::Ratio(f64::NAN), |_| {})
            .await
            .unwrap(),
        SeekResult::InvalidTarget
    );
    assert_eq!(
        h.engine
            .seek(&guild, SeekTarget::Ratio(1.5), |_| {})
            .await
            .unwrap(),
        SeekResult::InvalidTarget
    );
    assert_eq!(
        h.engine
            .seek(&guild, SeekTarget::DeltaSec(f64::INFINITY), |_| {})
            .await
            .unwrap(),
        SeekResult::InvalidTarget
    );
}

/// Seek pendant une pause : le restant gelé est déplacé, puis la reprise décale
/// l'ancre du temps de pause restant sans perdre le seek.
#[tokio::test]
async fn seek_pendant_la_pause_deplace_le_restant_gele() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let asset = sample_media_asset(h.clock.now());
    h.db.media_assets().insert(&asset).await.unwrap();
    let job = sample_media_job(guild.clone(), h.clock.now(), asset.id, 20);
    h.engine.enqueue(&job).await.unwrap();
    h.advance(5_000);
    let pause = h
        .engine
        .pause(&guild, None, |_| {})
        .await
        .unwrap()
        .paused()
        .unwrap();
    assert_eq!(pause.remaining_ms, 15_000);

    let SeekResult::Seeked(seek) = h
        .engine
        .seek(&guild, SeekTarget::DeltaSec(-2.0), |_| {})
        .await
        .unwrap()
    else {
        panic!("le seek doit déplacer le job en cours");
    };
    assert_eq!((seek.position_ms, seek.remaining_ms), (3_000, 17_000));
    assert!(seek.paused);
    let paused = h.engine.paused_state(&guild).await.unwrap();
    assert_eq!(paused.remaining_ms, 17_000);

    h.advance(10_000);
    let resumed = h.engine.resume(&guild, |_| {}).await.unwrap().unwrap();
    assert_eq!(resumed.remaining_ms, 17_000);
    let current = h.engine.current_job(&guild).await.unwrap().unwrap();
    assert_eq!(current.remaining_ms, 17_000);
}

/// Aucun job, média non audio/vidéo ou cible invalide ne déplacent quoi que ce
/// soit.
#[tokio::test]
async fn seek_sans_job_ou_sur_un_media_non_deplacable_est_refuse() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    assert_eq!(
        h.engine
            .seek(&guild, SeekTarget::DeltaSec(5.0), |_| {})
            .await
            .unwrap(),
        SeekResult::NoJob
    );

    let text = sample_job(guild.clone(), h.clock.now());
    h.engine.enqueue(&text).await.unwrap();
    assert_eq!(
        h.engine
            .seek(&guild, SeekTarget::DeltaSec(5.0), |_| {})
            .await
            .unwrap(),
        SeekResult::NotSeekable
    );

    let mut image = sample_media_asset(h.clock.now());
    image.kind = lc_domain::MediaKind::Image;
    h.db.media_assets().insert(&image).await.unwrap();
    let image_job = sample_media_job(guild.clone(), h.clock.now(), image.id, 5);
    h.engine
        .stop(&guild, None, StopRequestSource::User)
        .await
        .unwrap();
    h.engine.enqueue(&image_job).await.unwrap();
    assert_eq!(
        h.engine
            .seek(&guild, SeekTarget::DeltaSec(5.0), |_| {})
            .await
            .unwrap(),
        SeekResult::NotSeekable
    );
}

/// Live asset: no file, no length.
fn live_asset(now: time::UtcDateTime) -> lc_domain::MediaAsset {
    let mut live = sample_media_asset(now);
    live.kind = lc_domain::MediaKind::Live;
    live.duration_sec = None;
    live.duration_cs = None;
    live.storage_path = String::new();
    live.size_bytes = 0;
    live
}

/// Job playing a live (its own duration means nothing: the guard decides).
fn live_job(
    guild: GuildId,
    now: time::UtcDateTime,
    asset: lc_domain::MediaAssetId,
) -> lc_domain::PlaybackJob {
    sample_media_job(guild, now, asset, 5)
}

/// A live plays for its safety guard, whatever the guild's media cap, from
/// its start (no offset).
#[tokio::test]
async fn a_live_plays_for_its_guard_whatever_the_guild_cap() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let now = h.clock.now();
    let mut guild_row = sample_guild(guild.clone());
    guild_row.max_media_time = Some(2);
    h.db.guilds().upsert(&guild_row).await.unwrap();
    let live = live_asset(now);
    h.db.media_assets().insert(&live).await.unwrap();

    h.engine.config().live_guard.set(43_200);
    let job = live_job(guild.clone(), now, live.id);
    h.engine.enqueue(&job).await.unwrap();

    let plays = h.sink.play_calls();
    assert_eq!(plays.len(), 1);
    assert_eq!(plays[0].duration_cs, Some(4_320_000));
    let media = plays[0].media.as_ref().unwrap();
    assert_eq!(media.kind, lc_protocol::MediaKind::Live);
    assert_eq!(media.start_offset_cs, None);
    assert_eq!(media.start_offset_sec, None);
}

/// Past its guard, a live is cut even while overlays still confirm it, and
/// every overlay is told why.
#[tokio::test]
async fn the_guard_cuts_a_live_despite_keep_alives() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let now = h.clock.now();
    let live = live_asset(now);
    h.db.media_assets().insert(&live).await.unwrap();
    h.engine.config().live_guard.set(60);
    let job = live_job(guild.clone(), now, live.id);
    h.engine.enqueue(&job).await.unwrap();

    // Still within the guard: the keep-alives hold it.
    h.advance(50_000);
    h.engine
        .handle_playback_state(PlaybackStateEvent::new(
            guild.clone(),
            Some(job.id),
            PlaybackState::Playing,
            Some(10_000),
        ))
        .await
        .unwrap();
    h.engine.tick().await.unwrap();
    assert_eq!(h.stored_job(job.id).await.status, JobStatus::Playing);
    assert!(h.sink.stop_calls().is_empty());

    // Past the guard (60 s + padding + grace), with a fresh keep-alive.
    h.advance(20_500);
    h.engine
        .handle_playback_state(PlaybackStateEvent::new(
            guild.clone(),
            Some(job.id),
            PlaybackState::Playing,
            Some(10_000),
        ))
        .await
        .unwrap();
    h.engine.tick().await.unwrap();
    assert_eq!(h.stored_job(job.id).await.status, JobStatus::Done);
    let stops = h.sink.stop_calls();
    assert_eq!(stops.len(), 1, "{stops:?}");
    assert_eq!(stops[0].reason, StopReason::LiveLimit);
    assert_eq!(stops[0].job_id, Some(job.id.to_canonical()));
}

/// A video past its length keeps the keep-alive suspension and is released
/// without a `stop` (unchanged behaviour).
#[tokio::test]
async fn a_video_past_its_length_is_released_silently() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let asset = sample_media_asset(h.clock.now());
    h.db.media_assets().insert(&asset).await.unwrap();
    let job = sample_media_job(guild.clone(), h.clock.now(), asset.id, 5);
    h.engine.enqueue(&job).await.unwrap();
    h.advance(30_000);
    h.engine.tick().await.unwrap();
    assert_eq!(h.stored_job(job.id).await.status, JobStatus::Done);
    assert!(h.sink.stop_calls().is_empty());
}

/// A live can be neither paused nor moved.
#[tokio::test]
async fn a_live_refuses_pause_and_seek() {
    let h = harness(1).await;
    let guild = h.guild_id.clone();
    let live = live_asset(h.clock.now());
    h.db.media_assets().insert(&live).await.unwrap();
    let job = live_job(guild.clone(), h.clock.now(), live.id);
    h.engine.enqueue(&job).await.unwrap();

    assert_eq!(
        h.engine.pause(&guild, None, |_| {}).await.unwrap(),
        PauseResult::NotPausable
    );
    assert!(h.engine.paused_state(&guild).await.is_none());
    assert_eq!(
        h.engine
            .seek(&guild, SeekTarget::DeltaSec(5.0), |_| {})
            .await
            .unwrap(),
        SeekResult::NotSeekable
    );
}

/// Sink qui retient le moteur dans `on_play` (verrou tenu) jusqu'à l'ouverture.
#[derive(Clone)]
struct GatedSink {
    /// Guilde dont le `play` est retenu.
    held: GuildId,
    entered: std::sync::Arc<tokio::sync::Semaphore>,
    gate: std::sync::Arc<tokio::sync::Semaphore>,
    /// `play` of the other guilds, `stop` and `resume` sent, in order.
    sent: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl lc_playback::PlaybackSink for GatedSink {
    async fn on_play(&self, guild_id: &GuildId, _payload: lc_protocol::PlayPayload) -> usize {
        if *guild_id == self.held {
            self.entered.add_permits(1);
            self.gate.acquire().await.unwrap().forget();
        } else {
            self.sent.lock().unwrap().push("play");
        }
        1
    }

    async fn on_stop(&self, _guild_id: &GuildId, _payload: lc_protocol::StopPayload) {
        // Long enough for another call to slip in, if the engine lets it.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        self.sent.lock().unwrap().push("stop");
    }

    async fn on_pause(&self, _guild_id: &GuildId, payload: lc_protocol::PausePayload) {
        assert!(!payload.paused);
        self.sent.lock().unwrap().push("resume");
    }
}

/// Demande une pause pendant que le moteur est retenu par une autre guilde.
/// Une seconde passe avant qu'il se libère ; `finish` y termine le job visé.
async fn pause_while_busy(
    finish: bool,
) -> (
    lc_playback::PlaybackEngine<GatedSink, support::SharedClock>,
    GuildId,
    lc_domain::PlaybackJob,
    PauseResult,
) {
    let busy = BusyEngine::new().await;
    let request = async {
        busy.sink.entered.acquire().await.unwrap().forget();
        let pause = busy.engine.pause(&busy.guild, None, |_| {});
        tokio::pin!(pause);
        let wait = std::time::Duration::from_millis(300);
        assert!(
            tokio::time::timeout(wait, pause.as_mut()).await.is_err(),
            "la pause doit attendre le moteur"
        );
        if finish {
            let jobs = busy.db.playback_jobs();
            jobs.finish(busy.target.id, JobStatus::Done, busy.clock.now())
                .await
                .unwrap();
        }
        busy.clock.advance(TimeDuration::seconds(1));
        busy.sink.gate.add_permits(1);
        pause.await.unwrap()
    };
    let (enqueued, result) = tokio::join!(busy.engine.enqueue(&busy.blocker), request);
    enqueued.unwrap();
    (busy.engine, busy.guild, busy.target, result)
}

/// Une pause demandée pendant que le moteur est occupé porte sur ce qui joue
/// quand elle est posée : un job fini entre-temps n'est pas mis en pause.
#[tokio::test]
async fn une_pause_en_attente_ne_fige_pas_un_job_fini() {
    let (engine, guild, _, result) = pause_while_busy(true).await;
    assert_eq!(result, PauseResult::NoJob);
    assert!(engine.paused_state(&guild).await.is_none());
}

/// Le temps passé à attendre le moteur compte comme du temps joué : la pause
/// est datée de l'instant où elle est posée.
#[tokio::test]
async fn une_pause_en_attente_est_datee_de_sa_pose() {
    let (_, _, target, result) = pause_while_busy(false).await;
    let PauseResult::Paused(pause) = result else {
        panic!("la pause devait être posée : {result:?}");
    };
    assert_eq!(pause.job_id, Some(target.id));
    assert_eq!(pause.paused_at, support::date(NOW_MS + 1_000));
    assert_eq!(pause.remaining_ms, 4_000);
}

/// Sends of the engine, in order: `play <job>`, `resume <job>`, `stop`.
fn sends(h: &support::Harness) -> Vec<String> {
    h.sink
        .calls()
        .into_iter()
        .map(|call| match call {
            support::SinkCall::Play { payload, .. } => format!("play {}", payload.job_id),
            support::SinkCall::Stop { .. } => "stop".to_owned(),
            support::SinkCall::Pause { guild, payload } => {
                assert_eq!(guild, h.guild_id.as_str());
                assert!(!payload.paused);
                assert_eq!(payload.remaining_ms, None);
                format!("resume {}", payload.job_id.unwrap_or_default())
            }
        })
        .collect()
}

/// First job playing and paused, second job waiting behind it.
async fn paused_job_and_next(
    h: &support::Harness,
) -> (lc_domain::PlaybackJob, lc_domain::PlaybackJob) {
    let first = sample_job(h.guild_id.clone(), h.clock.now());
    let second = sample_job(h.guild_id.clone(), h.clock.now());
    h.engine.enqueue(&first).await.unwrap();
    h.engine.enqueue(&second).await.unwrap();
    h.engine.pause(&h.guild_id, None, |_| {}).await.unwrap();
    (first, second)
}

fn play_resume_play(
    first: &lc_domain::PlaybackJob,
    second: &lc_domain::PlaybackJob,
) -> Vec<String> {
    vec![
        format!("play {}", first.id.to_canonical()),
        format!("resume {}", first.id.to_canonical()),
        format!("play {}", second.id.to_canonical()),
    ]
}

/// Every other overlay still holds the pause of a job one overlay ended: the
/// resume is sent once, before the next job.
#[tokio::test]
async fn the_end_of_a_paused_job_resumes_the_overlays() {
    let h = harness(2).await;
    let (first, second) = paused_job_and_next(&h).await;
    h.engine
        .handle_playback_ended(PlaybackEndedEvent::new(
            h.guild_id.clone(),
            first.id,
            PlaybackEndedReason::Completed,
        ))
        .await
        .unwrap();
    h.engine.tick().await.unwrap();
    assert_eq!(sends(&h), play_resume_play(&first, &second));
    assert!(h.engine.paused_state(&h.guild_id).await.is_none());
}

#[tokio::test]
async fn the_failure_of_a_paused_job_resumes_the_overlays() {
    let h = harness(2).await;
    let (first, second) = paused_job_and_next(&h).await;
    h.engine.handle_error(&h.guild_id, first.id).await.unwrap();
    assert_eq!(sends(&h), play_resume_play(&first, &second));
    assert!(h.engine.paused_state(&h.guild_id).await.is_none());
}

/// The job left `PLAYING` without the engine: the next tick notices it.
#[tokio::test]
async fn a_paused_job_found_finished_resumes_the_overlays() {
    let h = harness(2).await;
    let (first, second) = paused_job_and_next(&h).await;
    h.db.playback_jobs()
        .finish(first.id, JobStatus::Done, h.clock.now())
        .await
        .unwrap();
    h.advance(60_000);
    h.engine.tick().await.unwrap();
    assert_eq!(sends(&h), play_resume_play(&first, &second));
}

/// Another job failing, or a job ending outside a pause, resumes nothing.
#[tokio::test]
async fn only_the_end_of_the_paused_job_resumes_the_overlays() {
    let h = harness(2).await;
    let (first, second) = paused_job_and_next(&h).await;
    h.engine.handle_error(&h.guild_id, second.id).await.unwrap();
    let paused = h.engine.paused_state(&h.guild_id).await.unwrap();
    assert_eq!(paused.job_id, Some(first.id));
    h.engine.resume(&h.guild_id, |_| {}).await.unwrap();
    h.engine
        .handle_playback_ended(PlaybackEndedEvent::new(
            h.guild_id.clone(),
            first.id,
            PlaybackEndedReason::Completed,
        ))
        .await
        .unwrap();
    assert_eq!(sends(&h), vec![format!("play {}", first.id.to_canonical())]);
}

/// The `stop` already tells the overlays: no resume on top of it.
#[tokio::test]
async fn stopping_a_paused_job_sends_only_the_stop() {
    let h = harness(2).await;
    let first = sample_job(h.guild_id.clone(), h.clock.now());
    h.engine.enqueue(&first).await.unwrap();
    h.engine.pause(&h.guild_id, None, |_| {}).await.unwrap();
    h.engine
        .stop(&h.guild_id, None, StopRequestSource::User)
        .await
        .unwrap();
    h.engine.tick().await.unwrap();
    assert_eq!(
        sends(&h),
        vec![
            format!("play {}", first.id.to_canonical()),
            "stop".to_owned()
        ]
    );
}

/// `true` while another call holds the engine.
fn engine_is_held(h: &support::Harness) -> bool {
    let read = std::pin::pin!(h.engine.paused_state(&h.guild_id));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    std::future::Future::poll(read, &mut context).is_pending()
}

/// Every frame that carries the pause leaves before the engine does anything
/// else. Otherwise the job could end in between, and its resume overtake the
/// `pause` or the `seek`: the overlays would freeze again, for good.
#[tokio::test]
async fn pause_and_resume_are_sent_while_the_engine_is_held() {
    let h = harness(2).await;
    let (job, _) = paused_job_alone(&h).await;
    h.engine.resume(&h.guild_id, |_| {}).await.unwrap();
    let mut sent = Vec::new();

    let first = h.engine.pause(&h.guild_id, None, |pause| {
        assert_eq!(pause.job_id, Some(job.id));
        sent.push(("pause", engine_is_held(&h)));
    });
    let first = first.await.unwrap();
    let again = h.engine.pause(&h.guild_id, None, |pause| {
        assert_eq!(pause.job_id, Some(job.id));
        sent.push(("repeated pause", engine_is_held(&h)));
    });
    assert_eq!(again.await.unwrap(), first);
    let resumed = h.engine.resume(&h.guild_id, |pause| {
        assert_eq!(pause.and_then(|pause| pause.job_id), Some(job.id));
        sent.push(("resume", engine_is_held(&h)));
    });
    assert_eq!(resumed.await.unwrap(), first.paused());
    let nothing = h.engine.resume(&h.guild_id, |pause| {
        assert_eq!(pause, None);
        sent.push(("resume without a pause", engine_is_held(&h)));
    });
    assert_eq!(nothing.await.unwrap(), None);

    assert_eq!(
        sent,
        vec![
            ("pause", true),
            ("repeated pause", true),
            ("resume", true),
            ("resume without a pause", true),
        ]
    );
    assert!(!engine_is_held(&h));
}

#[tokio::test]
async fn a_seek_is_sent_while_the_engine_is_held() {
    let h = harness(1).await;
    let asset = sample_media_asset(h.clock.now());
    h.db.media_assets().insert(&asset).await.unwrap();
    let job = sample_media_job(h.guild_id.clone(), h.clock.now(), asset.id, 12);
    h.engine.enqueue(&job).await.unwrap();
    h.engine.pause(&h.guild_id, None, |_| {}).await.unwrap();

    let mut sent = None;
    let target = SeekTarget::Ratio(0.5);
    let seek = h.engine.seek(&h.guild_id, target, |seek| {
        sent = Some((*seek, engine_is_held(&h)));
    });
    let SeekResult::Seeked(seek) = seek.await.unwrap() else {
        panic!("the job on screen can be moved");
    };
    assert!(seek.paused);
    assert_eq!(sent, Some((seek, true)));
}

/// A 5 s job paused after 1 s: whenever it resumes, 4 s are left to play.
#[tokio::test]
async fn a_resume_keeps_the_guild_busy_for_the_rest_of_the_job() {
    let h = harness(1).await;
    let job = sample_job(h.guild_id.clone(), h.clock.now());
    h.engine.enqueue(&job).await.unwrap();
    h.advance(1_000);
    h.engine.pause(&h.guild_id, None, |_| {}).await.unwrap();
    h.advance(60_000);
    h.engine.resume(&h.guild_id, |_| {}).await.unwrap();
    let guild = h.db.guilds().get(&h.guild_id).await.unwrap().unwrap();
    // 250 ms of padding.
    let busy_until = support::date(NOW_MS + 61_000 + 4_000 + 250);
    assert_eq!(guild.busy_until, Some(busy_until));
}

/// The state of a job that is ending must not keep the guild busy: the next
/// media would wait for a job that is over.
#[tokio::test]
async fn a_state_next_to_the_end_of_the_job_is_ignored() {
    let busy = BusyEngine::new().await;
    let reason = PlaybackEndedReason::Completed;
    let ended = PlaybackEndedEvent::new(busy.guild.clone(), busy.target.id, reason);
    let state = PlaybackStateEvent::new(
        busy.guild.clone(),
        Some(busy.target.id),
        PlaybackState::Playing,
        Some(20_000),
    );
    let (ended, state) = busy
        .queue(
            busy.engine.handle_playback_ended(ended),
            busy.engine.handle_playback_state(state),
        )
        .await;
    assert!(ended.unwrap().released);
    assert_eq!(state.unwrap(), PlaybackStateOutcome::Ignored);
    let guild = busy.db.guilds().get(&busy.guild).await.unwrap().unwrap();
    assert_eq!(guild.busy_until, None);
}

/// The clock can be set back during a pause: the start of the job stays put.
#[tokio::test]
async fn a_clock_set_back_during_a_pause_does_not_move_the_job() {
    let h = harness(1).await;
    let (job, _) = paused_job_alone(&h).await;
    let started_at = h.stored_job(job.id).await.started_at;
    assert!(started_at.is_some());
    h.advance(-500);
    h.engine.resume(&h.guild_id, |_| {}).await.unwrap();
    assert_eq!(h.stored_job(job.id).await.started_at, started_at);
}

/// A job that only has an offset in seconds: the position sent is the one in
/// the media, not in the job.
#[tokio::test]
async fn a_seek_counts_the_start_offset_in_seconds() {
    let h = harness(1).await;
    let asset = sample_media_asset(h.clock.now());
    h.db.media_assets().insert(&asset).await.unwrap();
    let mut job = sample_media_job(h.guild_id.clone(), h.clock.now(), asset.id, 5);
    job.status = JobStatus::Playing;
    job.started_at = Some(h.clock.now());
    job.resume_offset_sec = 3;
    h.db.playback_jobs().create(&job).await.unwrap();
    let target = SeekTarget::Ratio(0.5);
    let seek = h.engine.seek(&h.guild_id, target, |_| {}).await.unwrap();
    let SeekResult::Seeked(seek) = seek else {
        panic!("the job on screen can be moved");
    };
    assert_eq!((seek.position_ms, seek.remaining_ms), (5_500, 2_500));
}

/// The guild stays paused when its resume fails: nothing is sent, and asking
/// again works.
#[tokio::test]
async fn a_failed_resume_keeps_the_pause() {
    for (table, column) in [("guilds", "busy_until"), ("playback_jobs", "started_at")] {
        let h = harness(2).await;
        paused_job_alone(&h).await;
        let pause = h.engine.paused_state(&h.guild_id).await;
        break_updates(&h, table, column).await;
        h.advance(1_000);
        let refused = |_: Option<&lc_playback::PauseState>| panic!("a failed resume was sent");
        assert!(h.engine.resume(&h.guild_id, refused).await.is_err());
        assert!(pause.is_some());
        assert_eq!(h.engine.paused_state(&h.guild_id).await, pause, "{column}");
    }
}

/// The overlays already play again: a queue that fails right after is not a
/// failed resume.
#[tokio::test]
async fn a_resume_is_sent_even_if_the_queue_fails() {
    let h = harness(2).await;
    break_updates(&h, "playback_jobs", "status").await;
    let job = sample_job(h.guild_id.clone(), h.clock.now());
    assert!(h.engine.enqueue(&job).await.is_err());
    let mut sent = 0;
    let resumed = h.engine.resume(&h.guild_id, |_| sent += 1).await;
    assert_eq!(resumed.unwrap(), None);
    assert_eq!(sent, 1);
}

/// No job to pause or to move, or a live: nothing is sent to the overlays.
#[tokio::test]
async fn a_refused_pause_or_seek_is_not_sent() {
    let h = harness(1).await;
    let refused = |_: &lc_playback::PauseState| panic!("a refused pause was sent");
    let unmoved = |_: &lc_playback::SeekState| panic!("a refused seek was sent");
    let target = SeekTarget::DeltaSec(1.0);
    h.engine.pause(&h.guild_id, None, refused).await.unwrap();
    h.engine.seek(&h.guild_id, target, unmoved).await.unwrap();

    let live = live_asset(h.clock.now());
    h.db.media_assets().insert(&live).await.unwrap();
    let job = live_job(h.guild_id.clone(), h.clock.now(), live.id);
    h.engine.enqueue(&job).await.unwrap();
    h.engine.pause(&h.guild_id, None, refused).await.unwrap();
    h.engine.seek(&h.guild_id, target, unmoved).await.unwrap();
}

/// Job on screen and a busy engine: it is dispatching the job of another guild
/// until `sink.gate` opens. Whatever is asked meanwhile waits in line.
struct BusyEngine {
    db: lc_db::Db,
    clock: support::SharedClock,
    sink: GatedSink,
    engine: lc_playback::PlaybackEngine<GatedSink, support::SharedClock>,
    guild: GuildId,
    target: lc_domain::PlaybackJob,
    blocker: lc_domain::PlaybackJob,
}

impl BusyEngine {
    /// The engine gets busy once `blocker` is enqueued.
    async fn new() -> Self {
        let db = support::memory_db().await;
        let clock = support::SharedClock::new(support::now());
        let guild = support::guild_id();
        let other = GuildId::parse("223456789012345678").unwrap();
        let sink = GatedSink {
            held: other.clone(),
            entered: std::sync::Arc::new(tokio::sync::Semaphore::new(0)),
            gate: std::sync::Arc::new(tokio::sync::Semaphore::new(0)),
            sent: std::sync::Arc::default(),
        };
        let engine = lc_playback::PlaybackEngine::new(
            db.clone(),
            PlaybackConfig::default(),
            sink.clone(),
            clock.clone(),
        );
        let target = sample_job(guild.clone(), clock.now());
        engine.enqueue(&target).await.unwrap();
        let blocker = sample_job(other, clock.now());
        Self {
            db,
            clock,
            sink,
            engine,
            guild,
            target,
            blocker,
        }
    }

    /// Asks for `first` then `second` while the engine is busy, and runs them.
    async fn queue<A, B>(
        &self,
        first: impl std::future::Future<Output = A>,
        second: impl std::future::Future<Output = B>,
    ) -> (A, B) {
        let requests = async {
            self.sink.entered.acquire().await.unwrap().forget();
            tokio::pin!(first, second);
            let wait = std::time::Duration::from_millis(300);
            assert!(tokio::time::timeout(wait, first.as_mut()).await.is_err());
            assert!(tokio::time::timeout(wait, second.as_mut()).await.is_err());
            self.sink.gate.add_permits(1);
            tokio::join!(first, second)
        };
        let (enqueued, done) = tokio::join!(self.engine.enqueue(&self.blocker), requests);
        enqueued.unwrap();
        done
    }

    fn sent(&self) -> Vec<&'static str> {
        self.sink.sent.lock().unwrap().clone()
    }
}

/// A tick next to a stop must not take the pause for one whose job ended: the
/// `stop` is enough. Nor may it start the next job before the `stop` is sent: a
/// `stop` without a job id would take it off the screens.
#[tokio::test]
async fn a_tick_next_to_a_stop_neither_resumes_nor_overtakes_it() {
    for tick_first in [true, false] {
        let busy = BusyEngine::new().await;
        let next = sample_job(busy.guild.clone(), busy.clock.now());
        busy.engine.enqueue(&next).await.unwrap();
        busy.engine.pause(&busy.guild, None, |_| {}).await.unwrap();
        let tick = busy.engine.notify(&busy.guild);
        let stop = busy
            .engine
            .stop_all_with_reason(&busy.guild, StopReason::Purge);
        let (tick, stop) = if tick_first {
            busy.queue(tick, stop).await
        } else {
            let (stop, tick) = busy.queue(stop, tick).await;
            (tick, stop)
        };
        tick.unwrap();
        assert_eq!(stop.unwrap().stopped, vec![busy.target.id.to_canonical()]);
        assert_eq!(busy.sent(), vec!["play", "stop", "play"], "{tick_first}");
    }
}

/// A resume asked while a revocation releases the paused job finds no pause: it
/// must not book the guild for the rest of a job that is over.
#[tokio::test]
async fn a_resume_next_to_a_release_does_not_delay_the_next_job() {
    let busy = BusyEngine::new().await;
    let next = sample_job(busy.guild.clone(), busy.clock.now());
    busy.engine.enqueue(&next).await.unwrap();
    busy.engine.pause(&busy.guild, None, |_| {}).await.unwrap();
    let (released, resumed) = busy
        .queue(
            busy.engine
                .release_playing_without_stop(&busy.guild, None, StopReason::Revoked),
            busy.engine.resume(&busy.guild, |_| {}),
        )
        .await;
    released.unwrap();
    assert_eq!(resumed.unwrap(), None);
    assert_eq!(busy.sent(), vec!["play", "resume", "play"]);
}

/// Releasing one job leaves the pause of another one alone.
#[tokio::test]
async fn stopping_or_releasing_another_job_keeps_the_pause() {
    let h = harness(2).await;
    let (_, waiting) = paused_job_and_next(&h).await;
    let pause = h.engine.paused_state(&h.guild_id).await;
    assert!(pause.is_some());
    let target = Some(waiting.id);
    h.engine
        .release_playing_without_stop(&h.guild_id, target, StopReason::Revoked)
        .await
        .unwrap();
    assert_eq!(h.engine.paused_state(&h.guild_id).await, pause);
    h.engine
        .stop(&h.guild_id, target, StopRequestSource::User)
        .await
        .unwrap();
    assert_eq!(h.engine.paused_state(&h.guild_id).await, pause);
}

/// Two overlays end the same job at the same instant: the second one must not
/// release it again, on top of the job that follows.
#[tokio::test]
async fn a_job_ended_twice_at_once_is_released_once() {
    let busy = BusyEngine::new().await;
    busy.engine.pause(&busy.guild, None, |_| {}).await.unwrap();
    let reason = PlaybackEndedReason::Completed;
    let event = PlaybackEndedEvent::new(busy.guild.clone(), busy.target.id, reason);
    let (first, second) = busy
        .queue(
            busy.engine.handle_playback_ended(event.clone()),
            busy.engine.handle_playback_ended(event),
        )
        .await;
    assert!(first.unwrap().released);
    assert!(!second.unwrap().released);
    assert_eq!(busy.sent(), vec!["play", "resume"]);
}

/// Same thing for an error and an end.
#[tokio::test]
async fn a_job_that_fails_as_it_ends_is_released_once() {
    let busy = BusyEngine::new().await;
    let reason = PlaybackEndedReason::Completed;
    let event = PlaybackEndedEvent::new(busy.guild.clone(), busy.target.id, reason);
    let (ended, failed) = busy
        .queue(
            busy.engine.handle_playback_ended(event),
            busy.engine.handle_error(&busy.guild, busy.target.id),
        )
        .await;
    assert!(ended.unwrap().released);
    assert!(!failed.unwrap().released);
    let stored = busy.db.playback_jobs().get(busy.target.id).await.unwrap();
    assert_eq!(stored.unwrap().status, JobStatus::Done);
}

/// Makes every update of `column` in `table` fail.
async fn break_updates(h: &support::Harness, table: &str, column: &str) {
    sqlx::query(&format!(
        "CREATE TRIGGER fail_{column} BEFORE UPDATE OF {column} ON {table} \
         BEGIN SELECT RAISE(ABORT, '{column} boom'); END"
    ))
    .execute(h.db.pool())
    .await
    .unwrap();
}

/// One paused job, nothing behind it: no later tick has a reason to look at
/// this guild, so the resume cannot be left for later.
async fn paused_job_alone(h: &support::Harness) -> (lc_domain::PlaybackJob, Vec<String>) {
    let job = sample_job(h.guild_id.clone(), h.clock.now());
    h.engine.enqueue(&job).await.unwrap();
    h.engine.pause(&h.guild_id, None, |_| {}).await.unwrap();
    let id = job.id.to_canonical();
    (job, vec![format!("play {id}"), format!("resume {id}")])
}

/// The job is over even if the rest of its release fails.
#[tokio::test]
async fn a_failed_release_still_resumes_the_overlays() {
    let h = harness(2).await;
    let (job, play_resume) = paused_job_alone(&h).await;
    break_updates(&h, "guilds", "busy_until").await;
    let reason = PlaybackEndedReason::Completed;
    let event = PlaybackEndedEvent::new(h.guild_id.clone(), job.id, reason);
    assert!(h.engine.handle_playback_ended(event).await.is_err());
    assert_eq!(sends(&h), play_resume);

    let h = harness(2).await;
    let (job, play_resume) = paused_job_alone(&h).await;
    break_updates(&h, "guilds", "busy_until").await;
    assert!(h.engine.handle_error(&h.guild_id, job.id).await.is_err());
    assert_eq!(sends(&h), play_resume);
}

/// Same for a stop: the jobs are over, so the `stop` is sent. Without it, the
/// next tick would find the pause alone and play the media again.
#[tokio::test]
async fn a_failed_release_still_sends_the_stop() {
    let h = harness(2).await;
    let (job, _) = paused_job_alone(&h).await;
    break_updates(&h, "guilds", "busy_until").await;
    let stop = h.engine.stop(&h.guild_id, None, StopRequestSource::User);
    assert!(stop.await.is_err());
    h.engine.tick().await.unwrap();
    let play = format!("play {}", job.id.to_canonical());
    assert_eq!(sends(&h), vec![play, "stop".to_owned()]);
}

/// Same as `a_paused_job_found_finished_resumes_the_overlays`, with nothing
/// waiting: the pause alone keeps the guild on the list of the tick.
#[tokio::test]
async fn a_paused_job_found_finished_with_an_empty_queue_resumes_the_overlays() {
    let h = harness(2).await;
    let (job, play_resume) = paused_job_alone(&h).await;
    h.db.playback_jobs()
        .finish(job.id, JobStatus::Done, h.clock.now())
        .await
        .unwrap();
    assert_eq!(h.engine.tick().await.unwrap().processed_guilds, 1);
    assert_eq!(sends(&h), play_resume);
    assert_eq!(h.engine.tick().await.unwrap().processed_guilds, 0);
}

/// A revocation sends its `stop` before it releases the jobs: an overlay that
/// joined in between was welcomed with the pause and needs the resume.
#[tokio::test]
async fn a_release_without_stop_resumes_the_overlays() {
    let h = harness(2).await;
    let (_, play_resume) = paused_job_alone(&h).await;
    h.engine
        .release_playing_without_stop(&h.guild_id, None, StopReason::Revoked)
        .await
        .unwrap();
    assert_eq!(sends(&h), play_resume);
}
