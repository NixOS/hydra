CREATE TABLE IF NOT EXISTS narinfo_seen (
    hash    TEXT PRIMARY KEY,
    seen_at INTEGER NOT NULL
);

-- `narinfo_seen` replaces `narinfo_presence`, which stored expiry times. Its rows
-- were all written with a fixed 60 day TTL, so the seen time is exact.
CREATE TABLE IF NOT EXISTS narinfo_presence (
    hash   TEXT PRIMARY KEY,
    expiry INTEGER NOT NULL
);
INSERT OR IGNORE INTO narinfo_seen (hash, seen_at)
    SELECT hash, expiry - 60 * 24 * 60 * 60 FROM narinfo_presence;
DROP TABLE narinfo_presence;
