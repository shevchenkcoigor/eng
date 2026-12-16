//! Audio of a conversation: cutting lines out of the live streams and storing them as WAV files.

use std::collections::VecDeque;
use std::path::Path;

use anyhow::{Context, Result, bail};

/// Sample rate of the microphone chunks that reach the session.
pub const LEARNER_RATE: u32 = 16_000;
/// Sample rate of the tutor speech.
pub const TUTOR_RATE: u32 = 24_000;
/// Mic audio kept from before the first transcript chunk: the transcript lags behind the voice,
/// and without it the first words would be clipped. 1.5 s is a heuristic, not measured on real talks.
const PREROLL_SAMPLES: usize = LEARNER_RATE as usize * 3 / 2;

/// Mono 16-bit speech of one line.
#[derive(Clone, PartialEq, Eq)]
pub struct Clip {
    pub samples: Vec<i16>,
    pub rate: u32,
}

impl std::fmt::Debug for Clip {
    // Only the size: raw speech must never end up in a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Clip")
            .field("samples", &self.samples.len())
            .field("rate", &self.rate)
            .finish()
    }
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder")
            .field("preroll", &self.preroll_len)
            .field("learner", &self.learner.len())
            .field("tutor", &self.tutor.len())
            .finish()
    }
}

/// Collects the audio of the line being said, for both sides.
#[derive(Default)]
pub struct Recorder {
    /// Recent mic chunks while no learner line is open.
    preroll: VecDeque<Vec<i16>>,
    preroll_len: usize,
    /// Mic audio since the learner line opened (pre-roll included).
    learner: Vec<i16>,
    /// Length of `learner` at the last transcript chunk; `None` while no line is open.
    learner_end: Option<usize>,
    tutor: Vec<i16>,
}

impl Recorder {
    /// A mic chunk, in the order it is sent to the session.
    pub fn mic(&mut self, chunk: &[i16]) {
        if self.learner_end.is_some() {
            self.learner.extend_from_slice(chunk);
            return;
        }
        self.preroll.push_back(chunk.to_vec());
        self.preroll_len += chunk.len();
        while let Some(front) = self.preroll.front()
            && self.preroll_len - front.len() >= PREROLL_SAMPLES
        {
            self.preroll_len -= front.len();
            self.preroll.pop_front();
        }
    }

    /// A transcript chunk of the learner arrived: the line starts here (with the pre-roll) or goes on.
    pub fn learner_text(&mut self) {
        if self.learner_end.is_none() {
            self.learner = self.preroll.drain(..).flatten().collect();
            self.preroll_len = 0;
        }
        self.learner_end = Some(self.learner.len());
    }

    /// Speech of the tutor, 24 kHz.
    pub fn tutor_audio(&mut self, speech: &[i16]) {
        self.tutor.extend_from_slice(speech);
    }

    /// The learner line from its first to its last transcript chunk; clears it.
    pub fn take_learner(&mut self) -> Option<Clip> {
        let end = self.learner_end.take()?;
        let mut samples = std::mem::take(&mut self.learner);
        samples.truncate(end);
        Some(Clip {
            samples,
            rate: LEARNER_RATE,
        })
    }

    /// The tutor speech collected since the last call, if any.
    pub fn take_tutor(&mut self) -> Option<Clip> {
        let samples = std::mem::take(&mut self.tutor);
        (!samples.is_empty()).then_some(Clip {
            samples,
            rate: TUTOR_RATE,
        })
    }
}

/// 16-bit mono PCM with a WAV header.
pub fn wav(samples: &[i16], rate: u32) -> Result<Vec<u8>> {
    let data_len = u32::try_from(samples.len() * 2).context("слишком длинная запись")?;
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // size of the format block
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes()); // bytes per second
    out.extend_from_slice(&2u16.to_le_bytes()); // bytes per sample
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    Ok(out)
}

/// Writes the clip to `<dir>/<session>/<id>.wav` and returns the relative name `<session>/<id>.wav`.
pub fn save(dir: &Path, session: i64, id: i64, clip: &Clip) -> Result<String> {
    let name = format!("{session}/{id}.wav");
    let path = dir.join(&name);
    std::fs::create_dir_all(path.parent().context("no parent directory")?)?;
    // Write then rename, so a reader never sees half a file.
    let partial = path.with_extension("part");
    std::fs::write(&partial, wav(&clip.samples, clip.rate)?)?;
    std::fs::rename(partial, path)?;
    Ok(name)
}

/// Whether `name` is exactly `<digits>/<digits>.wav`.
fn is_plain(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    name.split_once('/')
        .and_then(|(session, file)| Some((session, file.strip_suffix(".wav")?)))
        .is_some_and(|(session, id)| digits(session) && digits(id))
}

/// The bytes of a stored recording.
///
/// # Errors
/// Fails when `name` is not a plain `<digits>/<digits>.wav` or the file cannot be read.
pub fn read(dir: &Path, name: &str) -> Result<Vec<u8>> {
    if !is_plain(name) {
        bail!("недопустимое имя записи");
    }
    std::fs::read(dir.join(name)).with_context(|| format!("запись {name} не прочиталась"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(value: i16, len: usize) -> Vec<i16> {
        vec![value; len]
    }

    fn temp() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("eng-cards-rec-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn learner_line_runs_from_preroll_to_last_transcript_chunk() {
        let mut r = Recorder::default();
        // Ten chunks of silence (marked 0): only the last 1.5 s before the first transcript chunk is kept.
        for _ in 0..10 {
            r.mic(&chunk(0, 8_000));
        }
        r.mic(&chunk(1, 8_000));
        r.learner_text();
        r.mic(&chunk(2, 8_000));
        r.learner_text();
        // Audio after the last transcript chunk (the tutor talking, noise) is cut off.
        r.mic(&chunk(3, 8_000));
        let clip = r.take_learner().unwrap();
        assert_eq!(clip.rate, LEARNER_RATE);
        let marks: Vec<i16> = clip.samples.chunks(8_000).map(|c| c[0]).collect();
        assert_eq!(marks, [0, 0, 1, 2]);
        assert!(r.take_learner().is_none());
    }

    #[test]
    fn debug_prints_sizes_only() {
        let clip = Clip {
            samples: vec![12345; 4],
            rate: 16_000,
        };
        let text = format!("{clip:?} {:?}", Recorder::default());
        assert!(!text.contains("12345"), "{text}");
        assert!(text.contains("samples: 4"), "{text}");
    }

    #[test]
    fn next_line_does_not_reuse_taken_audio() {
        let mut r = Recorder::default();
        r.mic(&chunk(1, 100));
        r.learner_text();
        r.take_learner().unwrap();
        r.mic(&chunk(2, 100));
        r.learner_text();
        assert_eq!(r.take_learner().unwrap().samples, chunk(2, 100));
    }

    #[test]
    fn no_transcript_means_no_learner_clip() {
        let mut r = Recorder::default();
        r.mic(&chunk(1, 100));
        assert!(r.take_learner().is_none());
    }

    #[test]
    fn tutor_speech_is_collected_until_taken() {
        let mut r = Recorder::default();
        assert!(r.take_tutor().is_none());
        r.tutor_audio(&[1, 2]);
        r.tutor_audio(&[3]);
        let clip = r.take_tutor().unwrap();
        assert_eq!((clip.samples, clip.rate), (vec![1, 2, 3], TUTOR_RATE));
        assert!(r.take_tutor().is_none());
    }

    #[test]
    fn wav_has_header_rate_and_samples() {
        let bytes = wav(&[1, -2], 16_000).unwrap();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..16], b"WAVEfmt ");
        assert_eq!(
            u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            16_000
        );
        assert_eq!(
            u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
            32_000
        );
        assert_eq!(u32::from_le_bytes(bytes[40..44].try_into().unwrap()), 4);
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 40);
        assert_eq!(&bytes[44..], [1, 0, 0xFE, 0xFF]);
    }

    #[test]
    fn saves_and_reads_back_by_relative_name() {
        let dir = temp();
        let clip = Clip {
            samples: vec![5, 6, 7],
            rate: TUTOR_RATE,
        };
        let name = save(&dir, 1700, 42, &clip).unwrap();
        assert_eq!(name, "1700/42.wav");
        assert_eq!(
            read(&dir, &name).unwrap(),
            wav(&clip.samples, clip.rate).unwrap()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_plain_names_are_read() {
        let dir = temp();
        std::fs::write(dir.join("secret.wav"), b"x").unwrap();
        for bad in [
            "../secret.wav",
            "1/../../secret.wav",
            "/etc/passwd",
            "secret.wav",
            "1/2",
            "1/2.wav.bak",
            "1/a.wav",
            "/1.wav",
            "1/.wav",
            "1/2/3.wav",
            "",
        ] {
            assert!(read(&dir, bad).is_err(), "{bad:?} must be rejected");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
