//! Card laid over a video while the video still downloads.
//!
//! The full download composes a card video once its media is complete
//! ([`crate::tweet_card_video`]). A progressive stream cannot wait for that: the
//! card is laid over the video inside the ffmpeg process that normalizes the
//! stream. The video stays the main input of the filter graph, padded to the
//! card size at its slot, and the card picture, pierced where the video shows,
//! is overlaid on top of it. The output therefore keeps the timestamps and the
//! frame rate of the video: a seek, a cut or a window behaves as for the bare
//! video, and `overlay` repeats the single card picture for every frame.

use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use crate::error::{MediaError, MediaErrorCode, MediaResult};
use crate::tiktok_comment::{self, TikTokCommentCard};
use crate::tweet_card::{
    self, build_video_mask_png, CardVideoSlot, CardVideoTarget, RenderedCard, TweetCardContent,
};
use crate::tweet_card_video::{png_dimensions, CompositeLayout};

/// Prefix of the directory holding the pictures of one card overlay.
pub const CARD_DIR_PREFIX: &str = "card-";

/// Label of the composed video in the filter graph of [`CardOverlay::filter_graph`].
pub const CARD_VIDEO_LABEL: &str = "[cardout]";

/// Height assumed for a TikTok video whose probe gave none.
const DEFAULT_TIKTOK_HEIGHT: u32 = 1920;

/// A card to lay over the video of a progressive stream.
#[derive(Clone, Debug)]
pub enum ProgressiveCard {
    /// A tweet card, its video shown in the slot of `target`.
    Tweet {
        /// Card content, its pictures already downloaded.
        content: Box<TweetCardContent>,
        /// Slot of the streamed video: the tweet's own, or the quoted one.
        target: CardVideoTarget,
    },
    /// A shared TikTok comment, its video above the comment.
    TikTokComment {
        /// Card content, its pictures already downloaded.
        card: TikTokCommentCard,
    },
}

impl ProgressiveCard {
    /// Slot of the card where the streamed video shows.
    #[must_use]
    pub fn target(&self) -> CardVideoTarget {
        match self {
            Self::Tweet { target, .. } => *target,
            Self::TikTokComment { .. } => CardVideoTarget::Parent,
        }
    }

    /// Renders the card for a video of `width` × `height` (as probed).
    ///
    /// A tweet card knows the shape of its video from the tweet; a comment card
    /// sizes its slot from the probed video.
    pub fn render(&self, width: Option<u32>, height: Option<u32>) -> MediaResult<RenderedCard> {
        match self {
            Self::Tweet { content, .. } => tweet_card::render_tweet_card_with_slots(content),
            Self::TikTokComment { card } => tiktok_comment::render_comment_card_over_video(
                card,
                width.unwrap_or(tiktok_comment::CARD_WIDTH),
                height.unwrap_or(DEFAULT_TIKTOK_HEIGHT),
            ),
        }
    }
}

/// A rendered card written next to the stream, with the geometry of its slot.
///
/// Its directory is removed when the value is dropped.
#[derive(Debug)]
pub struct CardOverlay {
    _dir: TempDir,
    card: PathBuf,
    mask: PathBuf,
    /// Width of the composed video.
    width: u32,
    /// Height of the composed video.
    height: u32,
    /// Whether the card picture is resized to the composed size.
    resizes: bool,
    /// Where the video shows, in the composed video.
    slot: CardVideoSlot,
}

impl CardOverlay {
    /// Writes the card picture and the mask of its `target` slot under `dir`.
    ///
    /// A card taller than `max_height` is scaled down to it, as the full
    /// download does.
    pub fn write(
        rendered: &RenderedCard,
        target: CardVideoTarget,
        max_height: u32,
        dir: &Path,
    ) -> MediaResult<Self> {
        let (card_width, card_height) = png_dimensions(&rendered.png)
            .ok_or_else(|| overlay_error("dimensions de la carte illisibles"))?;
        let slot = rendered
            .video_slots
            .iter()
            .find(|slot| slot.target == target)
            .ok_or_else(|| overlay_error(format!("zone vidéo {target:?} absente de la carte")))?;
        let layout = CompositeLayout::new(card_width, card_height, max_height);
        let slot = fit_slot(&layout.scale_slot(slot), layout.width, layout.height);

        fs::create_dir_all(dir).map_err(|error| io_error("dossier de la carte", &error))?;
        let directory = tempfile::Builder::new()
            .prefix(CARD_DIR_PREFIX)
            .tempdir_in(dir)
            .map_err(|error| io_error("dossier de la carte", &error))?;
        let card = directory.path().join("card.png");
        fs::write(&card, &rendered.png).map_err(|error| io_error("image de la carte", &error))?;
        let mask = directory.path().join("mask.png");
        let mask_png = build_video_mask_png(slot.width, slot.height, slot.radius)?;
        fs::write(&mask, mask_png).map_err(|error| io_error("masque de la carte", &error))?;
        Ok(Self {
            _dir: directory,
            card,
            mask,
            width: layout.width,
            height: layout.height,
            resizes: layout.resizes_card(),
            slot,
        })
    }

    /// Width of the composed video.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height of the composed video.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Where the video shows in the composed video.
    #[must_use]
    pub fn slot(&self) -> &CardVideoSlot {
        &self.slot
    }

    /// The two inputs of the overlay: the card picture, then the slot mask.
    #[must_use]
    pub fn input_args(&self) -> Vec<String> {
        vec![
            "-i".to_string(),
            self.card.display().to_string(),
            "-i".to_string(),
            self.mask.display().to_string(),
        ]
    }

    /// Filter graph laying the card over input `video`; the card picture is
    /// input `card` and its mask input `card + 1` (see [`Self::input_args`]).
    ///
    /// Its output is [`CARD_VIDEO_LABEL`]. The video fills its slot (centred
    /// crop) and is padded to the card size; the mask, inverted and padded,
    /// becomes the alpha of the card, which is opaque everywhere but the slot.
    #[must_use]
    pub fn filter_graph(&self, video: usize, card: usize) -> String {
        let mask = card + 1;
        let (width, height) = (self.width, self.height);
        let CardVideoSlot {
            x,
            y,
            width: slot_width,
            height: slot_height,
            ..
        } = self.slot;
        let resize = if self.resizes {
            format!("scale={width}:{height},")
        } else {
            String::new()
        };
        [
            format!(
                "[{video}:v]scale={slot_width}:{slot_height}:force_original_aspect_ratio=increase,\
                 crop={slot_width}:{slot_height},setsar=1,\
                 pad={width}:{height}:{x}:{y}:color=black[cardvideo]"
            ),
            format!(
                "[{mask}:v]format=gray,negate,pad={width}:{height}:{x}:{y}:color=white[cardalpha]"
            ),
            format!("[{card}:v]{resize}format=rgba[cardimage]"),
            "[cardimage][cardalpha]alphamerge[cardtop]".to_string(),
            format!("[cardvideo][cardtop]overlay=0:0:format=yuv420{CARD_VIDEO_LABEL}"),
        ]
        .join(";")
    }
}

/// Keeps a slot inside a `width` × `height` picture, on even coordinates.
///
/// `pad` refuses a video larger than its picture, and a 4:2:0 video can only
/// start on even coordinates: the mask, padded at the same place, must match
/// it to the pixel.
fn fit_slot(slot: &CardVideoSlot, width: u32, height: u32) -> CardVideoSlot {
    let x = even_floor(slot.x.min(width.saturating_sub(2)));
    let y = even_floor(slot.y.min(height.saturating_sub(2)));
    let slot_width = even_floor(slot.width.min(width.saturating_sub(x))).max(2);
    let slot_height = even_floor(slot.height.min(height.saturating_sub(y))).max(2);
    CardVideoSlot {
        x,
        y,
        width: slot_width,
        height: slot_height,
        radius: slot.radius.min(slot_width / 2).min(slot_height / 2),
        target: slot.target,
    }
}

/// `value` rounded down to an even number.
fn even_floor(value: u32) -> u32 {
    value - value % 2
}

fn overlay_error(message: impl Into<String>) -> MediaError {
    MediaError::new(MediaErrorCode::TranscodeFailed, message.into())
}

fn io_error(what: &str, error: &std::io::Error) -> MediaError {
    MediaError::from_io(
        MediaErrorCode::TranscodeFailed,
        &format!("écriture : {what}"),
        error,
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    /// A plain PNG of `width` × `height`, as a rendered card.
    fn png(width: u32, height: u32) -> Vec<u8> {
        let pixmap = tiny_skia::Pixmap::new(width, height).unwrap();
        pixmap.encode_png().unwrap()
    }

    fn slot(x: u32, y: u32, width: u32, height: u32, target: CardVideoTarget) -> CardVideoSlot {
        CardVideoSlot {
            x,
            y,
            width,
            height,
            radius: 14,
            target,
        }
    }

    fn rendered(width: u32, height: u32, slots: Vec<CardVideoSlot>) -> RenderedCard {
        RenderedCard {
            png: png(width, height),
            video_slots: slots,
        }
    }

    #[test]
    fn the_overlay_uses_the_slot_of_its_target() {
        let dir = TempDir::new().unwrap();
        let card = rendered(
            1000,
            1000,
            vec![
                slot(40, 100, 400, 300, CardVideoTarget::Quoted),
                slot(60, 500, 800, 400, CardVideoTarget::Parent),
            ],
        );

        let overlay = CardOverlay::write(&card, CardVideoTarget::Parent, 1080, dir.path()).unwrap();

        assert_eq!((overlay.width(), overlay.height()), (1000, 1000));
        assert_eq!(
            *overlay.slot(),
            slot(60, 500, 800, 400, CardVideoTarget::Parent)
        );
        let quoted = CardOverlay::write(&card, CardVideoTarget::Quoted, 1080, dir.path()).unwrap();
        assert_eq!(
            *quoted.slot(),
            slot(40, 100, 400, 300, CardVideoTarget::Quoted)
        );
    }

    #[test]
    fn a_card_without_the_target_slot_is_refused() {
        let dir = TempDir::new().unwrap();
        let card = rendered(
            1000,
            1000,
            vec![slot(40, 100, 400, 300, CardVideoTarget::Quoted)],
        );
        let error = CardOverlay::write(&card, CardVideoTarget::Parent, 1080, dir.path())
            .expect_err("no parent slot");
        assert!(error.is(MediaErrorCode::TranscodeFailed));
    }

    /// A card taller than the maximum height is scaled down with its slot, as
    /// the full download composes it.
    #[test]
    fn a_tall_card_is_scaled_down_with_its_slot() {
        let dir = TempDir::new().unwrap();
        let card = rendered(
            1080,
            2160,
            vec![slot(40, 600, 1000, 1200, CardVideoTarget::Parent)],
        );

        let overlay = CardOverlay::write(&card, CardVideoTarget::Parent, 1080, dir.path()).unwrap();

        assert_eq!((overlay.width(), overlay.height()), (540, 1080));
        assert_eq!(
            *overlay.slot(),
            CardVideoSlot {
                x: 20,
                y: 300,
                width: 500,
                height: 600,
                radius: 7,
                target: CardVideoTarget::Parent,
            }
        );
        let graph = overlay.filter_graph(0, 1);
        assert!(graph.contains("[1:v]scale=540:1080,format=rgba"), "{graph}");
    }

    /// The pictures live in their own directory, removed with the overlay.
    #[test]
    fn the_pictures_are_removed_with_the_overlay() {
        let dir = TempDir::new().unwrap();
        let card = rendered(
            200,
            200,
            vec![slot(20, 20, 100, 100, CardVideoTarget::Parent)],
        );
        let overlay = CardOverlay::write(&card, CardVideoTarget::Parent, 1080, dir.path()).unwrap();
        let entries: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1);
        let name = entries[0].as_ref().unwrap().file_name();
        assert!(name.to_string_lossy().starts_with(CARD_DIR_PREFIX));
        let args = overlay.input_args();
        assert_eq!(args.len(), 4);
        assert!(Path::new(&args[1]).is_file() && Path::new(&args[3]).is_file());

        drop(overlay);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// The video is the main input of `overlay`: the card follows its
    /// timestamps, and shows only where its mask is cut out.
    #[test]
    fn the_graph_pads_the_video_under_the_pierced_card() {
        let dir = TempDir::new().unwrap();
        let card = rendered(
            1000,
            800,
            vec![slot(60, 300, 800, 400, CardVideoTarget::Parent)],
        );
        let overlay = CardOverlay::write(&card, CardVideoTarget::Parent, 1080, dir.path()).unwrap();

        let graph = overlay.filter_graph(0, 1);

        assert_eq!(
            graph,
            "[0:v]scale=800:400:force_original_aspect_ratio=increase,crop=800:400,setsar=1,\
             pad=1000:800:60:300:color=black[cardvideo];\
             [2:v]format=gray,negate,pad=1000:800:60:300:color=white[cardalpha];\
             [1:v]format=rgba[cardimage];\
             [cardimage][cardalpha]alphamerge[cardtop];\
             [cardvideo][cardtop]overlay=0:0:format=yuv420[cardout]"
        );
        // A split source has its audio as input 1: the card comes after it.
        assert!(overlay.filter_graph(0, 2).contains("[3:v]format=gray"));
    }

    #[test]
    fn a_slot_is_kept_inside_the_card_on_even_coordinates() {
        assert_eq!(
            fit_slot(&slot(61, 301, 801, 401, CardVideoTarget::Parent), 1000, 800),
            slot(60, 300, 800, 400, CardVideoTarget::Parent)
        );
        // A slot running past the card edge is cut at it.
        assert_eq!(
            fit_slot(
                &slot(100, 100, 950, 750, CardVideoTarget::Parent),
                1000,
                800
            ),
            slot(100, 100, 900, 700, CardVideoTarget::Parent)
        );
        // The corner radius never exceeds half the slot.
        let tiny = fit_slot(
            &CardVideoSlot {
                radius: 50,
                ..slot(0, 0, 20, 10, CardVideoTarget::Parent)
            },
            1000,
            800,
        );
        assert_eq!(tiny.radius, 5);
        let narrow = fit_slot(
            &CardVideoSlot {
                radius: 50,
                ..slot(0, 0, 10, 20, CardVideoTarget::Parent)
            },
            1000,
            800,
        );
        assert_eq!(narrow.radius, 5);
        // A slot outside the card is moved in.
        let outside = fit_slot(
            &slot(2000, 2000, 10, 10, CardVideoTarget::Parent),
            1000,
            800,
        );
        assert_eq!((outside.x, outside.y), (998, 798));
        assert_eq!((outside.width, outside.height), (2, 2));
    }

    /// A comment card sizes its slot from the probed video; a tweet card from
    /// the tweet.
    #[test]
    fn a_comment_card_follows_the_probed_video() {
        let comment = ProgressiveCard::TikTokComment {
            card: TikTokCommentCard {
                author_name: "someone".to_string(),
                text: "nice".to_string(),
                ..TikTokCommentCard::default()
            },
        };
        assert_eq!(comment.target(), CardVideoTarget::Parent);
        let portrait = comment.render(Some(1080), Some(1920)).unwrap();
        let landscape = comment.render(Some(1920), Some(1080)).unwrap();
        let ratio = |card: &RenderedCard| {
            let slot = &card.video_slots[0];
            f64::from(slot.width) / f64::from(slot.height)
        };
        assert!(ratio(&portrait) < 1.0, "portrait slot");
        assert!(ratio(&landscape) > 1.0, "landscape slot");

        let tweet = ProgressiveCard::Tweet {
            content: Box::new(TweetCardContent {
                author_name: "someone".to_string(),
                author_handle: "someone".to_string(),
                text: "a video".to_string(),
                video: Some(tweet_card::TweetVideo { aspect: 0.5625 }),
                ..TweetCardContent::default()
            }),
            target: CardVideoTarget::Parent,
        };
        assert_eq!(tweet.target(), CardVideoTarget::Parent);
        let card = tweet.render(None, None).unwrap();
        assert!(card
            .video_slots
            .iter()
            .any(|slot| slot.target == CardVideoTarget::Parent));
    }
}
