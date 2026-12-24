//! The exported server's one SQLite file: DataStores, cross-server messages,
//! and the instance, player and ticket tables. The supervisor and every
//! instance process open it at the same time.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use rustudio_engine::runtime::domains::data::{set_local_backend, LocalBackend, LocalWrite};
use rustudio_standalone::auth::unix_now;
use rustudio_standalone::protocol::Profile;

const MESSAGE_SECONDS: u64 = 60;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS data (bucket TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
    revision INTEGER NOT NULL, PRIMARY KEY (bucket, key));
CREATE TABLE IF NOT EXISTS sequence (id INTEGER PRIMARY KEY CHECK (id = 1), n INTEGER NOT NULL);
INSERT OR IGNORE INTO sequence VALUES (1, 0);
CREATE TABLE IF NOT EXISTS messages (id INTEGER PRIMARY KEY AUTOINCREMENT, topic TEXT NOT NULL,
    message TEXT NOT NULL, sent INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS instances (id INTEGER PRIMARY KEY, port INTEGER NOT NULL,
    players INTEGER NOT NULL, heartbeat INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS players (user_id INTEGER PRIMARY KEY, name TEXT NOT NULL,
    display_name TEXT NOT NULL, instance INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS tickets (nonce TEXT PRIMARY KEY, expires INTEGER NOT NULL);
";

#[derive(Clone, Debug)]
pub struct InstanceRow {
    pub id: u32,
    pub port: u16,
    pub players: u32,
    /// Unix seconds.
    pub heartbeat: u64,
}

#[derive(Clone, Debug)]
pub struct PlayerRow {
    pub profile: Profile,
    pub instance: u32,
}

pub struct Store {
    conn: Mutex<Connection>,
}

fn text<E: std::fmt::Display>(e: E) -> String {
    format!("game database: {e}")
}

/// Opens the database and makes it the DataStores and MessagingService of
/// every Play in this process. Call before Play starts.
pub fn install(db_path: &Path) -> Result<Arc<Store>, String> {
    let store = Arc::new(Store::open(db_path)?);
    if !set_local_backend(store.clone()) {
        return Err("game database: already installed".into());
    }
    Ok(store)
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(text)?;
        }
        let mut conn = Connection::open(path).map_err(text)?;
        conn.busy_timeout(Duration::from_secs(10)).map_err(text)?;
        // Switching to WAL can report busy without waiting when several
        // processes open a new file together.
        let mut tries = 0;
        while let Err(e) = conn.pragma_update(None, "journal_mode", "WAL") {
            tries += 1;
            if tries == 50 {
                return Err(text(e));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        conn.pragma_update(None, "synchronous", "NORMAL").map_err(text)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(text)?;
        tx.execute_batch(SCHEMA).map_err(text)?;
        tx.commit().map_err(text)?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `f` holding the write lock from the start.
    fn write<T>(&self, f: impl FnOnce(&Transaction) -> rusqlite::Result<T>) -> Result<T, String> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(text)?;
        let out = f(&tx).map_err(text)?;
        tx.commit().map_err(text)?;
        Ok(out)
    }

    fn rows<T>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
        row: impl FnMut(&rusqlite::Row) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, String> {
        let conn = self.conn();
        let mut statement = conn.prepare_cached(sql).map_err(text)?;
        let rows = statement.query_map(params, row).map_err(text)?;
        rows.collect::<rusqlite::Result<_>>().map_err(text)
    }

    /// Also the heartbeat.
    pub fn upsert_instance(&self, id: u32, port: u16, players: u32) -> Result<(), String> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO instances VALUES (?1, ?2, ?3, ?4) ON CONFLICT (id) DO UPDATE
                 SET port = ?2, players = ?3, heartbeat = ?4",
                params![id, port, players, unix_now()],
            )
            .map(drop)
        })
    }

    /// Removes the instance and the players recorded in it.
    pub fn remove_instance(&self, id: u32) -> Result<(), String> {
        self.write(|tx| {
            tx.execute("DELETE FROM instances WHERE id = ?1", [id])?;
            tx.execute("DELETE FROM players WHERE instance = ?1", [id]).map(drop)
        })
    }

    /// Forgets every instance, player and ticket, for a server that is
    /// starting. DataStores are kept.
    pub fn clear_presence(&self) -> Result<(), String> {
        self.write(|tx| tx.execute_batch("DELETE FROM instances; DELETE FROM players; DELETE FROM tickets;"))
    }

    /// Instances heard from in the last `max_age` seconds, by id.
    pub fn instances(&self, max_age: u64) -> Result<Vec<InstanceRow>, String> {
        self.rows(
            "SELECT id, port, players, heartbeat FROM instances WHERE heartbeat >= ?1 ORDER BY id",
            [unix_now().saturating_sub(max_age)],
            |r| Ok(InstanceRow { id: r.get(0)?, port: r.get(1)?, players: r.get(2)?, heartbeat: r.get(3)? }),
        )
    }

    /// A user is in one instance at a time; the newest record wins.
    pub fn record_player(&self, profile: &Profile, instance: u32) -> Result<(), String> {
        self.write(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO players VALUES (?1, ?2, ?3, ?4)",
                params![profile.user_id, profile.name, profile.display_name, instance],
            )
            .map(drop)
        })
    }

    /// Does nothing if the user has since been recorded in another instance.
    pub fn remove_player(&self, user_id: u64, instance: u32) -> Result<(), String> {
        self.write(|tx| {
            tx.execute("DELETE FROM players WHERE user_id = ?1 AND instance = ?2", params![user_id, instance])
                .map(drop)
        })
    }

    pub fn players(&self) -> Result<Vec<PlayerRow>, String> {
        self.rows("SELECT user_id, name, display_name, instance FROM players ORDER BY user_id", [], |r| {
            Ok(PlayerRow {
                profile: Profile { user_id: r.get(0)?, name: r.get(1)?, display_name: r.get(2)? },
                instance: r.get(3)?,
            })
        })
    }

    /// False if the nonce was used before, by any process.
    pub fn use_ticket(&self, nonce: &str, expires: u64) -> Result<bool, String> {
        self.write(|tx| {
            tx.execute("DELETE FROM tickets WHERE expires <= ?1", [unix_now()])?;
            tx.execute("INSERT OR IGNORE INTO tickets VALUES (?1, ?2)", params![nonce, expires])
                .map(|added| added == 1)
        })
    }

    /// (nonce, expiry) of the tickets used and not yet expired.
    pub fn used_tickets(&self) -> Result<Vec<(String, u64)>, String> {
        self.rows("SELECT nonce, expires FROM tickets WHERE expires > ?1", [unix_now()], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
    }
}

fn next(tx: &Transaction) -> rusqlite::Result<u64> {
    tx.query_row("UPDATE sequence SET n = n + 1 WHERE id = 1 RETURNING n", [], |r| r.get(0))
}

impl LocalBackend for Store {
    fn get(&self, bucket: &str, key: &str) -> Result<Option<(String, u64)>, String> {
        self.conn()
            .query_row("SELECT value, revision FROM data WHERE bucket = ?1 AND key = ?2", [bucket, key], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .map_err(text)
    }

    fn list(&self, bucket: &str) -> Result<Vec<(String, String)>, String> {
        self.rows("SELECT key, value FROM data WHERE bucket = ?1", [bucket], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    fn commit(&self, writes: &[LocalWrite]) -> Result<bool, String> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(text)?;
        let run = || -> rusqlite::Result<bool> {
            for w in writes {
                let Some(expected) = w.expected else { continue };
                let revision: Option<u64> = tx
                    .query_row("SELECT revision FROM data WHERE bucket = ?1 AND key = ?2", [&w.bucket, &w.key], |r| r.get(0))
                    .optional()?;
                if revision.unwrap_or(0) != expected {
                    return Ok(false);
                }
            }
            for w in writes {
                match &w.value {
                    Some(value) => {
                        let revision = next(&tx)?;
                        tx.execute(
                            "INSERT OR REPLACE INTO data VALUES (?1, ?2, ?3, ?4)",
                            params![w.bucket, w.key, value, revision],
                        )?;
                    }
                    None => {
                        tx.execute("DELETE FROM data WHERE bucket = ?1 AND key = ?2", [&w.bucket, &w.key])?;
                    }
                }
            }
            Ok(true)
        };
        // A refused commit rolls back when `tx` drops.
        let done = run().map_err(text)?;
        if done {
            tx.commit().map_err(text)?;
        }
        Ok(done)
    }

    fn sequence(&self) -> Result<u64, String> {
        self.write(next)
    }

    fn publish(&self, topic: &str, message: &str) -> Result<(), String> {
        self.write(|tx| {
            let now = unix_now();
            tx.execute("DELETE FROM messages WHERE sent < ?1", [now.saturating_sub(MESSAGE_SECONDS)])?;
            tx.execute("INSERT INTO messages (topic, message, sent) VALUES (?1, ?2, ?3)", params![topic, message, now])
                .map(drop)
        })
    }

    fn latest_message(&self) -> Result<u64, String> {
        // sqlite_sequence keeps the last id after old messages are deleted.
        self.conn()
            .query_row("SELECT seq FROM sqlite_sequence WHERE name = 'messages'", [], |r| r.get(0))
            .optional()
            .map(|id| id.unwrap_or(0))
            .map_err(text)
    }

    fn messages_after(&self, after: u64) -> Result<Vec<(u64, String, String)>, String> {
        self.rows("SELECT id, topic, message FROM messages WHERE id > ?1 ORDER BY id LIMIT 200", [after], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDb(std::path::PathBuf);

    impl TempDb {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("rustudio-store-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }
        fn open(&self) -> Store {
            Store::open(&self.0.join("game.db")).unwrap()
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write(value: &str, expected: Option<u64>) -> [LocalWrite; 1] {
        [LocalWrite { bucket: "std:coins".into(), key: "global/p".into(), value: Some(value.into()), expected }]
    }

    #[test]
    fn concurrent_increments_from_two_connections_lose_nothing() {
        let db = TempDb::new("increment");
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let store = db.open();
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        loop {
                            let (n, revision) = match store.get("std:coins", "global/p").unwrap() {
                                Some((v, r)) => (v.parse::<u64>().unwrap(), r),
                                None => (0, 0),
                            };
                            if store.commit(&write(&(n + 1).to_string(), Some(revision))).unwrap() {
                                break;
                            }
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(db.open().get("std:coins", "global/p").unwrap().unwrap().0, "400");
    }

    #[test]
    fn stale_revisions_are_refused() {
        let db = TempDb::new("stale");
        let (a, b) = (db.open(), db.open());
        assert!(a.commit(&write("1", Some(0))).unwrap());
        assert!(!b.commit(&write("2", Some(0))).unwrap());
        let (_, first) = b.get("std:coins", "global/p").unwrap().unwrap();
        assert!(a.commit(&write("3", Some(first))).unwrap());
        assert!(!b.commit(&write("4", Some(first))).unwrap());
        assert_eq!(b.get("std:coins", "global/p").unwrap().unwrap().0, "3");
    }

    #[test]
    fn presence_tickets_and_messages_are_shared() {
        let db = TempDb::new("presence");
        let (a, b) = (db.open(), db.open());
        a.upsert_instance(1, 5001, 0).unwrap();
        a.upsert_instance(1, 5001, 2).unwrap();
        assert_eq!(b.instances(30).unwrap()[0].players, 2);
        let user = Profile { user_id: 156, name: "builderman".into(), display_name: "B".into() };
        a.record_player(&user, 1).unwrap();
        b.record_player(&user, 2).unwrap();
        a.remove_player(156, 1).unwrap();
        assert_eq!(a.players().unwrap()[0].instance, 2);
        a.remove_instance(2).unwrap();
        assert!(a.players().unwrap().is_empty());

        let later = unix_now() + 60;
        assert!(a.use_ticket("n", later).unwrap());
        assert!(!b.use_ticket("n", later).unwrap());
        assert_eq!(b.used_tickets().unwrap().len(), 1);

        let start = b.latest_message().unwrap();
        a.publish("news", "hello").unwrap();
        let got = b.messages_after(start).unwrap();
        assert_eq!((got[0].1.as_str(), got[0].2.as_str()), ("news", "hello"));
        assert_eq!(b.latest_message().unwrap(), got[0].0);
    }
}
