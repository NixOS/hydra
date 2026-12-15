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

    #[tokio::test]
    async fn migrates_old_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presence.db");

        let opts = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let old = sqlx::SqlitePool::connect_with(opts).await.unwrap();
        sqlx::query(
            "CREATE TABLE narinfo_presence (hash TEXT PRIMARY KEY, expiry INTEGER NOT NULL)",
        )
        .execute(&old)
        .await
        .unwrap();
        // Recorded a day ago with the old fixed 60 day TTL.
        let expiry = now_epoch() + 59 * 24 * 60 * 60;
        sqlx::query("INSERT INTO narinfo_presence VALUES ('abc', ?)")
            .bind(expiry)
            .execute(&old)
            .await
            .unwrap();
        old.close().await;

        let cache = PresenceCache::open(&path, Duration::from_hours(48))
            .await
            .unwrap();
        assert!(cache.is_present("abc").await);
        let cache = PresenceCache::open(&path, Duration::from_hours(12))
            .await
            .unwrap();
        assert!(!cache.is_present("abc").await);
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
