//! One voice conversation: devices, the Gemini session, saved lines and UI events.

use serde::Serialize;
use tauri::{AppHandle, Manager, ipc::Channel};
use tokio::sync::{mpsc, oneshot};

use crate::analysis;
use crate::audio::Audio;
use crate::gemini::{self, Output, Profile};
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
    let key = gemini::api_key(&app.root)?;
    let phrases = if profile.cards {
        lock(&app.db).due_phrases(CARDS_PER_TALK)?
    } else {
        Vec::new()
    };
    let instruction = gemini::instruction(profile, &phrases);
    let (mic_tx, mic_rx) = mpsc::channel(MIC_QUEUE);
    let mut audio = Audio::start(mic_tx)?;
    let mut save_error = None;
    gemini::live(&key, &instruction, mic_rx, stop, |output| match output {
        Output::Audio(speech) => audio.play(&speech),
        Output::Interrupted => audio.silence(),
        Output::Line { role, text, done } => {
            if done && let Err(e) = lock(&app.db).add_message(session, role, &text) {
                save_error = Some(e);
            }
            let _ = events.send(TalkEvent::Line { role, text, done });
        }
    })
    .await?;
    save_error.map_or(Ok(()), Err)
}
