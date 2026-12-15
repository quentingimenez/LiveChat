//! Card-size copy of a board picture.
//!
//! A board card is about 232 px wide and 16:10, but the picture it shows is
//! the media itself (up to 1800 px a side) or a video's cover (640 to 1280 px).
//! A browser keeps every picture it draws as a texture of its own size: 262
//! cards measured 461 MiB of textures for 33 MiB of pixels on screen. The card
//! therefore gets its own small picture, made once and kept on disk.
//!
//! The copy fills a [`CARD_WIDTH`] x [`CARD_HEIGHT`] box like the card's
//! `object-fit: cover` does: scaled until it covers the box, then cropped
//! around its centre. It is the first frame of an animated picture.
//!
//! Copies live in `<storage root>/cards/`, a directory of their own: the purge
//! only looks at the files of the storage root, where a file without an asset
//! row is an orphan. A copy is named after its asset and the size and date of
//! the file it was made from, so a replaced picture (the editor rewrites a
//! cover in place) gets a new copy. [`sweep_card_cache`] removes the copies
//! that are no longer rewritten, old ones included.

use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::process;
use crate::storage::{sanitize_hash, staged_path, MediaStorage};

/// Width of a card picture, in pixels.
///
/// A card is 232 px wide by default and its width follows the board's size
/// slider and the display scale: 384 px keeps it sharp at 150 %.
pub const CARD_WIDTH: u32 = 384;

/// Height of a card picture: [`CARD_WIDTH`] at the card's 16:10.
pub const CARD_HEIGHT: u32 = 240;

/// Directory of the card pictures, under the storage root.
pub const CARD_CACHE_DIR: &str = "cards";

/// Age after which a card picture is removed. A picture still on a board is
/// made again at its next request.
pub const CARD_CACHE_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);

/// JPEG quality of a card picture (`ffmpeg -q:v`, 2 is the best).
const CARD_JPEG_QUALITY: u8 = 4;

/// Longest one ffmpeg run may take.
const CARD_TIMEOUT: Duration = Duration::from_secs(15);

/// Smallest file that can be a picture.
const MIN_CARD_BYTES: u64 = 64;

/// File format of a card picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardFormat {
    /// For a JPEG source: it has no transparency to keep.
    Jpeg,
    /// For every other source (PNG, WebP, GIF): keeps its transparency.
    Png,
}

impl CardFormat {
    /// Format of the card picture of a source of that MIME type.
    #[must_use]
    pub fn for_mime(mime: &str) -> Self {
        let essence = mime.split(';').next().unwrap_or_default().trim();
        if essence.eq_ignore_ascii_case("image/jpeg") || essence.eq_ignore_ascii_case("image/jpg") {
            Self::Jpeg
        } else {
            Self::Png
        }
    }

    /// MIME type of the card picture.
    #[must_use]
    pub const fn mime(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
        }
    }

    /// File extension of the card picture.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
        }
    }
}

/// `true` when a picture of that size has more pixels than a card picture, so
/// a copy saves memory. A picture of unknown size gets a copy.
#[must_use]
pub fn is_larger_than_card(width: Option<u32>, height: Option<u32>) -> bool {
    match (width, height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => {
            u64::from(width) * u64::from(height) > u64::from(CARD_WIDTH) * u64::from(CARD_HEIGHT)
        }
        _ => true,
    }
}

/// Where the card picture of an asset is kept.
///
/// `source_len` and `source_modified_ms` are those of the file the picture is
/// made from: a file replaced in place gives another name.
#[must_use]
pub fn card_cache_path(
    root: &Path,
    asset_key: &str,
    source_len: u64,
    source_modified_ms: i64,
    format: CardFormat,
) -> PathBuf {
    root.join(CARD_CACHE_DIR).join(format!(
        "{}-{source_len:x}-{source_modified_ms:x}.{}",
        sanitize_hash(asset_key),
        format.extension()
    ))
}

/// Filter that fills the card box and crops what goes beyond it.
fn card_filter() -> String {
    format!(
        "scale={CARD_WIDTH}:{CARD_HEIGHT}:force_original_aspect_ratio=increase:flags=lanczos,\
         crop={CARD_WIDTH}:{CARD_HEIGHT}"
    )
}

/// Arguments of the ffmpeg run that writes the card picture of `input`.
#[must_use]
pub fn build_card_args(input: &Path, output: &Path, format: CardFormat) -> Vec<String> {
    let mut args: Vec<String> = ["-y", "-hide_banner", "-nostdin", "-v", "error", "-i"]
        .map(str::to_owned)
        .to_vec();
    args.push(input.display().to_string());
    args.extend(["-an", "-sn", "-dn", "-frames:v", "1", "-vf"].map(str::to_owned));
    args.push(card_filter());
    match format {
        CardFormat::Jpeg => {
            args.extend(["-q:v".to_owned(), CARD_JPEG_QUALITY.to_string()]);
            args.extend(["-f", "mjpeg"].map(str::to_owned));
        }
        CardFormat::Png => {
            args.extend(["-c:v", "png", "-f", "image2"].map(str::to_owned));
        }
    }
    args.push(output.display().to_string());
    args
}

/// Writes the card picture of `input` at `output` and returns its size.
///
/// The picture is written beside `output` and renamed, so a reader never sees
/// half of it and two runs for the same picture do not mix.
pub async fn make_card(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    format: CardFormat,
) -> MediaResult<u64> {
    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            MediaError::from_io(
                MediaErrorCode::TranscodeFailed,
                "dossier des images de carte",
                &error,
            )
        })?;
    }
    let staged = staged_path(output);
    let args = build_card_args(input, &staged, format);
    if let Err(error) =
        process::run_command(ffmpeg, &args, CARD_TIMEOUT, MediaErrorCode::TranscodeFailed).await
    {
        let _removed = std::fs::remove_file(&staged);
        return Err(error);
    }
    let size = match MediaStorage::file_size(&staged) {
        Ok(size) if size >= MIN_CARD_BYTES => size,
        _ => {
            let _removed = std::fs::remove_file(&staged);
            return Err(MediaError::new(
                MediaErrorCode::TranscodeFailed,
                "image de carte vide",
            ));
        }
    };
    if let Err(error) = MediaStorage::commit_file(&staged, output) {
        let _removed = std::fs::remove_file(&staged);
        return Err(error);
    }
    Ok(size)
}

/// Removes the card pictures of `root` last written more than `max_age` before
/// `now_ms`, and returns how many.
///
/// Only regular files directly in the card directory are looked at; a link is
/// never followed. A file that cannot be removed is left for the next sweep.
pub fn sweep_card_cache(root: &Path, now_ms: i64, max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(root.join(CARD_CACHE_DIR)) else {
        return 0;
    };
    let max_age_ms = i64::try_from(max_age.as_millis()).unwrap_or(i64::MAX);
    let mut removed = 0;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        let Some(modified_ms) = entry.metadata().ok().and_then(|meta| modified_ms(&meta)) else {
            continue;
        };
        if now_ms.saturating_sub(modified_ms) < max_age_ms {
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => removed += 1,
            Err(error) => tracing::warn!(
                path = %entry.path().display(),
                %error,
                "image de carte non supprimée, laissée au prochain passage"
            ),
        }
    }
    removed
}

/// Last write of a file, in milliseconds since the Unix epoch.
#[must_use]
pub fn modified_ms(metadata: &std::fs::Metadata) -> Option<i64> {
    let since_epoch = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(since_epoch.as_millis()).ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    /// Value following `flag` in `args`.
    fn value_of<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.iter()
            .position(|arg| arg == flag)
            .and_then(|index| args.get(index + 1))
            .map(String::as_str)
    }

    #[test]
    fn the_card_is_one_frame_that_covers_the_box_and_is_cropped_to_it() {
        let args = build_card_args(
            Path::new("/media/a.jpg"),
            Path::new("/media/cards/a.tmp.jpg"),
            CardFormat::Jpeg,
        );
        assert_eq!(value_of(&args, "-i"), Some("/media/a.jpg"));
        // One frame: an animated picture gives a still card.
        assert_eq!(value_of(&args, "-frames:v"), Some("1"));
        assert_eq!(
            value_of(&args, "-vf"),
            Some("scale=384:240:force_original_aspect_ratio=increase:flags=lanczos,crop=384:240")
        );
        assert_eq!(value_of(&args, "-f"), Some("mjpeg"));
        assert_eq!(value_of(&args, "-q:v"), Some("4"));
        for flag in ["-y", "-nostdin", "-an", "-sn", "-dn"] {
            assert!(args.iter().any(|arg| arg == flag), "{flag}: {args:?}");
        }
        assert_eq!(
            args.last().map(String::as_str),
            Some("/media/cards/a.tmp.jpg")
        );
    }

    #[test]
    fn a_source_that_may_be_transparent_gets_a_png_card() {
        let args = build_card_args(Path::new("a.png"), Path::new("a.card.png"), CardFormat::Png);
        assert_eq!(value_of(&args, "-c:v"), Some("png"));
        assert_eq!(value_of(&args, "-f"), Some("image2"));
        // No JPEG setting on a PNG.
        assert_eq!(value_of(&args, "-q:v"), None);
        assert_eq!(
            value_of(&args, "-vf"),
            value_of(
                &build_card_args(Path::new("a.jpg"), Path::new("b.jpg"), CardFormat::Jpeg),
                "-vf"
            ),
            "same box whatever the format"
        );
    }

    #[test]
    fn only_a_jpeg_source_gets_a_jpeg_card() {
        for mime in [
            "image/jpeg",
            "IMAGE/JPEG",
            "image/jpeg; charset=binary",
            "image/jpg",
        ] {
            assert_eq!(CardFormat::for_mime(mime), CardFormat::Jpeg, "{mime}");
        }
        for mime in [
            "image/png",
            "image/webp",
            "image/gif",
            "",
            "application/octet-stream",
        ] {
            assert_eq!(CardFormat::for_mime(mime), CardFormat::Png, "{mime}");
        }
        assert_eq!(CardFormat::Jpeg.mime(), "image/jpeg");
        assert_eq!(CardFormat::Jpeg.extension(), "jpg");
        assert_eq!(CardFormat::Png.mime(), "image/png");
        assert_eq!(CardFormat::Png.extension(), "png");
    }

    #[test]
    fn a_picture_gets_a_card_only_when_it_has_more_pixels_than_one() {
        // Exactly a card: nothing to save.
        assert!(!is_larger_than_card(Some(384), Some(240)));
        assert!(!is_larger_than_card(Some(240), Some(384)));
        assert!(!is_larger_than_card(Some(1), Some(1)));
        // One more column or row of pixels.
        assert!(is_larger_than_card(Some(385), Some(240)));
        assert!(is_larger_than_card(Some(384), Some(241)));
        assert!(is_larger_than_card(Some(1280), Some(720)));
        assert!(is_larger_than_card(Some(540), Some(960)));
        // Unknown or impossible sizes: the copy is made.
        assert!(is_larger_than_card(None, Some(240)));
        assert!(is_larger_than_card(Some(384), None));
        assert!(is_larger_than_card(None, None));
        assert!(is_larger_than_card(Some(0), Some(0)));
        // No overflow on the largest sizes.
        assert!(is_larger_than_card(Some(u32::MAX), Some(u32::MAX)));
    }

    #[test]
    fn a_card_is_named_after_its_asset_and_the_file_it_was_made_from() {
        let root = Path::new("/media");
        let asset = "e3b7e1a0-4c1d-4b1f-9a5e-2b6c7d8e9f00";
        let path = card_cache_path(root, asset, 4_096, 1_700_000_000_000, CardFormat::Jpeg);
        assert_eq!(
            path,
            root.join("cards")
                .join("e3b7e1a0-4c1d-4b1f-9a5e-2b6c7d8e9f00-1000-18bcfe56800.jpg")
        );
        let same = card_cache_path(root, asset, 4_096, 1_700_000_000_000, CardFormat::Jpeg);
        assert_eq!(path, same);
        // A file rewritten in place (another size or another date) is another card.
        for other in [
            card_cache_path(root, asset, 4_097, 1_700_000_000_000, CardFormat::Jpeg),
            card_cache_path(root, asset, 4_096, 1_700_000_000_001, CardFormat::Jpeg),
            card_cache_path(root, asset, 4_096, 1_700_000_000_000, CardFormat::Png),
            card_cache_path(
                root,
                "ffffffff-ffff-4fff-8fff-ffffffffffff",
                4_096,
                1_700_000_000_000,
                CardFormat::Jpeg,
            ),
        ] {
            assert_ne!(path, other);
        }
        // An asset key can never leave the card directory.
        let hostile = card_cache_path(root, "../../etc/passwd", 1, 1, CardFormat::Png);
        assert_eq!(hostile.parent(), Some(root.join("cards").as_path()));
        assert!(!hostile.to_string_lossy().contains(".."), "{hostile:?}");
    }

    fn set_modified(path: &Path, modified_ms: i64) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_millis(modified_ms as u64))
            .unwrap();
    }

    #[test]
    fn the_sweep_removes_old_cards_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cards = root.join(CARD_CACHE_DIR);
        std::fs::create_dir_all(cards.join("sub")).unwrap();
        let now_ms: i64 = 1_800_000_000_000;
        let max_age = Duration::from_secs(3_600);
        let old = cards.join("old.jpg");
        let at_the_limit = cards.join("limit.jpg");
        let recent = cards.join("recent.png");
        let nested = cards.join("sub").join("old.jpg");
        let media = root.join("hash.jpg");
        for path in [&old, &at_the_limit, &recent, &nested, &media] {
            std::fs::write(path, b"picture").unwrap();
        }
        set_modified(&old, now_ms - 3_600_001);
        set_modified(&at_the_limit, now_ms - 3_600_000);
        set_modified(&recent, now_ms - 3_599_999);
        set_modified(&nested, now_ms - 9_000_000);
        // A media of the storage root is never a card, however old.
        set_modified(&media, now_ms - 9_000_000);

        assert_eq!(sweep_card_cache(root, now_ms, max_age), 2);
        assert!(!old.exists());
        assert!(!at_the_limit.exists());
        assert!(recent.exists());
        assert!(nested.exists(), "only the files of the card directory");
        assert!(media.exists());
        // Nothing left to remove, and a storage without cards is fine.
        assert_eq!(sweep_card_cache(root, now_ms, max_age), 0);
        assert_eq!(sweep_card_cache(&root.join("absent"), now_ms, max_age), 0);
    }

    #[tokio::test]
    async fn a_missing_ffmpeg_fails_and_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("a.jpg");
        std::fs::write(&input, b"not a picture").unwrap();
        let output = dir.path().join(CARD_CACHE_DIR).join("a.jpg");
        let result = make_card(
            Path::new("lc-ffmpeg-absent-for-this-test"),
            &input,
            &output,
            CardFormat::Jpeg,
        )
        .await;
        assert!(result.is_err());
        assert!(!output.exists());
        let left: Vec<_> = std::fs::read_dir(dir.path().join(CARD_CACHE_DIR))
            .unwrap()
            .flatten()
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }
}
