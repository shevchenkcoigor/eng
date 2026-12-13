//! Microphone and speaker for the live session. Use headphones: there is no echo cancellation.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError, mpsc as std_mpsc};

use anyhow::{Context, Result, ensure};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, SupportedStreamConfig};
use tokio::sync::mpsc;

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

type Queue = Arc<Mutex<VecDeque<f32>>>;

/// Both streams run until this is dropped.
pub struct Audio {
    queue: Queue,
    resampler: Resampler,
    _stop: std_mpsc::Sender<()>,
}

impl Audio {
    /// Opens the default devices; microphone chunks (16 kHz mono) go to `mic`.
    pub fn start(mic: mpsc::Sender<Vec<i16>>) -> Result<Self> {
        let queue = Queue::default();
        let (ready_tx, ready_rx) = std_mpsc::channel();
        let (stop_tx, stop_rx) = std_mpsc::channel::<()>();
        let playback = Arc::clone(&queue);
        // The streams live on their own thread, so nothing has to move them between threads.
        std::thread::spawn(move || match streams(mic, playback) {
            Ok((_input, _output, rate)) => {
                let _ = ready_tx.send(Ok(rate));
                // Returns once `Audio` drops the sender.
                let _ = stop_rx.recv();
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        });
        let rate = ready_rx.recv().context("audio thread stopped")??;
        Ok(Self {
            queue,
            resampler: Resampler::new(SPEECH_RATE, rate),
            _stop: stop_tx,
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

fn check(config: &SupportedStreamConfig) -> Result<()> {
    ensure!(
        config.sample_format() == SampleFormat::F32,
        "неподдерживаемый формат звука {}",
        config.sample_format()
    );
    Ok(())
}

fn streams(mic: mpsc::Sender<Vec<i16>>, queue: Queue) -> Result<(cpal::Stream, cpal::Stream, u32)> {
    let host = cpal::default_host();
    let input = host.default_input_device().context("микрофон не найден")?;
    let output = host
        .default_output_device()
        .context("нет устройства вывода звука")?;
    let in_config = input.default_input_config()?;
    let out_config = output.default_output_config()?;
    check(&in_config)?;
    check(&out_config)?;
    let in_channels = usize::from(in_config.channels());
    let out_channels = usize::from(out_config.channels());
    let out_rate = out_config.sample_rate();

    let mut resampler = Resampler::new(in_config.sample_rate(), MIC_RATE);
    let mut chunk = Vec::with_capacity(MIC_CHUNK);
    let capture = input.build_input_stream(
        in_config.into(),
        move |data: &[f32], _: &_| {
            for frame in data.chunks_exact(in_channels) {
                let mono = frame.iter().sum::<f32>() / in_channels as f32;
                resampler.push(mono, |v| chunk.push((v.clamp(-1.0, 1.0) * 32767.0) as i16));
            }
            if chunk.len() >= MIC_CHUNK {
                // A full channel means the network is behind; dropping beats blocking the audio thread.
                let _ = mic.try_send(std::mem::replace(&mut chunk, Vec::with_capacity(MIC_CHUNK)));
            }
        },
        |e| eprintln!("microphone: {e}"),
        None,
    )?;
    let playback = output.build_output_stream(
        out_config.into(),
        move |data: &mut [f32], _: &_| {
            let mut queue = queue.lock().unwrap_or_else(PoisonError::into_inner);
            for frame in data.chunks_mut(out_channels) {
                frame.fill(queue.pop_front().unwrap_or(0.0));
            }
        },
        |e| eprintln!("speaker: {e}"),
        None,
    )?;
    capture.play()?;
    playback.play()?;
    Ok((capture, playback, out_rate))
}
