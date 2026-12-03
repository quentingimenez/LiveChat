//! In-memory cache of the configurable rights (`role_rights` table).
//!
//! The table is read once at startup ([`RightsStore::reload`]) and reloaded
//! after every successful `PUT /admin/api/rights`. Every enforcement point reads
//! this cache instead of comparing roles directly: overlay handlers, the Discord
//! bot (through [`lc_discord::rights::RightsSource`]) and `POST /ingest`.
//!
//! The table lock is never held across an `.await`: checks take a snapshot of the
//! table through [`RightsStore::snapshot`] or the tiny read-lock helpers. The store is
//! shared by cloning (`Arc<RwLock<…>>`), so every `AppState` clone sees the same
//! rights.

use std::future::Future;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use lc_db::{Db, DbError};
use lc_domain::rights::{Action, RightsRole, RightsTable, Surface};

/// `server_flags` key of the `discordAdminIsAdmin` switch.
pub const DISCORD_ADMIN_IS_ADMIN_FLAG: &str = "discordAdminIsAdmin";

/// Built-in value of the switch, used to keep `server_flags` free of rows that
/// merely repeat a default (`RightsTable::new`).
const DISCORD_ADMIN_IS_ADMIN_DEFAULT: bool = true;

/// Shared rights cache held by [`crate::app::AppState`].
#[derive(Clone, Debug, Default)]
pub struct RightsStore {
    table: Arc<RwLock<RightsTable>>,
    /// Held from reading the database to replacing `table`, see [`Self::reload`].
    reloading: Arc<tokio::sync::Mutex<()>>,
}

impl RightsStore {
    /// Store with the built-in defaults (no database configured, or before the
    /// startup load).
    pub fn new() -> Self {
        Self::default()
    }

    /// Store holding an explicit table (tests, startup failure fallback).
    pub fn with_table(table: RightsTable) -> Self {
        Self {
            table: Arc::new(RwLock::new(table)),
            reloading: Arc::default(),
        }
    }

    /// Clone of the current table, for a consistent multi-cell computation.
    pub fn snapshot(&self) -> RightsTable {
        self.read().clone()
    }

    /// `true` when `role` may perform `action` on `surface`.
    pub fn allowed(&self, surface: Surface, action: Action, role: RightsRole) -> bool {
        self.read().allowed(surface, action, role)
    }

    /// `true` when a Discord server administrator counts as `admin`.
    pub fn discord_admin_is_admin(&self) -> bool {
        self.read().discord_admin_is_admin()
    }

    /// Replaces the cached table with the one stored in `db`.
    ///
    /// Unknown `surface`/`action`/`role` values are skipped with a warning: the
    /// admin route validates them before writing, so they can only come from a
    /// hand-edited database.
    ///
    /// Reloads run one at a time. Otherwise, of two concurrent changes, the
    /// older read could be cached last and hide the newer change until the next
    /// reload: a revoked right would stay granted.
    pub async fn reload(&self, db: &Db) -> Result<(), DbError> {
        self.reload_with(load_table(db)).await
    }

    /// Runs `load`, then caches the table it returns.
    async fn reload_with(
        &self,
        load: impl Future<Output = Result<RightsTable, DbError>>,
    ) -> Result<(), DbError> {
        let _reloading = self.reloading.lock().await;
        let table = load.await?;
        *self.write() = table;
        Ok(())
    }

    /// Replaces the cached table without touching the database (tests).
    pub fn replace(&self, table: RightsTable) {
        *self.write() = table;
    }

    fn read(&self) -> RwLockReadGuard<'_, RightsTable> {
        self.table
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, RightsTable> {
        self.table
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Loads the persisted overrides and the `discordAdminIsAdmin` flag.
pub async fn load_table(db: &Db) -> Result<RightsTable, DbError> {
    let rows = sqlx::query_as::<_, (String, String, String, i64)>(
        "SELECT surface, action, role, allowed FROM role_rights",
    )
    .fetch_all(db.pool())
    .await
    .map_err(DbError::from)?;

    let mut table = RightsTable::new();
    for (surface, action, role, allowed) in rows {
        let Some(surface) = Surface::from_id(surface.trim()) else {
            tracing::warn!(%surface, "role_rights row ignored: unknown surface");
            continue;
        };
        let Some(action) = Action::from_id(action.trim()) else {
            tracing::warn!(%action, "role_rights row ignored: unknown action");
            continue;
        };
        let Some(role) = RightsRole::from_id(role.trim()) else {
            tracing::warn!(%role, "role_rights row ignored: unknown role");
            continue;
        };
        let allowed = allowed != 0;
        // A row that repeats the built-in default carries no information: the
        // contract treats a missing row as "use the built-in default", and
        // `save_table` deletes such rows. Skipping it here keeps the in-memory
        // override set identical to the normalized storage.
        if allowed == RightsTable::default_allowed(surface, action, role) {
            tracing::debug!(
                surface = surface.id(),
                action = action.id(),
                role = role.id(),
                "role_rights row ignored: equals the built-in default"
            );
            continue;
        }
        table.set_override(surface, action, role, allowed);
    }

    if let Some(value) = server_flag(db, DISCORD_ADMIN_IS_ADMIN_FLAG).await? {
        match value.trim() {
            "true" | "1" => table.set_discord_admin_is_admin(true),
            "false" | "0" => table.set_discord_admin_is_admin(false),
            other => tracing::warn!(
                flag = DISCORD_ADMIN_IS_ADMIN_FLAG,
                value = other,
                "server_flags value ignored (expected a boolean)"
            ),
        }
    }

    Ok(table)
}

/// One cell accepted by the admin route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RightsCell {
    /// Surface configured.
    pub surface: Surface,
    /// Action configured.
    pub action: Action,
    /// Role configured.
    pub role: RightsRole,
    /// New value.
    pub allowed: bool,
}

/// Applies the provided cells in one transaction.
///
/// The admin console sends **only the cells the operator changed**
/// (`rightsPayload` in `apps/lc-admin-web/src/rights.ts`), so omitted cells keep
/// their stored override. A cell set back to its built-in default is **deleted**
/// rather than stored: `docs/rust/admin-console-api.md` defines a missing row as
/// "use the built-in default", so a stored row equal to the current default would
/// shadow a future default change. The console's « Valeurs par défaut » button
/// therefore produces deletions, not upserts.
///
/// `discord_admin_is_admin` is only written when `Some`, so a `PUT` that sends
/// only cells keeps the current switch. Setting it back to its default (`true`)
/// deletes the flag row for the same reason.
pub async fn save_table(
    db: &Db,
    cells: &[RightsCell],
    discord_admin_is_admin: Option<bool>,
) -> Result<(), DbError> {
    let mut tx = db.pool().begin().await.map_err(DbError::Sqlx)?;

    for cell in cells {
        let default = RightsTable::default_allowed(cell.surface, cell.action, cell.role);
        if cell.allowed == default {
            sqlx::query("DELETE FROM role_rights WHERE surface = ? AND action = ? AND role = ?")
                .bind(cell.surface.id())
                .bind(cell.action.id())
                .bind(cell.role.id())
                .execute(&mut *tx)
                .await
                .map_err(DbError::Sqlx)?;
        } else {
            sqlx::query(
                "INSERT INTO role_rights (surface, action, role, allowed) VALUES (?, ?, ?, ?) \
                 ON CONFLICT (surface, action, role) DO UPDATE SET allowed = excluded.allowed",
            )
            .bind(cell.surface.id())
            .bind(cell.action.id())
            .bind(cell.role.id())
            .bind(if cell.allowed { 1_i64 } else { 0_i64 })
            .execute(&mut *tx)
            .await
            .map_err(DbError::Sqlx)?;
        }
    }

    if let Some(value) = discord_admin_is_admin {
        if value == DISCORD_ADMIN_IS_ADMIN_DEFAULT {
            sqlx::query("DELETE FROM server_flags WHERE key = ?")
                .bind(DISCORD_ADMIN_IS_ADMIN_FLAG)
                .execute(&mut *tx)
                .await
                .map_err(DbError::Sqlx)?;
        } else {
            sqlx::query(
                "INSERT INTO server_flags (key, value) VALUES (?, ?) \
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            )
            .bind(DISCORD_ADMIN_IS_ADMIN_FLAG)
            .bind(if value { "true" } else { "false" })
            .execute(&mut *tx)
            .await
            .map_err(DbError::Sqlx)?;
        }
    }

    tx.commit().await.map_err(DbError::Sqlx)
}

/// Reads one `server_flags` row.
async fn server_flag(db: &Db, key: &str) -> Result<Option<String>, DbError> {
    sqlx::query_scalar::<_, String>("SELECT value FROM server_flags WHERE key = ?")
        .bind(key)
        .fetch_optional(db.pool())
        .await
        .map_err(DbError::from)
}

impl lc_discord::rights::RightsSource for RightsStore {
    fn table(&self) -> RightsTable {
        self.snapshot()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use futures_util::FutureExt;
    use lc_db::{Db, DbConfig};
    use lc_domain::rights::{Action, RightsRole, Surface};

    use super::{load_table, save_table, RightsCell, RightsStore};

    #[tokio::test]
    async fn defaults_are_used_without_any_row() {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        let store = RightsStore::new();
        store.reload(&db).await.unwrap();

        assert!(store.discord_admin_is_admin());
        assert!(!store.allowed(Surface::Overlay, Action::TriggerPlayback, RightsRole::Guest));
        assert!(store.allowed(
            Surface::Overlay,
            Action::TriggerPlayback,
            RightsRole::Member
        ));
    }

    #[tokio::test]
    async fn rows_and_flag_are_loaded() {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        save_table(
            &db,
            &[RightsCell {
                surface: Surface::Discord,
                action: Action::Stop,
                role: RightsRole::Guest,
                allowed: true,
            }],
            Some(false),
        )
        .await
        .unwrap();

        let table = load_table(&db).await.unwrap();
        assert!(!table.discord_admin_is_admin());
        assert!(table.allowed(Surface::Discord, Action::Stop, RightsRole::Guest));
        assert!(!table.allowed(Surface::Discord, Action::Stop, RightsRole::Member));
    }

    #[tokio::test]
    async fn save_upserts_cells_and_keeps_the_flag_when_absent() {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        let first = RightsCell {
            surface: Surface::Overlay,
            action: Action::TriggerPlayback,
            role: RightsRole::Guest,
            allowed: true,
        };
        save_table(&db, &[first], Some(false)).await.unwrap();
        assert!(!load_table(&db).await.unwrap().discord_admin_is_admin());

        // A later PUT only carries the cells the operator changed: the first
        // override must survive.
        let second = RightsCell {
            surface: Surface::Extension,
            action: Action::Send,
            role: RightsRole::Guest,
            allowed: true,
        };
        save_table(&db, &[second], None).await.unwrap();
        let table = load_table(&db).await.unwrap();
        assert!(!table.discord_admin_is_admin());
        assert!(table.allowed(Surface::Extension, Action::Send, RightsRole::Guest));
        assert!(table.allowed(Surface::Overlay, Action::TriggerPlayback, RightsRole::Guest));
    }

    #[tokio::test]
    async fn saving_the_same_cell_twice_updates_it() {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        let cell = |allowed| RightsCell {
            surface: Surface::Overlay,
            action: Action::AddMedia,
            role: RightsRole::Guest,
            allowed,
        };
        save_table(&db, &[cell(true)], None).await.unwrap();
        assert!(load_table(&db).await.unwrap().allowed(
            Surface::Overlay,
            Action::AddMedia,
            RightsRole::Guest
        ));
        save_table(&db, &[cell(false)], None).await.unwrap();
        assert!(!load_table(&db).await.unwrap().allowed(
            Surface::Overlay,
            Action::AddMedia,
            RightsRole::Guest
        ));
    }

    #[tokio::test]
    async fn corrupt_rows_are_ignored() {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        // The table CHECK constraints freeze surface and role values; an
        // unknown action can still be written by a hand-edited database.
        sqlx::query(
            "INSERT INTO role_rights (surface, action, role, allowed) \
             VALUES ('overlay', 'inconnue', 'guest', 1)",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let table = load_table(&db).await.unwrap();
        assert_eq!(table.override_count(), 0);
    }

    #[tokio::test]
    async fn rows_equal_to_the_default_are_ignored() {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        // `addMedia` for a guest defaults to `false`: a legacy row written by the
        // former reset behaviour must not count as an override.
        sqlx::query(
            "INSERT INTO role_rights (surface, action, role, allowed) \
             VALUES ('overlay', 'addMedia', 'guest', 0)",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let table = load_table(&db).await.unwrap();
        assert_eq!(table.override_count(), 0);
        assert!(!table.allowed(Surface::Overlay, Action::AddMedia, RightsRole::Guest));
    }

    /// Rows stored for one cell, the diagnostic used by the reset tests.
    async fn stored_rows(db: &Db) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM role_rights")
            .fetch_one(db.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn setting_a_cell_back_to_its_default_removes_the_override() {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        let cell = |allowed| RightsCell {
            surface: Surface::Overlay,
            action: Action::TriggerPlayback,
            role: RightsRole::Guest,
            allowed,
        };
        // The built-in default for this cell is `false`: storing `true` creates
        // an override, storing `false` again must leave no row behind.
        save_table(&db, &[cell(true)], None).await.unwrap();
        assert_eq!(stored_rows(&db).await, 1);

        save_table(&db, &[cell(false)], None).await.unwrap();
        assert_eq!(stored_rows(&db).await, 0);
        let table = load_table(&db).await.unwrap();
        assert_eq!(
            table.override_of(Surface::Overlay, Action::TriggerPlayback, RightsRole::Guest),
            None
        );
        assert!(!table.allowed(Surface::Overlay, Action::TriggerPlayback, RightsRole::Guest));
    }

    /// Stored `discordAdminIsAdmin` row, `None` when the default applies.
    async fn stored_flag(db: &Db) -> Option<String> {
        sqlx::query_scalar("SELECT value FROM server_flags WHERE key = ?")
            .bind("discordAdminIsAdmin")
            .fetch_optional(db.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn setting_the_discord_flag_back_to_its_default_removes_the_row() {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();

        save_table(&db, &[], Some(false)).await.unwrap();
        assert_eq!(stored_flag(&db).await.as_deref(), Some("false"));

        // `true` is the built-in default: the row must go away so a future
        // default change applies instead of being shadowed by a stale row.
        save_table(&db, &[], Some(true)).await.unwrap();
        assert_eq!(stored_flag(&db).await, None);
        assert!(load_table(&db).await.unwrap().discord_admin_is_admin());
    }

    /// A reload that read the table before a change must not overwrite a reload
    /// that read it after: the cache would keep a right the database revoked.
    #[tokio::test]
    async fn an_older_reload_never_overwrites_a_newer_one() {
        let store = RightsStore::new();
        // The only action granted to the guests.
        let granted = std::cell::Cell::new(Action::Tts);
        let gate = tokio::sync::Notify::new();
        // Like `load_table`, reads what is stored once it is awaited.
        let load = |wait: bool| {
            let (granted, gate) = (&granted, &gate);
            async move {
                let mut table = lc_domain::rights::RightsTable::new();
                table.set_override(Surface::Discord, granted.get(), RightsRole::Guest, true);
                if wait {
                    gate.notified().await;
                }
                Ok(table)
            }
        };

        tokio::join!(
            biased;
            async { store.reload_with(load(true)).await.unwrap() },
            async {
                // The first reload has read `Tts`: grant `Stop` instead, reload
                // again, and only then let the first one finish.
                granted.set(Action::Stop);
                let mut newer = std::pin::pin!(store.reload_with(load(false)));
                let done = newer.as_mut().now_or_never().is_some();
                gate.notify_one();
                if !done {
                    newer.await.unwrap();
                }
            }
        );
        assert!(store.allowed(Surface::Discord, Action::Stop, RightsRole::Guest));
        assert!(!store.allowed(Surface::Discord, Action::Tts, RightsRole::Guest));
    }

    /// `reload` reads the database once its turn comes, not before waiting.
    #[tokio::test]
    async fn a_waiting_reload_sees_the_changes_made_meanwhile() {
        let db = Db::open_in_memory(&DbConfig::default()).await.unwrap();
        let store = RightsStore::new();
        let turn = store.reloading.lock().await;
        let mut reload = std::pin::pin!(store.reload(&db));
        let wait = std::time::Duration::from_millis(100);
        assert!(tokio::time::timeout(wait, reload.as_mut()).await.is_err());

        let cell = RightsCell {
            surface: Surface::Discord,
            action: Action::Stop,
            role: RightsRole::Guest,
            allowed: true,
        };
        save_table(&db, &[cell], None).await.unwrap();
        drop(turn);
        reload.await.unwrap();
        assert!(store.allowed(cell.surface, cell.action, cell.role));
    }

    #[test]
    fn a_store_built_from_a_table_and_its_discord_view_use_that_table() {
        let mut table = lc_domain::rights::RightsTable::new();
        table.set_override(Surface::Discord, Action::Tts, RightsRole::Guest, true);
        let store = RightsStore::with_table(table);
        assert!(store.allowed(Surface::Discord, Action::Tts, RightsRole::Guest));

        // The Discord bot reads the rights through `RightsSource`.
        let seen = lc_discord::rights::RightsSource::table(&store);
        assert!(seen.allowed(Surface::Discord, Action::Tts, RightsRole::Guest));
        assert_eq!(seen.override_count(), 1);
    }
}
