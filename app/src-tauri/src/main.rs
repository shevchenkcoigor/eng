//! Minimal spaced-repetition cards with local speech.

mod audio;
mod db;
mod gemini;
mod talk;
mod tts;

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use tauri::{AppHandle, Manager, State, ipc::Channel, ipc::Response};
use tokio::sync::oneshot;

use db::{Db, Imported, Item, Queue};
use gemini::{Profile, Suggestion};
use talk::TalkEvent;
use tts::Tts;

struct App {
    /// Stops the running conversation.
    talk: Mutex<Option<oneshot::Sender<()>>>,
    root: PathBuf,
    db: Mutex<Db>,
    tts: Mutex<Tts>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic in one command must not disable the app; SQLite transactions roll back by themselves.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn text(error: anyhow::Error) -> String {
    format!("{error:#}")
}

#[tauri::command]
fn queue(app: State<'_, App>) -> Result<Queue, String> {
    lock(&app.db).queue().map_err(text)
}

#[tauri::command]
fn rate(app: State<'_, App>, id: String, rating: i64) -> Result<(), String> {
    lock(&app.db).rate(&id, rating).map_err(text)
}

#[tauri::command]
fn import(app: State<'_, App>, lines: String) -> Result<Imported, String> {
    lock(&app.db).import(&lines).map_err(text)
}

#[tauri::command]
fn items(app: State<'_, App>) -> Result<Vec<Item>, String> {
    lock(&app.db).items().map_err(text)
}

#[tauri::command]
fn delete(app: State<'_, App>, id: String) -> Result<(), String> {
    lock(&app.db).delete(&id).map_err(text)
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
        .speak(&phrase, &voice, speed)
        .map(Response::new)
        .map_err(text)
}

#[tauri::command]
async fn suggest(app: State<'_, App>) -> Result<Vec<Suggestion>, String> {
    // The database lock is released before the slow network request.
    let (transcript, items) = {
        let db = lock(&app.db);
        (
            db.last_transcript().map_err(text)?,
            db.items().map_err(text)?,
        )
    };
    let known: Vec<&str> = items.iter().map(Item::front).collect();
    let key = gemini::api_key(&app.root).map_err(text)?;
    gemini::suggest(&key, &transcript, &known)
        .await
        .map_err(text)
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

#[tauri::command]
fn stop_talk(app: State<'_, App>) {
    if let Some(stop) = lock(&app.talk).take() {
        // Fails only if the conversation has already ended.
        let _ = stop.send(());
    }
}

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            // Personal local build: the speech model and `.env` live in the project folder.
            let root = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
            let data = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data)?;
            let mut db = Db::open(&data.join("cards.db"))?;
            if db.items()?.is_empty()
                && let Ok(seed) = std::fs::read_to_string(root.join("anki_words.txt"))
            {
                db.import(&seed)?;
            }
            let tts = Mutex::new(Tts::new(root.join("models/kokoro"), data.join("tts")));
            app.manage(App {
                talk: Mutex::default(),
                root,
                db: Mutex::new(db),
                tts,
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            queue, rate, import, items, delete, speak, suggest, start_talk, stop_talk
        ])
        .run(tauri::generate_context!())
        .expect("failed to run the Tauri application");
}
