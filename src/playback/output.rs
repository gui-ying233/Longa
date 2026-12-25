use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{
            AtomicBool, AtomicU8, AtomicU32, AtomicU64,
            Ordering::{AcqRel, Acquire, Relaxed},
        },
    },
    time::{Duration, Instant},
};

use anyhow::{Result, bail, ensure};
use cpal::{
    FromSample, SampleFormat, SizedSample,
    traits::{DeviceTrait, StreamTrait},
};
use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer, Observer, Producer, Split},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::model::Preview;

use super::{audio::output_failure, resample::Frame};

const QUEUED: u8 = 0;
const STARTED: u8 = 1;
const CANCELLED: u8 = 2;
const IMMEDIATE: u32 = 1 << 31;

pub(super) struct OutputControl {
    pub cancel: CancellationToken,
    pub paused: AtomicBool,
    stopped: AtomicBool,
    volume: AtomicU32,
    failure: OnceLock<cpal::Error>,
    failed: Notify,
}

impl OutputControl {
    pub fn new(volume: f32) -> Self {
        Self {
            cancel: CancellationToken::new(),
            paused: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            volume: AtomicU32::new(volume.abs().to_bits()),
            failure: OnceLock::new(),
            failed: Notify::new(),
        }
    }

    pub fn volume(&self, volume: f32, immediate: bool) {
        let flag = if immediate { IMMEDIATE } else { 0 };
        self.volume.store(volume.abs().to_bits() | flag, Relaxed);
    }

    pub fn stop(&self) {
        self.stopped.store(true, Relaxed);
        self.cancel.cancel();
    }

    pub async fn failure(&self) -> anyhow::Error {
        self.failed.notified().await;
        output_failure(self.failure.get().expect("audio output failure").clone())
    }
}

pub(super) struct Segment {
    pub cancel: CancellationToken,
    pub activated: Notify,
    pub primed: Notify,
    selected: AtomicBool,
    pub buffering: AtomicBool,
    pub frames: AtomicU64,
    pub rate: AtomicU32,
    pub start: OnceLock<(u64, Option<Preview>)>,
    pub downloaded: OnceLock<Arc<OnceLock<bool>>>,
    pub drained: OnceLock<Instant>,
    phase: AtomicU8,
    eof: OnceLock<bool>,
    result: Mutex<Option<Result<()>>>,
}

impl Segment {
    pub fn new(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            activated: Notify::new(),
            primed: Notify::new(),
            selected: AtomicBool::new(false),
            buffering: AtomicBool::new(true),
            frames: AtomicU64::new(0),
            rate: AtomicU32::new(0),
            start: OnceLock::new(),
            downloaded: OnceLock::new(),
            drained: OnceLock::new(),
            phase: AtomicU8::new(QUEUED),
            eof: OnceLock::new(),
            result: Mutex::new(None),
        }
    }

    pub fn started(&self) -> bool {
        self.phase.load(Acquire) == STARTED
    }

    pub fn activate(&self) {
        self.selected.store(true, Relaxed);
        self.activated.notify_one();
    }

    pub fn is_selected(&self) -> bool {
        self.selected.load(Relaxed) || self.started()
    }

    pub fn cancel_pending(&self) -> bool {
        if self
            .phase
            .compare_exchange(QUEUED, CANCELLED, AcqRel, Acquire)
            .is_err()
        {
            return self.phase.load(Acquire) == CANCELLED;
        }
        self.cancel.cancel();
        true
    }

    pub fn stop(&self) {
        self.phase.store(CANCELLED, Relaxed);
        self.cancel.cancel();
    }

    fn start_output(&self) -> bool {
        self.started()
            || self
                .phase
                .compare_exchange(QUEUED, STARTED, AcqRel, Acquire)
                .is_ok()
    }

    pub fn finish(&self, result: Result<()>) {
        let success = result.is_ok();
        *self.result.lock().unwrap() = Some(result);
        let _ = self.eof.set(success);
        // EOF lets even a short final buffer play below the usual prefill threshold.
        if self.buffering.load(Relaxed) {
            self.primed.notify_one();
        }
    }

    pub fn take_result(&self) -> Option<Result<()>> {
        self.drained.get().filter(|&&at| at <= Instant::now())?;
        self.result.lock().unwrap().take()
    }
}

pub(super) struct Output {
    pub rate: u32,
    _stream: cpal::Stream,
    queue: HeapProd<Pcm>,
    retired: HeapCons<Pcm>,
}

struct Pcm {
    clock: Arc<Segment>,
    samples: HeapCons<Frame>,
    last_output: Option<Instant>,
}

impl Output {
    pub fn open(device: &cpal::Device, control: Arc<OutputControl>) -> Result<Self> {
        let config = device.default_output_config().map_err(output_failure)?;
        let rate = config.sample_rate();
        ensure!(
            rate > 0 && config.channels() > 0,
            "音频设备给出的输出格式无效"
        );
        let (queue, waiting) = HeapRb::new(4).split();
        let (retire, retired) = HeapRb::new(8).split();
        let mixer = Mixer {
            control,
            current: None,
            waiting,
            retire,
            rate,
        };
        macro_rules! with_sample {
            ($sample:ty) => {
                mixer.open::<$sample>(device, config.config())
            };
        }
        let stream = match config.sample_format() {
            SampleFormat::F32 => with_sample!(f32),
            SampleFormat::F64 => with_sample!(f64),
            SampleFormat::I8 => with_sample!(i8),
            SampleFormat::I16 => with_sample!(i16),
            SampleFormat::I24 => with_sample!(cpal::I24),
            SampleFormat::I32 => with_sample!(i32),
            SampleFormat::I64 => with_sample!(i64),
            SampleFormat::U8 => with_sample!(u8),
            SampleFormat::U16 => with_sample!(u16),
            SampleFormat::U24 => with_sample!(cpal::U24),
            SampleFormat::U32 => with_sample!(u32),
            SampleFormat::U64 => with_sample!(u64),
            _ => bail!("音频设备的采样格式不受支持"),
        }
        .map_err(output_failure)?;
        stream.play().map_err(output_failure)?;
        Ok(Self {
            rate,
            _stream: stream,
            queue,
            retired,
        })
    }

    pub fn queue(&mut self, clock: Arc<Segment>) -> Option<HeapProd<Frame>> {
        while self.retired.try_pop().is_some() {}
        if self.queue.is_full() {
            return None;
        }
        let (producer, samples) = HeapRb::new((self.rate as usize / 4).max(1024)).split();
        clock.rate.store(self.rate, Relaxed);
        self.queue
            .try_push(Pcm {
                clock,
                samples,
                last_output: None,
            })
            .ok()?;
        Some(producer)
    }
}

struct Mixer {
    control: Arc<OutputControl>,
    current: Option<Pcm>,
    waiting: HeapCons<Pcm>,
    retire: HeapProd<Pcm>,
    rate: u32,
}

impl Mixer {
    fn open<T: SizedSample + FromSample<f32>>(
        mut self,
        device: &cpal::Device,
        config: cpal::StreamConfig,
    ) -> Result<cpal::Stream, cpal::Error> {
        let channels = usize::from(config.channels);
        let control = self.control.clone();
        let mut gain = Gain::new(control.volume.load(Relaxed), self.rate);
        device.build_output_stream(
            config,
            move |output: &mut [T], info| {
                let time = info.timestamp();
                let latency = time.playback.duration_since(time.callback);
                self.render(output, Instant::now() + latency, channels, &mut gain);
            },
            move |error| {
                if !matches!(
                    error.kind(),
                    cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied
                ) && control.failure.set(error).is_ok()
                {
                    control.failed.notify_one();
                }
            },
            None,
        )
    }

    fn render<T: SizedSample + FromSample<f32>>(
        &mut self,
        output: &mut [T],
        playback: Instant,
        channels: usize,
        gain: &mut Gain,
    ) {
        output.fill(T::from_sample(0.0));
        gain.update(self.control.volume.load(Relaxed));
        if self.control.paused.load(Relaxed)
            || self.control.stopped.load(Relaxed)
            || self.control.failure.get().is_some()
        {
            return;
        }
        let mut offset = 0;
        let total = output.len() / channels;
        let mut frames = [[0.0; 2]; 128];
        while offset < total {
            if self.current.is_none() {
                self.current = self.waiting.try_pop();
            }
            let Some(pcm) = self.current.as_mut() else {
                break;
            };
            if pcm.clock.phase.load(Acquire) == CANCELLED {
                if !self.retire_current() {
                    break;
                }
                continue;
            }
            if let Some(&success) = pcm.clock.eof.get()
                && pcm.samples.is_empty()
            {
                let _ = pcm.clock.drained.set(pcm.last_output.unwrap_or(playback));
                if !success || !self.retire_current() {
                    break;
                }
                continue;
            }
            let available = pcm.samples.occupied_len();
            if pcm.clock.buffering.load(Relaxed)
                && (available == 0
                    || available < prefill_frames(self.rate) && pcm.clock.eof.get().is_none())
            {
                break;
            }
            if !pcm.clock.start_output() {
                if !self.retire_current() {
                    break;
                }
                continue;
            }
            let needed = (total - offset).min(frames.len());
            let read = pcm.samples.pop_slice(&mut frames[..needed]);
            pcm.clock.buffering.store(read == 0, Relaxed);
            if read == 0 {
                break;
            }
            for (frame, &[left, right]) in output[offset * channels..(offset + read) * channels]
                .chunks_exact_mut(channels)
                .zip(&frames[..read])
            {
                let gain = gain.next();
                if channels == 1 {
                    frame[0] = convert((left + right) * 0.5, gain);
                } else {
                    frame[0] = convert(left, gain);
                    frame[1] = convert(right, gain);
                }
            }
            offset += read;
            pcm.clock.frames.fetch_add(read as u64, Relaxed);
            pcm.last_output =
                Some(playback + Duration::from_secs_f64(offset as f64 / f64::from(self.rate)));
        }
    }

    fn retire_current(&mut self) -> bool {
        if self.retire.is_full() {
            return false;
        }
        if let Some(pcm) = self.current.take()
            && let Err(pcm) = self.retire.try_push(pcm)
        {
            self.current = Some(pcm);
            return false;
        }
        true
    }
}

pub(super) fn prefill_frames(rate: u32) -> usize {
    let millis = if rate > 96_000 { 80 } else { 40 };
    (rate as usize * millis / 1_000).max(1)
}

fn convert<T: SizedSample + FromSample<f32>>(sample: f32, gain: f32) -> T {
    let ceiling = if T::FORMAT.is_float() {
        1.0
    } else {
        f32::from_bits(1.0f32.to_bits() - 1)
    };
    T::from_sample((sample * gain).clamp(-1.0, ceiling))
}

struct Gain {
    command: u32,
    value: f32,
    target: f32,
    step: f32,
    left: u32,
    frames: u32,
}

impl Gain {
    fn new(command: u32, rate: u32) -> Self {
        let value = f32::from_bits(command & !IMMEDIATE);
        Self {
            command,
            value,
            target: value,
            step: 0.0,
            left: 0,
            frames: (rate * 12 / 1000).max(1),
        }
    }

    fn update(&mut self, command: u32) {
        if command == self.command {
            return;
        }
        self.command = command;
        self.target = f32::from_bits(command & !IMMEDIATE);
        if command & IMMEDIATE != 0 || self.value == self.target {
            self.value = self.target;
            self.left = 0;
        } else {
            self.left = self.frames;
            self.step = (self.target - self.value) / self.frames as f32;
        }
    }

    fn next(&mut self) -> f32 {
        if self.left > 0 {
            self.left -= 1;
            self.value = if self.left == 0 {
                self.target
            } else {
                self.value + self.step
            };
        }
        self.value
    }
}
