//! Paired devices for Gertie's remote access page (#65): only SHA-256
//! hashes of session tokens touch disk, and a token's last-seen stamp
//! moves at most once a minute so an open SSE stream never churns SQLite.

use crate::SessionStore;
use rusqlite::Connection;

#[derive(Clone, Debug)]
pub struct PairedDevice {
    pub id: i64,
    pub label: String,
    pub created_at: String,
    pub last_seen_at: Option<String>,
    /// SHA-256 hash of the device's session token. Never serialized to the
    /// remote page; used locally to revoke live streams immediately.
    pub token_hash: String,
}

pub(crate) fn migrate(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS remote_devices (
             id INTEGER PRIMARY KEY,
             token_hash TEXT NOT NULL UNIQUE,
             label TEXT NOT NULL,
             created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
             last_seen_at TEXT
         );",
    )
}

impl SessionStore {
    pub fn add_remote_device(&self, token_hash: &str, label: &str) -> rusqlite::Result<()> {
        self.with_connection(|connection| {
            connection.execute(
                "INSERT INTO remote_devices (token_hash, label) VALUES (?1, ?2)
                 ON CONFLICT(token_hash) DO UPDATE SET label = excluded.label",
                rusqlite::params![token_hash, label],
            )?;
            Ok(())
        })
    }

    pub fn remote_device_hash_exists(&self, token_hash: &str) -> bool {
        self.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT 1 FROM remote_devices WHERE token_hash = ?1",
                    rusqlite::params![token_hash],
                    |_| Ok(()),
                )
                .is_ok()
        })
    }

    pub fn touch_remote_device(&self, token_hash: &str) -> rusqlite::Result<()> {
        self.with_connection(|connection| {
            connection.execute(
                "UPDATE remote_devices
                 SET last_seen_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 WHERE token_hash = ?1
                   AND (last_seen_at IS NULL
                        OR last_seen_at <= strftime('%Y-%m-%dT%H:%M:%fZ','now', '-60 seconds'))",
                rusqlite::params![token_hash],
            )?;
            Ok(())
        })
    }

    pub fn list_remote_devices(&self) -> rusqlite::Result<Vec<PairedDevice>> {
        self.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, label, created_at, last_seen_at, token_hash FROM remote_devices ORDER BY id DESC",
            )?;
            let rows = statement.query_map([], |row| {
                Ok(PairedDevice {
                    id: row.get(0)?,
                    label: row.get(1)?,
                    created_at: row.get(2)?,
                    last_seen_at: row.get(3)?,
                    token_hash: row.get(4)?,
                })
            })?;
            rows.collect()
        })
    }

    pub fn remove_remote_device(&self, id: i64) -> rusqlite::Result<Option<String>> {
        self.with_connection(|connection| {
            let hash: Option<String> = connection
                .query_row(
                    "SELECT token_hash FROM remote_devices WHERE id = ?1",
                    rusqlite::params![id],
                    |row| row.get(0),
                )
                .ok();
            connection.execute(
                "DELETE FROM remote_devices WHERE id = ?1",
                rusqlite::params![id],
            )?;
            Ok(hash)
        })
    }

    pub fn clear_remote_devices(&self) -> rusqlite::Result<()> {
        self.with_connection(|connection| {
            connection.execute("DELETE FROM remote_devices", [])?;
            Ok(())
        })
    }

    pub fn remove_remote_device_hashes(&self, hashes: &[String]) -> rusqlite::Result<()> {
        self.with_connection(|connection| {
            for hash in hashes {
                connection.execute(
                    "DELETE FROM remote_devices WHERE token_hash = ?1",
                    rusqlite::params![hash],
                )?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_devices_persist_hashes_throttle_last_seen_and_forget() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sessions.db");
        {
            let store = SessionStore::open(&path).unwrap();
            store.add_remote_device("hash-a", "Pixel 9a").unwrap();
            store.add_remote_device("hash-b", "ThinkPad").unwrap();
            assert!(store.remote_device_hash_exists("hash-a"));
            assert!(!store.remote_device_hash_exists("raw-a"));
            store.touch_remote_device("hash-a").unwrap();
            let first_seen = store
                .list_remote_devices()
                .unwrap()
                .into_iter()
                .find(|d| d.label == "Pixel 9a")
                .unwrap()
                .last_seen_at;
            assert!(first_seen.is_some());
            // A second touch right away is throttled by the SQL WHERE.
            store.touch_remote_device("hash-a").unwrap();
            assert_eq!(
                store
                    .list_remote_devices()
                    .unwrap()
                    .into_iter()
                    .find(|d| d.label == "Pixel 9a")
                    .unwrap()
                    .last_seen_at,
                first_seen
            );
            let raw = std::fs::read(&path).unwrap();
            assert!(!raw.windows(5).any(|w| w == b"raw-a"));
        }
        let store = SessionStore::open(&path).unwrap();
        assert!(store.remote_device_hash_exists("hash-a"));
        let target = store
            .list_remote_devices()
            .unwrap()
            .into_iter()
            .find(|d| d.label == "Pixel 9a")
            .unwrap();
        store.remove_remote_device(target.id).unwrap();
        assert!(!store.remote_device_hash_exists("hash-a"));
        assert!(store.remote_device_hash_exists("hash-b"));
    }
}
