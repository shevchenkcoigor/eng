//! Minimal spaced-repetition cards with local speech.

mod analysis;
mod assets;
mod audio;
mod db;
mod gemini;
mod log;
mod mistakes;
mod recording;
mod talk;
mod tts;
mod youtube;

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use tauri::{AppHandle, Manager, State, WebviewWindowBuilder, ipc::Channel, ipc::Response};
use tokio::sync::oneshot;

use analysis::SuggestionsState;
use db::{Db, Imported, Item, OpenError, Queue, TextFull, TextSummary};
use gemini::{Profile, Translation, WordCard};
use talk::TalkEvent;
use tts::Tts;

/// Plain JavaScript injected into every frame; it acts only inside a YouTube embed.
const YT_CAPTIONS_JS: &str = include_str!("yt_captions.js");

struct App {
    /// Stops the running conversation.
    talk: Mutex<Option<oneshot::Sender<()>>>,
    /// Where `.env` is looked for, best first.
    dirs: Vec<PathBuf>,
    db: Mutex<Db>,
    /// Where the audio of the conversations is stored.
    recordings: PathBuf,
    tts: Mutex<Tts>,
    /// Sessions being analysed right now.
    running: analysis::Running,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic in one command must not disable the app; SQLite transactions roll back by themselves.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn message(error: anyhow::Error) -> String {
    format!("{error:#}")
}

#[tauri::command]
fn queue(app: State<'_, App>) -> Result<Queue, String> {
    lock(&app.db).queue().map_err(message)
}

#[tauri::command]
fn rate(app: State<'_, App>, id: String, rating: i64) -> Result<(), String> {
    lock(&app.db).rate(&id, rating).map_err(message)
}

#[tauri::command]
fn import(app: State<'_, App>, lines: String) -> Result<Imported, String> {
    lock(&app.db).import(&lines).map_err(message)
}

#[tauri::command]
fn items(app: State<'_, App>) -> Result<Vec<Item>, String> {
    lock(&app.db).items().map_err(message)
}

#[tauri::command]
fn delete(app: State<'_, App>, id: String) -> Result<(), String> {
    lock(&app.db).delete(&id).map_err(message)
}

#[tauri::command]
fn add_text(app: State<'_, App>, title: String, body: String) -> Result<TextSummary, String> {
    lock(&app.db).add_text(&title, &body).map_err(message)
}

#[tauri::command]
fn texts(app: State<'_, App>) -> Result<Vec<TextSummary>, String> {
    lock(&app.db).texts().map_err(message)
}

#[tauri::command]
fn text(app: State<'_, App>, id: i64) -> Result<TextFull, String> {
    lock(&app.db).text(id).map_err(message)
}

#[tauri::command]
fn delete_text(app: State<'_, App>, id: i64) -> Result<(), String> {
    lock(&app.db).delete_text(id).map_err(message)
}

/// English subtitles of a YouTube video (URL or id), run through `yt-dlp` off the UI thread.
#[tauri::command]
async fn youtube_subtitles(url: String) -> Result<Vec<youtube::Cue>, String> {
    tauri::async_runtime::spawn_blocking(move || youtube::subtitles(&url))
        .await
        .map_err(|e| e.to_string())?
}

// `async` keeps speech synthesis off the UI thread.
#[tauri::command(async)]
fn speak(
    app: State<'_, App>,
    phrase: String,
    voice: String,
    speed: f32,
) -> Result<Response, String> {
    lock(&app.tts)
        .speak(&app.db, &phrase, &voice, speed)
        .map(Response::new)
        .map_err(message)
}

/// Reads the stored analysis of the latest talk; makes no network call.
#[tauri::command]
fn suggest(app: State<'_, App>) -> Result<SuggestionsState, String> {
    analysis::read(&app.db).map_err(message)
}

/// Marks the latest talk `pending` and analyses it again in the background.
#[tauri::command]
fn reanalyse(handle: AppHandle, app: State<'_, App>) -> Result<(), String> {
    // The talk `suggest` shows: the latest with a stored row, else the latest with learner lines.
    let session = {
        let db = lock(&app.db);
        match db.latest_analysed().map_err(message)? {
            Some(session) => Some(session),
            None => db.latest_session().map_err(message)?,
        }
    }
    .ok_or("Сначала поговори: в приложении ещё нет твоих реплик")?;
    match analysis::prepare(&app.db, &app.running, session).map_err(message)? {
        analysis::Prepared::Job(job) => analysis::spawn(handle, vec![job]),
        // Already running: nothing to do.
        analysis::Prepared::Busy => {}
        analysis::Prepared::Short => {
            return Err("В последнем разговоре слишком мало твоих реплик".to_owned());
        }
    }
    Ok(())
}

/// A card for a word of a reading, built by the text model from its sentence.
/// `level` is the learner's CEFR level, for example `B1`. Makes a network call unless the same
/// word, sentence and level are in the cache.
#[tauri::command]
async fn explain_word(
    app: State<'_, App>,
    word: String,
    sentence: String,
    level: String,
) -> Result<WordCard, String> {
    gemini::explain_word_cached(&app.db, &word, &sentence, &level, || async {
        let key = gemini::api_key(&app.dirs)?;
        gemini::explain_word(&key, &word, &sentence, &level).await
    })
    .await
    .map_err(message)
}

/// A Russian translation of a word in its sentence and of the whole sentence.
/// Only a translation: no card saved. Makes a network call unless the same word and sentence
/// are in the cache.
#[tauri::command]
async fn translate(
    app: State<'_, App>,
    word: String,
    sentence: String,
) -> Result<Translation, String> {
    gemini::translate_cached(&app.db, &word, &sentence, || async {
        let key = gemini::api_key(&app.dirs)?;
        gemini::translate(&key, &word, &sentence).await
    })
    .await
    .map_err(message)
}

/// Saves a card from `explain_word` like an import line; an existing front is updated.
#[tauri::command]
fn save_word_card(app: State<'_, App>, card: WordCard) -> Result<Imported, String> {
    lock(&app.db)
        .save_card(&card.front, &card.back, &card.context)
        .map_err(message)
}

#[tauri::command]
fn start_talk(
    handle: AppHandle,
    app: State<'_, App>,
    profile: Profile,
    events: Channel<TalkEvent>,
) -> Result<(), String> {
    let mut talk = lock(&app.talk);
    if talk.as_ref().is_some_and(|stop| !stop.is_closed()) {
        return Err("Разговор уже идёт".to_owned());
    }
    let (stop_tx, stop_rx) = oneshot::channel();
    *talk = Some(stop_tx);
    tauri::async_runtime::spawn(talk::run(handle, profile, stop_rx, events));
    Ok(())
}

/// The WAV bytes of a stored line, by its name `<session>/<message id>.wav`.
#[tauri::command]
fn recording(app: State<'_, App>, name: String) -> Result<Response, String> {
    recording::read(&app.recordings, &name)
        .map(Response::new)
        .map_err(message)
}

#[tauri::command]
fn stop_talk(app: State<'_, App>) {
    if let Some(stop) = lock(&app.talk).take() {
        // Fails only if the conversation has already ended.
        let _ = stop.send(());
    }
}

/// Tells the user why the database could not be opened, then exits. The database is untouched.
fn startup_failed(error: &anyhow::Error) -> ! {
    eprintln!("cannot open cards.db: {error:#}");
    let text = match error.downcast_ref::<OpenError>() {
        Some(OpenError::NewerSchema { found, supported }) => format!(
            "База данных cards.db создана более новой версией приложения (версия схемы {found}, \
             эта версия поддерживает {supported}). Обновите приложение. Данные не изменены."
        ),
        None => {
            format!("Не удалось открыть базу данных cards.db. Данные не изменены.\n\n{error:#}")
        }
    };
    // A native macOS dialog through osascript; the text goes in as an argument, not into the script.
    let _ = std::process::Command::new("osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            "display dialog (item 1 of argv) with title \"Eng Cards\" buttons {\"OK\"} default button \"OK\" with icon stop",
            "-e",
            "end run",
            &text,
        ])
        .status();
    std::process::exit(1)
}

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            // Assets come from the app data directory; the project root is a development fallback.
            let root = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
            let data = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data)?;
            log::init(&data);
            let mut db = match Db::open(&data.join("cards.db")) {
                Ok(db) => db,
                Err(e) => startup_failed(&e),
            };
            if db.items()?.is_empty()
                && let Ok(seed) = std::fs::read_to_string(root.join("anki_words.txt"))
            {
                db.import(&seed)?;
            }
            let dirs = assets::search_dirs(&data, &root);
            let tts = Mutex::new(Tts::new(
                assets::candidates(&dirs, "models/kokoro"),
                data.join("tts"),
            ));
            app.manage(App {
                talk: Mutex::default(),
                dirs,
                db: Mutex::new(db),
                recordings: data.join("recordings"),
                tts,
                running: analysis::Running::default(),
            });
            analysis::resume(app.handle());
            // Built in code (config has `create: false`) to add a script that also runs in
            // the cross-origin YouTube iframe.
            let config = app.config().app.windows[0].clone();
            WebviewWindowBuilder::from_config(app.handle(), &config)?
                .initialization_script_for_all_frames(YT_CAPTIONS_JS)
                .build()?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            queue,
            rate,
            import,
            items,
            delete,
            speak,
            suggest,
            reanalyse,
            explain_word,
            translate,
            save_word_card,
            start_talk,
            stop_talk,
            recording,
            add_text,
            texts,
            text,
            delete_text,
            youtube_subtitles
        ])
        .run(tauri::generate_context!())
        .expect("failed to run the Tauri application");
}
