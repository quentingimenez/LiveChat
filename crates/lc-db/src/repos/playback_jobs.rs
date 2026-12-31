//! Repository `playback_jobs` (file de lecture FIFO).
//!
//! La sélection du prochain job est **atomique en une seule requête**
//! (`claim_next`) : le scheduler Phase 3 peut appeler `claim_next(now)` depuis
//! plusieurs workers/tasks sans jamais démarrer deux fois le même job ni deux
//! jobs en parallèle sur une même guilde.

use std::sync::LazyLock;

use lc_domain::entities::PlaybackJob;
use lc_domain::enums::{JobSource, JobStatus};
use lc_domain::ids::{GuildId, MediaAssetId, PlaybackJobId};
use lc_domain::DomainError;
use sqlx::SqlitePool;
use time::UtcDateTime;

use crate::convert::{
    decode, decode_opt, from_bool, from_ms, from_opt_ms, to_bool, to_ms, to_opt_ms,
};
use crate::error::{DbError, DbResult};

const TABLE: &str = "playback_jobs";

/// Insertion d'un job, position dans la file comprise.
///
/// La position est `MAX(queue_position) + 1` sur toute la guilde (1 si elle est
/// vide), calculée dans l'écriture : deux créations concurrentes ne peuvent pas
/// lire le même maximum.
///
/// L'index est `(guild_id, status, queue_position)` : un `MAX` sur la guilde
/// seule en lit toutes les lignes, historique des 72 h compris. Le maximum de
/// **chaque statut** est la dernière entrée de sa plage d'index, lue
/// directement. Les statuts viennent de [`JobStatus::ALL`] : un statut ajouté
/// à l'enum est compté sans rien changer ici.
///
/// Paramètres numérotés, tous : `?2` (la guilde) sert plusieurs fois, et sqlx
/// ne sait pas mêler `?` et `?N`.
static INSERT_SQL: LazyLock<String> = LazyLock::new(|| {
    let highest_per_status = JobStatus::ALL
        .iter()
        .map(|status| {
            format!(
                "SELECT MAX(queue_position) AS highest FROM playback_jobs \
                 WHERE guild_id = ?2 AND status = '{}'",
                status.as_db_str()
            )
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    format!(
        "INSERT INTO playback_jobs ( \
            id, guild_id, media_asset_id, text, show_text, author_name, author_image, \
            duration_sec, duration_cs, source, status, resume_offset_sec, start_offset_cs, \
            last_playback_state_at, submission_date, execution_date, scheduled_at, \
            started_at, finished_at, queue_position \
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, \
            ?17, ?18, ?19, \
            (SELECT COALESCE(MAX(highest), 0) + 1 FROM ({highest_per_status})))"
    )
});

/// Ligne SQLite de `playback_jobs`.
#[derive(Debug, sqlx::FromRow)]
struct PlaybackJobRow {
    id: String,
    guild_id: String,
    media_asset_id: Option<String>,
    text: Option<String>,
    show_text: i64,
    author_name: Option<String>,
    author_image: Option<String>,
    duration_sec: i64,
    source: String,
    status: String,
    resume_offset_sec: i64,
    start_offset_cs: Option<i64>,
    duration_cs: Option<i64>,
    last_playback_state_at: Option<i64>,
    submission_date: i64,
    execution_date: i64,
    scheduled_at: i64,
    started_at: Option<i64>,
    finished_at: Option<i64>,
}

impl PlaybackJobRow {
    fn into_entity(self) -> DbResult<PlaybackJob> {
        Ok(PlaybackJob {
            id: decode(TABLE, "id", &self.id, PlaybackJobId::parse)?,
            guild_id: decode(TABLE, "guild_id", &self.guild_id, GuildId::parse)?,
            media_asset_id: decode_opt(
                TABLE,
                "media_asset_id",
                self.media_asset_id.as_deref(),
                MediaAssetId::parse,
            )?,
            text: self.text,
            show_text: from_bool(self.show_text),
            author_name: self.author_name,
            author_image: self.author_image,
            duration_sec: self.duration_sec,
            source: decode(TABLE, "source", &self.source, JobSource::from_db_str)?,
            status: decode(TABLE, "status", &self.status, JobStatus::from_db_str)?,
            resume_offset_sec: self.resume_offset_sec,
            start_offset_cs: self.start_offset_cs,
            duration_cs: self.duration_cs,
            last_playback_state_at: from_opt_ms(
                TABLE,
                "last_playback_state_at",
                self.last_playback_state_at,
            )?,
            submission_date: from_ms(TABLE, "submission_date", self.submission_date)?,
            execution_date: from_ms(TABLE, "execution_date", self.execution_date)?,
            scheduled_at: from_ms(TABLE, "scheduled_at", self.scheduled_at)?,
            started_at: from_opt_ms(TABLE, "started_at", self.started_at)?,
            finished_at: from_opt_ms(TABLE, "finished_at", self.finished_at)?,
        })
    }
}

/// Repository des jobs de lecture.
#[derive(Clone, Debug)]
pub struct PlaybackJobsRepository {
    pool: SqlitePool,
}

impl PlaybackJobsRepository {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Insère un job dans la file.
    ///
    /// Le job reçoit la position `MAX(queue_position) + 1` de sa guilde : il
    /// passe derrière les jobs déjà en file, y compris après un
    /// réordonnancement. Lecture du maximum et insertion sont une seule
    /// écriture : deux créations concurrentes ont des positions distinctes.
    pub async fn create(&self, job: &PlaybackJob) -> DbResult<()> {
        sqlx::query(INSERT_SQL.as_str())
            .bind(job.id.to_canonical())
            .bind(job.guild_id.as_str())
            .bind(job.media_asset_id.map(|id| id.to_canonical()))
            .bind(job.text.as_deref())
            .bind(to_bool(job.show_text))
            .bind(job.author_name.as_deref())
            .bind(job.author_image.as_deref())
            .bind(job.duration_sec)
            .bind(job.duration_cs)
            .bind(job.source.as_db_str())
            .bind(job.status.as_db_str())
            .bind(job.resume_offset_sec)
            .bind(job.start_offset_cs)
            .bind(to_opt_ms(job.last_playback_state_at))
            .bind(to_ms(job.submission_date))
            .bind(to_ms(job.execution_date))
            .bind(to_ms(job.scheduled_at))
            .bind(to_opt_ms(job.started_at))
            .bind(to_opt_ms(job.finished_at))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Récupère un job par identifiant.
    pub async fn get(&self, id: PlaybackJobId) -> DbResult<Option<PlaybackJob>> {
        let row = sqlx::query_as::<_, PlaybackJobRow>("SELECT * FROM playback_jobs WHERE id = ?")
            .bind(id.to_canonical())
            .fetch_optional(&self.pool)
            .await?;
        row.map(PlaybackJobRow::into_entity).transpose()
    }

    /// Réclame le prochain job éligible et le passe `PLAYING` en une seule
    /// requête atomique.
    ///
    /// Critères de sélection :
    /// - `status = 'PENDING'`, `scheduled_at <= now`, `finished_at IS NULL` ;
    /// - aucun autre job `PLAYING` pour la même guilde (invariant « au plus un
    ///   job en lecture par guilde ») ;
    /// - `guilds.busy_until` absent ou `<= now` (verrou anti-collision legacy) ;
    /// - ordre de la file `queue_position ASC`, puis `submission_date ASC`,
    ///   `id ASC` (départage).
    ///
    /// Retourne `None` si aucun job n'est éligible. Sûr en concurrence : la
    /// sélection et la mise à jour `PENDING → PLAYING` sont la même écriture
    /// SQLite (le perdant voit `None` ou un autre job).
    ///
    /// Les verrous SQLite transitoires (`SQLITE_BUSY`/`SQLITE_LOCKED`, dus à un
    /// autre écrivain — migrateur, sauvegarde, second processus) sont réessayés
    /// avec un backoff court via [`crate::with_busy_retry`] : un incident
    /// transitoire ne doit pas arrêter la boucle du scheduler. Une violation de
    /// l'index unique partiel `idx_playback_jobs_single_playing` (course entre
    /// deux instances) est traduite en `None`.
    pub async fn claim_next(&self, now: UtcDateTime) -> DbResult<Option<PlaybackJob>> {
        let now_ms = to_ms(now);
        let pool = self.pool.clone();
        let row = match crate::with_busy_retry(|| {
            let pool = pool.clone();
            async move {
                sqlx::query_as::<_, PlaybackJobRow>(
                    "UPDATE playback_jobs \
                     SET status = 'PLAYING', started_at = ? \
                     WHERE id = ( \
                         SELECT j.id FROM playback_jobs j \
                         WHERE j.status = 'PENDING' \
                           AND j.scheduled_at <= ? \
                           AND j.finished_at IS NULL \
                           AND NOT EXISTS ( \
                               SELECT 1 FROM playback_jobs busy \
                               WHERE busy.guild_id = j.guild_id AND busy.status = 'PLAYING' \
                           ) \
                           AND NOT EXISTS ( \
                               SELECT 1 FROM guilds g \
                               WHERE g.id = j.guild_id \
                                 AND g.busy_until IS NOT NULL \
                                 AND g.busy_until > ? \
                           ) \
                         ORDER BY j.queue_position ASC, j.submission_date ASC, j.id ASC \
                         LIMIT 1 \
                     ) \
                     AND status = 'PENDING' \
                     RETURNING *",
                )
                .bind(now_ms)
                .bind(now_ms)
                .bind(now_ms)
                .fetch_optional(&pool)
                .await
                .map_err(DbError::from)
            }
        })
        .await
        {
            Ok(row) => row,
            Err(error) if error.is_unique_violation() => return Ok(None),
            Err(error) => return Err(error),
        };
        row.map(PlaybackJobRow::into_entity).transpose()
    }

    /// Change le statut d'un job sans toucher aux dates de cycle de vie.
    ///
    /// Le passage à [`JobStatus::Playing`] est protégé par l'index unique
    /// partiel `idx_playback_jobs_single_playing` (migration 0002) : s'il existe
    /// déjà un job `PLAYING` pour la même guilde, l'écriture échoue et l'erreur
    /// est traduite en [`DbError::Domain`] (`DomainError::InvalidState`) plutôt
    /// qu'en erreur SQLite brute.
    ///
    /// Retourne `false` si le job n'existe pas.
    pub async fn set_status(&self, id: PlaybackJobId, status: JobStatus) -> DbResult<bool> {
        let result = sqlx::query("UPDATE playback_jobs SET status = ? WHERE id = ?")
            .bind(status.as_db_str())
            .bind(id.to_canonical())
            .execute(&self.pool)
            .await;
        match result {
            Ok(result) => Ok(result.rows_affected() > 0),
            Err(error) => {
                let error = DbError::from(error);
                if status == JobStatus::Playing && error.is_unique_violation() {
                    Err(DbError::Domain(DomainError::invalid_state(
                        "un autre job est déjà PLAYING pour cette guilde \
                         (index idx_playback_jobs_single_playing)",
                    )))
                } else {
                    Err(error)
                }
            }
        }
    }

    /// Termine un job : statut terminal (`DONE`/`FAILED`) + `finished_at`.
    ///
    /// `Err(DomainError::Validation)` si `status` n'est pas terminal.
    pub async fn finish(
        &self,
        id: PlaybackJobId,
        status: JobStatus,
        finished_at: UtcDateTime,
    ) -> DbResult<bool> {
        if !status.is_terminal() {
            return Err(DbError::Domain(DomainError::validation(
                "finish exige un statut DONE ou FAILED",
            )));
        }
        let result =
            sqlx::query("UPDATE playback_jobs SET status = ?, finished_at = ? WHERE id = ?")
                .bind(status.as_db_str())
                .bind(to_ms(finished_at))
                .bind(id.to_canonical())
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Liste les jobs en attente d'une guilde, dans l'ordre de la file
    /// (`queue_position ASC`, puis `submission_date ASC`, `id ASC`).
    pub async fn list_pending_by_guild(&self, guild_id: &GuildId) -> DbResult<Vec<PlaybackJob>> {
        let rows = sqlx::query_as::<_, PlaybackJobRow>(
            "SELECT * FROM playback_jobs WHERE guild_id = ? AND status = 'PENDING' \
             ORDER BY queue_position ASC, submission_date ASC, id ASC",
        )
        .bind(guild_id.as_str())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(PlaybackJobRow::into_entity).collect()
    }

    /// Liste les jobs `PLAYING` d'une guilde, du démarrage le plus ancien au
    /// plus récent (`started_at ASC`, puis `id ASC`).
    ///
    /// L'index `idx_playback_jobs_single_playing` en garantit au plus un ; la
    /// liste existe pour que le moteur puisse réparer l'anomalie.
    ///
    /// Un identifiant illisible est une erreur de validation du domaine. Un
    /// identifiant lisible mais non canonique est ignoré : toutes les écritures
    /// visent la forme canonique, aucune ne pourrait terminer ce job.
    pub async fn list_playing_by_guild(&self, guild_id: &GuildId) -> DbResult<Vec<PlaybackJob>> {
        let rows = sqlx::query_as::<_, PlaybackJobRow>(
            "SELECT * FROM playback_jobs WHERE guild_id = ? AND status = 'PLAYING' \
             ORDER BY started_at ASC, id ASC",
        )
        .bind(guild_id.as_str())
        .fetch_all(&self.pool)
        .await?;
        let mut jobs = Vec::with_capacity(rows.len());
        for row in rows {
            if PlaybackJobId::parse(&row.id)?.to_canonical() == row.id {
                jobs.push(row.into_entity()?);
            }
        }
        Ok(jobs)
    }

    /// Compte les jobs d'un statut donné (toutes guildes).
    pub async fn count_by_status(&self, status: JobStatus) -> DbResult<i64> {
        let count =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM playback_jobs WHERE status = ?")
                .bind(status.as_db_str())
                .fetch_one(&self.pool)
                .await?;
        Ok(count)
    }

    /// Supprime les jobs terminés `DONE`/`FAILED` dont `finished_at` est
    /// antérieur ou égal à `cutoff`.
    ///
    /// Retourne le nombre de jobs supprimés.
    pub async fn purge_done_before(&self, cutoff: UtcDateTime) -> DbResult<u64> {
        let result = sqlx::query(
            "DELETE FROM playback_jobs \
             WHERE status IN ('DONE', 'FAILED') \
               AND finished_at IS NOT NULL \
               AND finished_at <= ?",
        )
        .bind(to_ms(cutoff))
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// Persiste la date du dernier état de lecture reçu de l'overlay
    /// (`playback.state`).
    ///
    /// Le statut et `busy_until` de la guilde sont gérés par l'appelant
    /// (service).
    pub async fn set_playback_state(
        &self,
        id: PlaybackJobId,
        last_playback_state_at: UtcDateTime,
    ) -> DbResult<bool> {
        let result =
            sqlx::query("UPDATE playback_jobs SET last_playback_state_at = ? WHERE id = ?")
                .bind(to_ms(last_playback_state_at))
                .bind(id.to_canonical())
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Remet un job en attente de lecture (`PENDING`), avec une nouvelle date
    /// d'éligibilité.
    ///
    /// Efface `started_at`/`finished_at` et le marqueur de retrait
    /// (`removed_at`/`removed_by`, migration 0024) ; conserve les données
    /// auteur. La durée exacte et les offsets de départ sont remis à zéro : un
    /// job dispatché porte la durée déjà jouée et l'offset consommé, qu'un
    /// re-dispatch soustrairait une seconde fois. Le média est donc rejoué
    /// depuis le début. Utile pour relancer un job échoué ou rejouer le
    /// dernier média.
    pub async fn requeue(&self, id: PlaybackJobId, scheduled_at: UtcDateTime) -> DbResult<bool> {
        let result = sqlx::query(
            "UPDATE playback_jobs \
             SET status = 'PENDING', started_at = NULL, finished_at = NULL, \
                 removed_at = NULL, removed_by = NULL, duration_cs = NULL, \
                 start_offset_cs = NULL, resume_offset_sec = 0, scheduled_at = ? \
             WHERE id = ?",
        )
        .bind(to_ms(scheduled_at))
        .bind(id.to_canonical())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }
}
