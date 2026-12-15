//! Microphone capture (16 kHz mono i16 for Gemini) and speaker playback
//! (Gemini sends 24 kHz mono i16). Uses cpal, which talks to PipeWire on Fedora.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};
use tokio::sync::mpsc::UnboundedSender;

use crate::state::SharedRef;

pub const MIC_RATE: u32 = 16_000;
/// Send microphone audio in 100 ms chunks.
const MIC_CHUNK: usize = (MIC_RATE / 10) as usize;
/// After Gemini stops talking, keep the mic gated a little longer so the
/// tail of its voice (and room echo) isn't sent back to it.
const ECHO_TAIL: Duration = Duration::from_millis(450);

/// Simple streaming linear resampler with a box-filter for downsampling.
struct Resampler {
    step: f64,
    pos: f64,
    prev: f32,
    box_len: usize,
    box_hist: VecDeque<f32>,
    box_sum: f32,
}

impl Resampler {
    fn new(in_rate: u32, out_rate: u32) -> Self {
        let step = in_rate as f64 / out_rate as f64;
        Self {
            step,
            pos: 0.0,
            prev: 0.0,
            box_len: if step > 1.0 { step.round() as usize } else { 1 },
            box_hist: VecDeque::new(),
            box_sum: 0.0,
        }
    }

    fn lowpass(&mut self, x: f32) -> f32 {
        if self.box_len <= 1 {
            return x;
        }
        self.box_hist.push_back(x);
        self.box_sum += x;
        if self.box_hist.len() > self.box_len {
            self.box_sum -= self.box_hist.pop_front().unwrap();
        }
        self.box_sum / self.box_hist.len() as f32
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if input.is_empty() {
            return;
        }
        let filtered: Vec<f32> = input.iter().map(|&x| self.lowpass(x)).collect();
        let n = filtered.len();
        // Virtual signal: s[0] = prev, s[1..=n] = filtered.
        while self.pos < n as f64 {
            let i = self.pos.floor() as usize;
            let frac = (self.pos - i as f64) as f32;
            let a = if i == 0 { self.prev } else { filtered[i - 1] };
            let b = filtered[i];
            out.push(a + (b - a) * frac);
            self.pos += self.step;
        }
        self.pos -= n as f64;
        self.prev = filtered[n - 1];
    }
}

/// Audio queued for the speakers, at the output device's sample rate.
pub struct Player {
    buf: Mutex<VecDeque<f32>>,
    resampler: Mutex<Option<(u32, Resampler)>>,
    device_rate: u32,
    start: Instant,
    /// Milliseconds since `start` when audio was last played.
    last_played_ms: AtomicU64,
}

impl Player {
    fn new(device_rate: u32) -> Self {
        Self {
            buf: Mutex::new(VecDeque::new()),
            resampler: Mutex::new(None),
            device_rate,
            start: Instant::now(),
            last_played_ms: AtomicU64::new(0),
        }
    }

    /// Queue little-endian 16-bit mono PCM at `rate` Hz.
    pub fn push_pcm16(&self, bytes: &[u8], rate: u32) {
        let samples: Vec<f32> = bytes
            .as_chunks::<2>().0.iter()
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
            .collect();
        let mut out = Vec::with_capacity(samples.len() * self.device_rate as usize / rate as usize + 2);
        {
            let mut rs = self.resampler.lock().unwrap();
            if rs.as_ref().is_none_or(|(r, _)| *r != rate) {
                *rs = Some((rate, Resampler::new(rate, self.device_rate)));
            }
            rs.as_mut().unwrap().1.process(&samples, &mut out);
        }
        self.buf.lock().unwrap().extend(out);
        self.mark_played();
    }

    /// Drop everything queued (Gemini was interrupted).
    pub fn clear(&self) {
        self.buf.lock().unwrap().clear();
    }

    fn mark_played(&self) {
        self.last_played_ms
            .store(self.start.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    /// True while Gemini's voice is coming out of the speakers (plus a short tail).
    pub fn is_speaking(&self) -> bool {
        if !self.buf.lock().unwrap().is_empty() {
            return true;
        }
        let last = self.last_played_ms.load(Ordering::Relaxed);
        let now = self.start.elapsed().as_millis() as u64;
        now.saturating_sub(last) < ECHO_TAIL.as_millis() as u64
    }

    fn fill<T: SizedSample + FromSample<f32>>(&self, data: &mut [T], channels: usize) {
        let mut buf = self.buf.lock().unwrap();
        let had_audio = !buf.is_empty();
        for frame in data.chunks_mut(channels) {
            let s = buf.pop_front().unwrap_or(0.0);
            let v = T::from_sample(s);
            frame.iter_mut().for_each(|x| *x = v);
        }
        drop(buf);
        if had_audio {
            self.mark_played();
        }
    }
}

pub struct AudioHandles {
    pub player: Arc<Player>,
}

/// Starts microphone + speaker streams on a dedicated thread (cpal streams are
/// not `Send`). Microphone chunks (16 kHz i16 LE bytes) are sent on `mic_tx`.
pub fn start(shared: SharedRef, mic_tx: UnboundedSender<Vec<u8>>, half_duplex: bool) -> Result<AudioHandles> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<Arc<Player>>>();
    std::thread::Builder::new()
        .name("audio".into())
        .spawn(move || {
            let res = (|| -> Result<(cpal::Stream, cpal::Stream, Arc<Player>)> {
                let host = cpal::default_host();
                log::info!("audio host: {:?}", host.id());

                let out_dev = host
                    .default_output_device()
                    .ok_or_else(|| anyhow!("no speakers/output device found"))?;
                let out_cfg = out_dev.default_output_config().context("speaker config")?;
                log::info!("output: {:?}", out_cfg);
                let player = Arc::new(Player::new(out_cfg.sample_rate()));
                let out_stream = build_output(&out_dev, out_cfg.sample_format(), out_cfg.config(), player.clone())?;

                let in_dev = host
                    .default_input_device()
                    .ok_or_else(|| anyhow!("no microphone found"))?;
                let in_cfg = in_dev.default_input_config().context("microphone config")?;
                log::info!("input: {:?}", in_cfg);
                let mic = MicState {
                    shared: shared.clone(),
                    player: player.clone(),
                    tx: mic_tx,
                    resampler: Resampler::new(in_cfg.sample_rate(), MIC_RATE),
                    channels: in_cfg.channels() as usize,
                    pending: Vec::with_capacity(MIC_CHUNK * 2),
                    half_duplex,
                };
                let in_stream = build_input(&in_dev, in_cfg.sample_format(), in_cfg.config(), mic)?;

                out_stream.play().context("starting speakers")?;
                in_stream.play().context("starting microphone")?;
                Ok((in_stream, out_stream, player))
            })();

            match res {
                Ok((_in, _out, player)) => {
                    let _ = ready_tx.send(Ok(player));
                    while !shared.hung_up() {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        })?;

    let player = ready_rx
        .recv_timeout(Duration::from_secs(15))
        .map_err(|_| anyhow!("audio devices did not start in time"))??;
    Ok(AudioHandles { player })
}

/// Names of the default microphone and speakers (or why they're missing).
pub fn check_devices() -> (std::result::Result<String, String>, std::result::Result<String, String>) {
    let host = cpal::default_host();
    let describe = |d: Option<cpal::Device>, what: &str| match d {
        Some(d) => Ok(d
            .description()
            .map(|x| x.name().to_string())
            .unwrap_or_else(|_| "found".into())),
        None => Err(format!("no {what} found")),
    };
    (
        describe(host.default_input_device(), "microphone"),
        describe(host.default_output_device(), "speakers"),
    )
}

struct MicState {
    shared: SharedRef,
    player: Arc<Player>,
    tx: UnboundedSender<Vec<u8>>,
    resampler: Resampler,
    channels: usize,
    pending: Vec<f32>,
    half_duplex: bool,
}

impl MicState {
    fn on_input<T: SizedSample>(&mut self, data: &[T])
    where
        f32: FromSample<T>,
    {
        let mono: Vec<f32> = data
            .chunks(self.channels.max(1))
            .map(|f| f.iter().map(|s| s.to_sample::<f32>()).sum::<f32>() / f.len() as f32)
            .collect();
        self.resampler.process(&mono, &mut self.pending);

        while self.pending.len() >= MIC_CHUNK {
            let chunk: Vec<f32> = self.pending.drain(..MIC_CHUNK).collect();
            // Muted, or Gemini is talking through the speakers: send silence so
            // the session stays alive but Gemini doesn't hear itself.
            let silent = self.shared.is_muted() || (self.half_duplex && self.player.is_speaking());
            let mut bytes = Vec::with_capacity(MIC_CHUNK * 2);
            for s in chunk {
                let v = if silent { 0 } else { (s.clamp(-1.0, 1.0) * 32767.0) as i16 };
                bytes.extend_from_slice(&v.to_le_bytes());
            }
            let _ = self.tx.send(bytes);
        }
    }
}

fn err_fn(e: cpal::Error) {
    log::warn!("audio stream error: {e}");
}

fn build_input(dev: &cpal::Device, fmt: SampleFormat, cfg: StreamConfig, mut mic: MicState) -> Result<cpal::Stream> {
    macro_rules! build {
        ($t:ty) => {
            dev.build_input_stream::<$t, _, _>(cfg, move |d: &[$t], _| mic.on_input(d), err_fn, None)
        };
    }
    let s = match fmt {
        SampleFormat::F32 => build!(f32),
        SampleFormat::I16 => build!(i16),
        SampleFormat::I32 => build!(i32),
        SampleFormat::U16 => build!(u16),
        SampleFormat::F64 => build!(f64),
        SampleFormat::U8 => build!(u8),
        SampleFormat::I8 => build!(i8),
        other => return Err(anyhow!("unsupported microphone sample format {other:?}")),
    };
    s.context("opening microphone")
}

fn build_output(dev: &cpal::Device, fmt: SampleFormat, cfg: StreamConfig, player: Arc<Player>) -> Result<cpal::Stream> {
    let ch = cfg.channels as usize;
    macro_rules! build {
        ($t:ty) => {{
            let p = player.clone();
            dev.build_output_stream::<$t, _, _>(cfg, move |d: &mut [$t], _| p.fill(d, ch), err_fn, None)
        }};
    }
    let s = match fmt {
        SampleFormat::F32 => build!(f32),
        SampleFormat::I16 => build!(i16),
        SampleFormat::I32 => build!(i32),
        SampleFormat::U16 => build!(u16),
        SampleFormat::F64 => build!(f64),
        SampleFormat::U8 => build!(u8),
        SampleFormat::I8 => build!(i8),
        other => return Err(anyhow!("unsupported speaker sample format {other:?}")),
    };
    s.context("opening speakers")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_ratio() {
        let mut r = Resampler::new(48_000, 16_000);
        let mut out = Vec::new();
        for _ in 0..10 {
            r.process(&vec![0.5; 4800], &mut out);
        }
        assert!((out.len() as i64 - 16_000).abs() <= 2, "got {}", out.len());
        assert!((out[out.len() / 2] - 0.5).abs() < 1e-4);

        let mut r = Resampler::new(24_000, 48_000);
        let mut out = Vec::new();
        r.process(&vec![0.25; 2400], &mut out);
        assert!((out.len() as i64 - 4800).abs() <= 2, "got {}", out.len());
    }
}
