//! Local Kokoro speech with a WAV cache on disk. The model is loaded on first use.

use std::path::PathBuf;

use anyhow::{Context, Result};
use loqui_g2p::OovFallback;
use loqui_kokoro::{Blend, Device, Kokoro, KokoroModel, SAMPLE_RATE};
use sha2::{Digest, Sha256};

use crate::assets;

pub struct Tts {
    /// Candidate directories for `model.onnx` and `voices/`, best first.
    models: Vec<PathBuf>,
    cache: PathBuf,
    kokoro: Option<Kokoro>,
}

impl Tts {
    pub fn new(models: Vec<PathBuf>, cache: PathBuf) -> Self {
        Self {
            models,
            cache,
            kokoro: None,
        }
    }

    /// Returns WAV bytes, synthesising only when this text, voice and speed are not cached.
    pub fn speak(&mut self, text: &str, voice: &str, speed: f32) -> Result<Vec<u8>> {
        let key = Sha256::digest(format!("kokoro-rs-1.0|{voice}|{speed}|{text}"));
        let name: String = key.iter().map(|b| format!("{b:02x}")).collect();
        let path = self.cache.join(format!("{name}.wav"));
        if let Ok(cached) = std::fs::read(&path) {
            return Ok(cached);
        }
        let kokoro = match &mut self.kokoro {
            Some(kokoro) => kokoro,
            empty => {
                let dir = assets::first_with(&self.models, "model.onnx").with_context(|| {
                    format!(
                        "не найдена модель озвучки (искали: {})",
                        assets::listed(&self.models)
                    )
                })?;
                let model = KokoroModel::load(&dir.join("model.onnx"), Device::Cpu, None)
                    .with_context(|| format!("не удалось загрузить модель из {}", dir.display()))?;
                empty.insert(Kokoro::new(model, dir.join("voices"), OovFallback::Neural))
            }
        };
        let voice: Blend = voice.parse()?;
        let wav = wav(&kokoro.speak(text, &voice, speed)?)?;
        std::fs::create_dir_all(&self.cache)?;
        // Write then rename, so an interrupted write never leaves a broken cache entry.
        let partial = path.with_extension("part");
        std::fs::write(&partial, &wav)?;
        std::fs::rename(partial, path)?;
        Ok(wav)
    }
}

/// 16-bit mono PCM with a WAV header.
fn wav(samples: &[f32]) -> Result<Vec<u8>> {
    let data_len = u32::try_from(samples.len() * 2).context("слишком длинный текст")?;
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // size of the format block
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // bytes per second
    out.extend_from_slice(&2u16.to_le_bytes()); // bytes per sample
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    Ok(out)
}
