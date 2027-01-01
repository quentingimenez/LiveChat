//! Tests du repository `playback_jobs` : scheduling, concurrence, cycle de vie.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use lc_db::{Db, DbError};
use lc_domain::{DomainError, GuildId, JobStatus, PlaybackJobId};
use time::Duration;

#[tokio::test]
async fn creation_get_et_listes() {
    let (db, _dir) = common::temp_db().await;
    let repo = db.playback_jobs();
    let now = common::now();
    let guild = common::guild("111111111111111111");
    let other_guild = common::guild("222222222222222222");

    let job = common::sample_job(&guild, now);
    repo.create(&job).await.unwrap();
    assert_eq!(repo.get(job.id).await.unwrap().unwrap(), job);
    assert!(repo.get(PlaybackJobId::new_v4()).await.unwrap().is_none());

    let other_job = common::sample_job(&other_guild, now);
    repo.create(&other_job).await.unwrap();

    let pending = repo.list_pending_by_guild(&guild).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, job.id);
    assert_eq!(repo.count_by_status(JobStatus::Pending).await.unwrap(), 2);
    assert_eq!(repo.count_by_status(JobStatus::Playing).await.unwrap(), 0);
}

#[tokio::test]
async fn liste_attente_par_guilde_ordonnee() {
    let (db, _dir) = common::temp_db().await;
    let repo = db.playback_jobs();
    let now = common::now();
    let guild = common::guild("333333333333333333");

    // La position est attribuée à la création : l'ordre de la file est
    // l'ordre d'arrivée, même si une date de soumission a été antidatée.
    let mut medium_older = common::sample_job(&guild, now);
    medium_older.submission_date = now - Duration::seconds(1);
    let mut medium = common::sample_job(&guild, now);
    medium.submission_date = now;
    let mut high = common::sample_job(&guild, now);
    high.submission_date = now + Duration::seconds(1);
    repo.create(&medium).await.unwrap();
    repo.create(&high).await.unwrap();
    repo.create(&medium_older).await.unwrap();

    let listed = repo.list_pending_by_guild(&guild).await.unwrap();
    let ids: Vec<_> = listed.iter().map(|job| job.id).collect();
    assert_eq!(ids, vec![medium.id, high.id, medium_older.id]);
}

#[tokio::test]
async fn reordonnancement_explicite_de_la_file() {
    let (db, _dir) = common::temp_db().await;
    let repo = db.playback_jobs();
    let now = common::now();
    let guild = common::guild("333333333333333334");

    let first = common::sample_job(&guild, now);
    let second = common::sample_job(&guild, now);
    repo.create(&first).await.unwrap();
    repo.create(&second).await.unwrap();

    // La position explicite prime sur la date de soumission : l'admin peut
    // inverser deux jobs de la file.
    for (id, position) in [(&first.id, 2), (&second.id, 1)] {
        sqlx::query("UPDATE playback_jobs SET queue_position = ? WHERE id = ?")
            .bind(position)
            .bind(id.to_canonical())
            .execute(db.pool())
            .await
            .unwrap();
    }
    let listed = repo.list_pending_by_guild(&guild).await.unwrap();
    assert_eq!(
        listed.iter().map(|job| job.id).collect::<Vec<_>>(),
        vec![second.id, first.id]
    );
    let claimed = repo.claim_next(now).await.unwrap().unwrap();
    assert_eq!(claimed.id, second.id, "le job réordonné passe en tête");
    repo.finish(claimed.id, JobStatus::Done, now).await.unwrap();

    // Un nouveau job se place derrière la file, même si sa date est plus
    // ancienne : c'est la position qui décide.
    let mut third = common::sample_job(&guild, now);
    third.submission_date = now - Duration::seconds(10);
    repo.create(&third).await.unwrap();
    let listed = repo.list_pending_by_guild(&guild).await.unwrap();
    assert_eq!(
        listed.iter().map(|job| job.id).collect::<Vec<_>>(),
        vec![first.id, third.id]
    );
}

#[tokio::test]
async fn claim_respecte_scheduled_at_et_statut() {
    let (db, _dir) = common::temp_db().await;
    let repo = db.playback_jobs();
    let now = common::now();

    let guild = common::guild("444444444444444444");
    let mut future = common::sample_job(&guild, now);
    future.scheduled_at = now + Duration::seconds(30);
    repo.create(&future).await.unwrap();

    assert!(
        repo.claim_next(now).await.unwrap().is_none(),
        "un job planifié dans le futur n'est pas éligible"
    );
    let claimed = repo
        .claim_next(now + Duration::seconds(31))
        .await
        .unwrap()
        .expect("job éligible après scheduled_at");
    assert_eq!(claimed.id, future.id);
    assert_eq!(claimed.status, JobStatus::Playing);
    assert_eq!(claimed.started_at, Some(now + Duration::seconds(31)));

    // Un job non PENDING n'est jamais réclamé.
    let guild_playing = common::guild("445555555555555555");
    let mut already_playing = common::sample_job(&guild_playing, now);
    already_playing.status = JobStatus::Playing;
    already_playing.started_at = Some(now);
    repo.create(&already_playing).await.unwrap();

    // Un job PENDING déjà terminé (`finished_at` posé) n'est pas réclamé
    // (parité `finishedAt: null` du scheduler legacy).
    let guild_finished = common::guild("446666666666666666");
    let mut finished = common::sample_job(&guild_finished, now);
    finished.finished_at = Some(now);
    repo.create(&finished).await.unwrap();

    assert!(repo.claim_next(now).await.unwrap().is_none());
}

#[tokio::test]
async fn claim_un_seul_playing_par_guilde() {
    let (db, _dir) = common::temp_db().await;
    let repo = db.playback_jobs();
    let now = common::now();
    let guild = common::guild("555555555555555555");

    let mut first = common::sample_job(&guild, now);
    first.submission_date = now - Duration::seconds(1);
    let second = common::sample_job(&guild, now);
    repo.create(&first).await.unwrap();
    repo.create(&second).await.unwrap();

    let claimed = repo.claim_next(now).await.unwrap().unwrap();
    assert_eq!(claimed.id, first.id, "soumission la plus ancienne d'abord");
    assert!(
        repo.claim_next(now).await.unwrap().is_none(),
        "une guilde ne joue qu'un job à la fois"
    );

    repo.finish(claimed.id, JobStatus::Done, now + Duration::seconds(1))
        .await
        .unwrap();
    let next = repo
        .claim_next(now + Duration::seconds(2))
        .await
        .unwrap()
        .expect("le second job devient éligible");
    assert_eq!(next.id, second.id);
}

#[tokio::test]
async fn claim_par_ordre_de_soumission_entre_guildes() {
    let (db, _dir) = common::temp_db().await;
    let repo = db.playback_jobs();
    let now = common::now();
    let guild_a = common::guild("556666666666666666");
    let guild_b = common::guild("557777777777777777");

    let mut first = common::sample_job(&guild_a, now);
    first.submission_date = now - Duration::seconds(1);
    let second = common::sample_job(&guild_b, now);
    repo.create(&first).await.unwrap();
    repo.create(&second).await.unwrap();

    let claimed = repo.claim_next(now).await.unwrap().unwrap();
    assert_eq!(claimed.id, first.id, "soumission la plus ancienne d'abord");
    let next = repo.claim_next(now).await.unwrap().unwrap();
    assert_eq!(next.id, second.id, "autre guilde ensuite");
}

#[tokio::test]
async fn claim_respecte_busy_until() {
    let (db, _dir) = common::temp_db().await;
    let repo = db.playback_jobs();
    let now = common::now();
    let guild = common::guild("560000000000000000");

    repo.create(&common::sample_job(&guild, now)).await.unwrap();

    db.guilds()
        .set_busy_until(&guild, Some(now + Duration::seconds(10)))
        .await
        .unwrap();
    assert!(
        repo.claim_next(now).await.unwrap().is_none(),
        "la guilde est verrouillée par busy_until"
    );

    db.guilds().set_busy_until(&guild, None).await.unwrap();
    assert!(repo.claim_next(now).await.unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claim_concurrent_ne_prend_pas_deux_fois_un_job() {
    let (db, _dir) = common::temp_db().await;
    let now = common::now();
    let job = common::sample_job(&common::guild("563333333333333333"), now);
    db.playback_jobs().create(&job).await.unwrap();

    let first = db.clone();
    let second = db.clone();
    let first_repo = first.playback_jobs();
    let second_repo = second.playback_jobs();
    let (first, second) = tokio::join!(first_repo.claim_next(now), second_repo.claim_next(now));
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(
        first.iter().chain(second.iter()).count(),
        1,
        "un seul claim doit réussir"
    );
    assert_eq!(
        db.playback_jobs()
            .count_by_status(JobStatus::Playing)
            .await
            .unwrap(),
        1
    );
    let stored = db.playback_jobs().get(job.id).await.unwrap().unwrap();
    assert_eq!(stored.status, JobStatus::Playing);
    assert_eq!(stored.started_at, Some(now));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claim_concurrent_deux_guildes_reussissent() {
    let (db, _dir) = common::temp_db().await;
    let now = common::now();
    let job_a = common::sample_job(&common::guild("564444444444444444"), now);
    let job_b = common::sample_job(&common::guild("565555555555555555"), now);
    db.playback_jobs().create(&job_a).await.unwrap();
    db.playback_jobs().create(&job_b).await.unwrap();

    let first = db.clone();
    let second = db.clone();
    let first_repo = first.playback_jobs();
    let second_repo = second.playback_jobs();
    let (first, second) = tokio::join!(first_repo.claim_next(now), second_repo.claim_next(now));
    let first = first.unwrap().expect("job de la guilde A réclamé");
    let second = second.unwrap().expect("job de la guilde B réclamé");
    assert_ne!(first.id, second.id);
    assert_eq!(
        db.playback_jobs()
            .count_by_status(JobStatus::Playing)
            .await
            .unwrap(),
        2
    );
}

/// Une autre instance démarre un job de la guilde entre la sélection et
/// l'écriture du claim : l'index unique refuse le second `PLAYING`, et le
/// perdant voit « rien à lire », pas une erreur qui arrêterait le scheduler.
///
/// Un trigger joue l'autre instance, à l'instant exact de la course : elle se
/// produit à chaque exécution, sans dépendre de l'ordonnancement.
#[tokio::test]
async fn claim_perdu_contre_une_autre_instance_rend_none() {
    let db = common::memory_db().await;
    let repo = db.playback_jobs();
    let now = common::now();
    let guild = common::guild("566666666666666666");
    let wanted = common::sample_job(&guild, now);
    let rival = common::sample_job(&guild, now);
    repo.create(&wanted).await.unwrap();
    repo.create(&rival).await.unwrap();
    sqlx::query(&format!(
        "CREATE TRIGGER rival_instance BEFORE UPDATE OF status ON playback_jobs \
         WHEN NEW.id = '{}' AND NEW.status = 'PLAYING' \
         BEGIN UPDATE playback_jobs SET status = 'PLAYING' WHERE id = '{}'; END",
        wanted.id.to_canonical(),
        rival.id.to_canonical()
    ))
    .execute(db.pool())
    .await
    .unwrap();

    let claimed = repo.claim_next(now).await;
    assert!(
        matches!(claimed, Ok(None)),
        "une course perdue doit rendre Ok(None) : {claimed:?}"
    );

    // Sans l'autre instance, le même job est réclamé : le `None` venait bien
    // de la course, et le claim perdu n'a rien écrit.
    sqlx::query("DROP TRIGGER rival_instance")
        .execute(db.pool())
        .await
        .unwrap();
    let retried = repo.claim_next(now).await.unwrap().unwrap();
    assert_eq!(retried.id, wanted.id);
}

/// `list_playing_by_guild` rend le job en lecture de la guilde, et ignore celui
/// dont l'identifiant n'est pas canonique : aucune écriture ne pourrait le
/// terminer.
#[tokio::test]
async fn liste_en_lecture_ignore_un_identifiant_non_canonique() {
    let (db, _dir) = common::temp_db().await;
    let repo = db.playback_jobs();
    let now = common::now();
    let healthy = common::guild("567777777777777777");
    let broken = common::guild("568888888888888888");
    for guild in [&healthy, &broken] {
        let mut job = common::sample_job(guild, now);
        // Identifiant fixe avec des lettres : `upper` doit le changer.
        if guild == &broken {
            job.id = PlaybackJobId::parse("aaaaaaaa-0000-4000-8000-000000000001").unwrap();
        }
        job.status = JobStatus::Playing;
        job.started_at = Some(now);
        repo.create(&job).await.unwrap();
        assert_eq!(repo.list_playing_by_guild(guild).await.unwrap(), [job]);
    }

    let updated = sqlx::query("UPDATE playback_jobs SET id = upper(id) WHERE guild_id = ?")
        .bind(broken.as_str())
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(updated.rows_affected(), 1);

    assert!(repo
        .list_playing_by_guild(&broken)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(repo.list_playing_by_guild(&healthy).await.unwrap().len(), 1);
}

#[tokio::test]
async fn set_status_playing_doublon_refuse() {
    let (db, _dir) = common::temp_db().await;
    let repo = db.playback_jobs();
    let now = common::now();
    let guild = common::guild("567777777777777777");

    let first = common::sample_job(&guild, now);
    let second = common::sample_job(&guild, now);
    repo.create(&first).await.unwrap();
    repo.create(&second).await.unwrap();

    assert!(repo.set_status(first.id, JobStatus::Playing).await.unwrap());

    // L'index unique partiel de la migration 0002 refuse le second PLAYING.
    let error = repo
        .set_status(second.id, JobStatus::Playing)
        .await
        .unwrap_err();
    match error {
        DbError::Domain(DomainError::InvalidState(message)) => {
            assert!(message.contains("PLAYING"), "{message}");
        }
        other => panic!("erreur inattendue : {other}"),
    }
    assert_eq!(
        repo.count_by_status(JobStatus::Playing).await.unwrap(),
        1,
        "l'invariant « un seul PLAYING par guilde » doit rester respecté"
    );
    let stored = repo.get(second.id).await.unwrap().unwrap();
    assert_eq!(stored.status, JobStatus::Pending);
}

#[tokio::test]
async fn cycle_de_vie_finish_et_purge() {
    let (db, _dir) = common::temp_db().await;
    let repo = db.playback_jobs();
    let now = common::now();
    let guild = common::guild("566666666666666666");

    let job = common::sample_job(&guild, now);
    repo.create(&job).await.unwrap();
    let claimed = repo.claim_next(now).await.unwrap().unwrap();
    assert_eq!(claimed.status, JobStatus::Playing);

    // `finish` refuse un statut non terminal.
    let error = repo
        .finish(claimed.id, JobStatus::Playing, now)
        .await
        .unwrap_err();
    match error {
        DbError::Domain(DomainError::Validation(message)) => {
            assert!(message.contains("DONE ou FAILED"), "{message}");
        }
        other => panic!("erreur inattendue : {other}"),
    }

    assert!(repo
        .finish(claimed.id, JobStatus::Done, now + Duration::seconds(5))
        .await
        .unwrap());
    let done = repo.get(claimed.id).await.unwrap().unwrap();
    assert_eq!(done.status, JobStatus::Done);
    assert_eq!(done.finished_at, Some(now + Duration::seconds(5)));

    // Purge : seul le job terminé avant le cutoff disparaît.
    let mut old_done = common::sample_job(&guild, now);
    old_done.status = JobStatus::Done;
    old_done.started_at = Some(now);
    old_done.finished_at = Some(now);
    repo.create(&old_done).await.unwrap();
    let pending = common::sample_job(&guild, now);
    repo.create(&pending).await.unwrap();

    assert_eq!(
        repo.purge_done_before(now + Duration::seconds(4))
            .await
            .unwrap(),
        1
    );
    assert!(repo.get(old_done.id).await.unwrap().is_none());
    assert!(repo.get(done.id).await.unwrap().is_some());
    assert!(repo.get(pending.id).await.unwrap().is_some());
}

#[tokio::test]
async fn requeue_et_set_status() {
    let (db, _dir) = common::temp_db().await;
    let repo = db.playback_jobs();
    let now = common::now();
    let guild = common::guild("567777777777777777");

    let job = common::sample_job(&guild, now);
    repo.create(&job).await.unwrap();
    let claimed = repo.claim_next(now).await.unwrap().unwrap();

    assert!(repo
        .set_status(claimed.id, JobStatus::Failed)
        .await
        .unwrap());
    assert_eq!(
        repo.get(claimed.id).await.unwrap().unwrap().status,
        JobStatus::Failed
    );
    assert!(!repo
        .set_status(PlaybackJobId::new_v4(), JobStatus::Done)
        .await
        .unwrap());

    // Un job retiré de la file par un opérateur porte un marqueur
    // (`removed_at`/`removed_by`, migration 0024).
    sqlx::query("UPDATE playback_jobs SET removed_at = ?, removed_by = ? WHERE id = ?")
        .bind(lc_domain::datetime_to_ms(now))
        .bind("Alice")
        .bind(claimed.id.to_canonical())
        .execute(db.pool())
        .await
        .unwrap();

    let retry_at = now + Duration::seconds(60);
    assert!(repo.requeue(claimed.id, retry_at).await.unwrap());
    let requeued = repo.get(claimed.id).await.unwrap().unwrap();
    assert_eq!(requeued.status, JobStatus::Pending);
    assert_eq!(requeued.started_at, None);
    assert_eq!(requeued.finished_at, None);
    // Relancer un job efface le marqueur : il n'est plus « retiré ».
    let marker: (Option<i64>, Option<String>) =
        sqlx::query_as("SELECT removed_at, removed_by FROM playback_jobs WHERE id = ?")
            .bind(claimed.id.to_canonical())
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(marker, (None, None));
    assert_eq!(requeued.scheduled_at, retry_at);
    assert!(repo
        .claim_next(now + Duration::seconds(59))
        .await
        .unwrap()
        .is_none());
    assert!(repo.claim_next(retry_at).await.unwrap().is_some());
}

#[tokio::test]
async fn requeue_efface_la_duree_exacte_et_les_offsets() {
    let (db, _dir) = common::temp_db().await;
    let repo = db.playback_jobs();
    let now = common::now();
    let guild = common::guild("567777777777777778");

    // Job déjà dispatché : `mark_dispatched` a remplacé la durée par ce qui a
    // été joué et a arrondi l'offset en secondes. Sans reset, un re-dispatch
    // soustrairait une seconde fois l'offset.
    let mut job = common::sample_job(&guild, now);
    job.duration_sec = 4;
    job.duration_cs = Some(390);
    job.start_offset_cs = Some(250);
    job.resume_offset_sec = 2;
    job.status = JobStatus::Playing;
    job.started_at = Some(now);
    repo.create(&job).await.unwrap();

    let requeued_at = now + Duration::seconds(5);
    assert!(repo.requeue(job.id, requeued_at).await.unwrap());
    let requeued = repo.get(job.id).await.unwrap().unwrap();
    assert_eq!(requeued.status, JobStatus::Pending);
    assert_eq!(requeued.started_at, None);
    assert_eq!(requeued.duration_cs, None, "durée exacte remise à inconnue");
    assert_eq!(requeued.start_offset_cs, None, "offset cs effacé");
    assert_eq!(
        requeued.resume_offset_sec, 0,
        "l'offset legacy ne doit pas survivre pour re-soustraire"
    );
    assert_eq!(requeued.scheduled_at, requeued_at);
}

#[tokio::test]
async fn etat_de_lecture_persiste() {
    let (db, _dir) = common::temp_db().await;
    let repo = db.playback_jobs();
    let now = common::now();
    let guild = common::guild("568888888888888888");

    repo.create(&common::sample_job(&guild, now)).await.unwrap();
    let claimed = repo.claim_next(now).await.unwrap().unwrap();

    let at = now + Duration::seconds(2);
    assert!(repo.set_playback_state(claimed.id, at).await.unwrap());
    let stored = repo.get(claimed.id).await.unwrap().unwrap();
    assert_eq!(stored.resume_offset_sec, 0);
    assert_eq!(stored.last_playback_state_at, Some(at));
    assert!(!repo
        .set_playback_state(PlaybackJobId::new_v4(), now)
        .await
        .unwrap());
}

/// La durée exacte d'un job survit à l'aller-retour SQL ; un job historique
/// sans durée exacte (`NULL`) reste sans durée exacte.
#[tokio::test]
async fn duree_exacte_du_job_fait_l_aller_retour() {
    let (db, _dir) = common::temp_db().await;
    let repo = db.playback_jobs();
    let now = common::now();
    let guild = common::guild("569999999999999999");

    let mut job = common::sample_job(&guild, now);
    job.duration_sec = 7;
    job.duration_cs = Some(601);
    repo.create(&job).await.unwrap();
    let fetched = repo.get(job.id).await.unwrap().expect("job inséré");
    assert_eq!(fetched.duration_cs, Some(601));
    assert_eq!(fetched.duration_sec, 7);

    let mut legacy = common::sample_job(&guild, now);
    legacy.duration_cs = None;
    repo.create(&legacy).await.unwrap();
    let fetched_legacy = repo.get(legacy.id).await.unwrap().expect("job inséré");
    assert_eq!(fetched_legacy.duration_cs, None);
    assert_eq!(fetched_legacy.duration_sec, legacy.duration_sec);
}

/// Position attribuée à `id`.
async fn position_of(db: &Db, id: PlaybackJobId) -> i64 {
    sqlx::query_scalar("SELECT queue_position FROM playback_jobs WHERE id = ?")
        .bind(id.to_canonical())
        .fetch_one(db.pool())
        .await
        .unwrap()
}

/// Un nouveau job passe derrière toute la guilde, quel que soit le statut qui
/// porte la plus grande position : un statut oublié rendrait une position déjà
/// prise. `JobStatus::ALL` couvre aussi les statuts ajoutés plus tard.
#[tokio::test]
async fn position_suivante_compte_chaque_statut() {
    let now = common::now();
    let guild = common::guild("700000000000000001");
    for highest in JobStatus::ALL {
        let (db, _dir) = common::temp_db().await;
        let repo = db.playback_jobs();
        for (index, status) in JobStatus::ALL.iter().enumerate() {
            let mut job = common::sample_job(&guild, now);
            job.status = *status;
            repo.create(&job).await.unwrap();
            let position = if status == highest {
                50
            } else {
                10 + index as i64
            };
            sqlx::query("UPDATE playback_jobs SET queue_position = ? WHERE id = ?")
                .bind(position)
                .bind(job.id.to_canonical())
                .execute(db.pool())
                .await
                .unwrap();
        }
        let next = common::sample_job(&guild, now);
        repo.create(&next).await.unwrap();
        assert_eq!(
            position_of(&db, next.id).await,
            51,
            "la position 50 du job {highest} n'a pas été comptée"
        );
    }
}

/// Le schéma et l'enum listent les mêmes statuts : la position suivante est
/// cherchée statut par statut, un statut connu du seul schéma serait oublié.
#[tokio::test]
async fn statuts_du_schema_et_de_l_enum_identiques() {
    let db = common::memory_db().await;
    let table: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'playback_jobs'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    let list = table
        .split_once("CHECK (status IN (")
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(list, _)| list)
        .expect("contrainte CHECK des statuts de playback_jobs");
    let mut schema: Vec<&str> = list
        .split(',')
        .map(|raw| raw.trim().trim_matches('\''))
        .collect();
    let mut known: Vec<&str> = JobStatus::ALL.iter().map(|s| s.as_db_str()).collect();
    schema.sort_unstable();
    known.sort_unstable();
    assert_eq!(schema, known, "statuts du schéma / statuts de JobStatus");
}

/// Remplit la guilde de `count` jobs terminés, positions `1..=count`.
async fn seed_history(db: &Db, guild: &GuildId, count: i64) {
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1) \
         INSERT INTO playback_jobs (id, guild_id, duration_sec, status, submission_date, \
             execution_date, scheduled_at, finished_at, queue_position) \
         SELECT printf('%s-%d', ?2, i), ?2, 5, CASE i % 3 WHEN 0 THEN 'FAILED' ELSE 'DONE' END, \
             i, i, i, i, i FROM n",
    )
    .bind(count)
    .bind(guild.as_str())
    .execute(db.pool())
    .await
    .unwrap();
}

/// Instructions de la machine virtuelle SQLite exécutées par un `create`.
///
/// Une mesure exacte, contrairement à un temps : elle grandit avec chaque
/// ligne lue et ne dépend pas de la charge de la machine.
async fn create_cost(db: &Db, guild: &GuildId) -> u64 {
    let steps = Arc::new(AtomicU64::new(0));
    let counter = steps.clone();
    let mut connection = db.pool().acquire().await.unwrap();
    connection
        .lock_handle()
        .await
        .unwrap()
        .set_progress_handler(1, move || {
            counter.fetch_add(1, Ordering::Relaxed);
            true
        });
    drop(connection);
    let job = common::sample_job(guild, common::now());
    db.playback_jobs().create(&job).await.unwrap();
    let cost = steps.load(Ordering::Relaxed);
    let mut connection = db.pool().acquire().await.unwrap();
    connection
        .lock_handle()
        .await
        .unwrap()
        .remove_progress_handler();
    cost
}

/// Créer un job coûte autant avec 10 jobs d'historique qu'avec 5 000 : la
/// recherche de la position ne parcourt pas la guilde.
#[tokio::test]
async fn cout_de_creation_independant_de_l_historique() {
    let db = common::memory_db().await;
    let small = common::guild("700000000000000002");
    let large = common::guild("700000000000000003");
    seed_history(&db, &small, 10).await;
    seed_history(&db, &large, 5_000).await;

    let small_cost = create_cost(&db, &small).await;
    let large_cost = create_cost(&db, &large).await;
    eprintln!("create : {small_cost} instructions avec 10 jobs, {large_cost} avec 5000");
    assert!(small_cost > 0, "le compteur SQLite n'a rien vu");
    assert!(
        large_cost <= small_cost + 50,
        "create lit l'historique de la guilde : {small_cost} instructions SQLite avec 10 jobs, \
         {large_cost} avec 5000"
    );
}

/// Des créations simultanées (plusieurs connexions) obtiennent des positions
/// distinctes et sans trou : la position est calculée dans l'écriture même.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creations_concurrentes_positions_distinctes() {
    const JOBS: i64 = 60;
    let (db, _dir) = common::temp_db().await;
    let guild = common::guild("700000000000000004");
    let barrier = Arc::new(tokio::sync::Barrier::new(JOBS as usize));
    let mut tasks = Vec::new();
    for _ in 0..JOBS {
        let (db, barrier) = (db.clone(), barrier.clone());
        let job = common::sample_job(&guild, common::now());
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            db.playback_jobs().create(&job).await
        }));
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    let positions: Vec<i64> = sqlx::query_scalar(
        "SELECT queue_position FROM playback_jobs WHERE guild_id = ? ORDER BY queue_position",
    )
    .bind(guild.as_str())
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(positions, (1..=JOBS).collect::<Vec<_>>());
}
