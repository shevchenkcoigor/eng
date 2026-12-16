//! One voice conversation: devices, the Gemini session, saved lines and UI events.

use std::path::Path;
use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Manager, ipc::Channel};
use tokio::sync::{mpsc, oneshot};

use crate::analysis;
use crate::audio::Audio;
use crate::db::Db;
use crate::gemini::{self, Output, Profile};
use crate::recording::{self, Clip};
use crate::{App, lock};

/// How many due cards one conversation practises.
const CARDS_PER_TALK: usize = 5;
/// Roughly 6 s of microphone audio may wait for the network.
const MIC_QUEUE: usize = 100;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum TalkEvent {
    Line {
        role: &'static str,
        text: String,
        done: bool,
        /// `<session>/<message id>.wav`, only on a finished line whose file was written.
        audio: Option<String>,
    },
    End {
        error: Option<String>,
    },
}

pub async fn run(
    handle: AppHandle,
    profile: Profile,
    stop: oneshot::Receiver<()>,
    events: Channel<TalkEvent>,
) {
    let session = chrono::Utc::now().timestamp_millis();
    let error = converse(&handle, session, &profile, stop, &events)
        .await
        .err()
        .map(|e| format!("{e:#}"));
    // The last line is saved. Mark the analysis pending before the UI hears that the talk ended,
    // so an immediate read sees `pending`; the request itself runs in its own task.
    let job = analysis::start(&handle, session);
    // Sending fails only when the window is already gone.
    let _ = events.send(TalkEvent::End { error });
    analysis::spawn(handle, job.into_iter().collect());
}

async fn converse(
    handle: &AppHandle,
    session: i64,
    profile: &Profile,
    stop: oneshot::Receiver<()>,
    events: &Channel<TalkEvent>,
) -> anyhow::Result<()> {
    let app = handle.state::<App>();
    let key = gemini::api_key(&app.dirs)?;
    let phrases = if profile.cards {
        lock(&app.db).due_phrases(CARDS_PER_TALK)?
    } else {
        Vec::new()
    };
    let instruction = gemini::instruction(profile, &phrases);
    let (mic_tx, mic_rx) = mpsc::channel(MIC_QUEUE);
    let mut audio = Audio::start(mic_tx)?;
    let mut save_error = None;
    gemini::live(
        &key,
        profile.record,
        &instruction,
        mic_rx,
        stop,
        |output| match output {
            Output::Audio(speech) => audio.play(&speech),
            Output::Interrupted => audio.silence(),
            Output::Line {
                role,
                text,
                done,
                clip,
            } => {
                let mut audio = None;
                if done {
                    // The file I/O inside is synchronous and short (a few hundred KB per line),
                    // so it stays on this task instead of going through `spawn_blocking`.
                    match store_line(&app.db, &app.recordings, session, role, &text, clip) {
                        Ok(name) => audio = name,
                        Err(e) => save_error = Some(e),
                    }
                }
                let _ = events.send(TalkEvent::Line {
                    role,
                    text,
                    done,
                    audio,
                });
            }
        },
    )
    .await?;
    save_error.map_or(Ok(()), Err)
}

/// Saves one finished line, then its recording; returns the recording name if it was stored.
/// Only a failure to save the line is an error: a recording failure is logged and the line stays without audio.
fn store_line(
    db: &Mutex<Db>,
    dir: &Path,
    session: i64,
    role: &str,
    text: &str,
    clip: Option<Clip>,
) -> anyhow::Result<Option<String>> {
    // The guard ends with this statement: `attach` locks the database again.
    let id = lock(db).add_message(session, role, text)?;
    Ok(clip.and_then(|clip| attach(db, dir, session, id, &clip)))
}

/// Writes the clip with no lock held and links it to message `id`; an orphan file is removed.
fn attach(db: &Mutex<Db>, dir: &Path, session: i64, id: i64, clip: &Clip) -> Option<String> {
    let name = recording::save(dir, session, id, clip)
        .inspect_err(|e| eprintln!("recording of message {id} not saved: {e:#}"))
        .ok()?;
    let linked = lock(db).set_audio(id, &name);
    if let Err(e) = linked {
        eprintln!("recording {name} not linked to message {id}: {e:#}");
        // Best effort: a file nobody points to is only wasted space.
        let _ = std::fs::remove_file(dir.join(&name));
        return None;
    }
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("eng-cards-talk-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn clip() -> Clip {
        Clip {
            samples: vec![1, 2, 3],
            rate: 16_000,
        }
    }

    #[test]
    fn stores_line_and_recording_without_deadlock() {
        let dir = temp();
        let db = Mutex::new(Db::open(&dir.join("cards.db")).unwrap());
        // A re-lock inside would hang here.
        let name = store_line(&db, &dir.join("rec"), 7, "learner", "hi", Some(clip())).unwrap();
        assert_eq!(name.as_deref(), Some("7/1.wav"));
        assert!(dir.join("rec/7/1.wav").is_file());
        assert_eq!(lock(&db).transcript(7).unwrap(), "learner: hi");
        let none = store_line(&db, &dir.join("rec"), 7, "tutor", "yo", None).unwrap();
        assert_eq!(none, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failed_link_removes_the_orphan_file() {
        let dir = temp();
        let db = Mutex::new(Db::open(&dir.join("cards.db")).unwrap());
        // No message 99, so `set_audio` fails after the file was written.
        assert_eq!(attach(&db, &dir.join("rec"), 7, 99, &clip()), None);
        assert!(!dir.join("rec/7/99.wav").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
