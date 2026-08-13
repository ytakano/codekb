//! The persistent stat-based hash cache (migration 8 in `migrations.rs`;
//! plan/codekb.md's incremental-update performance work, Part A): a snapshot-
//! independent table letting `codekb update` skip re-reading and re-hashing
//! an input file whose `stat(2)` identity has not changed since the last
//! time it was hashed.
//!
//! This module owns only the SQL: [`Store::load_stat_cache`] reads the whole
//! table in one query, and [`Store::upsert_stat_cache`] writes every
//! new/changed entry back in one transaction. Deciding a file's *current*
//! stat identity, comparing it against a loaded [`StatCacheEntry`], and
//! deciding whether a miss still needs a full read+hash is `codekb-cli`'s
//! job (`commands::update`'s stat-pass doc comment) -- this table knows
//! nothing about build contexts, shards, or snapshots at all; see
//! `migrations.rs`'s migration 8 doc comment for the freshness contract this
//! cache relies on and its `CODEKB_NO_STAT_CACHE` escape hatch.

use std::collections::HashMap;

use rusqlite::params;

use crate::error::StoreError;
use crate::store::Store;

/// One cached file's `stat(2)` identity and content hash, as stored in
/// `file_stat_cache` (migration 8): `size` in bytes, `mtime_ns` as whole
/// nanoseconds since the Unix epoch (`mtime * 1_000_000_000 + mtime_nsec`,
/// computed by the caller with checked `i128` arithmetic -- see
/// `commands::update`'s stat-pass doc comment), and `inode` (`st_ino`).
///
/// A file whose current stat triple matches an entry [`Store::load_stat_cache`]
/// read back can reuse `hash` without being read from disk again; any other
/// outcome (no entry for that path, or a triple that does not match) means
/// the file must be read and re-hashed, and the fresh
/// `(size, mtime_ns, inode, hash)` recorded via [`Store::upsert_stat_cache`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatCacheEntry {
    /// File size in bytes at the time `hash` was computed.
    pub size: u64,
    /// Modification time, in whole nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
    /// Inode number (`st_ino`) at the time `hash` was computed.
    pub inode: u64,
    /// The file's content hash (the same hex-SHA-256 encoding
    /// `commands::update::hash_input_file` produces).
    pub hash: String,
}

impl Store {
    /// Loads the entire persistent stat cache in one query, keyed by path.
    ///
    /// The cache is a pure, snapshot-independent best-effort table (see
    /// `migrations.rs`'s migration 8 doc comment): it may contain rows for
    /// paths that no longer exist, or that belong to a repository state this
    /// call's caller has already moved past. That is harmless -- a caller
    /// only ever trusts an entry after independently confirming the path's
    /// *current* stat identity still matches it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on database failure, or
    /// [`StoreError::IdOverflow`] if a stored `size`/`inode` does not fit a
    /// `u64` -- which can only happen for a row written by something other
    /// than [`Store::upsert_stat_cache`], since that method's own
    /// `u64 -> i64` conversion at write time already rejects a value that
    /// would not round-trip.
    pub fn load_stat_cache(&self) -> Result<HashMap<String, StatCacheEntry>, StoreError> {
        let guard = self.lock()?;
        let mut stmt =
            guard.prepare("SELECT path, size, mtime_ns, inode, hash FROM file_stat_cache")?;
        let rows = stmt.query_map([], |row| {
            let path: String = row.get(0)?;
            let size: i64 = row.get(1)?;
            let mtime_ns: i64 = row.get(2)?;
            let inode: i64 = row.get(3)?;
            let hash: String = row.get(4)?;
            Ok((path, size, mtime_ns, inode, hash))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (path, size, mtime_ns, inode, hash) = row?;
            let entry = StatCacheEntry {
                size: u64::try_from(size).map_err(|_| StoreError::IdOverflow)?,
                mtime_ns,
                inode: u64::try_from(inode).map_err(|_| StoreError::IdOverflow)?,
                hash,
            };
            out.insert(path, entry);
        }
        Ok(out)
    }

    /// Upserts every `(path, entry)` pair in `entries` into the persistent
    /// stat cache, in one transaction: a `path` already present is
    /// overwritten with `entry`'s fresh stat identity and hash, a `path` not
    /// yet present is inserted. Mirrors [`crate::Store::record_files`]'s
    /// one-lock/one-transaction batching (rather than one transaction per
    /// entry) for the same reason -- `codekb update` can call this with tens
    /// of thousands of entries in one run.
    ///
    /// An empty `entries` slice is a no-op: it does not even acquire the
    /// lock or open a transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::IdOverflow`] if an entry's `size`/`inode` does
    /// not fit the table's stored `INTEGER` (`i64`) width, or
    /// [`StoreError::Sqlite`] on any other database failure.
    pub fn upsert_stat_cache(
        &self,
        entries: &[(String, StatCacheEntry)],
    ) -> Result<(), StoreError> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut guard = self.lock()?;
        let tx = guard.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO file_stat_cache (path, size, mtime_ns, inode, hash) \
                 VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT(path) DO UPDATE SET \
                    size = excluded.size, mtime_ns = excluded.mtime_ns, \
                    inode = excluded.inode, hash = excluded.hash",
            )?;
            for (path, entry) in entries {
                let size = i64::try_from(entry.size).map_err(|_| StoreError::IdOverflow)?;
                let inode = i64::try_from(entry.inode).map_err(|_| StoreError::IdOverflow)?;
                stmt.execute(params![path, size, entry.mtime_ns, inode, entry.hash])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use super::*;

    fn open(tag: &str) -> Store {
        let path = std::env::temp_dir().join(format!(
            "codekb-store-stat-cache-test-{tag}-{}.sqlite3",
            std::process::id()
        ));
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let candidate = std::path::PathBuf::from(format!("{}{suffix}", path.display()));
            if std::fs::remove_file(&candidate).is_err() {
                // first run: nothing to clean up
            }
        }
        Store::open(&path).expect("open store")
    }

    fn entry(hash: &str) -> StatCacheEntry {
        StatCacheEntry {
            size: 1234,
            mtime_ns: 987_654_321,
            inode: 42,
            hash: hash.to_owned(),
        }
    }

    #[test]
    fn load_stat_cache_is_empty_before_any_upsert() {
        let store = open("empty");
        assert_eq!(store.load_stat_cache().expect("load"), HashMap::new());
    }

    #[test]
    fn upsert_then_reload_round_trips_every_entry() {
        let store = open("round-trip");
        let entries = vec![
            ("src/a.rs".to_owned(), entry("hash-a")),
            ("src/b.rs".to_owned(), entry("hash-b")),
        ];
        store.upsert_stat_cache(&entries).expect("upsert");

        let loaded = store.load_stat_cache().expect("load");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.get("src/a.rs"), Some(&entry("hash-a")));
        assert_eq!(loaded.get("src/b.rs"), Some(&entry("hash-b")));
    }

    #[test]
    fn upserting_the_same_path_again_overwrites_the_previous_entry() {
        let store = open("overwrite");
        store
            .upsert_stat_cache(&[("src/a.rs".to_owned(), entry("hash-v1"))])
            .expect("first upsert");

        let mut changed = entry("hash-v2");
        changed.size = 9999;
        changed.mtime_ns = 111_111_111;
        changed.inode = 7;
        store
            .upsert_stat_cache(&[("src/a.rs".to_owned(), changed.clone())])
            .expect("second upsert");

        let loaded = store.load_stat_cache().expect("load");
        assert_eq!(
            loaded.len(),
            1,
            "the same path must not create a second row"
        );
        assert_eq!(loaded.get("src/a.rs"), Some(&changed));
    }

    #[test]
    fn upsert_with_no_entries_is_a_no_op() {
        let store = open("no-op");
        store.upsert_stat_cache(&[]).expect("empty upsert");
        assert_eq!(store.load_stat_cache().expect("load"), HashMap::new());
    }
}
