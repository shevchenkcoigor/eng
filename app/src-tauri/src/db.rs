//! SQLite storage: cards plus an append-only review log. FSRS state is replayed from the log.

use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use rs_fsrs::{Card, FSRS, Rating, State};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::Serialize;

/// Cards still in (re)learning are shown this early when nothing else is due, as Anki does.
const LEARN_AHEAD: TimeDelta = TimeDelta::minutes(20);

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    id: String,
    front: String,
    back: String,
    context: String,
}

#[derive(Debug, Serialize)]
pub struct Queue {
    card: Option<Item>,
    /// Time until the next review for Again, Hard, Good, Easy.
    intervals: Vec<String>,
    due: usize,
    total: usize,
}

#[derive(Debug, Serialize)]
pub struct Imported {
    added: usize,
    updated: usize,
}

impl Item {
    pub fn front(&self) -> &str {
        &self.front
    }
}

pub struct Db(Connection);

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let mut conn =
            Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        migrate(&mut conn, MIGRATIONS)?;
        Ok(Self(conn))
    }

    /// Adds `front;back;context` lines. An existing front is updated and keeps its history.
    pub fn import(&mut self, text: &str) -> Result<Imported> {
        let mut result = Imported {
            added: 0,
            updated: 0,
        };
        let tx = self.0.transaction()?;
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let mut parts = line.splitn(3, ';').map(str::trim);
            let (Some(front), Some(back)) = (parts.next(), parts.next()) else {
                continue;
            };
            if front.is_empty() || back.is_empty() {
                continue;
            }
            let context = parts.next().unwrap_or("");
            let updated = tx.execute(
                "UPDATE items SET back = ?2, context = ?3, updated_at = ?4 WHERE front = ?1",
                params![front, back, context, Utc::now().timestamp_millis()],
            )?;
            if updated == 0 {
                tx.execute(
                    "INSERT INTO items (id, front, back, context, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![uuid::Uuid::new_v4().to_string(), front, back, context, Utc::now().timestamp_millis()],
                )?;
                result.added += 1;
            } else {
                result.updated += 1;
            }
        }
        tx.commit()?;
        Ok(result)
    }

    pub fn items(&self) -> Result<Vec<Item>> {
        let mut stmt = self
            .0
            .prepare("SELECT id, front, back, context FROM items ORDER BY created_at, rowid")?;
        let rows = stmt.query_map([], |r| {
            Ok(Item {
                id: r.get(0)?,
                front: r.get(1)?,
                back: r.get(2)?,
                context: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_message(&self, session: i64, role: &str, text: &str) -> Result<()> {
        self.0.execute(
            "INSERT INTO messages (session_id, role, text) VALUES (?1, ?2, ?3)",
            params![session, role, text],
        )?;
        Ok(())
    }

    /// The latest conversation in which the learner said something, one `role: text` per line.
    pub fn last_transcript(&self) -> Result<String> {
        let mut stmt = self.0.prepare(
            "SELECT role || ': ' || text FROM messages
             WHERE session_id = (SELECT MAX(session_id) FROM messages WHERE role = 'learner')
             ORDER BY rowid",
        )?;
        let lines = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        anyhow::ensure!(
            !lines.is_empty(),
            "Сначала поговори: в приложении ещё нет твоих реплик"
        );
        Ok(lines.join("\n"))
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        self.0.execute("DELETE FROM items WHERE id = ?1", [id])?;
        Ok(())
    }

    fn state(&self, id: &str) -> Result<Card> {
        let fsrs = FSRS::default();
        let mut card = Card::new();
        let mut stmt = self
            .0
            .prepare_cached("SELECT rating, reviewed_at FROM review_log WHERE item_id = ?1 ORDER BY reviewed_at, rowid")?;
        let rows = stmt.query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (rating, at) = row?;
            let at = DateTime::from_timestamp_millis(at).context("bad review time")?;
            card = fsrs.next(card, at, to_rating(rating)?).card;
        }
        Ok(card)
    }

    pub fn rate(&self, id: &str, rating: i64) -> Result<()> {
        to_rating(rating)?;
        self.0.execute(
            "INSERT INTO review_log (item_id, rating, reviewed_at) VALUES (?1, ?2, ?3)",
            params![id, rating, Utc::now().timestamp_millis()],
        )?;
        Ok(())
    }

    /// Cards to review now: overdue reviews first, then new cards, then learning cards due soon.
    fn ready(&self, items: Vec<Item>, now: DateTime<Utc>) -> Result<Vec<(Item, Card)>> {
        let mut ready = Vec::new();
        for item in items {
            let card = self.state(&item.id)?;
            let learning = matches!(card.state, State::Learning | State::Relearning);
            let rank = if card.state == State::New {
                1
            } else if card.due <= now {
                0
            } else if learning && card.due <= now + LEARN_AHEAD {
                2
            } else {
                continue;
            };
            ready.push((rank, card.due, item, card));
        }
        // New cards keep the order in which they were added (the sort is stable).
        ready.sort_by_key(|(rank, due, ..)| (*rank, (*rank != 1).then_some(*due)));
        Ok(ready
            .into_iter()
            .map(|(_, _, item, card)| (item, card))
            .collect())
    }

    /// The English side of up to `limit` cards that are due.
    pub fn due_phrases(&self, limit: usize) -> Result<Vec<String>> {
        let ready = self.ready(self.items()?, Utc::now())?;
        Ok(ready
            .into_iter()
            .take(limit)
            .map(|(item, _)| item.back)
            .collect())
    }

    pub fn queue(&self) -> Result<Queue> {
        let now = Utc::now();
        let items = self.items()?;
        let total = items.len();
        let ready = self.ready(items, now)?;
        let due = ready.len();
        let (card, intervals) = match ready.into_iter().next() {
            Some((item, state)) => {
                let intervals = (1..=4)
                    .map(|r| {
                        Ok(human(
                            FSRS::default()
                                .next(state.clone(), now, to_rating(r)?)
                                .card
                                .due
                                - now,
                        ))
                    })
                    .collect::<Result<_>>()?;
                (Some(item), intervals)
            }
            None => (None, Vec::new()),
        };
        Ok(Queue {
            card,
            intervals,
            due,
            total,
        })
    }
}

/// Schema migrations in order; `PRAGMA user_version` holds how many have been applied.
/// Append only: a released migration is never edited. Each one runs in its own transaction.
const MIGRATIONS: &[&str] = &[
    // 1: the original schema. Databases created before versioning already have it.
    "CREATE TABLE IF NOT EXISTS items (
       id TEXT PRIMARY KEY,
       front TEXT NOT NULL UNIQUE,
       back TEXT NOT NULL,
       context TEXT NOT NULL DEFAULT '',
       created_at INTEGER NOT NULL
     );
     CREATE TABLE IF NOT EXISTS messages (
       session_id INTEGER NOT NULL,
       role TEXT NOT NULL,
       text TEXT NOT NULL
     );
     CREATE TABLE IF NOT EXISTS review_log (
       item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
       rating INTEGER NOT NULL,
       reviewed_at INTEGER NOT NULL
     );",
    // 2: card metadata, sessions and texts. `updated_at` (milliseconds) is backfilled from
    // `created_at`; `messages.session_id` keeps working, `messages.session_ref` is the new link.
    "ALTER TABLE items ADD COLUMN kind TEXT NOT NULL DEFAULT 'vocab'
       CHECK (kind IN ('grammar', 'vocab', 'phrase', 'pronunciation'));
     ALTER TABLE items ADD COLUMN source TEXT NOT NULL DEFAULT 'chat'
       CHECK (source IN ('chat', 'reading', 'video', 'writing'));
     ALTER TABLE items ADD COLUMN cefr TEXT
       CHECK (cefr IS NULL OR cefr IN ('A1', 'A2', 'B1', 'B2', 'C1', 'C2'));
     ALTER TABLE items ADD COLUMN updated_at INTEGER NOT NULL DEFAULT 0;
     UPDATE items SET updated_at = created_at;
     -- Reserved: nothing writes elapsed_days yet.
     ALTER TABLE review_log ADD COLUMN elapsed_days INTEGER NOT NULL DEFAULT 0;
     CREATE TABLE sessions (
       id INTEGER PRIMARY KEY,
       started_at INTEGER NOT NULL,
       ended_at INTEGER
     );
     CREATE TABLE texts (
       id INTEGER PRIMARY KEY,
       title TEXT NOT NULL DEFAULT '',
       body TEXT NOT NULL,
       source TEXT NOT NULL DEFAULT 'reading'
         CHECK (source IN ('chat', 'reading', 'video', 'writing')),
       cefr TEXT CHECK (cefr IS NULL OR cefr IN ('A1', 'A2', 'B1', 'B2', 'C1', 'C2')),
       created_at INTEGER NOT NULL
     );
     ALTER TABLE messages ADD COLUMN session_ref INTEGER REFERENCES sessions(id);
     CREATE INDEX messages_session_ref ON messages(session_ref);",
];

/// Brings the database up to the latest schema. Safe to call on every open.
/// The version is read inside each step's immediate transaction, so two instances starting
/// together cannot apply the same step twice.
fn migrate(conn: &mut Connection, steps: &[&str]) -> Result<()> {
    for (i, sql) in steps.iter().enumerate() {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let applied =
            usize::try_from(tx.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?)?;
        anyhow::ensure!(
            applied <= steps.len(),
            "database schema version {applied} is newer than this app supports ({})",
            steps.len()
        );
        if applied > i {
            continue;
        }
        tx.execute_batch(sql)
            .with_context(|| format!("migration {}", i + 1))?;
        tx.pragma_update(None, "user_version", i64::try_from(i + 1)?)?;
        tx.commit()?;
    }
    Ok(())
}

fn to_rating(value: i64) -> Result<Rating> {
    Ok(match value {
        1 => Rating::Again,
        2 => Rating::Hard,
        3 => Rating::Good,
        4 => Rating::Easy,
        other => anyhow::bail!("unknown rating {other}"),
    })
}

fn human(delta: TimeDelta) -> String {
    match delta.num_minutes() {
        m if m < 60 => format!("{} мин", m.max(1)),
        m if m < 24 * 60 => format!("{} ч", m / 60),
        m => format!("{} дн", m / (24 * 60)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A database file in the temp directory, removed on drop.
    struct TempDb(std::path::PathBuf);

    impl TempDb {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("eng-cards-test-{}.db", uuid::Uuid::new_v4())))
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    const DAY_MS: i64 = 24 * 60 * 60 * 1000;

    /// Creates a database exactly as the app did before migrations existed.
    fn old_schema(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        let t0 = 1_700_000_000_000_i64;
        for (id, front) in [("a", "one"), ("b", "two")] {
            conn.execute(
                "INSERT INTO items (id, front, back, context, created_at) VALUES (?1, ?2, 'x', '', ?3)",
                params![id, front, t0],
            )
            .unwrap();
        }
        for (id, rating, day) in [("a", 3, 0), ("a", 1, 1), ("a", 4, 3), ("b", 2, 0)] {
            conn.execute(
                "INSERT INTO review_log (item_id, rating, reviewed_at) VALUES (?1, ?2, ?3)",
                params![id, rating, t0 + day * DAY_MS],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO messages (session_id, role, text) VALUES (7, 'learner', 'hi')",
            [],
        )
        .unwrap();
    }

    fn latest() -> i64 {
        i64::try_from(MIGRATIONS.len()).unwrap()
    }

    fn version(db: &Db) -> i64 {
        db.0.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap()
    }

    fn states(db: &Db) -> Vec<String> {
        ["a", "b"]
            .iter()
            .map(|id| format!("{:?}", db.state(id).unwrap()))
            .collect()
    }

    #[test]
    fn fresh_database_reaches_latest_version() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        assert_eq!(version(&db), latest());
        db.0.execute("INSERT INTO sessions (started_at) VALUES (1)", [])
            .unwrap();
        db.0.execute("INSERT INTO texts (body, created_at) VALUES ('t', 1)", [])
            .unwrap();
    }

    #[test]
    fn old_database_keeps_rows_and_replay() {
        let file = TempDb::new();
        old_schema(&file.0);
        let before = {
            let conn = Connection::open(&file.0).unwrap();
            let db = Db(conn);
            states(&db)
        };

        let db = Db::open(&file.0).unwrap();
        assert_eq!(version(&db), latest());
        assert_eq!(states(&db), before);
        assert_eq!(db.items().unwrap().len(), 2);
        let (kind, source, cefr, updated, created): (String, String, Option<String>, i64, i64) =
            db.0.query_row(
                "SELECT kind, source, cefr, updated_at, created_at FROM items WHERE id = 'a'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            (kind.as_str(), source.as_str(), cefr),
            ("vocab", "chat", None)
        );
        assert_eq!(updated, created);
        let (reviews, elapsed): (i64, i64) =
            db.0.query_row(
                "SELECT COUNT(*), SUM(elapsed_days) FROM review_log",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((reviews, elapsed), (4, 0));
        assert_eq!(db.last_transcript().unwrap(), "learner: hi");
        let link: Option<i64> =
            db.0.query_row("SELECT session_ref FROM messages", [], |r| r.get(0))
                .unwrap();
        assert_eq!(link, None);
    }

    #[test]
    fn opening_twice_is_a_no_op() {
        let file = TempDb::new();
        old_schema(&file.0);
        let schema = |db: &Db| -> Vec<String> {
            let mut stmt =
                db.0.prepare("SELECT sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY name")
                    .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let first = Db::open(&file.0).unwrap();
        let (schema_1, states_1) = (schema(&first), states(&first));
        drop(first);
        let second = Db::open(&file.0).unwrap();
        assert_eq!(version(&second), latest());
        assert_eq!(schema(&second), schema_1);
        assert_eq!(states(&second), states_1);
        assert_eq!(second.items().unwrap().len(), 2);
    }

    #[test]
    fn newer_database_is_refused() {
        let file = TempDb::new();
        let conn = Connection::open(&file.0).unwrap();
        conn.pragma_update(
            None,
            "user_version",
            i64::try_from(MIGRATIONS.len() + 1).unwrap(),
        )
        .unwrap();
        drop(conn);
        assert!(Db::open(&file.0).is_err());
    }

    #[test]
    fn import_sets_updated_at() {
        let file = TempDb::new();
        let mut db = Db::open(&file.0).unwrap();
        db.import("hello;привет;ctx").unwrap();
        let (created, updated): (i64, i64) =
            db.0.query_row("SELECT created_at, updated_at FROM items", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(created, updated);
        db.import("hello;здравствуй;").unwrap();
        let updated: i64 =
            db.0.query_row("SELECT updated_at FROM items", [], |r| r.get(0))
                .unwrap();
        assert!(updated >= created);
    }

    #[test]
    fn failed_step_rolls_back_and_keeps_version() {
        let file = TempDb::new();
        let mut conn = Connection::open(&file.0).unwrap();
        let steps = [
            "CREATE TABLE t (a INTEGER);",
            "ALTER TABLE t ADD COLUMN b INTEGER; SELECT * FROM missing_table_xyz;",
        ];
        assert!(migrate(&mut conn, &steps).is_err());
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 1);
        let has_b: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('t') WHERE name = 'b'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_b, 0);
    }

    #[test]
    fn check_constraints_reject_invalid_values() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        let insert = |kind: &str, cefr: Option<&str>| {
            db.0.execute(
                "INSERT INTO items (id, front, back, created_at, kind, cefr) VALUES ('i', 'f', 'b', 1, ?1, ?2)",
                params![kind, cefr],
            )
        };
        assert!(insert("nonsense", None).is_err());
        assert!(insert("vocab", Some("Z9")).is_err());
        assert!(insert("grammar", Some("B2")).is_ok());
    }

    #[test]
    fn add_then_drop_column_keeps_other_data() {
        let file = TempDb::new();
        let mut conn = Connection::open(&file.0).unwrap();
        let steps = [
            "CREATE TABLE t (a INTEGER, b TEXT); INSERT INTO t VALUES (1, 'x'), (2, 'y');",
            "ALTER TABLE t ADD COLUMN c INTEGER NOT NULL DEFAULT 0;",
            "ALTER TABLE t DROP COLUMN c;",
        ];
        migrate(&mut conn, &steps).unwrap();

        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, i64::try_from(steps.len()).unwrap());
        let mut stmt = conn.prepare("PRAGMA table_info(t)").unwrap();
        let columns: Vec<String> = stmt
            .query_map([], |r| r.get(1))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(columns, ["a", "b"]);
        let rows: Vec<(i64, String)> = conn
            .prepare("SELECT a, b FROM t ORDER BY a")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(rows, [(1, "x".to_string()), (2, "y".to_string())]);
    }
}
