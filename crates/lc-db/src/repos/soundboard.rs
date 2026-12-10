//! Repository of the members' soundboards (`soundboard_categories`,
//! `soundboard_entries`, migration 0031).
//!
//! A member's soundboard holds every media of their guild's board that has a
//! sound (`media_assets.has_audio`, migration 0032), whether or not they ever
//! touched it. A `soundboard_entries` row only records what the member set on
//! a sound (category, volume, shortcut) and where they put it; a sound with no
//! row has the defaults (no category, 100 %, no shortcut) and comes after the
//! ones with a row, in the board's order (newest first). Nothing leaves the
//! soundboard but the board item itself.
//!
//! Every write runs in a `BEGIN IMMEDIATE` transaction: the checks a write
//! depends on (the item is on the member's board and has sound, the category
//! is the member's, a shortcut is free in both tables, the category cap) are
//! read under the SQLite write lock, so two concurrent writes of the same
//! member cannot both pass them.
//!
//! A write the member's soundboard cannot take is not an error: it comes back
//! as a [`SoundboardRefusal`] inside `Ok`, for the caller to answer.

use lc_domain::enums::{MediaKind, MediaStatus};
use lc_domain::ids::{GuildMemberId, MediaAssetId, MediaBoardItemId, SoundboardCategoryId};
use lc_domain::soundboard::{
    SoundboardCategory, SoundboardEntry, SOUNDBOARD_MAX_CATEGORIES, SOUNDBOARD_VOLUME_DEFAULT,
};
use sqlx::{SqliteConnection, SqlitePool};
use time::UtcDateTime;

use crate::convert::{corrupt, decode, decode_opt, from_ms, to_ms};
use crate::error::DbResult;

const CATEGORIES: &str = "soundboard_categories";
const ENTRIES: &str = "soundboard_entries";

/// Columns of a `soundboard_categories` row, in [`CategoryRow`] order.
const CATEGORY_COLUMNS: &str = "id, member_id, name, position, random_accelerator, created_at";

/// Why a write was refused by the member's soundboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoundboardRefusal {
    /// The item is not on the board of the member's guild.
    ItemNotFound,
    /// The item's media has no sound to play (picture, silent video, live, or
    /// not known yet).
    NotAudible,
    /// The category does not exist in the member's soundboard.
    CategoryNotFound,
    /// Another category of the member already has this name.
    CategoryNameTaken,
    /// Another sound or category of the member already uses this shortcut.
    AcceleratorTaken,
    /// The soundboard already holds
    /// [`lc_domain::soundboard::SOUNDBOARD_MAX_CATEGORIES`] categories.
    CategoriesFull,
    /// The order given is not exactly the member's categories and the sounds
    /// of the board.
    OrderMismatch,
}

/// Result of a soundboard write: a database error, a refusal, or the value.
pub type SoundboardResult<T> = DbResult<Result<T, SoundboardRefusal>>;

/// Settings of a sound, written whole by [`SoundboardRepository::put_entry`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EntrySettings<'a> {
    /// Category of the sound, `None` to leave it unsorted.
    pub category_id: Option<SoundboardCategoryId>,
    /// Volume in percent of the original level, `0..=200`.
    pub volume_percent: u16,
    /// Global shortcut, already normalized.
    pub accelerator: Option<&'a str>,
}

/// Edit of a category applied by [`SoundboardRepository::update_category`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CategoryEdit<'a> {
    /// New name (`None` keeps it), already normalized.
    pub name: Option<&'a str>,
    /// New random shortcut: `None` keeps it, `Some(None)` clears it.
    pub random_accelerator: Option<Option<&'a str>>,
}

/// Picture of a board item, when it is ready.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SoundboardArtwork {
    /// Image asset.
    pub asset_id: MediaAssetId,
    /// Width in pixels, when known.
    pub width: Option<i64>,
    /// Height in pixels, when known.
    pub height: Option<i64>,
}

/// A sound of the soundboard with what the overlay needs of its board item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoundboardEntryView {
    /// The sound itself.
    pub entry: SoundboardEntry,
    /// Title of the board item.
    pub title: Option<String>,
    /// Media played.
    pub asset_id: MediaAssetId,
    /// Kind of the media (audio or video when the sound was added).
    pub kind: MediaKind,
    /// Length of the media in seconds, when known.
    pub duration_sec: Option<i64>,
    /// State of the media: being imported, ready, or an import that failed
    /// (a media downloaded again keeps its sound while that runs).
    pub status: MediaStatus,
    /// Picture of the item, when it has a ready one.
    pub artwork: Option<SoundboardArtwork>,
    /// The member marked the item as favorite.
    pub favorite: bool,
}

/// Row of `soundboard_categories`.
#[derive(Debug, sqlx::FromRow)]
struct CategoryRow {
    id: String,
    member_id: String,
    name: String,
    position: i64,
    random_accelerator: Option<String>,
    created_at: i64,
}

impl CategoryRow {
    fn into_entity(self) -> DbResult<SoundboardCategory> {
        Ok(SoundboardCategory {
            id: decode(CATEGORIES, "id", &self.id, SoundboardCategoryId::parse)?,
            member_id: decode(
                CATEGORIES,
                "member_id",
                &self.member_id,
                GuildMemberId::parse,
            )?,
            name: self.name,
            position: self.position,
            random_accelerator: self.random_accelerator,
            created_at: from_ms(CATEGORIES, "created_at", self.created_at)?,
        })
    }
}

/// Row of `soundboard_entries`.
#[derive(Debug, sqlx::FromRow)]
struct EntryRow {
    member_id: String,
    item_id: String,
    category_id: Option<String>,
    position: i64,
    volume: i64,
    accelerator: Option<String>,
    created_at: i64,
}

impl EntryRow {
    fn into_entity(self) -> DbResult<SoundboardEntry> {
        Ok(SoundboardEntry {
            member_id: decode(ENTRIES, "member_id", &self.member_id, GuildMemberId::parse)?,
            item_id: decode(ENTRIES, "item_id", &self.item_id, MediaBoardItemId::parse)?,
            category_id: decode_opt(
                ENTRIES,
                "category_id",
                self.category_id.as_deref(),
                SoundboardCategoryId::parse,
            )?,
            position: self.position,
            volume_percent: u16::try_from(self.volume)
                .map_err(|_| corrupt(ENTRIES, format!("volume : {}", self.volume)))?,
            accelerator: self.accelerator,
            created_at: from_ms(ENTRIES, "created_at", self.created_at)?,
        })
    }
}

/// Row of [`SoundboardRepository::entries`]: a sound and its board item.
#[derive(Debug, sqlx::FromRow)]
struct EntryViewRow {
    #[sqlx(flatten)]
    entry: EntryRow,
    title: Option<String>,
    asset_id: String,
    kind: String,
    duration_sec: Option<i64>,
    status: String,
    art_id: Option<String>,
    art_width: Option<i64>,
    art_height: Option<i64>,
    favorite: i64,
}

impl EntryViewRow {
    fn into_view(self) -> DbResult<SoundboardEntryView> {
        let artwork = decode_opt(
            "media_assets",
            "id",
            self.art_id.as_deref(),
            MediaAssetId::parse,
        )?
        .map(|asset_id| SoundboardArtwork {
            asset_id,
            width: self.art_width,
            height: self.art_height,
        });
        Ok(SoundboardEntryView {
            entry: self.entry.into_entity()?,
            title: self.title,
            asset_id: decode("media_assets", "id", &self.asset_id, MediaAssetId::parse)?,
            kind: decode("media_assets", "kind", &self.kind, MediaKind::from_db_str)?,
            duration_sec: self.duration_sec,
            status: decode(
                "media_assets",
                "status",
                &self.status,
                MediaStatus::from_db_str,
            )?,
            artwork,
            favorite: self.favorite != 0,
        })
    }
}

/// Repository of the members' soundboards.
#[derive(Clone, Debug)]
pub struct SoundboardRepository {
    pool: SqlitePool,
}

impl SoundboardRepository {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// The member's categories, in their order.
    pub async fn categories(&self, member_id: GuildMemberId) -> DbResult<Vec<SoundboardCategory>> {
        let rows: Vec<CategoryRow> = sqlx::query_as(&format!(
            "SELECT {CATEGORY_COLUMNS} FROM soundboard_categories WHERE member_id = ? \
              ORDER BY position, created_at, id"
        ))
        .bind(member_id.to_canonical())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(CategoryRow::into_entity).collect()
    }

    /// The member's sounds, in their order, with their board item.
    ///
    /// Every board media of the member's guild that has a sound is listed: the
    /// ones the member placed or set first, by `position`, then the others in
    /// the board's order. `entry.position` is the rank in this list.
    pub async fn entries(&self, member_id: GuildMemberId) -> DbResult<Vec<SoundboardEntryView>> {
        let rows: Vec<EntryViewRow> = sqlx::query_as(&format!(
            "SELECT m.id AS member_id, b.id AS item_id, e.category_id, \
                    COALESCE(e.position, 0) AS position, \
                    COALESCE(e.volume, {SOUNDBOARD_VOLUME_DEFAULT}) AS volume, \
                    e.accelerator, COALESCE(e.created_at, b.created_at) AS created_at, \
                    b.title, a.id AS asset_id, a.kind, a.duration_sec, a.status, \
                    art.id AS art_id, art.width AS art_width, art.height AS art_height, \
                    EXISTS (SELECT 1 FROM media_board_favorites f \
                             WHERE f.member_id = m.id AND f.item_id = b.id) AS favorite \
               FROM guild_members m \
               JOIN media_board_items b ON b.guild_id = m.guild_id \
               JOIN media_assets a ON a.id = b.media_asset_id AND a.has_audio = 1 \
               LEFT JOIN soundboard_entries e ON e.member_id = m.id AND e.item_id = b.id \
               LEFT JOIN media_assets art \
                      ON art.id = b.artwork_asset_id AND art.status = ?2 \
              WHERE m.id = ?1 \
              ORDER BY e.item_id IS NULL, e.position, e.created_at, b.created_at DESC, b.id"
        ))
        .bind(member_id.to_canonical())
        .bind(MediaStatus::Ready.as_db_str())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .zip(0_i64..)
            .map(|(row, rank)| {
                let mut view = row.into_view()?;
                view.entry.position = rank;
                Ok(view)
            })
            .collect()
    }

    /// Writes the settings of a sound of the member's soundboard.
    ///
    /// A sound the member never set gets its row here. To keep it where it
    /// was, the unset sounds before it in the board's order get theirs too,
    /// with the defaults, after the member's last one; an edited sound keeps
    /// its place. Refusals, in this order: [`SoundboardRefusal::ItemNotFound`],
    /// [`SoundboardRefusal::NotAudible`], [`SoundboardRefusal::CategoryNotFound`],
    /// [`SoundboardRefusal::AcceleratorTaken`].
    pub async fn put_entry(
        &self,
        member_id: GuildMemberId,
        item_id: MediaBoardItemId,
        settings: EntrySettings<'_>,
        now: UtcDateTime,
    ) -> SoundboardResult<SoundboardEntry> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let member = member_id.to_canonical();
        let item = item_id.to_canonical();
        let has_audio: Option<Option<i64>> = sqlx::query_scalar(
            "SELECT a.has_audio FROM media_board_items b \
               JOIN media_assets a ON a.id = b.media_asset_id \
               JOIN guild_members m ON m.guild_id = b.guild_id \
              WHERE b.id = ? AND m.id = ?",
        )
        .bind(&item)
        .bind(&member)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(has_audio) = has_audio else {
            return Ok(Err(SoundboardRefusal::ItemNotFound));
        };
        if has_audio != Some(1) {
            return Ok(Err(SoundboardRefusal::NotAudible));
        }
        if let Some(category_id) = settings.category_id {
            if !category_exists(&mut tx, member_id, category_id).await? {
                return Ok(Err(SoundboardRefusal::CategoryNotFound));
            }
        }
        if let Some(accelerator) = settings.accelerator {
            if accelerator_taken(&mut tx, member_id, accelerator, Some(item_id), None).await? {
                return Ok(Err(SoundboardRefusal::AcceleratorTaken));
            }
        }
        let category = settings.category_id.map(SoundboardCategoryId::to_canonical);
        let updated = sqlx::query(
            "UPDATE soundboard_entries SET category_id = ?, volume = ?, accelerator = ? \
              WHERE member_id = ? AND item_id = ?",
        )
        .bind(&category)
        .bind(i64::from(settings.volume_percent))
        .bind(settings.accelerator)
        .bind(&member)
        .bind(&item)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if updated == 0 {
            // The sounds the member never set, in the board's order, up to this one.
            let unset = unset_items(&mut tx, member_id).await?;
            let upto = unset
                .iter()
                .position(|candidate| *candidate == item)
                .map_or(unset.len(), |index| index + 1);
            for candidate in &unset[..upto] {
                let own = *candidate == item;
                insert_entry(
                    &mut tx,
                    &member,
                    candidate,
                    own.then_some(&category).and_then(Option::as_deref),
                    if own {
                        i64::from(settings.volume_percent)
                    } else {
                        i64::from(SOUNDBOARD_VOLUME_DEFAULT)
                    },
                    own.then_some(settings.accelerator).flatten(),
                    now,
                )
                .await?;
            }
        }
        let row: EntryRow = sqlx::query_as(
            "SELECT member_id, item_id, category_id, position, volume, accelerator, created_at \
               FROM soundboard_entries WHERE member_id = ? AND item_id = ?",
        )
        .bind(&member)
        .bind(&item)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Ok(row.into_entity()?))
    }

    /// Creates a category after the member's last one.
    ///
    /// Refusals, in this order: [`SoundboardRefusal::CategoryNameTaken`],
    /// [`SoundboardRefusal::AcceleratorTaken`],
    /// [`SoundboardRefusal::CategoriesFull`].
    pub async fn create_category(
        &self,
        member_id: GuildMemberId,
        name: &str,
        random_accelerator: Option<&str>,
        now: UtcDateTime,
    ) -> SoundboardResult<SoundboardCategory> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if name_taken(&mut tx, member_id, name, None).await? {
            return Ok(Err(SoundboardRefusal::CategoryNameTaken));
        }
        if let Some(accelerator) = random_accelerator {
            if accelerator_taken(&mut tx, member_id, accelerator, None, None).await? {
                return Ok(Err(SoundboardRefusal::AcceleratorTaken));
            }
        }
        let member = member_id.to_canonical();
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM soundboard_categories WHERE member_id = ?")
                .bind(&member)
                .fetch_one(&mut *tx)
                .await?;
        if usize::try_from(count).unwrap_or(usize::MAX) >= SOUNDBOARD_MAX_CATEGORIES {
            return Ok(Err(SoundboardRefusal::CategoriesFull));
        }
        let category_id = SoundboardCategoryId::new_v4();
        sqlx::query(
            "INSERT INTO soundboard_categories \
                (id, member_id, name, position, random_accelerator, created_at) \
             VALUES (?1, ?2, ?3, \
                (SELECT COALESCE(MAX(position) + 1, 0) FROM soundboard_categories \
                  WHERE member_id = ?2), \
                ?4, ?5)",
        )
        .bind(category_id.to_canonical())
        .bind(&member)
        .bind(name)
        .bind(random_accelerator)
        .bind(to_ms(now))
        .execute(&mut *tx)
        .await?;
        let category = read_category(&mut tx, member_id, category_id).await?;
        tx.commit().await?;
        match category {
            Some(category) => Ok(Ok(category)),
            None => Err(corrupt(CATEGORIES, "catégorie insérée introuvable")),
        }
    }

    /// Renames a category or changes its random shortcut.
    ///
    /// Refusals, in this order: [`SoundboardRefusal::CategoryNotFound`],
    /// [`SoundboardRefusal::CategoryNameTaken`],
    /// [`SoundboardRefusal::AcceleratorTaken`].
    pub async fn update_category(
        &self,
        member_id: GuildMemberId,
        category_id: SoundboardCategoryId,
        edit: CategoryEdit<'_>,
    ) -> SoundboardResult<SoundboardCategory> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let Some(current) = read_category(&mut tx, member_id, category_id).await? else {
            return Ok(Err(SoundboardRefusal::CategoryNotFound));
        };
        if let Some(name) = edit.name {
            if name_taken(&mut tx, member_id, name, Some(category_id)).await? {
                return Ok(Err(SoundboardRefusal::CategoryNameTaken));
            }
        }
        if let Some(Some(accelerator)) = edit.random_accelerator {
            if accelerator_taken(&mut tx, member_id, accelerator, None, Some(category_id)).await? {
                return Ok(Err(SoundboardRefusal::AcceleratorTaken));
            }
        }
        let name = edit.name.unwrap_or(&current.name);
        let random_accelerator = match edit.random_accelerator {
            Some(accelerator) => accelerator,
            None => current.random_accelerator.as_deref(),
        };
        sqlx::query(
            "UPDATE soundboard_categories SET name = ?, random_accelerator = ? WHERE id = ?",
        )
        .bind(name)
        .bind(random_accelerator)
        .bind(category_id.to_canonical())
        .execute(&mut *tx)
        .await?;
        let category = read_category(&mut tx, member_id, category_id).await?;
        tx.commit().await?;
        match category {
            Some(category) => Ok(Ok(category)),
            None => Err(corrupt(CATEGORIES, "catégorie modifiée introuvable")),
        }
    }

    /// Deletes a category; its sounds stay, unsorted. `false` when the member
    /// has no such category.
    pub async fn delete_category(
        &self,
        member_id: GuildMemberId,
        category_id: SoundboardCategoryId,
    ) -> DbResult<bool> {
        let result =
            sqlx::query("DELETE FROM soundboard_categories WHERE id = ? AND member_id = ?")
                .bind(category_id.to_canonical())
                .bind(member_id.to_canonical())
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Puts the member's categories and sounds in the order given.
    ///
    /// `categories` must hold exactly the member's categories and `items`
    /// exactly the sounds [`Self::entries`] lists, each once: anything else is
    /// [`SoundboardRefusal::OrderMismatch`] and nothing moves. Every sound
    /// listed ends up with a row, the defaults for the ones the member never
    /// set.
    pub async fn reorder(
        &self,
        member_id: GuildMemberId,
        categories: &[SoundboardCategoryId],
        items: &[MediaBoardItemId],
        now: UtcDateTime,
    ) -> SoundboardResult<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let member = member_id.to_canonical();
        let categories: Vec<String> = categories.iter().map(|id| id.to_canonical()).collect();
        let items: Vec<String> = items.iter().map(|id| id.to_canonical()).collect();
        let existing_categories: Vec<String> =
            sqlx::query_scalar("SELECT id FROM soundboard_categories WHERE member_id = ?")
                .bind(&member)
                .fetch_all(&mut *tx)
                .await?;
        let existing_items: Vec<String> = sqlx::query_scalar(
            "SELECT b.id FROM guild_members m \
               JOIN media_board_items b ON b.guild_id = m.guild_id \
               JOIN media_assets a ON a.id = b.media_asset_id AND a.has_audio = 1 \
              WHERE m.id = ?",
        )
        .bind(&member)
        .fetch_all(&mut *tx)
        .await?;
        if !same_members(&categories, existing_categories) || !same_members(&items, existing_items)
        {
            return Ok(Err(SoundboardRefusal::OrderMismatch));
        }
        for (position, id) in categories.iter().enumerate() {
            sqlx::query("UPDATE soundboard_categories SET position = ? WHERE id = ?")
                .bind(i64::try_from(position).unwrap_or(i64::MAX))
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        for (position, id) in items.iter().enumerate() {
            sqlx::query(
                "INSERT INTO soundboard_entries \
                    (member_id, item_id, category_id, position, volume, accelerator, created_at) \
                 VALUES (?1, ?2, NULL, ?3, ?4, NULL, ?5) \
                 ON CONFLICT (member_id, item_id) DO UPDATE SET position = excluded.position",
            )
            .bind(&member)
            .bind(id)
            .bind(i64::try_from(position).unwrap_or(i64::MAX))
            .bind(i64::from(SOUNDBOARD_VOLUME_DEFAULT))
            .bind(to_ms(now))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(Ok(()))
    }
}

/// `true` when `given` holds exactly the ids of `existing`, each once
/// (`existing` comes from a key, so it has no duplicate).
fn same_members(given: &[String], mut existing: Vec<String>) -> bool {
    let mut given = given.to_vec();
    given.sort_unstable();
    existing.sort_unstable();
    given == existing
}

/// The board items of the member's guild with a sound that the member never
/// set (no row), in the board's order (newest first).
async fn unset_items(
    connection: &mut SqliteConnection,
    member_id: GuildMemberId,
) -> DbResult<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT b.id FROM guild_members m \
           JOIN media_board_items b ON b.guild_id = m.guild_id \
           JOIN media_assets a ON a.id = b.media_asset_id AND a.has_audio = 1 \
          WHERE m.id = ?1 \
            AND NOT EXISTS (SELECT 1 FROM soundboard_entries e \
                             WHERE e.member_id = m.id AND e.item_id = b.id) \
          ORDER BY b.created_at DESC, b.id",
    )
    .bind(member_id.to_canonical())
    .fetch_all(&mut *connection)
    .await?)
}

/// Adds a row for `item` after the member's last one.
async fn insert_entry(
    connection: &mut SqliteConnection,
    member: &str,
    item: &str,
    category: Option<&str>,
    volume: i64,
    accelerator: Option<&str>,
    now: UtcDateTime,
) -> DbResult<()> {
    sqlx::query(
        "INSERT INTO soundboard_entries \
            (member_id, item_id, category_id, position, volume, accelerator, created_at) \
         VALUES (?1, ?2, ?3, \
            (SELECT COALESCE(MAX(position) + 1, 0) FROM soundboard_entries \
              WHERE member_id = ?1), \
            ?4, ?5, ?6)",
    )
    .bind(member)
    .bind(item)
    .bind(category)
    .bind(volume)
    .bind(accelerator)
    .bind(to_ms(now))
    .execute(&mut *connection)
    .await?;
    Ok(())
}

/// The member's category `category_id`, if it is theirs.
async fn read_category(
    connection: &mut SqliteConnection,
    member_id: GuildMemberId,
    category_id: SoundboardCategoryId,
) -> DbResult<Option<SoundboardCategory>> {
    let row: Option<CategoryRow> = sqlx::query_as(&format!(
        "SELECT {CATEGORY_COLUMNS} FROM soundboard_categories WHERE id = ? AND member_id = ?"
    ))
    .bind(category_id.to_canonical())
    .bind(member_id.to_canonical())
    .fetch_optional(&mut *connection)
    .await?;
    row.map(CategoryRow::into_entity).transpose()
}

/// `true` when the member has the category `category_id`.
async fn category_exists(
    connection: &mut SqliteConnection,
    member_id: GuildMemberId,
    category_id: SoundboardCategoryId,
) -> DbResult<bool> {
    Ok(read_category(connection, member_id, category_id)
        .await?
        .is_some())
}

/// `true` when another category of the member (than `except`) is named
/// `name`.
async fn name_taken(
    connection: &mut SqliteConnection,
    member_id: GuildMemberId,
    name: &str,
    except: Option<SoundboardCategoryId>,
) -> DbResult<bool> {
    let taken: i64 = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM soundboard_categories \
                         WHERE member_id = ? AND name = ? AND id IS NOT ?)",
    )
    .bind(member_id.to_canonical())
    .bind(name)
    .bind(except.map(SoundboardCategoryId::to_canonical))
    .fetch_one(&mut *connection)
    .await?;
    Ok(taken != 0)
}

/// `true` when a sound (other than `except_item`) or a category (other than
/// `except_category`) of the member already uses `accelerator`, compared
/// without ASCII case (the columns' `COLLATE NOCASE`).
async fn accelerator_taken(
    connection: &mut SqliteConnection,
    member_id: GuildMemberId,
    accelerator: &str,
    except_item: Option<MediaBoardItemId>,
    except_category: Option<SoundboardCategoryId>,
) -> DbResult<bool> {
    let taken: i64 = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM soundboard_entries \
                         WHERE member_id = ?1 AND accelerator = ?2 AND item_id IS NOT ?3) \
             OR EXISTS (SELECT 1 FROM soundboard_categories \
                         WHERE member_id = ?1 AND random_accelerator = ?2 AND id IS NOT ?4)",
    )
    .bind(member_id.to_canonical())
    .bind(accelerator)
    .bind(except_item.map(MediaBoardItemId::to_canonical))
    .bind(except_category.map(SoundboardCategoryId::to_canonical))
    .fetch_one(&mut *connection)
    .await?;
    Ok(taken != 0)
}
