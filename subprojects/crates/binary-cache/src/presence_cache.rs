//! Persistent positive cache for narinfo presence.
//!
//! A narinfo HEAD costs ~165ms and the same heavily-shared inputs (stdenv,
//! bash, ...) are checked over and over; the in-memory cache also starts cold
//! after a restart. Persisting recent present paths in `SQLite` avoids both.
//!
//! Only positive results are cached, with a TTL: the cache can garbage-collect
//! a path, so a stale "present" must expire and fall back to a real HEAD. Rows
//! store when a path was seen, so a changed TTL applies to existing rows too.

use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

#[derive(Debug, Clone)]
pub(crate) struct PresenceCache {
    pool: sqlx::SqlitePool,
    ttl_secs: i64,
}

fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .try_into()
        .unwrap_or(i64::MAX)
}

/// Renames the old `narinfo_presence` table, whose expiry was always seen time
/// plus 60 days, to `narinfo_seen`. If `narinfo_seen` already has rows, the host
/// migrated before, so the old table is dropped instead. Copying the rows took
/// minutes for 28M rows and ran past systemd's start timeout.
async fn migrate_presence_table(pool: &sqlx::SqlitePool) -> Result<(), sqlx::Error> {
    // Hold the write lock from the checks through the commit.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let has_old: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'narinfo_presence')",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !has_old {
        return Ok(());
    }
    let seen_populated: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM narinfo_seen)")
        .fetch_one(&mut *tx)
        .await?;

    tracing::info!("migrating presence cache table narinfo_presence");
    let start = std::time::Instant::now();
    let sql = if seen_populated {
        "DROP TABLE narinfo_presence;"
    } else {
        "DROP TABLE narinfo_seen;
         ALTER TABLE narinfo_presence RENAME TO narinfo_seen;
         ALTER TABLE narinfo_seen RENAME COLUMN expiry TO seen_at;
         UPDATE narinfo_seen SET seen_at = seen_at - 60 * 24 * 60 * 60;"
    };
    sqlx::query(sql).execute(&mut *tx).await?;
    tx.commit().await?;
    // Shrink the WAL, which the rewrite grows to about the table's size.
    if let Err(e) = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(pool)
        .await
    {
        tracing::warn!("presence cache WAL truncate failed: {e}");
    }
    tracing::info!("presence cache migrated in {:?}", start.elapsed());
    Ok(())
}

impl PresenceCache {
    pub(crate) async fn open(path: &std::path::Path, ttl: Duration) -> Result<Self, sqlx::Error> {
        if let Some(parent) = path.parent() {
            fs_err::tokio::create_dir_all(parent)
                .await
                .map_err(sqlx::Error::Io)?;
        }
        // It is only a cache, so trade durability for far fewer fsyncs: WAL
        // plus synchronous=NORMAL avoids a sync per write, which on ZFS is a
        // ZIL commit and dominated ingestion time.
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(30));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await?;
        // The schema also feeds `sqlx-prepare.sh`, which checks the queries
        // below against a SQLite database built from it.
        sqlx::query(include_str!("presence_cache.sql"))
            .execute(&pool)
            .await?;
        migrate_presence_table(&pool).await?;
        Ok(Self {
            pool,
            ttl_secs: i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX),
        })
    }

    pub(crate) async fn is_present(&self, hash: &str) -> bool {
        let row = sqlx::query_scalar!("SELECT seen_at FROM narinfo_seen WHERE hash = ?", hash)
            .fetch_optional(&self.pool)
            .await;
        match row {
            Ok(Some(seen_at)) => seen_at > now_epoch().saturating_sub(self.ttl_secs),
            Ok(None) => false,
            Err(e) => {
                tracing::warn!("presence cache read for {hash} failed: {e}");
                false
            }
        }
    }

    pub(crate) async fn record_present(&self, hash: &str) {
        let now = now_epoch();
        if let Err(e) = sqlx::query!(
            "INSERT OR REPLACE INTO narinfo_seen (hash, seen_at) VALUES (?, ?)",
            hash,
            now
        )
        .execute(&self.pool)
        .await
        {
            tracing::warn!("presence cache write for {hash} failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[tokio::test]
    async fn records_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presence.db");

        let cache = PresenceCache::open(&path, Duration::from_mins(1))
            .await
            .unwrap();
        assert!(!cache.is_present("abc").await);
        cache.record_present("abc").await;
        assert!(cache.is_present("abc").await);

        // A zero TTL entry is immediately stale.
        let expiring = PresenceCache::open(&path, Duration::ZERO).await.unwrap();
        expiring.record_present("def").await;
        assert!(!expiring.is_present("def").await);
    }

    #[tokio::test]
    async fn changed_ttl_applies_to_existing_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presence.db");

        let long = PresenceCache::open(&path, Duration::from_hours(24 * 60))
            .await
            .unwrap();
        long.record_present("abc").await;
        assert!(long.is_present("abc").await);

        let zero = PresenceCache::open(&path, Duration::ZERO).await.unwrap();
        assert!(!zero.is_present("abc").await);

        // The row stores when the path was seen, so raising the TTL makes it present again.
        let short = PresenceCache::open(&path, Duration::from_hours(24 * 7))
            .await
            .unwrap();
        assert!(short.is_present("abc").await);
    }

    const OLD_TABLE: &str =
        "CREATE TABLE narinfo_presence (hash TEXT PRIMARY KEY, expiry INTEGER NOT NULL);";
    const NEW_TABLE: &str =
        "CREATE TABLE narinfo_seen (hash TEXT PRIMARY KEY, seen_at INTEGER NOT NULL);";
    const DAY: i64 = 24 * 60 * 60;

    async fn seed(path: &std::path::Path, sql: String) {
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true);
        let pool = sqlx::SqlitePool::connect_with(opts).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    async fn tables(cache: &PresenceCache) -> Vec<String> {
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .fetch_all(&cache.pool)
            .await
            .unwrap()
    }

    /// Written a day ago with the old fixed 60 day TTL.
    fn old_row(hash: &str) -> String {
        let expiry = now_epoch() - DAY + 60 * DAY;
        format!("INSERT INTO narinfo_presence VALUES ('{hash}', {expiry});")
    }

    #[tokio::test]
    async fn migrates_when_not_started() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presence.db");
        seed(&path, format!("{OLD_TABLE}{}", old_row("abc"))).await;

        let cache = PresenceCache::open(&path, Duration::from_hours(48))
            .await
            .unwrap();
        assert_eq!(tables(&cache).await, ["narinfo_seen"]);
        assert!(cache.is_present("abc").await);
        let cache = PresenceCache::open(&path, Duration::from_hours(12))
            .await
            .unwrap();
        assert!(!cache.is_present("abc").await);
    }

    #[tokio::test]
    async fn migrates_after_interrupted_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presence.db");
        // Left behind by the killed copy-based migration.
        seed(&path, format!("{OLD_TABLE}{NEW_TABLE}{}", old_row("abc"))).await;

        let cache = PresenceCache::open(&path, Duration::from_hours(48))
            .await
            .unwrap();
        assert_eq!(tables(&cache).await, ["narinfo_seen"]);
        assert!(cache.is_present("abc").await);
        let cache = PresenceCache::open(&path, Duration::from_hours(12))
            .await
            .unwrap();
        assert!(!cache.is_present("abc").await);
    }

    #[tokio::test]
    async fn keeps_finished_migration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presence.db");
        let seen_at = now_epoch() - DAY;
        seed(
            &path,
            format!("{NEW_TABLE}INSERT INTO narinfo_seen VALUES ('abc', {seen_at});"),
        )
        .await;

        let cache = PresenceCache::open(&path, Duration::from_hours(48))
            .await
            .unwrap();
        assert_eq!(tables(&cache).await, ["narinfo_seen"]);
        assert!(cache.is_present("abc").await);
        let cache = PresenceCache::open(&path, Duration::from_hours(12))
            .await
            .unwrap();
        assert!(!cache.is_present("abc").await);
    }

    #[tokio::test]
    async fn keeps_finished_migration_over_recreated_old_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presence.db");
        // A rollback to a version before `narinfo_seen` recreated the old table.
        let seen_at = now_epoch() - DAY;
        seed(
            &path,
            format!(
                "{NEW_TABLE}INSERT INTO narinfo_seen VALUES ('abc', {seen_at});{OLD_TABLE}{}",
                old_row("def")
            ),
        )
        .await;

        let cache = PresenceCache::open(&path, Duration::from_hours(48))
            .await
            .unwrap();
        assert_eq!(tables(&cache).await, ["narinfo_seen"]);
        assert!(cache.is_present("abc").await);
        assert!(!cache.is_present("def").await);
    }

    #[tokio::test]
    async fn survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presence.db");
        {
            let cache = PresenceCache::open(&path, Duration::from_mins(1))
                .await
                .unwrap();
            cache.record_present("persisted").await;
        }
        let reopened = PresenceCache::open(&path, Duration::from_mins(1))
            .await
            .unwrap();
        assert!(reopened.is_present("persisted").await);
    }
}
