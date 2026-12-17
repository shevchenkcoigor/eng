//! Background analysis of finished talks: card suggestions stored per session.

use std::collections::HashSet;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use futures_util::FutureExt;
use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::db::{AnalysisStatus, Db};
use crate::gemini::{self, Suggested, Suggestion};
use crate::{App, lock};

/// A talk with fewer learner lines has too little to learn from and costs a model call for nothing.
pub const MIN_LEARNER_LINES: usize = 3;

/// What the "show cards" button reads; it never causes a model call.
#[derive(Debug, Serialize)]
pub struct SuggestionsState {
    pub status: AnalysisStatus,
    pub cards: Vec<Suggestion>,
    pub error: Option<String>,
}

impl SuggestionsState {
    fn none() -> Self {
        Self {
            status: AnalysisStatus::None,
            cards: Vec::new(),
            error: None,
        }
    }
}

/// Sessions with an analysis in flight in this run of the app; one session never has two.
pub type Running = Arc<Mutex<HashSet<i64>>>;

/// Removes its session from `Running` when dropped, however the job ends.
#[derive(Debug)]
struct Registered {
    running: Running,
    session: i64,
}

impl Drop for Registered {
    fn drop(&mut self) {
        lock(&self.running).remove(&self.session);
    }
}

/// The input of one model call, read from the database before the lock is released.
#[derive(Debug)]
pub struct Job {
    session: i64,
    transcript: String,
    known: Vec<String>,
    registered: Registered,
}

/// What `prepare` found.
#[derive(Debug)]
pub enum Prepared {
    /// Fewer than `MIN_LEARNER_LINES` learner lines; nothing was changed.
    Short,
    /// An analysis of this session is already running; nothing was changed.
    Busy,
    /// The session is marked `pending`; run the job.
    Job(Job),
}

/// Marks the session `pending` and collects the model input.
pub fn prepare(db: &Mutex<Db>, running: &Running, session: i64) -> Result<Prepared> {
    if !lock(running).insert(session) {
        return Ok(Prepared::Busy);
    }
    let registered = Registered {
        running: Arc::clone(running),
        session,
    };
    let db = lock(db);
    if db.learner_lines(session)? < MIN_LEARNER_LINES {
        return Ok(Prepared::Short);
    }
    db.save_analysis(session, AnalysisStatus::Pending, "[]", None)?;
    Ok(Prepared::Job(Job {
        session,
        transcript: db.transcript(session)?,
        known: db
            .items()?
            .iter()
            .map(|item| item.front().to_owned())
            .collect(),
        registered,
    }))
}

/// Runs the model for a prepared job and stores `done` or `failed`; a panic in the model is `failed` too.
/// The database lock is not held while `model` runs.
///
/// # Errors
///
/// Returns an error only when the outcome cannot be stored; a model error is stored as `failed`.
pub async fn complete<M, F>(db: &Mutex<Db>, job: Job, model: M) -> Result<()>
where
    M: FnOnce(String, Vec<String>) -> F,
    F: Future<Output = Result<Suggested>>,
{
    let Job {
        session,
        transcript,
        known,
        registered: _registered,
    } = job;
    let outcome = AssertUnwindSafe(async { model(transcript, known).await })
        .catch_unwind()
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("the analysis stopped unexpectedly")));
    // Log lines are collected and written after the database lock is released.
    let mut lines = Vec::new();
    let stored = {
        let db = lock(db);
        match outcome {
            Ok(found) => {
                lines.push(format!(
                    "session={session} analysis: cards={} singles={}",
                    found.cards.len(),
                    found.singles.len()
                ));
                lines.extend(
                    found
                        .trace
                        .iter()
                        .map(|line| format!("session={session} {line}")),
                );
                match db.finish_analysis(session, &found) {
                    Ok(more) => {
                        lines.extend(more);
                        Ok(())
                    }
                    Err(e) => {
                        lines.push(format!(
                            "session={session} analysis not stored: {}",
                            crate::log::flat(&format!("{e:#}"))
                        ));
                        Err(e)
                    }
                }
            }
            Err(e) => {
                lines.push(format!(
                    "session={session} analysis failed: {}",
                    crate::log::flat(&format!("{e:#}"))
                ));
                db.save_analysis(
                    session,
                    AnalysisStatus::Failed,
                    "[]",
                    Some(&format!("{e:#}")),
                )
            }
        }
    };
    for line in &lines {
        crate::log::line(line);
    }
    stored
}

/// Runs the jobs one after another, so a restart does not fire many paid requests at once.
pub async fn complete_all<M, F>(db: &Mutex<Db>, jobs: Vec<Job>, mut model: M)
where
    M: FnMut(String, Vec<String>) -> F,
    F: Future<Output = Result<Suggested>>,
{
    for job in jobs {
        let session = job.session;
        if let Err(e) = complete(db, job, &mut model).await {
            eprintln!("could not store the analysis of session {session}: {e:#}");
        }
    }
}

/// Jobs for the sessions a previous run left `pending`.
pub fn resume_jobs(db: &Mutex<Db>, running: &Running) -> Vec<Job> {
    let sessions = match lock(db).pending_sessions() {
        Ok(sessions) => sessions,
        Err(e) => {
            eprintln!("could not list the interrupted analyses: {e:#}");
            return Vec::new();
        }
    };
    let mut jobs = Vec::new();
    for session in sessions {
        match prepare(db, running, session) {
            Ok(Prepared::Job(job)) => jobs.push(job),
            Ok(Prepared::Short | Prepared::Busy) => {}
            Err(e) => eprintln!("could not resume the analysis of session {session}: {e:#}"),
        }
    }
    jobs
}

/// Reads the state of the latest talk that has a stored analysis. Cards whose front is now in `items` are dropped.
pub fn read(db: &Mutex<Db>) -> Result<SuggestionsState> {
    let db = lock(db);
    let Some(session) = db.latest_analysed()? else {
        return Ok(SuggestionsState::none());
    };
    let Some(row) = db.analysis(session)? else {
        return Ok(SuggestionsState::none());
    };
    let known: HashSet<String> = db
        .items()?
        .iter()
        .map(|item| item.front().trim().to_lowercase())
        .collect();
    let mut cards: Vec<Suggestion> =
        serde_json::from_str(&row.result).context("stored suggestions are not valid")?;
    cards.retain(|card| !known.contains(&card.front().trim().to_lowercase()));
    Ok(SuggestionsState {
        status: row.status,
        cards,
        error: row.error,
    })
}

/// The real model: the paid text model through the Gemini API.
async fn ask_gemini(
    dirs: Vec<std::path::PathBuf>,
    transcript: String,
    known: Vec<String>,
) -> Result<Suggested> {
    let key = gemini::api_key(&dirs)?;
    let known: Vec<&str> = known.iter().map(String::as_str).collect();
    gemini::suggest(&key, &transcript, &known).await
}

/// Analyses prepared jobs one after another in the background; nobody waits for it.
pub fn spawn(handle: AppHandle, jobs: Vec<Job>) {
    if jobs.is_empty() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let app = handle.state::<App>();
        let model = |transcript, known| ask_gemini(app.dirs.clone(), transcript, known);
        complete_all(&app.db, jobs, model).await;
    });
}

/// Marks the talk `pending` and returns its job; `None` for a short or already running talk.
pub fn start(handle: &AppHandle, session: i64) -> Option<Job> {
    let app = handle.state::<App>();
    match prepare(&app.db, &app.running, session) {
        Ok(Prepared::Job(job)) => Some(job),
        Ok(Prepared::Short | Prepared::Busy) => None,
        Err(e) => {
            eprintln!("could not start the analysis of session {session}: {e:#}");
            None
        }
    }
}

/// Re-runs the analyses a previous run of the app left `pending`.
pub fn resume(handle: &AppHandle) {
    let app = handle.state::<App>();
    spawn(handle.clone(), resume_jobs(&app.db, &app.running));
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct TempDb(std::path::PathBuf);

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// A migrated database in the temp directory (never the real `cards.db`).
    fn open() -> (TempDb, Mutex<Db>) {
        let path = std::env::temp_dir().join(format!("eng-cards-test-{}.db", uuid::Uuid::new_v4()));
        let db = Db::open(&path).unwrap();
        (TempDb(path), Mutex::new(db))
    }

    fn talk(db: &Mutex<Db>, session: i64, learner_lines: usize) {
        let db = lock(db);
        for i in 0..learner_lines {
            db.add_message(session, "learner", &format!("line {i}"))
                .unwrap();
            db.add_message(session, "tutor", "ok").unwrap();
        }
    }

    fn card(front: &str) -> Suggestion {
        serde_json::from_value(serde_json::json!({
            "front": front, "back": "b", "context": "c",
            "confidence": 0.9, "kind": "vocabulary",
        }))
        .unwrap()
    }

    fn running() -> Running {
        Running::default()
    }

    /// The model is faked: it answers from `reply` and counts the calls.
    async fn analyse(
        db: &Mutex<Db>,
        running: &Running,
        session: i64,
        calls: &AtomicUsize,
        reply: Result<Suggested, &str>,
    ) -> bool {
        let Prepared::Job(job) = prepare(db, running, session).unwrap() else {
            return false;
        };
        let model = |_, _| async {
            calls.fetch_add(1, Ordering::SeqCst);
            reply.map_err(|e| anyhow::anyhow!("{e}"))
        };
        complete(db, job, model).await.unwrap();
        true
    }

    fn fronts(state: &SuggestionsState) -> Vec<&str> {
        state.cards.iter().map(Suggestion::front).collect()
    }

    #[tokio::test]
    async fn short_talk_is_skipped() {
        let (_file, db) = open();
        let run = running();
        talk(&db, 1, MIN_LEARNER_LINES - 1);
        let calls = AtomicUsize::new(0);
        assert!(!analyse(&db, &run, 1, &calls, Ok(vec![card("x")].into())).await);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(read(&db).unwrap().status, AnalysisStatus::None);
        assert!(lock(&run).is_empty());
    }

    #[tokio::test]
    async fn failed_analysis_is_stored_and_can_be_retried() {
        let (_file, db) = open();
        let run = running();
        talk(&db, 1, MIN_LEARNER_LINES);
        let calls = AtomicUsize::new(0);
        analyse(&db, &run, 1, &calls, Err("network down")).await;
        let state = read(&db).unwrap();
        assert_eq!(state.status, AnalysisStatus::Failed);
        assert_eq!(state.error.as_deref(), Some("network down"));
        assert!(state.cards.is_empty());

        analyse(&db, &run, 1, &calls, Ok(vec![card("run out of")].into())).await;
        let state = read(&db).unwrap();
        assert_eq!(state.status, AnalysisStatus::Done);
        assert_eq!(state.error, None);
        assert_eq!(fronts(&state), ["run out of"]);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn item_added_after_analysis_is_not_shown() {
        let (_file, db) = open();
        talk(&db, 1, MIN_LEARNER_LINES);
        let calls = AtomicUsize::new(0);
        let cards = vec![card("Run Out Of"), card("fed up")];
        analyse(&db, &running(), 1, &calls, Ok(cards.into())).await;
        assert_eq!(fronts(&read(&db).unwrap()), ["Run Out Of", "fed up"]);
        lock(&db).import("  run out of ;кончаться;").unwrap();
        assert_eq!(fronts(&read(&db).unwrap()), ["fed up"]);
    }

    #[tokio::test]
    async fn reading_twice_makes_no_model_call() {
        let (_file, db) = open();
        talk(&db, 1, MIN_LEARNER_LINES);
        let calls = AtomicUsize::new(0);
        analyse(
            &db,
            &running(),
            1,
            &calls,
            Ok(vec![card("a"), card("b")].into()),
        )
        .await;
        let first = fronts(&read(&db).unwrap()).join(",");
        let second = fronts(&read(&db).unwrap()).join(",");
        assert_eq!((first.as_str(), second.as_str()), ("a,b", "a,b"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn single_mistake_in_two_talks_is_suggested_after_the_second() {
        let (_file, db) = open();
        let run = running();
        talk(&db, 1, MIN_LEARNER_LINES);
        talk(&db, 2, MIN_LEARNER_LINES);
        let calls = AtomicUsize::new(0);
        let slip = || Suggested {
            cards: Vec::new(),
            singles: vec![card("я согласен")],
            trace: Vec::new(),
        };
        analyse(&db, &run, 1, &calls, Ok(slip())).await;
        assert!(fronts(&read(&db).unwrap()).is_empty());
        analyse(&db, &run, 2, &calls, Ok(slip())).await;
        assert_eq!(fronts(&read(&db).unwrap()), ["я согласен"]);
    }

    #[tokio::test]
    async fn second_start_while_running_is_busy() {
        let (_file, db) = open();
        let run = running();
        talk(&db, 1, MIN_LEARNER_LINES);
        let Prepared::Job(job) = prepare(&db, &run, 1).unwrap() else {
            panic!("the first start must get a job");
        };
        assert!(matches!(prepare(&db, &run, 1).unwrap(), Prepared::Busy));
        assert_eq!(read(&db).unwrap().status, AnalysisStatus::Pending);
        complete(&db, job, |_, _| async { Ok(vec![card("a")].into()) })
            .await
            .unwrap();
        // Finished: the session may be analysed again.
        assert!(matches!(prepare(&db, &run, 1).unwrap(), Prepared::Job(_)));
    }

    #[tokio::test]
    async fn panicking_model_leaves_failed_not_pending() {
        let (_file, db) = open();
        let run = running();
        talk(&db, 1, MIN_LEARNER_LINES);
        let Prepared::Job(job) = prepare(&db, &run, 1).unwrap() else {
            panic!("expected a job");
        };
        complete(&db, job, |_, _| async {
            panic!("model blew up");
            #[expect(unreachable_code)]
            Ok(Suggested::default())
        })
        .await
        .unwrap();
        assert_eq!(read(&db).unwrap().status, AnalysisStatus::Failed);
        assert!(lock(&run).is_empty());
    }

    #[tokio::test]
    async fn restart_resumes_pending_sessions_one_by_one() {
        let (_file, db) = open();
        talk(&db, 1, MIN_LEARNER_LINES);
        talk(&db, 2, MIN_LEARNER_LINES);
        // The previous run died with both analyses pending: its jobs are dropped, rows stay.
        for session in [1, 2] {
            assert!(matches!(
                prepare(&db, &running(), session).unwrap(),
                Prepared::Job(_)
            ));
        }
        assert_eq!(lock(&db).pending_sessions().unwrap(), [1, 2]);

        // A new run starts with an empty set of running sessions.
        let run = running();
        let jobs = resume_jobs(&db, &run);
        assert_eq!(jobs.len(), 2);
        // While the resumed jobs wait, a re-analysis of the same session is a no-op.
        assert!(matches!(prepare(&db, &run, 2).unwrap(), Prepared::Busy));

        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let model = |_, _| async {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            tokio::task::yield_now().await;
            active.fetch_sub(1, Ordering::SeqCst);
            Ok(vec![card("a")].into())
        };
        complete_all(&db, jobs, model).await;
        assert_eq!(peak.load(Ordering::SeqCst), 1);
        assert!(lock(&db).pending_sessions().unwrap().is_empty());
        assert_eq!(read(&db).unwrap().status, AnalysisStatus::Done);
        assert!(lock(&run).is_empty());
    }

    #[tokio::test]
    async fn earlier_result_is_shown_after_a_short_talk() {
        let (_file, db) = open();
        talk(&db, 1, MIN_LEARNER_LINES);
        let calls = AtomicUsize::new(0);
        analyse(&db, &running(), 1, &calls, Ok(vec![card("old")].into())).await;
        talk(&db, 2, 1);
        let state = read(&db).unwrap();
        assert_eq!(
            (state.status, fronts(&state)),
            (AnalysisStatus::Done, vec!["old"])
        );
    }

    #[tokio::test]
    async fn nothing_stored_reads_as_none() {
        let (_file, db) = open();
        talk(&db, 1, 1);
        assert_eq!(read(&db).unwrap().status, AnalysisStatus::None);
    }
}
