//! One voice conversation: devices, the Gemini session, saved lines and UI events.

use serde::Serialize;
use tauri::{AppHandle, Manager, ipc::Channel};
use tokio::sync::{mpsc, oneshot};

use crate::audio::Audio;
use crate::gemini::{self, Output};
use crate::{App, lock};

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

pub async fn run(handle: AppHandle, stop: oneshot::Receiver<()>, events: Channel<TalkEvent>) {
    let error = converse(&handle, stop, &events)
        .await
        .err()
        .map(|e| format!("{e:#}"));
    // Sending fails only when the window is already gone.
    let _ = events.send(TalkEvent::End { error });
}

async fn converse(
    handle: &AppHandle,
    stop: oneshot::Receiver<()>,
    events: &Channel<TalkEvent>,
) -> anyhow::Result<()> {
    let app = handle.state::<App>();
    let key = gemini::api_key(&app.root)?;
    let (mic_tx, mic_rx) = mpsc::channel(MIC_QUEUE);
    let mut audio = Audio::start(mic_tx)?;
    let session = chrono::Utc::now().timestamp_millis();
    let mut save_error = None;
    gemini::live(&key, mic_rx, stop, |output| match output {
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
