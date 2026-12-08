//! Personal soundboard of a guild member.
//!
//! Each member has one soundboard per guild (a member belongs to one guild): it
//! holds every media of the guild's board that has a sound, sorted by the
//! member into categories, each with its own volume and optional global
//! shortcut. A sound the member never set has the defaults (no category,
//! [`SOUNDBOARD_VOLUME_DEFAULT`], no shortcut) and comes after the others. The
//! overlay plays them locally, into the member's microphone and headset, never
//! through the guild queue. What the member set is stored on the server so it
//! follows them on every device, like favorites.
//!
//! A shortcut is the overlay's accelerator text (`Ctrl+Shift+K`). The overlay
//! sends it in canonical form; the server only bounds it and compares it
//! without ASCII case, so `ctrl+k` and `Ctrl+K` are the same shortcut.

use time::UtcDateTime;

use crate::ids::{GuildMemberId, MediaBoardItemId, SoundboardCategoryId};

/// Most categories a member's soundboard holds.
pub const SOUNDBOARD_MAX_CATEGORIES: usize = 50;

/// Longest category name, in characters.
pub const SOUNDBOARD_NAME_MAX_CHARS: usize = 64;

/// Longest shortcut text, in characters.
pub const SOUNDBOARD_ACCELERATOR_MAX_CHARS: usize = 64;

/// Loudest volume of a sound, in percent of its original level.
pub const SOUNDBOARD_VOLUME_MAX: u16 = 200;

/// Volume of a sound when none is given, in percent.
pub const SOUNDBOARD_VOLUME_DEFAULT: u16 = 100;

/// A category of a member's soundboard (`soundboard_categories`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoundboardCategory {
    /// Primary key (UUID).
    pub id: SoundboardCategoryId,
    /// Owner of the soundboard.
    pub member_id: GuildMemberId,
    /// Name shown to the member, unique in their soundboard.
    pub name: String,
    /// Rank among the member's categories (ascending).
    pub position: i64,
    /// Global shortcut that plays a random sound of the category.
    pub random_accelerator: Option<String>,
    /// Creation date.
    pub created_at: UtcDateTime,
}

/// What a member set on a sound of their soundboard (`soundboard_entries`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoundboardEntry {
    /// Owner of the soundboard.
    pub member_id: GuildMemberId,
    /// Board item played.
    pub item_id: MediaBoardItemId,
    /// Category, `None` when the sound is not sorted (or its category was
    /// deleted).
    pub category_id: Option<SoundboardCategoryId>,
    /// Rank among the member's sounds (ascending), across categories. A row
    /// holds where the member put it; a listed sound carries its rank in the
    /// whole list.
    pub position: i64,
    /// Volume in percent of the original level, `0..=200`.
    pub volume_percent: u16,
    /// Global shortcut that plays the sound.
    pub accelerator: Option<String>,
    /// Date the member first set the sound (the board item's, for a sound they
    /// never set).
    pub created_at: UtcDateTime,
}

/// A category name as stored: trimmed, `1..=64` characters, no control
/// character. `None` when the raw text cannot be one.
#[must_use]
pub fn normalize_category_name(raw: &str) -> Option<String> {
    bounded_text(raw, SOUNDBOARD_NAME_MAX_CHARS)
}

/// A shortcut as stored: trimmed, `1..=64` characters, no control character.
/// `None` when the raw text cannot be one.
#[must_use]
pub fn normalize_accelerator(raw: &str) -> Option<String> {
    bounded_text(raw, SOUNDBOARD_ACCELERATOR_MAX_CHARS)
}

/// Trimmed `raw` when it holds `1..=max_chars` characters and no control
/// character.
fn bounded_text(raw: &str, max_chars: usize) -> Option<String> {
    let trimmed = raw.trim();
    let chars = trimmed.chars().count();
    if chars == 0 || chars > max_chars || trimmed.chars().any(char::is_control) {
        return None;
    }
    Some(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn names_are_trimmed_and_bounded() {
        assert_eq!(
            normalize_category_name("  Memes  ").as_deref(),
            Some("Memes")
        );
        assert_eq!(normalize_category_name("   "), None);
        assert_eq!(normalize_category_name(""), None);
        let longest = "é".repeat(SOUNDBOARD_NAME_MAX_CHARS);
        assert_eq!(normalize_category_name(&longest), Some(longest.clone()));
        assert_eq!(normalize_category_name(&format!("{longest}é")), None);
        assert_eq!(normalize_category_name("Me\u{0}mes"), None);
        assert_eq!(normalize_category_name("Me\nmes"), None);
    }

    #[test]
    fn accelerators_are_trimmed_and_bounded() {
        assert_eq!(
            normalize_accelerator(" Ctrl+Shift+K ").as_deref(),
            Some("Ctrl+Shift+K")
        );
        assert_eq!(normalize_accelerator(""), None);
        // A key pressed alone is a shortcut too: no modifier is required.
        for bare in ["F13", " Pause ", "num5", "A"] {
            assert_eq!(normalize_accelerator(bare).as_deref(), Some(bare.trim()));
        }
        let longest = "K".repeat(SOUNDBOARD_ACCELERATOR_MAX_CHARS);
        assert_eq!(normalize_accelerator(&longest), Some(longest.clone()));
        assert_eq!(normalize_accelerator(&format!("{longest}K")), None);
        assert_eq!(normalize_accelerator("Ctrl+\tK"), None);
    }
}
