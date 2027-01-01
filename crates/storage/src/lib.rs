//! SQLite persistence layer for `quick-expander`.
//!
//! Manages schema initialization, WAL mode configuration, and CRUD operations
//! for folders, snippets, and clipboard history.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use domain::{
    ClipboardContentType, ClipboardEntry, ClipboardEntryId, Folder, FolderId, Snippet,
    SnippetId, SnippetKind, SnippetOptions, UpsertSnippet,
};
use rusqlite::{params, Connection, OptionalExtension, Row};

/// Thread-owned SQLite repository wrapper.
///
/// # Architecture Note
/// `rusqlite::Connection` is `!Sync`. Open separate connections per thread (one in the
/// background listener thread, one in the GUI thread) — SQLite WAL mode handles concurrent
/// readers and single-writer synchronization safely without blocking the UI.
pub struct Database {
    conn: Connection,
}

impl Database {
    /// Opens (or creates) the SQLite database at `path`, enables WAL mode, and runs migrations.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let conn = Connection::open(path.as_ref())
            .with_context(|| format!("Failed to open SQLite database at {:?}", path.as_ref()))?;

        let db = Self { conn };
        db.configure_pragmas()?;
        db.run_migrations()?;
        Ok(db)
    }

    /// Opens an isolated in-memory SQLite database. Primarily intended for unit and integration tests.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("Failed to open in-memory SQLite DB")?;
        let db = Self { conn };
        db.configure_pragmas()?;
        db.run_migrations()?;
        Ok(db)
    }

    /// Configures performance and concurrency pragmas for responsive desktop usage.
    fn configure_pragmas(&self) -> Result<()> {
        self.conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 3000;
            ",
        )?;
        Ok(())
    }

    /// Creates initial tables and indexes if they do not yet exist.
    ///
    /// # Extension Point
    /// Add `PRAGMA user_version` checks here when introducing future schema migrations.
    fn run_migrations(&self) -> Result<()> {
        self.conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS folders (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                parent_id INTEGER REFERENCES folders(id) ON DELETE CASCADE,
                name TEXT NOT NULL,
                sort_order INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS snippets (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                folder_id INTEGER REFERENCES folders(id) ON DELETE SET NULL,
                title TEXT NOT NULL,
                trigger TEXT,
                content TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'plain_text',
                options_json TEXT NOT NULL DEFAULT '{}',
                is_enabled INTEGER NOT NULL DEFAULT 1,
                updated_at INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_snippets_trigger
                ON snippets(trigger)
                WHERE is_enabled = 1 AND trigger IS NOT NULL;

            CREATE INDEX IF NOT EXISTS idx_snippets_folder
                ON snippets(folder_id);

            CREATE TABLE IF NOT EXISTS clipboard_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                content_type TEXT NOT NULL DEFAULT 'text',
                text_content TEXT,
                blob_data BLOB,
                source_app TEXT,
                is_pinned INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_clipboard_created
                ON clipboard_history(is_pinned DESC, created_at DESC);
            ",
        )?;
        Ok(())
    }

    // =========================================================================
    // FOLDER OPERATIONS
    // =========================================================================

    /// Creates a new folder and returns its generated [`FolderId`].
    pub fn create_folder(
        &self,
        name: &str,
        parent_id: Option<FolderId>,
        sort_order: i32,
    ) -> Result<FolderId> {
        self.conn.execute(
            "INSERT INTO folders (parent_id, name, sort_order) VALUES (?1, ?2, ?3)",
            params![parent_id, name, sort_order],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Lists all folders ordered by `sort_order` and `name`.
    pub fn list_folders(&self) -> Result<Vec<Folder>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, parent_id, name, sort_order FROM folders ORDER BY sort_order ASC, name ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Folder {
                id: row.get(0)?,
                parent_id: row.get(1)?,
                name: row.get(2)?,
                sort_order: row.get(3)?,
            })
        })?;

        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to map folder rows")
    }

    /// Renames or moves an existing folder.
    pub fn update_folder(
        &self,
        id: FolderId,
        name: &str,
        parent_id: Option<FolderId>,
        sort_order: i32,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE folders SET name = ?1, parent_id = ?2, sort_order = ?3 WHERE id = ?4",
            params![name, parent_id, sort_order, id],
        )?;
        Ok(())
    }

    /// Deletes a folder by ID. Child folders cascade; contained snippets become uncategorized (`NULL`).
    pub fn delete_folder(&self, id: FolderId) -> Result<()> {
        self.conn
            .execute("DELETE FROM folders WHERE id = ?1", params![id])?;
        Ok(())
    }

    // =========================================================================
    // SNIPPET OPERATIONS
    // =========================================================================

    /// Inserts a new snippet or updates an existing one depending on `dto.id`.
    /// Returns the persisted [`SnippetId`].
    pub fn upsert_snippet(&self, dto: &UpsertSnippet) -> Result<SnippetId> {
        let now = unix_now();
        let options_json =
            serde_json::to_string(&dto.options).context("Failed to serialize SnippetOptions")?;
        let kind_str = dto.kind.as_str();
        let is_enabled_int: i32 = i32::from(dto.is_enabled);

        // Normalize empty triggers to `None` so partial indexes stay clean.
        let normalized_trigger = dto
            .trigger
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let Some(existing_id) = dto.id {
            self.conn.execute(
                "
                UPDATE snippets
                SET folder_id = ?1,
                    title = ?2,
                    trigger = ?3,
                    content = ?4,
                    kind = ?5,
                    options_json = ?6,
                    is_enabled = ?7,
                    updated_at = ?8
                WHERE id = ?9
                ",
                params![
                    dto.folder_id,
                    dto.title,
                    normalized_trigger,
                    dto.content,
                    kind_str,
                    options_json,
                    is_enabled_int,
                    now,
                    existing_id
                ],
            )?;
            Ok(existing_id)
        } else {
            self.conn.execute(
                "
                INSERT INTO snippets (
                    folder_id, title, trigger, content, kind, options_json, is_enabled, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                ",
                params![
                    dto.folder_id,
                    dto.title,
                    normalized_trigger,
                    dto.content,
                    kind_str,
                    options_json,
                    is_enabled_int,
                    now
                ],
            )?;
            Ok(self.conn.last_insert_rowid())
        }
    }

    /// Fetches a single snippet by its primary key.
    pub fn get_snippet(&self, id: SnippetId) -> Result<Option<Snippet>> {
        let mut stmt = self.conn.prepare(
            "
            SELECT id, folder_id, title, trigger, content, kind, options_json, is_enabled, updated_at
            FROM snippets
            WHERE id = ?1
            ",
        )?;

        stmt.query_row(params![id], Self::map_snippet_row)
            .optional()
            .context("Failed to fetch snippet by id")
    }

    /// Loads all enabled snippets that have an assigned trigger.
    /// Used by `engine` to rebuild its in-memory trigger index.
    pub fn list_active_triggers(&self) -> Result<Vec<Snippet>> {
        let mut stmt = self.conn.prepare(
            "
            SELECT id, folder_id, title, trigger, content, kind, options_json, is_enabled, updated_at
            FROM snippets
            WHERE is_enabled = 1 AND trigger IS NOT NULL
            ",
        )?;

        let rows = stmt.query_map([], Self::map_snippet_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to load active triggers")
    }

    /// Searches snippets by title, trigger, or content substring for the GUI list view.
    ///
    /// # Extension Point
    /// Replace `LIKE` with an SQLite `FTS5` virtual table if snippet count exceeds ~10,000 items.
    pub fn search_snippets(
        &self,
        query: &str,
        folder_id: Option<FolderId>,
    ) -> Result<Vec<Snippet>> {
        let pattern = format!("%{}%", query.trim());

        let sql = if folder_id.is_some() {
            "
            SELECT id, folder_id, title, trigger, content, kind, options_json, is_enabled, updated_at
            FROM snippets
            WHERE folder_id = ?1
              AND (title LIKE ?2 OR trigger LIKE ?2 OR content LIKE ?2)
            ORDER BY updated_at DESC
            "
        } else {
            "
            SELECT id, folder_id, title, trigger, content, kind, options_json, is_enabled, updated_at
            FROM snippets
            WHERE (title LIKE ?1 OR trigger LIKE ?1 OR content LIKE ?1)
            ORDER BY updated_at DESC
            "
        };

        let mut stmt = self.conn.prepare(sql)?;
        let rows = if let Some(fid) = folder_id {
            stmt.query_map(params![fid, pattern], Self::map_snippet_row)?
        } else {
            stmt.query_map(params![pattern], Self::map_snippet_row)?
        };

        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to search snippets")
    }

    /// Deletes a snippet by ID.
    pub fn delete_snippet(&self, id: SnippetId) -> Result<()> {
        self.conn
            .execute("DELETE FROM snippets WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Maps a SQLite row into a [`Snippet`] domain struct.
    fn map_snippet_row(row: &Row<'_>) -> rusqlite::Result<Snippet> {
        let kind_raw: String = row.get(5)?;
        let options_raw: String = row.get(6)?;
        let is_enabled_int: i32 = row.get(7)?;

        let options: SnippetOptions = serde_json::from_str(&options_raw).unwrap_or_default();

        Ok(Snippet {
            id: row.get(0)?,
            folder_id: row.get(1)?,
            title: row.get(2)?,
            trigger: row.get(3)?,
            content: row.get(4)?,
            kind: SnippetKind::from_db_str(&kind_raw),
            options,
            is_enabled: is_enabled_int != 0,
            updated_at: row.get(8)?,
        })
    }

    // =========================================================================
    // CLIPBOARD HISTORY OPERATIONS
    // =========================================================================

    /// Records a newly copied clipboard item.
    ///
    /// Deduplicates consecutive identical text entries by bumping `created_at` on the most recent
    /// row instead of creating duplicate entries.
    pub fn record_clipboard_text(
        &self,
        text: &str,
        source_app: Option<&str>,
    ) -> Result<ClipboardEntryId> {
        let now = unix_now();

        // Check if the latest unpinned text entry is identical to avoid duplicate spam.
        let latest: Option<(ClipboardEntryId, Option<String>)> = self
            .conn
            .query_row(
                "SELECT id, text_content FROM clipboard_history ORDER BY created_at DESC, id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        if let Some((last_id, Some(last_text))) = latest {
            if last_text == text {
                self.conn.execute(
                    "UPDATE clipboard_history SET created_at = ?1, source_app = COALESCE(?2, source_app) WHERE id = ?3",
                    params![now, source_app, last_id],
                )?;
                return Ok(last_id);
            }
        }

        self.conn.execute(
            "
            INSERT INTO clipboard_history (content_type, text_content, source_app, is_pinned, created_at)
            VALUES (?1, ?2, ?3, 0, ?4)
            ",
            params![ClipboardContentType::Text.as_str(), text, source_app, now],
        )?;

        Ok(self.conn.last_insert_rowid())
    }

    /// Retrieves recent clipboard entries (pinned items first, then newest first).
    pub fn list_clipboard_history(
        &self,
        search_query: &str,
        limit: usize,
    ) -> Result<Vec<ClipboardEntry>> {
        let pattern = format!("%{}%", search_query.trim());
        let mut stmt = self.conn.prepare(
            "
            SELECT id, content_type, text_content, blob_data, source_app, is_pinned, created_at
            FROM clipboard_history
            WHERE text_content LIKE ?1 OR ?1 = '%%'
            ORDER BY is_pinned DESC, created_at DESC, id DESC
            LIMIT ?2
            ",
        )?;

        let rows = stmt.query_map(params![pattern, limit as i64], Self::map_clipboard_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("Failed to list clipboard history")
    }

    /// Fetches a specific clipboard entry by 0-based history offset (0 = most recent).
    /// Used by `{{clipboard:N}}` placeholders during template expansion.
    pub fn get_clipboard_by_offset(&self, offset: usize) -> Result<Option<ClipboardEntry>> {
        let mut stmt = self.conn.prepare(
            "
            SELECT id, content_type, text_content, blob_data, source_app, is_pinned, created_at
            FROM clipboard_history
            ORDER BY created_at DESC, id DESC
            LIMIT 1 OFFSET ?1
            ",
        )?;

        stmt.query_row(params![offset as i64], Self::map_clipboard_row)
            .optional()
            .context("Failed to fetch clipboard entry by offset")
    }

    /// Fetches multiple clipboard entries in the exact order requested by `ids`.
    /// Used when pasting multiple selected clips from the overlay.
    pub fn get_clipboard_entries_ordered(
        &self,
        ids: &[ClipboardEntryId],
    ) -> Result<Vec<ClipboardEntry>> {
        let mut results = Vec::with_capacity(ids.len());
        let mut stmt = self.conn.prepare(
            "
            SELECT id, content_type, text_content, blob_data, source_app, is_pinned, created_at
            FROM clipboard_history
            WHERE id = ?1
            ",
        )?;

        for &id in ids {
            if let Some(entry) = stmt
                .query_row(params![id], Self::map_clipboard_row)
                .optional()?
            {
                results.push(entry);
            }
        }
        Ok(results)
    }

    /// Toggles the pinned status of a clipboard history item.
    pub fn set_clipboard_pinned(&self, id: ClipboardEntryId, pinned: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE clipboard_history SET is_pinned = ?1 WHERE id = ?2",
            params![i32::from(pinned), id],
        )?;
        Ok(())
    }

    /// Deletes unpinned clipboard history items beyond `max_unpinned_items`.
    pub fn prune_clipboard_history(&self, max_unpinned_items: usize) -> Result<usize> {
        let deleted = self.conn.execute(
            "
            DELETE FROM clipboard_history
            WHERE is_pinned = 0
              AND id NOT IN (
                  SELECT id FROM clipboard_history
                  WHERE is_pinned = 0
                  ORDER BY created_at DESC, id DESC
                  LIMIT ?1
              )
            ",
            params![max_unpinned_items as i64],
        )?;
        Ok(deleted)
    }

    /// Maps a SQLite row into a [`ClipboardEntry`] domain struct.
    fn map_clipboard_row(row: &Row<'_>) -> rusqlite::Result<ClipboardEntry> {
        let content_type_raw: String = row.get(1)?;
        let is_pinned_int: i32 = row.get(5)?;

        Ok(ClipboardEntry {
            id: row.get(0)?,
            content_type: ClipboardContentType::from_db_str(&content_type_raw),
            text_content: row.get(2)?,
            blob_data: row.get(3)?,
            source_app: row.get(4)?,
            is_pinned: is_pinned_int != 0,
            created_at: row.get(6)?,
        })
    }
}

/// Returns current Unix timestamp in seconds.
fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippet_crud_and_trigger_lookup() -> Result<()> {
        let db = Database::open_in_memory()?;
        let folder_id = db.create_folder("Work", None, 0)?;

        let id = db.upsert_snippet(&UpsertSnippet {
            id: None,
            folder_id: Some(folder_id),
            title: "Greeting".into(),
            trigger: Some(" ;hi ".into()),
            content: "Hello, {{form:Name|text}}!".into(),
            kind: SnippetKind::RichTemplate,
            options: SnippetOptions::default(),
            is_enabled: true,
        })?;

        let fetched = db.get_snippet(id)?.expect("snippet must exist");
        assert_eq!(fetched.trigger.as_deref(), Some(";hi"));
        assert_eq!(fetched.kind, SnippetKind::RichTemplate);

        let active = db.list_active_triggers()?;
        assert_eq!(active.len(), 1);
        Ok(())
    }

    #[test]
    fn clipboard_dedup_and_pruning() -> Result<()> {
        let db = Database::open_in_memory()?;
        let id1 = db.record_clipboard_text("alpha", Some("notepad.exe"))?;
        let id2 = db.record_clipboard_text("alpha", Some("notepad.exe"))?;
        assert_eq!(id1, id2);

        db.record_clipboard_text("beta", None)?;
        db.record_clipboard_text("gamma", None)?;

        let pruned = db.prune_clipboard_history(2)?;
        assert_eq!(pruned, 1);

        let remaining = db.list_clipboard_history("", 10)?;
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].text_content.as_deref(), Some("gamma"));
        Ok(())
    }
}
