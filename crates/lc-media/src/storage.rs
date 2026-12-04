//! Stockage content-addressed des médias normalisés.
//!
//! La racine est `MEDIA_STORAGE_DIR` (défaut `./data/media`) ; chaque source est
//! matérialisée par une base `<racine>/<source_hash>` puis une variante
//! `<racine>/<source_hash>.<extension>`. Les fonctions d'ici ne touchent jamais
//! la base de données : elles gèrent uniquement les fichiers.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use lc_domain::MediaKind;

use crate::config::StorageConfig;
use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::source::{extension_from_mime, mime_from_extension};

/// Extension de repli quand le type MIME est inconnu.
pub const FALLBACK_EXTENSION: &str = "bin";

/// Fichier présent dans le stockage média.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredVariant {
    /// Chemin absolu du fichier.
    pub path: PathBuf,
    /// Taille en octets.
    pub size_bytes: u64,
    /// Date de dernière modification, en millisecondes epoch UTC.
    pub modified_ms: i64,
}

/// Racine de stockage des médias normalisés.
#[derive(Clone, Debug)]
pub struct MediaStorage {
    root: PathBuf,
}

impl MediaStorage {
    /// Construit le stockage depuis la configuration.
    pub fn new(config: &StorageConfig) -> Self {
        Self {
            root: config.directory.clone(),
        }
    }

    /// Construit le stockage depuis une racine explicite.
    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Racine du stockage.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Crée la racine si nécessaire.
    pub fn ensure(&self) -> MediaResult<()> {
        fs::create_dir_all(&self.root).map_err(|error| {
            MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "création du stockage média",
                &error,
            )
        })
    }

    /// Crée la racine puis vérifie qu'elle se canonicalise.
    ///
    /// Confinement *fail-closed* (AUD-A2-003/A4-014) : une racine absente ou non
    /// canonicalisable fait échouer l'ingestion au lieu de laisser le pipeline
    /// écrire/relire depuis un chemin arbitraire.
    pub fn ensure_canonical(&self) -> MediaResult<PathBuf> {
        self.ensure()?;
        self.canonical_root()
    }

    /// Canonicalise la racine de stockage (échec explicite si impossible).
    pub fn canonical_root(&self) -> MediaResult<PathBuf> {
        fs::canonicalize(&self.root).map_err(|error| {
            MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "racine média non canonicalisable (confinement du stockage)",
                &error,
            )
        })
    }

    /// Base de stockage (sans extension) d'une source.
    pub fn output_base_path(&self, source_hash: &str) -> PathBuf {
        self.root.join(sanitize_hash(source_hash))
    }

    /// Base (without extension) where a conversion writes before it is
    /// published: `<root>/unpublished-<seq>-<hash>`, unique in the process.
    ///
    /// Its files do not start with `<hash>.`, so they are no variant of the
    /// source: nothing serves them, and another ingestion of the source does
    /// not remove them. Left by a crash, they are orphans that the purge
    /// removes after its grace period.
    pub fn unpublished_base_path(&self, source_hash: &str) -> PathBuf {
        let sequence = STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        self.root.join(format!(
            "unpublished-{sequence:08x}-{}",
            sanitize_hash(source_hash)
        ))
    }

    /// Chemin complet d'une variante à partir de son type MIME.
    pub fn output_path(&self, source_hash: &str, mime: &str) -> PathBuf {
        let extension = extension_from_mime(mime).unwrap_or(FALLBACK_EXTENSION);
        self.variant_path(source_hash, extension)
    }

    /// Chemin complet d'une variante à partir de son extension.
    pub fn variant_path(&self, source_hash: &str, extension: &str) -> PathBuf {
        let normalized = extension
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
        let extension = if normalized.is_empty() {
            FALLBACK_EXTENSION.to_string()
        } else {
            normalized
        };
        self.output_base_path(source_hash).with_extension(extension)
    }

    /// Variantes existantes d'une source (préfixe `<hash>.`).
    pub fn variant_paths(&self, source_hash: &str) -> MediaResult<Vec<PathBuf>> {
        let prefix = format!("{}.", sanitize_hash(source_hash));
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "lecture du stockage média",
                    &error,
                ));
            }
        };
        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| {
                MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "lecture du stockage média",
                    &error,
                )
            })?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.starts_with(&prefix) {
                paths.push(entry.path());
            }
        }
        paths.sort();
        Ok(paths)
    }

    /// Résout une référence de stockage sous la racine média.
    ///
    /// Les lignes importées du legacy peuvent porter un `storage_path` relatif
    /// (`./data/media/<hash>.mp4`) : il doit être interprété relativement à la
    /// racine du stockage, **jamais** au répertoire courant du processus
    /// (AUD-V2-S-002). Les variantes sont plates sous la racine : on ne garde
    /// donc que le nom de fichier.
    pub fn resolve_reference(&self, path: &Path) -> PathBuf {
        resolve_storage_reference(&self.root, path)
    }

    /// Résout et confine un chemin de stockage sans suivre les liens.
    ///
    /// Retourne le chemin canonique à supprimer, ou `None` (après un `warn`)
    /// si la cible est un lien symbolique, sort de la racine ou n'existe pas :
    /// une suppression hors confinement est toujours refusée (AUD-V2-S-001/002).
    fn confined_path(&self, path: &Path) -> MediaResult<Option<PathBuf>> {
        let resolved = self.resolve_reference(path);
        if resolved.as_os_str().is_empty() {
            return Ok(None);
        }
        match fs::symlink_metadata(&resolved) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    tracing::warn!(
                        path = %resolved.display(),
                        "suppression média refusée : lien symbolique"
                    );
                    return Ok(None);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "inspection du fichier média",
                    &error,
                ));
            }
        }
        let canonical = fs::canonicalize(&resolved).map_err(|error| {
            MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "canonicalisation du fichier média",
                &error,
            )
        })?;
        let root = fs::canonicalize(&self.root).map_err(|error| {
            MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "canonicalisation de la racine média",
                &error,
            )
        })?;
        if !canonical.starts_with(&root) {
            tracing::warn!(
                path = %canonical.display(),
                root = %root.display(),
                "suppression média refusée : chemin hors de la racine de stockage"
            );
            return Ok(None);
        }
        Ok(Some(canonical))
    }

    /// Supprime toutes les variantes existantes d'une source (sous confinement).
    pub fn remove_variants(&self, source_hash: &str) -> MediaResult<usize> {
        let mut removed = 0;
        for path in self.variant_paths(source_hash)? {
            if self.remove_path(&path)? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Supprime les variantes d'une source autres que `keep` (sous confinement).
    ///
    /// Appelée **après** la publication atomique de la nouvelle variante : les
    /// anciennes extensions d'un même `source_hash` ne doivent jamais être
    /// effacées avant que le remplaçant soit sur disque (AUD-A4-007).
    ///
    /// Les images compagnes (`<hash>.cover.jpg|png`, miniatures de plateforme et
    /// pochettes) ne sont pas des variantes du média : elles sont conservées.
    /// Sans cela, une nouvelle ingestion du même lien efface la seule image que
    /// le board affiche encore.
    pub fn remove_other_variants(&self, source_hash: &str, keep: &Path) -> MediaResult<usize> {
        let keep = std::fs::canonicalize(keep).unwrap_or_else(|_| keep.to_path_buf());
        let cover_prefix = format!("{}.cover.", sanitize_hash(source_hash));
        let mut removed = 0;
        for path in self.variant_paths(source_hash)? {
            let is_cover = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&cover_prefix));
            if is_cover {
                continue;
            }
            let candidate = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if candidate == keep {
                continue;
            }
            if self.remove_path(&path)? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Supprime un fichier s'il existe, **uniquement sous la racine média**.
    pub fn remove_path(&self, path: &Path) -> MediaResult<bool> {
        let Some(confined) = self.confined_path(path)? else {
            return Ok(false);
        };
        classify_removal(fs::remove_file(&confined))
    }

    /// Publie atomiquement `staged` sous `final_path` (rename même volume).
    ///
    /// Le fichier temporaire est supprimé en cas d'échec ; `final_path` n'est
    /// jamais tronqué ni partiellement écrit (AUD-A4-007). Le `fsync` est
    /// best-effort : les systèmes de fichiers Windows refusent l'ouverture d'un
    /// répertoire en tant que fichier, ce n'est donc pas une erreur.
    pub fn commit_file(staged: &Path, final_path: &Path) -> MediaResult<()> {
        if let Some(parent) = final_path.parent() {
            if let Err(error) = fs::create_dir_all(parent) {
                let _removed = fs::remove_file(staged);
                return Err(MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "création du stockage",
                    &error,
                ));
            }
        }
        if let Ok(file) = fs::File::open(staged) {
            let _synced = file.sync_all();
        }
        if let Err(error) = fs::rename(staged, final_path) {
            let _removed = fs::remove_file(staged);
            return Err(MediaError::from_io(
                MediaErrorCode::DownloadFailed,
                "publication atomique du fichier média",
                &error,
            ));
        }
        if let Some(parent) = final_path.parent() {
            if let Ok(directory) = fs::File::open(parent) {
                let _synced = directory.sync_all();
            }
        }
        Ok(())
    }

    /// Taille d'un fichier en octets.
    pub fn file_size(path: &Path) -> MediaResult<u64> {
        let metadata = fs::metadata(path).map_err(|error| {
            MediaError::from_io(
                MediaErrorCode::InvalidMedia,
                "taille du fichier média",
                &error,
            )
        })?;
        Ok(metadata.len())
    }

    /// Liste les variantes stockées avec leur taille et date de modification.
    pub fn list_variants(&self) -> MediaResult<Vec<StoredVariant>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "lecture du stockage média",
                    &error,
                ));
            }
        };
        let mut variants = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| {
                MediaError::from_io(
                    MediaErrorCode::DownloadFailed,
                    "lecture du stockage média",
                    &error,
                )
            })?;
            // Ne jamais suivre un lien symbolique : la purge ne doit ni lister
            // ni supprimer la cible d'un lien (AUD-V2-S-001).
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() || !file_type.is_file() {
                continue;
            }
            let path = entry.path();
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            variants.push(StoredVariant {
                path,
                size_bytes: metadata.len(),
                modified_ms: metadata
                    .modified()
                    .ok()
                    .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                    .map(|duration| duration.as_millis() as i64)
                    .unwrap_or_else(now_ms),
            });
        }
        variants.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(variants)
    }

    /// Type MIME attendu pour le fichier d'une variante.
    pub fn mime_for_path(path: &Path) -> Option<&'static str> {
        let extension = path.extension()?.to_str()?;
        mime_from_extension(extension)
    }

    /// Type de média attendu pour une extension.
    pub fn kind_for_extension(extension: &str) -> Option<MediaKind> {
        mime_from_extension(extension).and_then(crate::source::kind_from_mime)
    }
}

/// Séquence des fichiers de transit (`<stem>.tmp-<seq>.<ext>`).
static STAGING_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Chemin de transit d'une variante finale, dans le même répertoire.
///
/// L'extension est conservée (ffmpeg choisit le conteneur d'après elle) et le
/// préfixe `.tmp-` permet au worker de purge (AUD-A4-008) de reconnaître les
/// fichiers de transit laissés par un arrêt brutal.
pub fn staged_path(final_path: &Path) -> PathBuf {
    let sequence = STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let extension = final_path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or(FALLBACK_EXTENSION);
    let stem = final_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("media");
    let name = format!("{stem}.tmp-{sequence:08x}.{extension}");
    match final_path.parent() {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
    }
}

/// Indique si un nom de fichier correspond à un fichier de transit
/// (`<stem>.tmp-<seq:08x>.<ext>`) laissé par une ingestion interrompue.
pub fn is_staged_file_name(name: &str) -> bool {
    let Some(extension_index) = name.rfind('.') else {
        return false;
    };
    let stem = &name[..extension_index];
    let Some(marker_index) = stem.rfind(".tmp-") else {
        return false;
    };
    let sequence = &stem[marker_index + ".tmp-".len()..];
    sequence.len() == 8
        && sequence
            .chars()
            .all(|character| character.is_ascii_hexdigit())
}

/// Nettoie un hash pour en faire un nom de fichier sûr (aucun séparateur).
pub fn sanitize_hash(hash: &str) -> String {
    let mut sanitized = String::with_capacity(hash.len());
    for character in hash.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
            sanitized.push(character.to_ascii_lowercase());
        } else {
            sanitized.push('_');
        }
    }
    if sanitized.is_empty() {
        "unknown".to_string()
    } else {
        sanitized
    }
}

/// Classe le résultat d'un `remove_file` sous confinement.
///
/// Un fichier disparu entre [`MediaStorage::confined_path`] et l'appel est un
/// succès idempotent (`false`) : un autre worker a déjà fait la suppression.
/// Tout autre échec est remonté (permission, chemin invalide…).
fn classify_removal(result: std::io::Result<()>) -> MediaResult<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(MediaError::from_io(
            MediaErrorCode::DownloadFailed,
            "suppression d'un fichier média",
            &error,
        )),
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

/// Résout une référence de stockage (`media_assets.storage_path`) sous `root`.
///
/// Un chemin absolu est gardé tel quel ; un chemin relatif hérité du legacy est
/// ramené à son nom de fichier sous la racine (les variantes sont plates). Le
/// legacy tournait sous Windows : `data\media\<hash>.mp4` doit donner le même
/// nom de fichier sous Linux, où `\` n'est pas un séparateur (sinon la purge
/// prend le fichier référencé pour un orphelin).
pub fn resolve_storage_reference(root: &Path, reference: &Path) -> PathBuf {
    if reference.is_absolute() {
        return reference.to_path_buf();
    }
    let raw = reference.to_string_lossy();
    match raw.rsplit(['/', '\\']).next() {
        Some(name) if !name.is_empty() && name != "." && name != ".." => root.join(name),
        _ => root.to_path_buf(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn resolves_legacy_references_with_either_separator() {
        let root = std::env::temp_dir().join("lc-media-root");
        assert_eq!(
            resolve_storage_reference(&root, Path::new("data\\media\\a.mp4")),
            root.join("a.mp4")
        );
        assert_eq!(
            resolve_storage_reference(&root, Path::new("./data/media/b.mp4")),
            root.join("b.mp4")
        );
        assert_eq!(
            resolve_storage_reference(&root, Path::new("c.mp4")),
            root.join("c.mp4")
        );
        assert_eq!(
            resolve_storage_reference(&root, Path::new("data\\..")),
            root
        );
        let absolute = root.join("d.mp4");
        assert_eq!(resolve_storage_reference(&root, &absolute), absolute);
    }

    #[test]
    fn builds_content_addressed_paths() {
        let storage = MediaStorage::from_root("data/media");
        assert_eq!(
            storage.output_base_path("abc123"),
            PathBuf::from("data/media").join("abc123")
        );
        assert_eq!(
            storage.variant_path("abc123", ".MP4"),
            PathBuf::from("data/media").join("abc123.mp4")
        );
        assert_eq!(
            storage.output_path("abc123", "audio/mpeg"),
            PathBuf::from("data/media").join("abc123.mp3")
        );
        assert_eq!(
            storage.output_path("abc123", "application/octet-stream"),
            PathBuf::from("data/media").join("abc123.bin")
        );
    }

    #[test]
    fn sanitizes_hash_for_file_names() {
        assert_eq!(sanitize_hash("AbC-12_3"), "abc-12_3");
        assert_eq!(sanitize_hash("../evil"), "___evil");
        assert_eq!(sanitize_hash("a/b\\c"), "a_b_c");
        assert_eq!(sanitize_hash(""), "unknown");
        assert_eq!(sanitize_hash("é"), "_");
    }

    #[test]
    fn ensure_and_variant_lifecycle() {
        let directory = tempfile::TempDir::new().unwrap();
        let storage = MediaStorage::from_root(directory.path().join("media"));
        storage.ensure().unwrap();
        assert!(storage.root().is_dir());
        let mp4 = storage.variant_path("hash1", "mp4");
        let mp3 = storage.variant_path("hash1", "mp3");
        fs::write(&mp4, b"video").unwrap();
        fs::write(&mp3, b"audio").unwrap();
        fs::write(storage.variant_path("hash2", "png"), b"image").unwrap();
        let variants = storage.variant_paths("hash1").unwrap();
        assert_eq!(variants.len(), 2);
        assert!(variants.contains(&mp4));
        assert_eq!(MediaStorage::file_size(&mp4).unwrap(), 5);
        assert_eq!(storage.remove_variants("hash1").unwrap(), 2);
        assert!(storage.variant_paths("hash1").unwrap().is_empty());
        assert_eq!(storage.remove_variants("inconnu").unwrap(), 0);
        assert!(storage.remove_path(&mp4).unwrap().eq(&false));
        assert!(!storage.remove_path(&mp3).unwrap());
        let listed = storage.list_variants().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].size_bytes, 5);
        assert!(listed[0].modified_ms > 0);
    }

    #[test]
    fn root_creation_and_empty_lists() {
        let directory = tempfile::TempDir::new().unwrap();
        let storage = MediaStorage::from_root(directory.path().join("absent"));
        assert!(storage.variant_paths("hash").unwrap().is_empty());
        assert!(storage.list_variants().unwrap().is_empty());
        storage.ensure().unwrap();
        assert!(storage.list_variants().unwrap().is_empty());
    }

    #[test]
    fn maps_extensions_to_mime_and_kind() {
        assert_eq!(
            MediaStorage::mime_for_path(Path::new("a/b.mp4")),
            Some("video/mp4")
        );
        assert_eq!(
            MediaStorage::kind_for_extension("mp3"),
            Some(MediaKind::Audio)
        );
        assert_eq!(MediaStorage::kind_for_extension("inconnu"), None);
        assert_eq!(
            MediaStorage::mime_for_path(Path::new("sans_extension")),
            None
        );
    }

    #[test]
    fn canonical_root_is_fail_closed() {
        let directory = tempfile::TempDir::new().unwrap();
        let absent = MediaStorage::from_root(directory.path().join("absent"));
        assert!(absent.canonical_root().is_err());
        let canonical = absent.ensure_canonical().expect("racine créée");
        assert!(canonical.is_absolute());
        assert_eq!(absent.canonical_root().unwrap(), canonical);
    }

    #[test]
    fn staged_path_preserves_extension_and_stays_sibling() {
        let final_path = Path::new("data/media/hash.mp4");
        let staged = staged_path(final_path);
        assert_eq!(staged.parent(), final_path.parent());
        assert_eq!(staged.extension().and_then(|ext| ext.to_str()), Some("mp4"));
        let name = staged.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("hash.tmp-"), "nom de transit : {name}");
        assert_ne!(staged_path(final_path), staged_path(final_path));
    }

    #[test]
    fn staged_file_names_are_recognized() {
        assert!(is_staged_file_name("hash.tmp-0000000a.mp4"));
        assert!(is_staged_file_name("7f8e9a.tmp-00000001.mp3"));
        assert!(!is_staged_file_name("hash.mp4"));
        assert!(!is_staged_file_name("hash.tmp-1.mp4"));
        assert!(!is_staged_file_name("hash.tmp-0000000a"));
        assert!(!is_staged_file_name("hash.tmp-zzzzzzzz.mp4"));
    }

    #[test]
    fn commit_file_publishes_atomically_and_removes_failed_staging() {
        let directory = tempfile::TempDir::new().unwrap();
        let staged = directory.path().join("hash.tmp-0000.mp4");
        let final_path = directory.path().join("hash.mp4");
        fs::write(&staged, b"contenu normalise").unwrap();

        MediaStorage::commit_file(&staged, &final_path).unwrap();
        assert!(!staged.exists());
        assert_eq!(fs::read(&final_path).unwrap(), b"contenu normalise");

        // Échec : destination dans un répertoire inexistant impossible à créer
        // (un fichier occupe le chemin parent) → le transit est nettoyé.
        let blocker = directory.path().join("blocker");
        fs::write(&blocker, b"fichier").unwrap();
        let staged = directory.path().join("autre.tmp-0001.mp4");
        fs::write(&staged, b"x").unwrap();
        let invalid_final = blocker.join("nested").join("hash.mp4");
        assert!(MediaStorage::commit_file(&staged, &invalid_final).is_err());
        assert!(!staged.exists());
    }

    #[test]
    fn remove_other_variants_keeps_the_published_file() {
        let directory = tempfile::TempDir::new().unwrap();
        let storage = MediaStorage::from_root(directory.path().join("media"));
        storage.ensure().unwrap();
        let keep = storage.variant_path("hash", "mp4");
        let stale = storage.variant_path("hash", "mp3");
        fs::write(&keep, b"video").unwrap();
        fs::write(&stale, b"audio").unwrap();

        assert_eq!(storage.remove_other_variants("hash", &keep).unwrap(), 1);
        assert!(keep.exists());
        assert!(!stale.exists());
    }

    /// A cover is not a stale variant of the media: re-ingesting the same link
    /// publishes a new media file and must leave the picture alone (the board
    /// still points at it).
    #[test]
    fn remove_other_variants_keeps_the_cover_image() {
        let directory = tempfile::TempDir::new().unwrap();
        let storage = MediaStorage::from_root(directory.path().join("media"));
        storage.ensure().unwrap();
        let keep = storage.variant_path("hash", "mp4");
        let stale = storage.variant_path("hash", "mp3");
        let cover = storage.variant_path("hash", "cover.jpg");
        fs::write(&keep, b"video").unwrap();
        fs::write(&stale, b"audio").unwrap();
        fs::write(&cover, b"image").unwrap();

        assert_eq!(storage.remove_other_variants("hash", &keep).unwrap(), 1);
        assert!(keep.exists());
        assert!(!stale.exists());
        assert!(
            cover.exists(),
            "la miniature doit survivre à la ré-ingestion"
        );
    }

    #[cfg(windows)]
    fn create_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_file(target, link)
    }

    #[cfg(unix)]
    fn create_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[test]
    fn remove_path_refuses_paths_outside_storage_root() {
        let directory = tempfile::TempDir::new().unwrap();
        let storage = MediaStorage::from_root(directory.path().join("media"));
        storage.ensure().unwrap();
        let outside = directory.path().join("outside.mp4");
        fs::write(&outside, b"secret").unwrap();

        assert!(!storage.remove_path(&outside).unwrap());
        assert!(outside.exists());
    }

    #[test]
    fn remove_path_refuses_symbolic_links_and_keeps_the_target() {
        let directory = tempfile::TempDir::new().unwrap();
        let storage = MediaStorage::from_root(directory.path().join("media"));
        storage.ensure().unwrap();
        let target = directory.path().join("target.mp4");
        fs::write(&target, b"secret").unwrap();
        let link = storage.root().join("innocent.mp4");
        if create_symlink(&target, &link).is_err() {
            // Création de lien symbolique refusée (privilège Windows) : le
            // scénario n'est pas reproductible sur cette machine.
            return;
        }

        assert!(!storage.remove_path(&link).unwrap());
        assert!(link.exists());
        assert!(target.exists());
    }

    #[test]
    fn list_variants_ignores_symbolic_links() {
        let directory = tempfile::TempDir::new().unwrap();
        let storage = MediaStorage::from_root(directory.path().join("media"));
        storage.ensure().unwrap();
        let target = directory.path().join("target.mp4");
        fs::write(&target, b"secret").unwrap();
        let link = storage.root().join("innocent.mp4");
        if create_symlink(&target, &link).is_err() {
            return;
        }

        assert!(storage.list_variants().unwrap().is_empty());
    }

    #[test]
    fn relative_references_are_resolved_against_the_storage_root() {
        let directory = tempfile::TempDir::new().unwrap();
        let root = directory.path().join("media");
        let storage = MediaStorage::from_root(&root);

        assert_eq!(
            storage.resolve_reference(Path::new("./data/media/hash.mp4")),
            root.join("hash.mp4")
        );
        assert_eq!(
            storage.resolve_reference(Path::new("hash.mp4")),
            root.join("hash.mp4")
        );
        let absolute = std::env::temp_dir().join("hash.mp4");
        assert_eq!(storage.resolve_reference(&absolute), absolute);
    }

    #[test]
    fn storage_root_that_is_a_file_surfaces_the_error() {
        let directory = tempfile::TempDir::new().unwrap();
        let root = directory.path().join("media");
        fs::write(&root, b"pas un dossier").unwrap();
        let storage = MediaStorage::from_root(&root);

        // Seule une racine absente est un stockage vide ; une racine invalide
        // doit faire échouer la lecture au lieu de masquer le problème.
        assert!(storage.variant_paths("hash").is_err());
        assert!(storage.list_variants().is_err());
    }

    #[test]
    fn confined_path_surfaces_invalid_os_paths() {
        // Un chemin OS invalide (NUL) produit `InvalidInput`, pas `NotFound` :
        // il ne doit pas être traité comme un fichier déjà absent.
        let storage = MediaStorage::from_root("invalid\0root");

        assert!(storage.remove_path(Path::new("hash.mp4")).is_err());
    }

    #[test]
    fn removal_classifies_missing_files_and_surfaces_other_errors() {
        assert!(classify_removal(Ok(())).unwrap());
        assert!(
            !classify_removal(Err(std::io::Error::from(std::io::ErrorKind::NotFound))).unwrap(),
            "un fichier disparu entre l'inspection et la suppression est déjà supprimé"
        );

        let denied = classify_removal(Err(std::io::Error::from(
            std::io::ErrorKind::PermissionDenied,
        )))
        .unwrap_err();
        assert_eq!(denied.code(), MediaErrorCode::DownloadFailed);
        assert!(denied.message().contains("suppression d'un fichier média"));
    }

    #[test]
    fn list_variants_ignores_directories() {
        let directory = tempfile::TempDir::new().unwrap();
        let storage = MediaStorage::from_root(directory.path().join("media"));
        storage.ensure().unwrap();
        let file = storage.root().join("hash.mp4");
        fs::write(&file, b"video").unwrap();
        fs::create_dir(storage.root().join("nested")).unwrap();

        let listed = storage.list_variants().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, file);
    }

    #[test]
    fn now_ms_is_a_current_epoch_timestamp() {
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let value = now_ms();

        assert!(
            value >= before && value <= before + 1_000,
            "now_ms doit rendre l'instant courant en millisecondes epoch, pas {value}"
        );
    }
}
