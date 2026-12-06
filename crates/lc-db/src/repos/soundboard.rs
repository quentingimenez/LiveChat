//! Repository of the members' soundboards (`soundboard_categories`,
//! `soundboard_entries`, migration 0031).
//!
//! Every write runs in a `BEGIN IMMEDIATE` transaction: the checks a write
//! depends on (the item is on the member's board and has sound, the category
//! is the member's, a shortcut is free in both tables, the caps) are read
//! under the SQLite write lock, so two concurrent writes of the same member
//! cannot both pass them.
//!
//! A write the member's soundboard cannot take is not an error: it comes back
//! as a [`SoundboardRefusal`] inside `Ok`, for the caller to answer.

use lc_domain::enums::{MediaKind, MediaStatus};
use lc_domain::ids::{GuildMemberId, MediaAssetId, MediaBoardItemId, SoundboardCategoryId};
use lc_domain::soundboard::{
    SoundboardCategory, SoundboardEntry, SOUNDBOARD_MAX_CATEGORIES, SOUNDBOARD_MAX_ENTRIES,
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
    /// The item's media has no sound to play (picture, live).
    NotAudible,
    /// The category does not exist in the member's soundboard.
    CategoryNotFound,
    /// Another category of the member already has this name.
    CategoryNameTaken,
    /// Another sound or category of the member already uses this shortcut.
    AcceleratorTaken,
    /// The soundboard already holds [`lc_domain::soundboard::SOUNDBOARD_MAX_ENTRIES`] sounds.
    EntriesFull,
    /// The soundboard already holds
    /// [`lc_domain::soundboard::SOUNDBOARD_MAX_CATEGORIES`] categories.
    CategoriesFull,
    /// The order given is not exactly the member's categories and sounds.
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
    /// `false` while the media is still being normalized.
    pub ready: bool,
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
            ready: decode(
                "media_assets",
                "status",
                &self.status,
                MediaStatus::from_db_str,
            )? == MediaStatus::Ready,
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
    pub async fn entries(&self, member_id: GuildMemberId) -> DbResult<Vec<SoundboardEntryView>> {
        let rows: Vec<EntryViewRow> = sqlx::query_as(
            "SELECT e.member_id, e.item_id, e.category_id, e.position, e.volume, \
                    e.accelerator, e.created_at, \
                    b.title, a.id AS asset_id, a.kind, a.duration_sec, a.status, \
                    art.id AS art_id, art.width AS art_width, art.height AS art_height, \
                    EXISTS (SELECT 1 FROM media_board_favorites f \
                             WHERE f.member_id = e.member_id AND f.item_id = e.item_id) \
                        AS favorite \
               FROM soundboard_entries e \
               JOIN media_board_items b ON b.id = e.item_id \
               JOIN media_assets a ON a.id = b.media_asset_id \
               LEFT JOIN media_assets art \
                      ON art.id = b.artwork_asset_id AND art.status = ?2 \
              WHERE e.member_id = ?1 \
              ORDER BY e.position, e.created_at, e.item_id",
        )
        .bind(member_id.to_canonical())
        .bind(MediaStatus::Ready.as_db_str())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(EntryViewRow::into_view).collect()
    }

    /// Adds a board item to the member's soundboard, or rewrites its settings.
    ///
    /// A new sound goes after the last one; an existing one keeps its place.
    /// Refusals, in this order: [`SoundboardRefusal::ItemNotFound`],
    /// [`SoundboardRefusal::NotAudible`], [`SoundboardRefusal::CategoryNotFound`],
    /// [`SoundboardRefusal::AcceleratorTaken`], [`SoundboardRefusal::EntriesFull`]
    /// (a new sound only).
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
        let kind: Option<String> = sqlx::query_scalar(
            "SELECT a.kind FROM media_board_items b \
               JOIN media_assets a ON a.id = b.media_asset_id \
               JOIN guild_members m ON m.guild_id = b.guild_id \
              WHERE b.id = ? AND m.id = ?",
        )
        .bind(&item)
        .bind(&member)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(kind) = kind else {
            return Ok(Err(SoundboardRefusal::ItemNotFound));
        };
        let kind = decode("media_assets", "kind", &kind, MediaKind::from_db_str)?;
        if !matches!(kind, MediaKind::Audio | MediaKind::Video) {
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
            let count: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM soundboard_entries WHERE member_id = ?")
                    .bind(&member)
                    .fetch_one(&mut *tx)
                    .await?;
            if usize::try_from(count).unwrap_or(usize::MAX) >= SOUNDBOARD_MAX_ENTRIES {
                return Ok(Err(SoundboardRefusal::EntriesFull));
            }
            sqlx::query(
                "INSERT INTO soundboard_entries \
                    (member_id, item_id, category_id, position, volume, accelerator, created_at) \
                 VALUES (?1, ?2, ?3, \
                    (SELECT COALESCE(MAX(position) + 1, 0) FROM soundboard_entries \
                      WHERE member_id = ?1), \
                    ?4, ?5, ?6)",
            )
            .bind(&member)
            .bind(&item)
            .bind(&category)
            .bind(i64::from(settings.volume_percent))
            .bind(settings.accelerator)
            .bind(to_ms(now))
            .execute(&mut *tx)
            .await?;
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

    /// Removes a sound; `false` when the member did not have it.
    pub async fn delete_entry(
        &self,
        member_id: GuildMemberId,
        item_id: MediaBoardItemId,
    ) -> DbResult<bool> {
        let result =
            sqlx::query("DELETE FROM soundboard_entries WHERE member_id = ? AND item_id = ?")
                .bind(member_id.to_canonical())
                .bind(item_id.to_canonical())
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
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
    /// Each list must hold exactly the member's categories (sounds), each
    /// once: anything else is [`SoundboardRefusal::OrderMismatch`] and nothing
    /// moves.
    pub async fn reorder(
        &self,
        member_id: GuildMemberId,
        categories: &[SoundboardCategoryId],
        items: &[MediaBoardItemId],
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
        let existing_items: Vec<String> =
            sqlx::query_scalar("SELECT item_id FROM soundboard_entries WHERE member_id = ?")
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
                "UPDATE soundboard_entries SET position = ? WHERE member_id = ? AND item_id = ?",
            )
            .bind(i64::try_from(position).unwrap_or(i64::MAX))
            .bind(&member)
            .bind(id)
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
