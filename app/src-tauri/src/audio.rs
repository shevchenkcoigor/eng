//! Microphone and speaker for the live session, both on one Apple `VoiceProcessingIO` audio unit.
//!
//! The unit cancels the echo of what it plays itself, so the tutor's voice does not come back through
//! the microphone and no headphones are needed. It uses the system default input and output devices.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result};
use coreaudio::audio_unit::audio_format::LinearPcmFlags;
use coreaudio::audio_unit::render_callback::{Args, data};
use coreaudio::audio_unit::{AudioUnit, Element, IOType, SampleFormat, Scope, StreamFormat};
use objc2_audio_toolbox::{
    AUVoiceIOOtherAudioDuckingConfiguration, AUVoiceIOOtherAudioDuckingLevel,
    kAUVoiceIOProperty_OtherAudioDuckingConfiguration,
};
use tokio::sync::mpsc;

/// Rate of the samples we exchange with the unit, which converts to and from the device rates.
/// A multiple of both `MIC_RATE` and `SPEECH_RATE`.
const UNIT_RATE: u32 = 48_000;
const MIC_RATE: u32 = 16_000;
const SPEECH_RATE: u32 = 24_000;
/// About 60 ms at 16 kHz.
const MIC_CHUNK: usize = 1024;

/// Streaming sample-rate conversion: averages when going down, interpolates when going up.
struct Resampler {
    step: f64,
    position: f64,
    previous: f32,
    sum: f32,
    count: u32,
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Self {
            step: f64::from(from) / f64::from(to),
            position: 0.0,
            previous: 0.0,
            sum: 0.0,
            count: 0,
        }
    }

    fn push(&mut self, sample: f32, mut out: impl FnMut(f32)) {
        if self.step > 1.0 {
            self.sum += sample;
            self.count += 1;
            self.position += 1.0;
            if self.position >= self.step {
                self.position -= self.step;
                out(self.sum / self.count as f32);
                (self.sum, self.count) = (0.0, 0);
            }
        } else {
            while self.position < 1.0 {
                out(self.previous + (sample - self.previous) * self.position as f32);
                self.position += self.step;
            }
            self.position -= 1.0;
            self.previous = sample;
        }
    }
}

/// Turns what the unit captured into the chunks the session sends.
struct Capture {
    resampler: Resampler,
    chunk: Vec<i16>,
}

impl Capture {
    fn new() -> Self {
        Self {
            resampler: Resampler::new(UNIT_RATE, MIC_RATE),
            chunk: Vec::with_capacity(MIC_CHUNK),
        }
    }

    /// Returns a chunk once at least `MIC_CHUNK` samples have gathered.
    fn push(&mut self, samples: &[f32]) -> Option<Vec<i16>> {
        for &s in samples {
            self.resampler.push(s, |v| {
                self.chunk.push((v.clamp(-1.0, 1.0) * 32767.0) as i16);
            });
        }
        (self.chunk.len() >= MIC_CHUNK)
            .then(|| std::mem::replace(&mut self.chunk, Vec::with_capacity(MIC_CHUNK)))
    }
}

type Queue = Arc<Mutex<VecDeque<f32>>>;

/// Plays what is queued, then silence.
fn fill(queue: &mut VecDeque<f32>, out: &mut [f32]) {
    for sample in out {
        *sample = queue.pop_front().unwrap_or(0.0);
    }
}

/// Capture and playback run until this is dropped.
pub struct Audio {
    queue: Queue,
    resampler: Resampler,
    // Dropping the unit stops it.
    _unit: AudioUnit,
}

impl Audio {
    /// Opens the default devices; microphone chunks (16 kHz mono) go to `mic`.
    pub fn start(mic: mpsc::Sender<Vec<i16>>) -> Result<Self> {
        let queue = Queue::default();
        let unit = open(mic, Arc::clone(&queue))
            .context("не удалось открыть микрофон и динамики (обработка голоса macOS)")?;
        Ok(Self {
            queue,
            resampler: Resampler::new(SPEECH_RATE, UNIT_RATE),
            _unit: unit,
        })
    }

    pub fn play(&mut self, speech: &[i16]) {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        for &s in speech {
            self.resampler
                .push(f32::from(s) / 32768.0, |v| queue.push_back(v));
        }
    }

    pub fn silence(&self) {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

fn open(mic: mpsc::Sender<Vec<i16>>, queue: Queue) -> Result<AudioUnit> {
    let mut unit = AudioUnit::new_uninitialized(IOType::VoiceProcessingIO)?;
    // Mono on both sides: of the many microphone channels some Macs expose here, the unit
    // hands over the first, which carries the processed voice.
    let format = StreamFormat {
        sample_rate: f64::from(UNIT_RATE),
        sample_format: SampleFormat::F32,
        flags: LinearPcmFlags::IS_FLOAT
            | LinearPcmFlags::IS_PACKED
            | LinearPcmFlags::IS_NON_INTERLEAVED,
        channels: 1,
    };
    // The formats of our side of the unit: what the microphone bus puts out, what the speaker bus takes.
    unit.set_stream_format(format, Scope::Output, Element::Input)?;
    unit.set_stream_format(format, Scope::Input, Element::Output)?;
    unit.initialize()?;

    // Voice processing turns other apps' sound down; ask for the least of that.
    let ducking = AUVoiceIOOtherAudioDuckingConfiguration {
        mEnableAdvancedDucking: 0,
        mDuckingLevel: AUVoiceIOOtherAudioDuckingLevel::Min,
    };
    if let Err(e) = unit.set_property(
        kAUVoiceIOProperty_OtherAudioDuckingConfiguration,
        Scope::Global,
        Element::Output,
        Some(&ducking),
    ) {
        // The property exists since macOS 14; the talk works without it.
        eprintln!("audio ducking not changed: {e}");
    }

    let mut capture = Capture::new();
    unit.set_input_callback(move |args: Args<data::NonInterleaved<f32>>| {
        for channel in args.data.channels() {
            if let Some(chunk) = capture.push(channel) {
                // A full channel means the network is behind; dropping beats blocking the audio thread.
                let _ = mic.try_send(chunk);
            }
        }
        Ok(())
    })?;
    unit.set_render_callback(move |mut args: Args<data::NonInterleaved<f32>>| {
        let mut queue = queue.lock().unwrap_or_else(PoisonError::into_inner);
        for channel in args.data.channels_mut() {
            fill(&mut queue, channel);
        }
        Ok(())
    })?;
    unit.start()?;
    Ok(unit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use coreaudio::audio_unit::macos_helpers::{get_audio_device_ids, get_device_name};
    use objc2_audio_toolbox::{
        kAUVoiceIOProperty_BypassVoiceProcessing, kAudioOutputUnitProperty_CurrentDevice,
    };

    #[test]
    fn capture_resamples_to_16_khz_and_sends_full_chunks() {
        let mut capture = Capture::new();
        assert_eq!(capture.push(&vec![0.5; MIC_CHUNK * 3 - 1]), None);
        let chunk = capture.push(&[0.5]).unwrap();
        assert_eq!(chunk, vec![16383; MIC_CHUNK]);
        assert_eq!(capture.push(&[0.5; 3]), None);
    }

    #[test]
    fn capture_clamps_overshoot() {
        let chunk = Capture::new().push(&vec![2.0; MIC_CHUNK * 3]).unwrap();
        assert_eq!(chunk[0], 32767);
    }

    #[test]
    fn speech_doubles_to_the_unit_rate() {
        let mut resampler = Resampler::new(SPEECH_RATE, UNIT_RATE);
        let mut out = Vec::new();
        for s in [1.0, 0.0] {
            resampler.push(s, |v| out.push(v));
        }
        assert_eq!(out, [0.0, 0.5, 1.0, 0.5]);
    }

    #[test]
    fn fill_pads_with_silence() {
        let mut queue = VecDeque::from([0.1, 0.2]);
        let mut out = [9.0; 4];
        fill(&mut queue, &mut out);
        assert_eq!(out, [0.1, 0.2, 0.0, 0.0]);
        assert!(queue.is_empty());
    }

    /// Harmonics with a moving pitch in syllable-long bursts, so that noise suppression does not
    /// take it for a steady noise and remove it whether or not echo cancellation works.
    fn babble(seconds: u32) -> Vec<i16> {
        let rate = f64::from(SPEECH_RATE);
        let mut phase = 0.0;
        (0..seconds * SPEECH_RATE)
            .map(|i| {
                let t = f64::from(i) / rate;
                let syllable = (t * 4.0).floor();
                let pitch = 110.0 + (syllable * 47.0) % 130.0;
                phase += std::f64::consts::TAU * pitch / rate;
                let voice: f64 = (1..=12)
                    .map(|h| (phase * f64::from(h)).sin() / f64::from(h))
                    .sum();
                let envelope = (std::f64::consts::PI * (t * 4.0).fract()).sin();
                (voice * envelope * 0.4 * f64::from(i16::MAX)) as i16
            })
            .collect()
    }

    /// Everything the microphone delivered so far.
    fn drain(mic: &mut mpsc::Receiver<Vec<i16>>) -> Vec<i16> {
        std::iter::from_fn(|| mic.try_recv().ok())
            .flatten()
            .collect()
    }

    /// Moves the unit's speaker side to the device named in `ENG_ECHO_OUTPUT`, leaving the system
    /// default alone. With headphones plugged in the default output gives no echo to measure.
    fn use_output_from_env(unit: &mut AudioUnit) {
        let Ok(name) = std::env::var("ENG_ECHO_OUTPUT") else {
            return;
        };
        let device = get_audio_device_ids()
            .unwrap()
            .into_iter()
            .find(|&id| get_device_name(id).is_ok_and(|n| n == name))
            .unwrap_or_else(|| panic!("no audio device named {name}"));
        unit.stop().unwrap();
        unit.uninitialize().unwrap();
        unit.set_property(
            kAudioOutputUnitProperty_CurrentDevice,
            Scope::Global,
            Element::Output,
            Some(&device),
        )
        .unwrap();
        unit.initialize().unwrap();
        unit.start().unwrap();
        println!("playing on {name}");
    }

    /// Needs real devices and the microphone permission, and makes noise. Plays one second of sound,
    /// one second of silence, several times, and reports the microphone level in both kinds of second,
    /// with voice processing on and bypassed. It does not measure how well a person can talk over the
    /// playback.
    #[test]
    #[ignore = "plays sound on the real speakers"]
    fn echo_of_playback_on_real_devices() {
        const CYCLES: usize = 8;
        let second = MIC_RATE as usize;
        // Left out at the start of every second: the devices and chunking delay the sound.
        let settle = second * 3 / 10;
        let wait = |ms| std::thread::sleep(std::time::Duration::from_millis(ms));
        let mut signal = Vec::new();
        for burst in babble(CYCLES as u32).chunks(SPEECH_RATE as usize) {
            signal.extend_from_slice(burst);
            signal.resize(signal.len() + SPEECH_RATE as usize, 0);
        }
        for bypass in [0u32, 1, 0, 1] {
            let (tx, mut mic) = mpsc::channel(1000);
            let mut audio = Audio::start(tx).unwrap();
            use_output_from_env(&mut audio._unit);
            for (side, scope, element) in [
                ("microphone", Scope::Input, Element::Input),
                ("speaker", Scope::Output, Element::Output),
            ] {
                let format = audio._unit.stream_format(scope, element).unwrap();
                println!(
                    "{side} device: {} Hz, {} channels",
                    format.sample_rate, format.channels
                );
            }
            audio
                ._unit
                .set_property(
                    kAUVoiceIOProperty_BypassVoiceProcessing,
                    Scope::Global,
                    Element::Input,
                    Some(&bypass),
                )
                .unwrap();
            wait(2000);
            drain(&mut mic);
            audio.play(&signal);
            wait(CYCLES as u64 * 2000 + 500);
            let heard = drain(&mut mic);
            println!("{} microphone samples in 16.5 s", heard.len());
            assert!(
                heard.iter().any(|&s| s != 0),
                "only zeros: no microphone permission?"
            );
            let (mut on, mut off) = (Vec::new(), Vec::new());
            for (i, part) in heard.chunks_exact(second).take(CYCLES * 2).enumerate() {
                let power = part[settle..]
                    .iter()
                    .map(|&s| (f64::from(s) / 32768.0).powi(2))
                    .sum::<f64>()
                    / (second - settle) as f64;
                let db = 10.0 * power.max(1e-12).log10();
                if i % 2 == 0 {
                    on.push(db);
                } else {
                    off.push(db);
                }
            }
            let median = |v: &mut Vec<f64>| {
                v.sort_by(f64::total_cmp);
                v[v.len() / 2]
            };
            println!(
                "bypass {bypass}: seconds with sound {on:.0?}\n          silent seconds     {off:.0?}"
            );
            println!(
                "bypass {bypass}: median with sound {:.1} dB, silent {:.1} dB",
                median(&mut on),
                median(&mut off)
            );
        }
    }
}
