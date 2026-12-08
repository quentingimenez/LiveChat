//! Rattrapage des médias déjà stockés : durées exactes, présence d'un son.
//!
//! # Durées exactes
//!
//! Les `MediaAsset` ingérés avant l'arrivée de `duration_cs` n'ont que leur
//! durée en secondes, arrondie à l'entier supérieur. Ce module sonde une fois
//! les fichiers encore présents, en arrière-plan au démarrage, et remplit
//! `duration_cs` pour que la lecture dispose de la durée réelle du fichier
//! (contrat « durées exactes »).
//!
//! Le rattrapage est idempotent : une seconde passe ne sonde plus rien tant que
//! toutes les lignes ont été remplies. Un fichier disparu ou un sondage en
//! échec laisse la ligne telle quelle, mais le curseur avance quand même :
//! les plus anciens échecs ne bloquent jamais les médias suivants. Le
//! démarrage du serveur n'échoue jamais à cause du rattrapage.
//!
//! # Présence d'un son
//!
//! La soundboard des membres ne propose que les médias qui ont un son
//! (`media_assets.has_audio`, migration 0032). La migration règle les audios et
//! les images ; seules les vidéos stockées avant elle attendent un verdict :
//! une passe les sonde une fois (`ffprobe`, piste audio), au démarrage et en
//! arrière-plan. Un fichier absent ou illisible reste sans verdict, donc hors de
//! la soundboard, et sera retenté au démarrage suivant ; le curseur par
//! identifiant empêche ces échecs de retenir les vidéos qui les suivent.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use lc_db::Db;
use lc_media::config::MediaConfig;
use lc_media::probe;
use lc_media::storage::MediaStorage;

use crate::app::AppState;
use crate::media::settings::media_config_for_state;

/// Médias sondés au plus par passe : borne le coût d'un démarrage.
const BACKFILL_MAX_ASSETS: usize = 10_000;
/// Taille d'un lot lu depuis la base.
const BACKFILL_BATCH: i64 = 50;

/// Sonde de durée, injectable pour les tests : un test n'a pas besoin de
/// `ffprobe`, et le rattrapage doit être testable sans fichier réel.
#[async_trait::async_trait]
pub(crate) trait DurationProbe: Send + Sync {
    /// Durée exacte du fichier en centisecondes, `None` s'il est illisible.
    async fn duration_cs(&self, path: &Path) -> Option<i64>;
}

/// `ffprobe`, avec le binaire configuré pour l'ingestion.
pub(crate) struct FfprobeDuration {
    ffprobe: PathBuf,
}

impl FfprobeDuration {
    fn new(config: &MediaConfig) -> Self {
        Self {
            ffprobe: config.tools.ffprobe.clone(),
        }
    }
}

#[async_trait::async_trait]
impl DurationProbe for FfprobeDuration {
    async fn duration_cs(&self, path: &Path) -> Option<i64> {
        match probe::probe(&self.ffprobe, path, probe::PROBE_TIMEOUT).await {
            Ok(probed) => probed.duration_cs(),
            Err(_) => None,
        }
    }
}

/// Sonde de la piste audio, injectable pour la même raison que
/// [`DurationProbe`].
#[async_trait::async_trait]
pub(crate) trait AudioProbe: Send + Sync {
    /// `Some(true)` si le fichier a une piste audio, `None` s'il est illisible.
    async fn has_audio(&self, path: &Path) -> Option<bool>;
}

#[async_trait::async_trait]
impl AudioProbe for FfprobeDuration {
    async fn has_audio(&self, path: &Path) -> Option<bool> {
        probe::probe(&self.ffprobe, path, probe::PROBE_TIMEOUT)
            .await
            .ok()
            .map(|probed| probed.has_audio)
    }
}

/// Contexte du rattrapage, construit depuis l'état de l'application.
pub struct BackfillContext {
    db: Db,
    storage: MediaStorage,
    probe: Arc<dyn DurationProbe>,
    audio_probe: Arc<dyn AudioProbe>,
}

/// Construit le contexte depuis l'état : sans base ni dossier de stockage
/// utilisable, il n'y a rien à rattraper.
pub fn context_for_state(state: &AppState) -> Option<BackfillContext> {
    let db = state.db.clone()?;
    let config = media_config_for_state(state);
    let ffprobe = Arc::new(FfprobeDuration::new(&config));
    Some(BackfillContext {
        db,
        storage: MediaStorage::new(&config.storage),
        probe: ffprobe.clone(),
        audio_probe: ffprobe,
    })
}

/// Bilan d'une passe, tel qu'il est journalisé au démarrage.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct BackfillReport {
    /// Fichiers sondés.
    pub probed: usize,
    /// Lignes dont la valeur sondée (`duration_cs`, `has_audio`) a été remplie.
    pub filled: usize,
    /// Médias laissés intacts (fichier absent, sonde en échec).
    pub failed: usize,
    /// Médias encore sans valeur à la fin de la passe.
    pub remaining: usize,
}

/// Remplit `duration_cs` et `has_audio` des médias `READY` qui ne les ont pas,
/// en arrière-plan : le démarrage n'attend jamais les sondages.
pub fn spawn_duration_backfill(state: &AppState) {
    let Some(context) = context_for_state(state) else {
        return;
    };
    tokio::spawn(async move {
        match backfill_durations(&context).await {
            Ok(report) => tracing::info!(
                probed = report.probed,
                filled = report.filled,
                failed = report.failed,
                remaining = report.remaining,
                "rattrapage des durées exactes terminé"
            ),
            Err(error) => {
                tracing::warn!(error = %error, "rattrapage des durées exactes impossible")
            }
        }
        match backfill_audio(&context).await {
            Ok(report) => tracing::info!(
                probed = report.probed,
                filled = report.filled,
                failed = report.failed,
                remaining = report.remaining,
                "rattrapage de la présence d'audio terminé"
            ),
            Err(error) => {
                tracing::warn!(error = %error, "rattrapage de la présence d'audio impossible")
            }
        }
    });
}

/// Une passe de rattrapage sur les vidéos `READY` sans verdict d'audio.
///
/// Même forme que [`backfill_durations`], avec un curseur par identifiant :
/// une vidéo dont le fichier manque ou ne se lit pas reste `NULL`, et le
/// curseur avance quand même.
pub(crate) async fn backfill_audio(context: &BackfillContext) -> lc_db::DbResult<BackfillReport> {
    backfill_audio_up_to(context, BACKFILL_MAX_ASSETS).await
}

/// [`backfill_audio`] avec une borne explicite, pour pouvoir la tester sans
/// dix mille médias.
async fn backfill_audio_up_to(
    context: &BackfillContext,
    max_assets: usize,
) -> lc_db::DbResult<BackfillReport> {
    let repo = context.db.media_assets();
    let mut report = BackfillReport::default();
    let mut cursor: Option<lc_domain::ids::MediaAssetId> = None;
    let attempted = |report: &BackfillReport| report.probed + report.failed;
    while attempted(&report) < max_assets {
        let batch = repo
            .list_unknown_audio_after(cursor, BACKFILL_BATCH)
            .await?;
        if batch.is_empty() {
            break;
        }
        let full_batch = batch.len() == usize::try_from(BACKFILL_BATCH).unwrap_or(usize::MAX);
        for asset in batch {
            if attempted(&report) >= max_assets {
                break;
            }
            cursor = Some(asset.id);
            let path = context
                .storage
                .resolve_reference(Path::new(&asset.storage_path));
            if !path.is_file() {
                tracing::warn!(
                    asset = %asset.id.to_canonical(),
                    path = %asset.storage_path,
                    "fichier absent : présence d'audio impossible"
                );
                report.failed += 1;
                continue;
            }
            report.probed += 1;
            match context.audio_probe.has_audio(&path).await {
                Some(has_audio) => {
                    if repo.set_has_audio(asset.id, has_audio).await? {
                        report.filled += 1;
                    }
                }
                None => {
                    tracing::warn!(
                        asset = %asset.id.to_canonical(),
                        "sondage de la présence d'audio en échec"
                    );
                    report.failed += 1;
                }
            }
        }
        if !full_batch {
            break;
        }
    }
    report.remaining = usize::try_from(repo.count_unknown_audio().await?).unwrap_or(usize::MAX);
    Ok(report)
}

/// Une passe de rattrapage sur les médias `READY` sans durée exacte.
///
/// La lecture est paginée par curseur keyset `(created_at, id)` : un média en
/// échec reste `NULL` et réapparaîtrait en tête de la page suivante, donc le
/// curseur avance après le dernier média du lot, sondé ou non. La passe
/// s'arrête quand la base ne renvoie plus rien ou après
/// [`BACKFILL_MAX_ASSETS`] tentatives.
pub(crate) async fn backfill_durations(
    context: &BackfillContext,
) -> lc_db::DbResult<BackfillReport> {
    let repo = context.db.media_assets();
    let mut report = BackfillReport::default();
    let mut cursor: Option<lc_domain::entities::MediaAsset> = None;
    let attempted = |report: &BackfillReport| report.probed + report.failed;
    while attempted(&report) < BACKFILL_MAX_ASSETS {
        let batch = match &cursor {
            Some(after) => {
                repo.list_missing_duration_cs_after(BACKFILL_BATCH, after)
                    .await?
            }
            None => repo.list_missing_duration_cs(BACKFILL_BATCH).await?,
        };
        if batch.is_empty() {
            break;
        }
        let full_batch = batch.len() == usize::try_from(BACKFILL_BATCH).unwrap_or(usize::MAX);
        for asset in batch {
            if attempted(&report) >= BACKFILL_MAX_ASSETS {
                break;
            }
            let path = context
                .storage
                .resolve_reference(Path::new(&asset.storage_path));
            if !path.is_file() {
                tracing::warn!(
                    asset = %asset.id.to_canonical(),
                    path = %asset.storage_path,
                    "fichier absent : durée exacte impossible"
                );
                report.failed += 1;
            } else {
                report.probed += 1;
                match context.probe.duration_cs(&path).await {
                    Some(duration_cs) if duration_cs > 0 => {
                        if repo.set_duration_cs(asset.id, duration_cs).await? {
                            report.filled += 1;
                        }
                    }
                    _ => {
                        tracing::warn!(
                            asset = %asset.id.to_canonical(),
                            "sondage de la durée exacte en échec"
                        );
                        report.failed += 1;
                    }
                }
            }
            // Le curseur avance même quand le média a échoué : sinon les
            // premiers échecs affameraient la boucle à chaque démarrage.
            cursor = Some(asset);
        }
        if !full_batch {
            break;
        }
    }
    report.remaining =
        usize::try_from(repo.count_missing_duration_cs().await?).unwrap_or(usize::MAX);
    Ok(report)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use lc_db::DbConfig;
    use lc_domain::entities::MediaAsset;
    use lc_domain::enums::{MediaKind, MediaStatus};
    use lc_domain::ids::MediaAssetId;
    use time::{Duration as TimeDuration, UtcDateTime};

    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        db: Db,
        storage: MediaStorage,
        now: UtcDateTime,
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("dossier temporaire");
        let db = Db::open(dir.path().join("test.db"), &DbConfig::default())
            .await
            .expect("base de test");
        let mut config = MediaConfig::default();
        config.storage.directory = dir.path().join("media");
        let storage = MediaStorage::new(&config.storage);
        storage.ensure().expect("racine de stockage");
        Fixture {
            _dir: dir,
            db,
            storage,
            now: UtcDateTime::now(),
        }
    }

    /// A `READY` asset stored under `file`, with the legacy whole seconds only.
    async fn asset(
        fixture: &Fixture,
        kind: MediaKind,
        duration_sec: Option<i64>,
        file: &str,
    ) -> MediaAsset {
        asset_at(fixture, kind, duration_sec, file, fixture.now).await
    }

    /// Same as [`asset`], with an explicit `created_at` to control the keyset
    /// order of the backfill.
    async fn asset_at(
        fixture: &Fixture,
        kind: MediaKind,
        duration_sec: Option<i64>,
        file: &str,
        created_at: UtcDateTime,
    ) -> MediaAsset {
        let asset = MediaAsset {
            id: MediaAssetId::new_v4(),
            source_hash: format!("test:durations:{}", MediaAssetId::new_v4().to_canonical()),
            source_url: file.to_owned(),
            source_title: None,
            kind,
            mime: "video/mp4".into(),
            duration_sec,
            duration_cs: None,
            width: None,
            height: None,
            is_vertical: false,
            crop: None,
            storage_path: file.to_owned(),
            size_bytes: 5,
            status: MediaStatus::Ready,
            error: None,
            last_accessed_at: created_at,
            expires_at: created_at + TimeDuration::hours(1),
            created_at,
        };
        fixture
            .db
            .media_assets()
            .insert(&asset)
            .await
            .expect("média inséré");
        asset
    }

    fn store(fixture: &Fixture, file: &str) {
        std::fs::write(fixture.storage.root().join(file), b"media").expect("fichier");
    }

    struct FakeProbe {
        duration_cs: Option<i64>,
        calls: AtomicUsize,
    }

    impl FakeProbe {
        fn returning(duration_cs: Option<i64>) -> Arc<Self> {
            Arc::new(Self {
                duration_cs,
                calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl DurationProbe for FakeProbe {
        async fn duration_cs(&self, _path: &Path) -> Option<i64> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.duration_cs
        }
    }

    fn context(fixture: &Fixture, probe: Arc<dyn DurationProbe>) -> BackfillContext {
        BackfillContext {
            db: fixture.db.clone(),
            storage: fixture.storage.clone(),
            probe,
            audio_probe: FakeAudioProbe::returning(&[]),
        }
    }

    /// Verdict of the sound probe by file name; a file not listed cannot be
    /// probed (`None`).
    struct FakeAudioProbe {
        verdicts: Vec<(String, bool)>,
        calls: AtomicUsize,
    }

    impl FakeAudioProbe {
        fn returning(verdicts: &[(&str, bool)]) -> Arc<Self> {
            Arc::new(Self {
                verdicts: verdicts
                    .iter()
                    .map(|(file, has_audio)| ((*file).to_owned(), *has_audio))
                    .collect(),
                calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl AudioProbe for FakeAudioProbe {
        async fn has_audio(&self, path: &Path) -> Option<bool> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let name = path.file_name()?.to_str()?;
            self.verdicts
                .iter()
                .find(|(file, _)| file == name)
                .map(|(_, has_audio)| *has_audio)
        }
    }

    fn audio_context(fixture: &Fixture, probe: Arc<dyn AudioProbe>) -> BackfillContext {
        BackfillContext {
            db: fixture.db.clone(),
            storage: fixture.storage.clone(),
            probe: FakeProbe::returning(None),
            audio_probe: probe,
        }
    }

    async fn has_audio_of(fixture: &Fixture, id: MediaAssetId) -> Option<bool> {
        fixture
            .db
            .media_assets()
            .has_audio(id)
            .await
            .expect("relecture")
    }

    async fn duration_cs_of(fixture: &Fixture, id: MediaAssetId) -> Option<i64> {
        fixture
            .db
            .media_assets()
            .get(id)
            .await
            .expect("relecture")
            .expect("média présent")
            .duration_cs
    }

    #[tokio::test]
    async fn le_rattrapage_remplit_la_duree_exacte_une_seule_fois() {
        let fixture = fixture().await;
        let audio = asset(&fixture, MediaKind::Audio, Some(7), "song.mp3").await;
        let video = asset(&fixture, MediaKind::Video, Some(4), "clip.mp4").await;
        // Une image n'a pas de durée exacte : le rattrapage ne la sonde pas.
        let image = asset(&fixture, MediaKind::Image, None, "photo.png").await;
        store(&fixture, "song.mp3");
        store(&fixture, "clip.mp4");
        store(&fixture, "photo.png");
        let probe = FakeProbe::returning(Some(101));
        let context = context(&fixture, probe.clone());

        let report = backfill_durations(&context).await.expect("passe");

        assert_eq!(
            report,
            BackfillReport {
                probed: 2,
                filled: 2,
                failed: 0,
                remaining: 0,
            }
        );
        assert_eq!(probe.calls(), 2, "une sonde par média audio/vidéo");
        for id in [audio.id, video.id] {
            assert_eq!(duration_cs_of(&fixture, id).await, Some(101));
            let stored = fixture
                .db
                .media_assets()
                .get(id)
                .await
                .expect("relecture")
                .expect("média présent");
            assert_eq!(stored.duration_sec, Some(2), "101 cs s'affiche 2 s");
        }
        assert_eq!(
            duration_cs_of(&fixture, image.id).await,
            None,
            "une image reste sans durée exacte"
        );

        // Seconde passe : plus rien à sonder, rien ne change.
        let second = backfill_durations(&context).await.expect("seconde passe");
        assert_eq!(second, BackfillReport::default());
        assert_eq!(probe.calls(), 2, "une seconde passe ne sonde aucun fichier");
    }

    #[tokio::test]
    async fn un_fichier_disparu_laisse_la_duree_en_secondes() {
        let fixture = fixture().await;
        let audio = asset(&fixture, MediaKind::Audio, Some(12), "gone.mp3").await;
        let probe = FakeProbe::returning(Some(601));
        let context = context(&fixture, probe.clone());

        let report = backfill_durations(&context).await.expect("passe");

        assert_eq!(
            report,
            BackfillReport {
                probed: 0,
                filled: 0,
                failed: 1,
                remaining: 1,
            }
        );
        assert_eq!(probe.calls(), 0, "un fichier absent n'est pas sondé");
        let stored = fixture
            .db
            .media_assets()
            .get(audio.id)
            .await
            .expect("relecture")
            .expect("média présent");
        assert_eq!(stored.duration_cs, None);
        assert_eq!(stored.duration_sec, Some(12));
    }

    #[tokio::test]
    async fn une_sonde_en_echec_laisse_la_ligne_intacte() {
        let fixture = fixture().await;
        let video = asset(&fixture, MediaKind::Video, Some(30), "broken.mp4").await;
        store(&fixture, "broken.mp4");
        let probe = FakeProbe::returning(None);
        let context = context(&fixture, probe.clone());

        let report = backfill_durations(&context).await.expect("passe");

        assert_eq!(
            report,
            BackfillReport {
                probed: 1,
                filled: 0,
                failed: 1,
                remaining: 1,
            }
        );
        assert_eq!(probe.calls(), 1);
        let stored = fixture
            .db
            .media_assets()
            .get(video.id)
            .await
            .expect("relecture")
            .expect("média présent");
        assert_eq!(stored.duration_cs, None);
        assert_eq!(stored.duration_sec, Some(30));
    }

    #[tokio::test]
    async fn le_rattrapage_atteint_les_medias_derriere_une_page_d_echecs() {
        let fixture = fixture().await;
        // Cinquante médias dont le fichier a disparu, créés avant le média
        // valide : sans curseur, la première page resterait bloquée sur eux et
        // le média valide ne serait jamais sondé.
        for index in 0..50 {
            let created_at = fixture.now + TimeDuration::seconds(index);
            asset_at(
                &fixture,
                MediaKind::Audio,
                Some(7),
                &format!("gone-{index}.mp3"),
                created_at,
            )
            .await;
        }
        let valid = asset_at(
            &fixture,
            MediaKind::Video,
            Some(4),
            "present.mp4",
            fixture.now + TimeDuration::seconds(50),
        )
        .await;
        store(&fixture, "present.mp4");
        let probe = FakeProbe::returning(Some(601));
        let context = context(&fixture, probe.clone());

        let report = backfill_durations(&context).await.expect("passe");

        assert_eq!(probe.calls(), 1, "seul le fichier présent est sondé");
        assert_eq!(
            report,
            BackfillReport {
                probed: 1,
                filled: 1,
                failed: 50,
                remaining: 50,
            },
            "le média valide est rattrapé dans la même passe"
        );
        assert_eq!(duration_cs_of(&fixture, valid.id).await, Some(601));
    }

    #[tokio::test]
    async fn le_rattrapage_de_l_audio_tranche_les_videos_une_seule_fois() {
        let fixture = fixture().await;
        let with_sound = asset(&fixture, MediaKind::Video, Some(4), "loud.mp4").await;
        let silent = asset(&fixture, MediaKind::Video, Some(4), "silent.mp4").await;
        // Not probed: an audio and an image are settled by their kind.
        let song = asset(&fixture, MediaKind::Audio, Some(7), "song.mp3").await;
        let picture = asset(&fixture, MediaKind::Image, None, "photo.png").await;
        for file in ["loud.mp4", "silent.mp4", "song.mp3", "photo.png"] {
            store(&fixture, file);
        }
        let probe = FakeAudioProbe::returning(&[("loud.mp4", true), ("silent.mp4", false)]);
        let context = audio_context(&fixture, probe.clone());

        let report = backfill_audio(&context).await.expect("passe");

        assert_eq!(
            report,
            BackfillReport {
                probed: 2,
                filled: 2,
                failed: 0,
                remaining: 0,
            }
        );
        assert_eq!(has_audio_of(&fixture, with_sound.id).await, Some(true));
        assert_eq!(has_audio_of(&fixture, silent.id).await, Some(false));
        assert_eq!(has_audio_of(&fixture, song.id).await, None);
        assert_eq!(has_audio_of(&fixture, picture.id).await, None);

        // A second pass probes nothing.
        let second = backfill_audio(&context).await.expect("seconde passe");
        assert_eq!(second, BackfillReport::default());
        assert_eq!(probe.calls(), 2);
    }

    #[tokio::test]
    async fn un_fichier_illisible_ou_absent_reste_sans_verdict() {
        let fixture = fixture().await;
        let gone = asset(&fixture, MediaKind::Video, Some(4), "gone.mp4").await;
        let broken = asset(&fixture, MediaKind::Video, Some(4), "broken.mp4").await;
        store(&fixture, "broken.mp4");
        // The probe knows no verdict for "broken.mp4".
        let probe = FakeAudioProbe::returning(&[]);
        let context = audio_context(&fixture, probe.clone());

        let report = backfill_audio(&context).await.expect("passe");

        assert_eq!(
            report,
            BackfillReport {
                probed: 1,
                filled: 0,
                failed: 2,
                remaining: 2,
            }
        );
        assert_eq!(probe.calls(), 1, "un fichier absent n'est pas sondé");
        assert_eq!(has_audio_of(&fixture, gone.id).await, None);
        assert_eq!(has_audio_of(&fixture, broken.id).await, None);
    }

    #[tokio::test]
    async fn le_rattrapage_de_l_audio_atteint_les_videos_derriere_une_page_d_echecs() {
        let fixture = fixture().await;
        // Fifty videos whose file is gone, then one that can be probed: the
        // cursor keeps the failures from holding the first page for ever.
        for index in 0..50 {
            asset(
                &fixture,
                MediaKind::Video,
                Some(4),
                &format!("gone-{index}.mp4"),
            )
            .await;
        }
        let valid = asset(&fixture, MediaKind::Video, Some(4), "present.mp4").await;
        store(&fixture, "present.mp4");
        let probe = FakeAudioProbe::returning(&[("present.mp4", true)]);
        let context = audio_context(&fixture, probe.clone());

        let report = backfill_audio(&context).await.expect("passe");

        assert_eq!(
            report,
            BackfillReport {
                probed: 1,
                filled: 1,
                failed: 50,
                remaining: 50,
            }
        );
        assert_eq!(has_audio_of(&fixture, valid.id).await, Some(true));
    }

    #[tokio::test]
    async fn le_rattrapage_de_l_audio_s_arrete_a_sa_borne() {
        let fixture = fixture().await;
        for index in 0..7 {
            let file = format!("clip-{index}.mp4");
            asset(&fixture, MediaKind::Video, Some(4), &file).await;
            store(&fixture, &file);
        }
        let verdicts: Vec<(String, bool)> = (0..7)
            .map(|index| (format!("clip-{index}.mp4"), true))
            .collect();
        let listed: Vec<(&str, bool)> = verdicts
            .iter()
            .map(|(name, value)| (name.as_str(), *value))
            .collect();
        let probe = FakeAudioProbe::returning(&listed);
        let context = audio_context(&fixture, probe.clone());

        let report = backfill_audio_up_to(&context, 3).await.expect("passe");

        assert_eq!(
            report,
            BackfillReport {
                probed: 3,
                filled: 3,
                failed: 0,
                remaining: 4,
            }
        );
        assert_eq!(probe.calls(), 3, "la passe s'arrête à la borne");
        // The next pass takes up where the cap stopped it.
        let next = backfill_audio_up_to(&context, 3)
            .await
            .expect("passe suivante");
        assert_eq!((next.probed, next.remaining), (3, 1));
    }

    const LOUD_VIDEO_JSON: &str = r#"{"streams":[{"codec_type":"video","codec_name":"h264","width":640,"height":360},{"codec_type":"audio","codec_name":"aac"}],"format":{"duration":"4.0","format_name":"mov,mp4,m4a,3gp,3g2,mj2"}}"#;
    const SILENT_VIDEO_JSON: &str = r#"{"streams":[{"codec_type":"video","codec_name":"h264","width":640,"height":360}],"format":{"duration":"4.0","format_name":"mov,mp4,m4a,3gp,3g2,mj2"}}"#;

    /// A minimal `ffprobe` test double printing `json` on stdout.
    fn fake_ffprobe(directory: &Path, json: &str) -> PathBuf {
        #[cfg(windows)]
        {
            let path = directory.join("fake-ffprobe.cmd");
            std::fs::write(&path, format!("@echo off\r\necho {json}\r\n")).expect("fake ffprobe");
            path
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let path = directory.join("fake-ffprobe.sh");
            std::fs::write(&path, format!("#!/bin/sh\nprintf '%s\\n' '{json}'\n"))
                .expect("fake ffprobe");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("fake ffprobe permissions");
            path
        }
    }

    #[tokio::test]
    async fn ffprobe_dit_si_un_fichier_a_du_son() {
        let fixture = fixture().await;
        let dir = fixture._dir.path().to_path_buf();
        let clip = dir.join("clip.mp4");
        std::fs::write(&clip, b"media").expect("fichier");

        let loud = FfprobeDuration {
            ffprobe: fake_ffprobe(&dir, LOUD_VIDEO_JSON),
        };
        assert_eq!(loud.has_audio(&clip).await, Some(true));
        let silent = FfprobeDuration {
            ffprobe: fake_ffprobe(&dir, SILENT_VIDEO_JSON),
        };
        assert_eq!(silent.has_audio(&clip).await, Some(false));
        let broken = FfprobeDuration {
            ffprobe: fake_ffprobe(&dir, "not json at all"),
        };
        assert_eq!(broken.has_audio(&clip).await, None, "sortie illisible");
        let missing = FfprobeDuration {
            ffprobe: dir.join("no-such-ffprobe"),
        };
        assert_eq!(missing.has_audio(&clip).await, None, "binaire absent");
    }

    #[tokio::test]
    async fn le_demarrage_tranche_le_son_des_videos_d_avant() {
        let fixture = fixture().await;
        let dir = fixture._dir.path().to_path_buf();
        let loud = asset(&fixture, MediaKind::Video, Some(4), "loud.mp4").await;
        store(&fixture, "loud.mp4");
        let probe = fake_ffprobe(&dir, LOUD_VIDEO_JSON);
        let config = crate::config::Config::from_pairs(vec![
            ("API_URL".to_owned(), "http://127.0.0.1:8099".to_owned()),
            (
                "MEDIA_URL_SECRET".to_owned(),
                "secret-test-backfill".to_owned(),
            ),
            (
                "MEDIA_STORAGE_DIR".to_owned(),
                fixture.storage.root().to_string_lossy().into_owned(),
            ),
            (
                "FFPROBE_BINARY".to_owned(),
                probe.to_string_lossy().into_owned(),
            ),
        ])
        .expect("configuration de test");
        let state = AppState::new(
            Arc::new(config),
            Some(fixture.db.clone()),
            crate::shutdown::Shutdown::detached(),
        );

        assert!(context_for_state(&state).is_some(), "il y a une base");
        spawn_duration_backfill(&state);

        let mut verdict = None;
        for _ in 0..200 {
            verdict = has_audio_of(&fixture, loud.id).await;
            if verdict.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(
            verdict,
            Some(true),
            "le rattrapage a tranché en arrière-plan"
        );
    }
}
