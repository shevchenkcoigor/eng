//! SQLite storage: cards plus an append-only review log. FSRS state is replayed from the log.

use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use rs_fsrs::{Card, FSRS, Rating, State};
use rusqlite::{Connection, params};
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
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS items (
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
        )?;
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
                "UPDATE items SET back = ?2, context = ?3 WHERE front = ?1",
                params![front, back, context],
            )?;
            if updated == 0 {
                tx.execute(
                    "INSERT INTO items (id, front, back, context, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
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
