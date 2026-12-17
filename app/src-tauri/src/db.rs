//! SQLite storage: cards plus an append-only review log. FSRS state is replayed from the log.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use rs_fsrs::{Card, FSRS, Rating, State};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;

use crate::gemini::{Suggested, Suggestion};
use crate::log;
use crate::mistakes::{EXPIRY_TALKS, REPEAT_THRESHOLD, normalise};

pub mod cache;

/// Cards still in (re)learning are shown this early when nothing else is due, as Anki does.
const LEARN_AHEAD: TimeDelta = TimeDelta::minutes(20);

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    id: String,
    front: String,
    back: String,
    context: String,
}

/// A saved reading text without its body, for the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextSummary {
    pub id: i64,
    pub title: String,
    /// Milliseconds since the Unix epoch.
    pub created_at: i64,
}

/// A saved reading text with its body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TextFull {
    pub id: i64,
    pub title: String,
    pub body: String,
}

/// Length of a title derived from the body, in characters.
const DERIVED_TITLE_CHARS: usize = 40;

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

/// Where the analysis of one conversation stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AnalysisStatus {
    /// There is nothing stored for the conversation.
    None,
    Pending,
    Done,
    Failed,
}

impl AnalysisStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Pending => "pending",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "pending" => Self::Pending,
            "done" => Self::Done,
            "failed" => Self::Failed,
            other => anyhow::bail!("unknown analysis status {other}"),
        })
    }
}

/// A stored analysis row; `result` is JSON text of the filtered cards.
#[derive(Debug)]
pub struct Analysis {
    pub status: AnalysisStatus,
    pub result: String,
    pub error: Option<String>,
}

pub struct Db(Connection);

/// Why `Db::open` refused a database, for callers that must tell the cases apart.
/// Other failures stay plain `anyhow` errors.
#[derive(Debug, PartialEq, Eq)]
pub enum OpenError {
    /// The file was written by a newer app than this one.
    NewerSchema { found: usize, supported: usize },
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NewerSchema { found, supported } => write!(
                f,
                "database schema version {found} is newer than this app supports ({supported})"
            ),
        }
    }
}

impl std::error::Error for OpenError {}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let mut conn =
            Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        let from = schema_version(&conn)?;
        if from < latest_version() && has_tables(&conn)? {
            backup(&conn, path, from, Utc::now()).context("backup before migration")?;
        }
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

    /// Saves one card through `import`, so it behaves like the lines of the import box.
    /// `;`, line breaks and a leading `#` would break the line format and are replaced.
    pub fn save_card(&mut self, front: &str, back: &str, context: &str) -> Result<Imported> {
        let clean = |text: &str| {
            let text: String = text
                .chars()
                .map(|c| {
                    if matches!(c, ';' | '\n' | '\r') {
                        ','
                    } else {
                        c
                    }
                })
                .collect();
            text.trim().trim_start_matches('#').trim().to_owned()
        };
        let (front, back) = (clean(front), clean(back));
        anyhow::ensure!(!front.is_empty() && !back.is_empty(), "the card is empty");
        self.import(&format!("{front};{back};{}", clean(context)))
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

    /// Saves a pasted reading text and returns its summary.
    ///
    /// An empty title is derived from the first characters of the body.
    ///
    /// # Errors
    ///
    /// Fails if the body is empty after trimming, or on a database error.
    pub fn add_text(&self, title: &str, body: &str) -> Result<TextSummary> {
        let body = body.trim();
        anyhow::ensure!(!body.is_empty(), "the text is empty");
        let title = match title.trim() {
            "" => body
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(DERIVED_TITLE_CHARS)
                .collect(),
            given => given.to_owned(),
        };
        let created_at = Utc::now().timestamp_millis();
        self.0.execute(
            "INSERT INTO texts (title, body, source, created_at) VALUES (?1, ?2, 'reading', ?3)",
            params![title, body, created_at],
        )?;
        Ok(TextSummary {
            id: self.0.last_insert_rowid(),
            title,
            created_at,
        })
    }

    /// Saved texts, newest first.
    pub fn texts(&self) -> Result<Vec<TextSummary>> {
        let mut stmt = self.0.prepare(
            "SELECT id, title, created_at FROM texts WHERE source = 'reading'
             ORDER BY created_at DESC, id DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(TextSummary {
                id: r.get(0)?,
                title: r.get(1)?,
                created_at: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// One saved text.
    ///
    /// # Errors
    ///
    /// Fails if there is no text with this id.
    pub fn text(&self, id: i64) -> Result<TextFull> {
        self.0
            .query_row(
                "SELECT id, title, body FROM texts WHERE id = ?1",
                [id],
                |r| {
                    Ok(TextFull {
                        id: r.get(0)?,
                        title: r.get(1)?,
                        body: r.get(2)?,
                    })
                },
            )
            .optional()?
            .with_context(|| format!("no text with id {id}"))
    }

    /// Deletes a saved text; an unknown id is not an error.
    pub fn delete_text(&self, id: i64) -> Result<()> {
        self.0.execute("DELETE FROM texts WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Stores one line and returns its id.
    pub fn add_message(&self, session: i64, role: &str, text: &str) -> Result<i64> {
        self.0.execute(
            "INSERT INTO messages (session_id, role, text) VALUES (?1, ?2, ?3)",
            params![session, role, text],
        )?;
        Ok(self.0.last_insert_rowid())
    }

    /// Remembers the recording of a line: its name relative to the recordings directory.
    pub fn set_audio(&self, message: i64, name: &str) -> Result<()> {
        let changed = self.0.execute(
            "UPDATE messages SET audio = ?2 WHERE rowid = ?1",
            params![message, name],
        )?;
        anyhow::ensure!(changed == 1, "нет реплики {message}");
        Ok(())
    }

    /// The latest conversation in which the learner said something.
    pub fn latest_session(&self) -> Result<Option<i64>> {
        Ok(self.0.query_row(
            "SELECT MAX(session_id) FROM messages WHERE role = 'learner'",
            [],
            |r| r.get(0),
        )?)
    }

    /// The latest conversation that has a stored analysis, in any status.
    pub fn latest_analysed(&self) -> Result<Option<i64>> {
        Ok(self
            .0
            .query_row("SELECT MAX(session_id) FROM session_suggestions", [], |r| {
                r.get(0)
            })?)
    }

    /// How many lines the learner said in one conversation.
    pub fn learner_lines(&self, session: i64) -> Result<usize> {
        let count: i64 = self.0.query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1 AND role = 'learner'",
            [session],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(count)?)
    }

    /// One conversation, one `role: text` per line.
    pub fn transcript(&self, session: i64) -> Result<String> {
        let mut stmt = self.0.prepare(
            "SELECT role || ': ' || text FROM messages WHERE session_id = ?1 ORDER BY rowid",
        )?;
        let lines = stmt
            .query_map([session], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(lines.join("\n"))
    }

    /// Stores the analysis state of a session; `result` is the JSON of the filtered cards.
    pub fn save_analysis(
        &self,
        session: i64,
        status: AnalysisStatus,
        result: &str,
        error: Option<&str>,
    ) -> Result<()> {
        self.0.execute(
            "INSERT INTO session_suggestions (session_id, status, result, error, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(session_id) DO UPDATE SET
               status = excluded.status, result = excluded.result,
               error = excluded.error, updated_at = excluded.updated_at",
            params![
                session,
                status.as_str(),
                result,
                error,
                Utc::now().timestamp_millis()
            ],
        )?;
        Ok(())
    }

    /// Stores a finished analysis: the cards plus the candidates that reached the threshold, and
    /// counts the talk's single mistakes. All in one transaction; running it again for the same
    /// session counts nothing twice.
    ///
    /// Returns the log lines about the counting. They are not written here: the caller writes
    /// them after the transaction is committed and the database lock is released.
    pub fn finish_analysis(&self, session: i64, found: &Suggested) -> Result<Vec<String>> {
        self.finish_with(session, found, REPEAT_THRESHOLD, EXPIRY_TALKS)
    }

    fn finish_with(
        &self,
        session: i64,
        found: &Suggested,
        threshold: i64,
        expiry: i64,
    ) -> Result<Vec<String>> {
        let tx = self.0.unchecked_transaction()?;
        let mut lines = Vec::new();
        let promoted = count_singles(&tx, session, found, threshold, &mut lines)?;
        let mut cards = found.cards.clone();
        let mut fronts: HashSet<String> = cards.iter().map(|c| normalise(c.front())).collect();
        cards.extend(
            promoted
                .into_iter()
                .filter(|c| fronts.insert(normalise(c.front()))),
        );
        self.save_analysis(
            session,
            AnalysisStatus::Done,
            &serde_json::to_string(&cards)?,
            None,
        )?;
        expire(&tx, expiry)?;
        tx.commit()?;
        Ok(lines)
    }

    pub fn analysis(&self, session: i64) -> Result<Option<Analysis>> {
        let row = self.0.query_row(
            "SELECT status, result, error FROM session_suggestions WHERE session_id = ?1",
            [session],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        );
        match row {
            Ok((status, result, error)) => Ok(Some(Analysis {
                status: AnalysisStatus::parse(&status)?,
                result,
                error,
            })),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Sessions whose analysis was interrupted, oldest first.
    pub fn pending_sessions(&self) -> Result<Vec<i64>> {
        let mut stmt = self.0.prepare(
            "SELECT session_id FROM session_suggestions WHERE status = 'pending' ORDER BY session_id",
        )?;
        Ok(stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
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
/// Append only: a released migration is never edited. All pending ones run in one transaction.
/// A step must not contain `VACUUM` or `PRAGMA foreign_keys`, which cannot run in a transaction.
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
    // 3: the stored result of analysing one talk. `session_id` is `messages.session_id`
    // (not unique there, so no foreign key); `result` is JSON text of the filtered cards.
    "CREATE TABLE session_suggestions (
       session_id INTEGER PRIMARY KEY,
       status TEXT NOT NULL CHECK (status IN ('pending', 'done', 'failed')),
       result TEXT NOT NULL DEFAULT '[]',
       error TEXT,
       updated_at INTEGER NOT NULL
     );",
    // 4: the recording of a line, `<session>/<message id>.wav` relative to the recordings directory.
    "ALTER TABLE messages ADD COLUMN audio TEXT;",
    // 5: the local cache of reproducible results (see `cache`). Not synced; `value` is the text
    // or, for `kind = 'file'`, the path of a file on disk.
    "CREATE TABLE cache (
       key TEXT PRIMARY KEY,
       kind TEXT NOT NULL CHECK (kind IN ('text', 'file')),
       value TEXT NOT NULL,
       size INTEGER NOT NULL,
       last_used_at INTEGER NOT NULL
     );
     CREATE INDEX cache_last_used ON cache(last_used_at);",
    // 6: single mistakes of talks, hidden until they repeat (see `mistakes`). `back_key` and
    // `front_key` are the normalised texts. `mistake_candidates.card` is the JSON of the latest
    // suggestion; `mistake_talks` has one row per talk the mistake appeared in (`session_id` is
    // `messages.session_id`), so counting is the same for any order and repetition of analyses.
    // Cards and the review log are not touched.
    "CREATE TABLE mistake_candidates (
       back_key TEXT NOT NULL,
       front_key TEXT NOT NULL,
       card TEXT NOT NULL,
       PRIMARY KEY (back_key, front_key)
     );
     CREATE TABLE mistake_talks (
       back_key TEXT NOT NULL,
       front_key TEXT NOT NULL,
       session_id INTEGER NOT NULL,
       PRIMARY KEY (back_key, front_key, session_id)
     );",
];

/// Tables whose row counts must not shrink during a migration (the log is append-only).
const GUARDED_TABLES: [&str; 2] = ["items", "review_log"];

/// How many backups of one database file are kept.
const BACKUPS_KEPT: usize = 3;

/// Backup timestamp format: fixed width, so names sort by time.
const STAMP_FORMAT: &str = "%Y%m%d%H%M%S%3f";

fn latest_version() -> i64 {
    i64::try_from(MIGRATIONS.len()).expect("migration count fits in i64")
}

fn schema_version(conn: &Connection) -> Result<i64> {
    Ok(conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
}

/// True when the file already holds at least one table, so there is data worth a backup.
fn has_tables(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table')",
        [],
        |r| r.get(0),
    )?)
}

/// Copies the database next to `path` as `<name>.bak-v<from>-<timestamp>` with `VACUUM INTO`
/// and deletes all but the newest [`BACKUPS_KEPT`] backups of this database.
///
/// # Errors
///
/// Returns an error when the copy cannot be written; the caller must not migrate then.
/// A failure to delete an old backup is ignored.
fn backup(conn: &Connection, path: &Path, from: i64, now: DateTime<Utc>) -> Result<PathBuf> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("bad database path {}", path.display()))?;
    let target = path.with_file_name(format!("{name}.bak-v{from}-{}", now.format(STAMP_FORMAT)));
    if let Err(e) = conn.execute("VACUUM INTO ?1", [target.to_string_lossy().as_ref()]) {
        // A partial copy must never count as a backup.
        let _ = std::fs::remove_file(&target);
        return Err(e).with_context(|| format!("copy to {}", target.display()));
    }

    let prefix = format!("{name}.bak-v");
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
    let mut found: Vec<(String, PathBuf)> = std::fs::read_dir(dir.unwrap_or(Path::new(".")))?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let file = e.file_name().into_string().ok()?;
            let (version, stamp) = file.strip_prefix(&prefix)?.split_once('-')?;
            let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
            (digits(version) && digits(stamp) && e.path() != target)
                .then(|| (stamp.to_owned(), e.path()))
        })
        .collect();
    found.sort();
    // The backup just made counts toward the limit and is never deleted.
    let excess = found.len().saturating_sub(BACKUPS_KEPT - 1);
    for (_, old) in found.into_iter().take(excess) {
        let _ = std::fs::remove_file(old);
    }
    Ok(target)
}

/// Row count of `table`, or `None` when the table does not exist yet.
fn row_count(conn: &Connection, table: &str) -> Result<Option<i64>> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    Ok(Some(conn.query_row(
        &format!("SELECT COUNT(*) FROM {table}"),
        [],
        |r| r.get(0),
    )?))
}

/// A foreign key violation as reported by `PRAGMA foreign_key_check`: table, rowid, parent, key id.
type Violation = (String, Option<i64>, String, i64);

fn violations(conn: &Connection) -> Result<HashSet<Violation>> {
    let mut stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// What the database looked like before the migration.
struct Snapshot {
    counts: Vec<Option<i64>>,
    violations: HashSet<Violation>,
}

fn snapshot(conn: &Connection) -> Result<Snapshot> {
    Ok(Snapshot {
        counts: GUARDED_TABLES
            .iter()
            .map(|t| row_count(conn, t))
            .collect::<Result<_>>()?,
        violations: violations(conn)?,
    })
}

/// Fails unless the database is intact, the migration added no foreign key violation
/// (ones that already existed do not block it) and no guarded table lost rows.
fn verify(conn: &Connection, before: &Snapshot) -> Result<()> {
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    anyhow::ensure!(integrity == "ok", "integrity_check failed: {integrity}");
    let mut added: Vec<String> = violations(conn)?
        .difference(&before.violations)
        .map(|(table, rowid, parent, _)| match rowid {
            Some(id) => format!("{table} rowid {id} -> {parent}"),
            None => format!("{table} -> {parent}"),
        })
        .collect();
    added.sort();
    anyhow::ensure!(
        added.is_empty(),
        "foreign_key_check: new violations: {}",
        added.join(", ")
    );
    for (table, was) in GUARDED_TABLES.iter().zip(&before.counts) {
        let (Some(was), Some(now)) = (was, row_count(conn, table)?) else {
            continue;
        };
        anyhow::ensure!(
            now >= *was,
            "table {table} lost rows during migration ({was} -> {now})"
        );
    }
    Ok(())
}

/// Brings the database up to the latest schema. Safe to call on every open.
/// All pending steps run in one immediate transaction, and the version is read inside it,
/// so two instances starting together cannot apply the same step twice. Before COMMIT the
/// result is verified; on any failure everything is rolled back and the error says what failed.
fn migrate(conn: &mut Connection, steps: &[&str]) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let applied = usize::try_from(schema_version(&tx)?)?;
    if applied > steps.len() {
        return Err(OpenError::NewerSchema {
            found: applied,
            supported: steps.len(),
        }
        .into());
    }
    if applied == steps.len() {
        return Ok(());
    }
    let before = snapshot(&tx)?;
    for (i, sql) in steps.iter().enumerate().skip(applied) {
        tx.execute_batch(sql)
            .with_context(|| format!("migration {}", i + 1))?;
    }
    tx.pragma_update(None, "user_version", i64::try_from(steps.len())?)?;
    verify(&tx, &before).context("migration verification")?;
    tx.commit()?;
    Ok(())
}

/// Counts the single mistakes of one talk; returns those that reached `threshold` in this talk
/// and adds one log line per single to `lines`.
/// The count is the number of distinct talks recorded for the mistake, so analysing a talk again,
/// duplicates in one reply and talks finishing out of order all count the same.
fn count_singles(
    conn: &Connection,
    session: i64,
    found: &Suggested,
    threshold: i64,
    lines: &mut Vec<String>,
) -> Result<Vec<Suggestion>> {
    let shown: HashSet<(String, String)> = found.cards.iter().map(keys).collect();
    let mut done = HashSet::new();
    let mut promoted = Vec::new();
    for single in &found.singles {
        let (back, front) = keys(single);
        let skip = if back.is_empty() || front.is_empty() {
            Some("empty key")
        } else if shown.contains(&(back.clone(), front.clone())) {
            Some("already a card of this talk")
        } else if !done.insert((back.clone(), front.clone())) {
            Some("same mistake twice in this talk")
        } else {
            None
        };
        if let Some(reason) = skip {
            lines.push(format!(
                "session={session} single front_key={} back_key={} skipped: {reason}",
                log::short(&front),
                log::short(&back)
            ));
            continue;
        }
        conn.execute(
            "INSERT OR IGNORE INTO mistake_talks (back_key, front_key, session_id)
             VALUES (?1, ?2, ?3)",
            params![back, front, session],
        )?;
        let (count, newest): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), MAX(session_id) FROM mistake_talks
             WHERE back_key = ?1 AND front_key = ?2",
            [&back, &front],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let card = serde_json::to_string(single)?;
        if newest == session {
            conn.execute(
                "INSERT INTO mistake_candidates (back_key, front_key, card) VALUES (?1, ?2, ?3)
                 ON CONFLICT(back_key, front_key) DO UPDATE SET card = excluded.card",
                params![back, front, card],
            )?;
        } else {
            conn.execute(
                "INSERT OR IGNORE INTO mistake_candidates (back_key, front_key, card)
                 VALUES (?1, ?2, ?3)",
                params![back, front, card],
            )?;
        }
        lines.push(format!(
            "session={session} single front_key={} back_key={} talks={count} threshold={threshold} promoted={}",
            log::short(&front),
            log::short(&back),
            count >= threshold
        ));
        if count >= threshold {
            promoted.push(single.clone().seen_in(u32::try_from(count)?));
        }
    }
    Ok(promoted)
}

/// Deletes the candidates not seen for `expiry` of the learner's talks, counted from the newest
/// talk they appeared in, together with their talk rows.
fn expire(conn: &Connection, expiry: i64) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT back_key, front_key, MAX(session_id) FROM mistake_talks GROUP BY back_key, front_key",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (back, front, newest) in rows {
        let since: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT session_id) FROM messages
             WHERE role = 'learner' AND session_id > ?1",
            [newest],
            |r| r.get(0),
        )?;
        if since >= expiry {
            for table in ["mistake_talks", "mistake_candidates"] {
                conn.execute(
                    &format!("DELETE FROM {table} WHERE back_key = ?1 AND front_key = ?2"),
                    [&back, &front],
                )?;
            }
        }
    }
    Ok(())
}

/// The normalised `(back, front)` of a suggestion: what counts as the same mistake.
fn keys(card: &Suggestion) -> (String, String) {
    (normalise(card.back()), normalise(card.front()))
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

    #[test]
    fn save_card_escapes_the_import_format_and_updates_by_front() {
        let file = TempDb::new();
        let mut db = Db::open(&file.0).unwrap();
        let r = db
            .save_card("bank - берег", "side; of\na river", "On the bank.")
            .unwrap();
        assert_eq!((r.added, r.updated), (1, 0));
        let r = db.save_card("bank - берег", "new", "On the bank.").unwrap();
        assert_eq!((r.added, r.updated), (0, 1));
        let item = db.items().unwrap().pop().unwrap();
        assert_eq!(item.back, "new");
        assert!(db.save_card(" ", "x", "").is_err());
        db.save_card("w", "side; of\na river", "").unwrap();
        assert_eq!(db.items().unwrap().last().unwrap().back, "side, of,a river");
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
    fn texts_are_listed_newest_first() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        let a = db.add_text("First", "one").unwrap();
        let b = db.add_text("Second", "two").unwrap();
        let ids: Vec<i64> = db.texts().unwrap().iter().map(|t| t.id).collect();
        assert_eq!(ids, [b.id, a.id]);
        assert_eq!(a.title, "First");
        let full = db.text(b.id).unwrap();
        assert_eq!((full.title.as_str(), full.body.as_str()), ("Second", "two"));
    }

    #[test]
    fn texts_of_other_sources_are_not_listed() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        db.0.execute(
            "INSERT INTO texts (title, body, source, created_at) VALUES ('x', 'y', 'chat', 1)",
            [],
        )
        .unwrap();
        let own = db.add_text("T", "body").unwrap();
        let ids: Vec<i64> = db.texts().unwrap().iter().map(|t| t.id).collect();
        assert_eq!(ids, [own.id]);
    }

    #[test]
    fn empty_text_body_is_rejected() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        assert!(db.add_text("Title", " \n\t ").is_err());
        assert!(db.texts().unwrap().is_empty());
    }

    #[test]
    fn empty_title_is_derived_from_the_body() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        let long = "word ".repeat(30);
        let t = db.add_text("  ", &format!("\n{long}")).unwrap();
        assert_eq!(t.title.chars().count(), DERIVED_TITLE_CHARS);
        assert!(t.title.starts_with("word word"));
        assert_eq!(db.text(t.id).unwrap().body, long.trim());
        assert_eq!(db.add_text("", "Short text").unwrap().title, "Short text");
    }

    #[test]
    fn deleting_a_text_removes_it() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        let t = db.add_text("T", "body").unwrap();
        db.delete_text(t.id).unwrap();
        assert!(db.texts().unwrap().is_empty());
        assert!(db.text(t.id).is_err());
    }

    #[test]
    fn missing_text_is_an_error() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        assert!(db.text(42).is_err());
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
        assert_eq!(db.transcript(7).unwrap(), "learner: hi");
        assert_eq!(db.latest_session().unwrap(), Some(7));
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
        let before = std::fs::read(&file.0).unwrap();
        let err = Db::open(&file.0)
            .err()
            .expect("a newer database is refused");
        assert_eq!(
            err.downcast_ref::<OpenError>(),
            Some(&OpenError::NewerSchema {
                found: MIGRATIONS.len() + 1,
                supported: MIGRATIONS.len(),
            })
        );
        assert_eq!(std::fs::read(&file.0).unwrap(), before);
    }

    #[test]
    fn migration_3_adds_the_table_and_keeps_data() {
        let file = TempDb::new();
        old_schema(&file.0);
        {
            // A database already at version 2, as released before this table existed.
            let conn = Connection::open(&file.0).unwrap();
            conn.execute_batch(MIGRATIONS[1]).unwrap();
            conn.pragma_update(None, "user_version", 2).unwrap();
        }
        let db = Db::open(&file.0).unwrap();
        assert_eq!(version(&db), latest());
        assert_eq!(db.items().unwrap().len(), 2);
        assert_eq!(db.transcript(7).unwrap(), "learner: hi");
        db.save_analysis(7, AnalysisStatus::Done, "[]", None)
            .unwrap();
        assert_eq!(
            db.analysis(7).unwrap().unwrap().status,
            AnalysisStatus::Done
        );
        let bad = db.0.execute(
            "INSERT INTO session_suggestions (session_id, status, updated_at) VALUES (8, 'bogus', 1)",
            [],
        );
        assert!(bad.is_err());
    }

    #[test]
    fn migration_6_adds_candidates_and_keeps_data() {
        let file = TempDb::new();
        old_schema(&file.0);
        {
            // A database at version 5, as released before this table existed.
            let conn = Connection::open(&file.0).unwrap();
            for step in &MIGRATIONS[1..5] {
                conn.execute_batch(step).unwrap();
            }
            conn.pragma_update(None, "user_version", 5).unwrap();
        }
        let db = Db::open(&file.0).unwrap();
        assert_eq!(version(&db), latest());
        assert_eq!(db.items().unwrap().len(), 2);
        assert_eq!(candidates(&db), 0);
        db.finish_analysis(7, &found(&[], &[("a", "b")])).unwrap();
        assert_eq!(candidates(&db), 1);
    }

    fn suggestion(front: &str, back: &str) -> Suggestion {
        serde_json::from_value(serde_json::json!({
            "front": front, "back": back, "context": "c",
            "confidence": 0.9, "kind": "mistake",
        }))
        .unwrap()
    }

    /// `singles` and `cards` are `(front, back)` pairs.
    fn found(cards: &[(&str, &str)], singles: &[(&str, &str)]) -> Suggested {
        let make = |pairs: &[(&str, &str)]| pairs.iter().map(|(f, b)| suggestion(f, b)).collect();
        Suggested {
            cards: make(cards),
            singles: make(singles),
            trace: Vec::new(),
        }
    }

    fn candidates(db: &Db) -> i64 {
        db.0.query_row("SELECT COUNT(*) FROM mistake_candidates", [], |r| r.get(0))
            .unwrap()
    }

    fn count_of(db: &Db) -> i64 {
        db.0.query_row("SELECT COALESCE(MAX(n), 0) FROM (SELECT COUNT(*) AS n FROM mistake_talks GROUP BY back_key, front_key)", [], |r| {
            r.get(0)
        })
        .unwrap()
    }

    /// The fronts shown for a session.
    fn shown(db: &Db, session: i64) -> Vec<String> {
        let row = db.analysis(session).unwrap().unwrap();
        let cards: Vec<Suggestion> = serde_json::from_str(&row.result).unwrap();
        cards.iter().map(|c| c.front().to_owned()).collect()
    }

    /// A talk of the learner with one line; its id is the session number.
    fn talk(db: &Db, session: i64) {
        db.add_message(session, "learner", "hi").unwrap();
    }

    const SLIP: (&str, &str) = ("я согласен", "I agree");

    #[test]
    fn same_mistake_in_two_talks_gives_one_suggestion() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        talk(&db, 1);
        talk(&db, 2);
        db.finish_analysis(1, &found(&[], &[SLIP])).unwrap();
        assert!(shown(&db, 1).is_empty());
        db.finish_analysis(2, &found(&[], &[SLIP])).unwrap();
        assert_eq!(shown(&db, 2), ["я согласен"]);
    }

    #[test]
    fn suggestion_tells_in_how_many_talks_it_was_seen() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        for session in 1..=3 {
            talk(&db, session);
        }
        db.finish_analysis(1, &found(&[], &[SLIP])).unwrap();
        db.finish_analysis(2, &found(&[], &[SLIP])).unwrap();
        let seen = |session| {
            let row = db.analysis(session).unwrap().unwrap();
            let value: serde_json::Value = serde_json::from_str(&row.result).unwrap();
            value[0]["seen_in_talks"].clone()
        };
        assert_eq!(seen(2), 2);
        db.finish_analysis(3, &found(&[], &[SLIP])).unwrap();
        assert_eq!(seen(3), 3);
        // A mistake repeated inside one talk counts as one.
        talk(&db, 4);
        db.finish_analysis(4, &found(&[("другое", "other")], &[]))
            .unwrap();
        assert_eq!(seen(4), 1);
    }

    #[test]
    fn log_lines_say_why_a_single_was_skipped_or_counted() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        talk(&db, 1);
        let lines = db
            .finish_analysis(
                1,
                &found(
                    &[("карта", "card")],
                    &[
                        ("???", "!!!"),
                        ("карта", "Card."),
                        SLIP,
                        SLIP,
                        ("другая", "other"),
                    ],
                ),
            )
            .unwrap();
        let text = lines.join("\n");
        assert!(text.contains("skipped: empty key"), "{text}");
        assert!(
            text.contains("skipped: already a card of this talk"),
            "{text}"
        );
        assert!(
            text.contains("skipped: same mistake twice in this talk"),
            "{text}"
        );
        assert!(
            text.contains("talks=1 threshold=2 promoted=false"),
            "{text}"
        );
        assert_eq!(lines.len(), 5, "{text}");
        talk(&db, 2);
        let lines = db.finish_analysis(2, &found(&[], &[SLIP])).unwrap();
        assert!(
            lines[0].contains("talks=2 threshold=2 promoted=true"),
            "{lines:?}"
        );
    }

    #[test]
    fn mistake_in_one_talk_only_gives_nothing() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        talk(&db, 1);
        db.finish_analysis(1, &found(&[], &[SLIP])).unwrap();
        assert!(shown(&db, 1).is_empty());
        assert_eq!(candidates(&db), 1);
    }

    #[test]
    fn spelling_variants_are_the_same_mistake_but_wordings_are_not() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        talk(&db, 1);
        talk(&db, 2);
        talk(&db, 3);
        db.finish_analysis(1, &found(&[], &[("Я согласен", "I agree.")]))
            .unwrap();
        db.finish_analysis(2, &found(&[], &[("я  согласен!", " i AGREE")]))
            .unwrap();
        assert_eq!(shown(&db, 2), ["я  согласен!"]);
        db.finish_analysis(3, &found(&[], &[("я согласен", "I do agree")]))
            .unwrap();
        assert!(shown(&db, 3).is_empty());
        assert_eq!(candidates(&db), 2);
    }

    #[test]
    fn mistake_repeated_inside_one_talk_is_a_card_at_once() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        talk(&db, 1);
        // The model puts it in `cards` (repeated = true); no candidate is made, even if also listed as single.
        db.finish_analysis(1, &found(&[SLIP], &[SLIP])).unwrap();
        assert_eq!(shown(&db, 1), ["я согласен"]);
        assert_eq!(candidates(&db), 0);
    }

    #[test]
    fn promotion_waits_for_the_threshold() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        for session in 1..=3 {
            talk(&db, session);
            db.finish_with(session, &found(&[], &[SLIP]), 3, EXPIRY_TALKS)
                .unwrap();
        }
        assert!(shown(&db, 1).is_empty());
        assert!(shown(&db, 2).is_empty());
        assert_eq!(shown(&db, 3), ["я согласен"]);
    }

    #[test]
    fn counter_grows_once_per_talk() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        talk(&db, 1);
        // The same mistake twice in one reply is one occurrence.
        db.finish_analysis(1, &found(&[], &[SLIP, SLIP])).unwrap();
        assert_eq!(count_of(&db), 1);
        // Re-analysis of the same talk counts nothing.
        db.finish_analysis(1, &found(&[], &[SLIP])).unwrap();
        db.finish_analysis(1, &found(&[], &[SLIP])).unwrap();
        assert_eq!(count_of(&db), 1);
        assert!(shown(&db, 1).is_empty());
    }

    #[test]
    fn reanalysing_the_promoting_talk_keeps_the_suggestion() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        talk(&db, 1);
        talk(&db, 2);
        db.finish_analysis(1, &found(&[], &[SLIP])).unwrap();
        db.finish_analysis(2, &found(&[], &[SLIP])).unwrap();
        db.finish_analysis(2, &found(&[], &[SLIP])).unwrap();
        assert_eq!(shown(&db, 2), ["я согласен"]);
        assert_eq!(count_of(&db), 2);
        // An older talk analysed again counts once, and shares the suggestion.
        db.finish_analysis(1, &found(&[], &[SLIP])).unwrap();
        assert_eq!(count_of(&db), 2);
        assert_eq!(shown(&db, 1), ["я согласен"]);
    }

    #[test]
    fn talks_finishing_out_of_order_count_the_same() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        talk(&db, 1);
        talk(&db, 2);
        db.finish_analysis(2, &found(&[], &[SLIP])).unwrap();
        assert!(shown(&db, 2).is_empty());
        db.finish_analysis(1, &found(&[], &[SLIP])).unwrap();
        assert_eq!(shown(&db, 1), ["я согласен"]);
        assert_eq!(count_of(&db), 2);
        assert_eq!(candidates(&db), 1);
    }

    #[test]
    fn candidate_expires_after_twenty_talks_without_a_repeat() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        talk(&db, 1);
        db.finish_analysis(1, &found(&[], &[SLIP])).unwrap();
        for session in 2..=20 {
            talk(&db, session);
            db.finish_analysis(session, &found(&[], &[])).unwrap();
        }
        // 19 talks since: still there.
        assert_eq!(candidates(&db), 1);
        talk(&db, 21);
        db.finish_analysis(21, &found(&[], &[])).unwrap();
        assert_eq!(candidates(&db), 0);
    }

    #[test]
    fn repeat_in_the_twentieth_talk_keeps_the_candidate() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        talk(&db, 1);
        db.finish_analysis(1, &found(&[], &[SLIP])).unwrap();
        for session in 2..=20 {
            talk(&db, session);
        }
        talk(&db, 21);
        db.finish_analysis(21, &found(&[], &[SLIP])).unwrap();
        assert_eq!(shown(&db, 21), ["я согласен"]);
        assert_eq!(candidates(&db), 1);
    }

    #[test]
    fn long_break_without_talks_removes_nothing() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        talk(&db, 1_000);
        db.finish_analysis(1_000, &found(&[], &[SLIP])).unwrap();
        // A talk a year later (ids are milliseconds) is one talk, not 20.
        talk(&db, 1_000 + 365 * 86_400_000);
        db.finish_analysis(1_000 + 365 * 86_400_000, &found(&[], &[]))
            .unwrap();
        assert_eq!(candidates(&db), 1);
    }

    #[test]
    fn expiry_leaves_cards_and_review_history() {
        let file = TempDb::new();
        let mut db = Db::open(&file.0).unwrap();
        db.import("a;b;").unwrap();
        let id = db.items().unwrap()[0].id.clone();
        db.rate(&id, 3).unwrap();
        talk(&db, 1);
        db.finish_analysis(1, &found(&[], &[SLIP])).unwrap();
        for session in 2..=21 {
            talk(&db, session);
        }
        db.finish_analysis(21, &found(&[], &[])).unwrap();
        assert_eq!(candidates(&db), 0);
        assert_eq!(db.items().unwrap().len(), 1);
        let log: i64 =
            db.0.query_row("SELECT COUNT(*) FROM review_log", [], |r| r.get(0))
                .unwrap();
        assert_eq!(log, 1);
    }

    #[test]
    fn migration_4_adds_audio_and_keeps_messages() {
        let file = TempDb::new();
        old_schema(&file.0);
        {
            // A database at version 3, as released before recordings existed.
            let conn = Connection::open(&file.0).unwrap();
            conn.execute_batch(MIGRATIONS[1]).unwrap();
            conn.execute_batch(MIGRATIONS[2]).unwrap();
            conn.pragma_update(None, "user_version", 3).unwrap();
        }
        let db = Db::open(&file.0).unwrap();
        assert_eq!(version(&db), latest());
        assert_eq!(db.transcript(7).unwrap(), "learner: hi");
        let audio = |db: &Db, id: i64| -> Option<String> {
            db.0.query_row("SELECT audio FROM messages WHERE rowid = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
        };
        assert_eq!(audio(&db, 1), None);
        let id = db.add_message(7, "tutor", "hello").unwrap();
        assert_eq!(audio(&db, id), None);
        db.set_audio(id, "7/2.wav").unwrap();
        assert_eq!(audio(&db, id).as_deref(), Some("7/2.wav"));
        assert_eq!(audio(&db, 1), None);
    }

    #[test]
    fn analysis_row_is_replaced_and_pending_listed() {
        let file = TempDb::new();
        let db = Db::open(&file.0).unwrap();
        db.save_analysis(1, AnalysisStatus::Pending, "[]", None)
            .unwrap();
        db.save_analysis(2, AnalysisStatus::Pending, "[]", None)
            .unwrap();
        db.save_analysis(2, AnalysisStatus::Failed, "[]", Some("boom"))
            .unwrap();
        assert_eq!(db.pending_sessions().unwrap(), [1]);
        let row = db.analysis(2).unwrap().unwrap();
        assert_eq!(
            (row.status, row.error.as_deref()),
            (AnalysisStatus::Failed, Some("boom"))
        );
        assert!(db.analysis(3).unwrap().is_none());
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

    fn user_version(conn: &Connection) -> i64 {
        schema_version(conn).unwrap()
    }

    #[test]
    fn failed_step_rolls_back_all_steps() {
        let file = TempDb::new();
        let mut conn = Connection::open(&file.0).unwrap();
        let steps = [
            "CREATE TABLE t (a INTEGER);",
            "ALTER TABLE t ADD COLUMN b INTEGER; SELECT * FROM missing_table_xyz;",
            "CREATE TABLE u (a INTEGER);",
        ];
        let err = migrate(&mut conn, &steps).unwrap_err();
        assert!(format!("{err:#}").contains("migration 2"), "{err:#}");
        assert_eq!(user_version(&conn), 0);
        let tables: i64 = conn
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tables, 0);
    }

    #[test]
    fn step_deleting_log_rows_is_rolled_back() {
        let file = TempDb::new();
        old_schema(&file.0);
        let mut conn = Connection::open(&file.0).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        let steps = [MIGRATIONS[0], "DELETE FROM review_log WHERE rating = 1;"];
        let err = migrate(&mut conn, &steps).unwrap_err();
        assert!(format!("{err:#}").contains("review_log"), "{err:#}");
        assert_eq!(user_version(&conn), 0);
        assert_eq!(row_count(&conn, "review_log").unwrap(), Some(4));
    }

    #[test]
    fn foreign_key_violation_is_rolled_back() {
        let file = TempDb::new();
        let mut conn = Connection::open(&file.0).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        let steps = [
            "CREATE TABLE p (id INTEGER PRIMARY KEY);
             CREATE TABLE c (p INTEGER REFERENCES p(id));",
            "INSERT INTO c VALUES (99);",
        ];
        let err = migrate(&mut conn, &steps).unwrap_err();
        assert!(format!("{err:#}").contains("foreign_key_check"), "{err:#}");
        assert_eq!(user_version(&conn), 0);
    }

    fn backups(dir: &Path, name: &str) -> Vec<String> {
        let mut found: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|f| f.starts_with(&format!("{name}.bak-v")))
            .collect();
        found.sort();
        found
    }

    /// A directory in the temp location, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("eng-cards-dir-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn open_backs_up_old_database() {
        let dir = TempDir::new();
        let path = dir.0.join("cards.db");
        old_schema(&path);
        let db = Db::open(&path).unwrap();
        assert_eq!(version(&db), latest());
        let found = backups(&dir.0, "cards.db");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("cards.db.bak-v0-"));
        let copy = Connection::open(dir.0.join(&found[0])).unwrap();
        assert_eq!(user_version(&copy), 0);
        assert_eq!(row_count(&copy, "review_log").unwrap(), Some(4));
        assert_eq!(row_count(&copy, "items").unwrap(), Some(2));
    }

    #[test]
    fn no_backup_for_fresh_or_current_database() {
        let dir = TempDir::new();
        let path = dir.0.join("cards.db");
        drop(Db::open(&path).unwrap());
        assert!(backups(&dir.0, "cards.db").is_empty());
        drop(Db::open(&path).unwrap());
        assert!(backups(&dir.0, "cards.db").is_empty());
    }

    #[test]
    fn no_backup_for_newer_database_with_data() {
        let dir = TempDir::new();
        let path = dir.0.join("cards.db");
        old_schema(&path);
        {
            // Tables and rows exist, so only the version check can skip the backup.
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(
                None,
                "user_version",
                i64::try_from(MIGRATIONS.len() + 1).unwrap(),
            )
            .unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        let err = Db::open(&path).err().expect("a newer database is refused");
        assert!(err.downcast_ref::<OpenError>().is_some(), "{err:#}");
        assert!(backups(&dir.0, "cards.db").is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn backup_keeps_three_newest_of_this_database_only() {
        let dir = TempDir::new();
        let path = dir.0.join("cards.db");
        old_schema(&path);
        let conn = Connection::open(&path).unwrap();
        let other = dir.0.join("cards.db.bak-v1-20200101000000000.txt");
        std::fs::write(&other, "x").unwrap();
        let other_db = dir.0.join("other.db.bak-v1-20200101000000000");
        std::fs::write(&other_db, "x").unwrap();
        let t = |s: i64| DateTime::from_timestamp(1_700_000_000 + s, 0).unwrap();
        for s in 0..5 {
            backup(&conn, &path, 1 + s % 2, t(s)).unwrap();
        }
        let found = backups(&dir.0, "cards.db");
        let mut expected: Vec<String> = (2..5)
            .map(|s| format!("cards.db.bak-v{}-{}", 1 + s % 2, t(s).format(STAMP_FORMAT)))
            .chain(["cards.db.bak-v1-20200101000000000.txt".to_owned()])
            .collect();
        expected.sort();
        assert_eq!(found, expected);
        assert!(other.exists() && other_db.exists());
    }

    #[test]
    fn new_backup_survives_rotation_when_clock_stepped_back() {
        let dir = TempDir::new();
        let path = dir.0.join("cards.db");
        old_schema(&path);
        let conn = Connection::open(&path).unwrap();
        for stamp in [
            "20300101000000000",
            "20300102000000000",
            "20300103000000000",
        ] {
            std::fs::write(dir.0.join(format!("cards.db.bak-v1-{stamp}")), "x").unwrap();
        }
        let made = backup(
            &conn,
            &path,
            1,
            DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        )
        .unwrap();
        assert!(made.exists());
        assert_eq!(backups(&dir.0, "cards.db").len(), 3);
    }

    #[test]
    fn existing_orphan_does_not_block_but_new_one_does() {
        let file = TempDb::new();
        let mut conn = Connection::open(&file.0).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute_batch(
            "CREATE TABLE p (id INTEGER PRIMARY KEY);
             CREATE TABLE c (p INTEGER REFERENCES p(id));
             INSERT INTO c VALUES (98);",
        )
        .unwrap();
        // version 0 with a legacy orphan: the first step must pass
        migrate(&mut conn, &["ALTER TABLE c ADD COLUMN x INTEGER;"]).unwrap();
        assert_eq!(user_version(&conn), 1);
        let err = migrate(&mut conn, &["", "INSERT INTO c (p) VALUES (99);"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("c rowid 2 -> p"), "{msg}");
        assert_eq!(user_version(&conn), 1);
        assert_eq!(row_count(&conn, "c").unwrap(), Some(1));
    }

    #[test]
    fn failed_backup_stops_migration() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (a);").unwrap();
        let missing = std::env::temp_dir()
            .join(format!("eng-missing-{}", uuid::Uuid::new_v4()))
            .join("cards.db");
        assert!(backup(&conn, &missing, 0, Utc::now()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn open_does_not_migrate_when_backup_fails() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new();
        let path = dir.0.join("cards.db");
        old_schema(&path);
        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = Db::open(&path);
        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = format!("{:#}", result.err().expect("open must fail"));
        assert!(err.contains("backup"), "{err}");
        let conn = Connection::open(&path).unwrap();
        assert_eq!(user_version(&conn), 0);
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
