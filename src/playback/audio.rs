use std::{
    io::{self, SeekFrom},
    path::PathBuf,
    sync::{Arc, OnceLock, atomic::Ordering::Relaxed},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use cpal::traits::{DeviceTrait, HostTrait};
use ringbuf::{HeapProd, traits::Producer};
use symphonia::core::{
    audio::{Channels, Position as ChannelPosition},
    errors::Error as DecodeFailure,
    formats::{FormatOptions, SeekMode, SeekTo, TrackType, probe::Hint},
    io::{MediaSource, MediaSourceStream},
    units::Time,
};
use tokio::sync::mpsc;
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use crate::{
    library::netease::Netease,
    model::{Media, OutputDevice, Preview, Quality},
    network::{Interrupted, MediaDemand, Priority},
};

use super::cache::{AudioCache, AudioSource};
use super::output::{Output, OutputControl, Segment, prefill_frames};
use super::resample::{Frame, StereoResampler};

use super::stream::{self, MediaRequest};

pub enum Event {
    TrackDrained(u64),
    SourceReady(u64),
    OutputFailed(u64, anyhow::Error),
}

#[derive(Debug)]
pub struct RestartOutput(&'static str);

impl std::fmt::Display for RestartOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for RestartOutput {}

#[derive(Debug)]
pub struct PreviewSkipped;

impl std::fmt::Display for PreviewSkipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("这首歌仅提供试听")
    }
}

impl std::error::Error for PreviewSkipped {}

pub struct Active {
    id: u64,
    control: Arc<OutputControl>,
    segment: Arc<Segment>,
    frame_check_until: Option<Instant>,
    queue: mpsc::Sender<DecodeJob>,
}

struct DecodeJob {
    segment: Arc<Segment>,
    input: JobInput,
}

enum JobInput {
    Initial {
        start_ms: u64,
        demand: MediaDemand,
        task: AbortOnDropHandle<Result<Prepared>>,
    },
    Staged(PlaybackRequest),
}

#[derive(Clone)]
struct AudioSourceContext {
    client: Netease,
    directory: PathBuf,
    cache: AudioCache,
    events: mpsc::Sender<Event>,
}

struct Prepared {
    input: Box<dyn MediaSource>,
    stop_download: Option<CancellationToken>,
    extension: Option<String>,
    preview: Option<Preview>,
    downloaded: Arc<OnceLock<bool>>,
}

struct DecodeWindow {
    start_ms: u64,
    remaining_ms: Option<u64>,
    seek_mode: SeekMode,
}

pub struct Position {
    pub position_ms: u64,
    pub elapsed_ms: u64,
    pub preview: Option<Preview>,
}

pub struct PlaybackRequest {
    pub track: Media,
    pub start_ms: u64,
    pub quality: Quality,
    pub skip_preview: bool,
}

pub(super) struct OutputRequest {
    pub id: u64,
    pub volume: f32,
    pub device: Option<String>,
}

pub fn output_devices() -> Result<Vec<OutputDevice>> {
    let mut devices: Vec<_> = cpal::default_host()
        .output_devices()?
        .filter_map(|device| {
            Some(OutputDevice {
                id: device.id().ok()?.to_string(),
                name: device.description().ok()?.name().to_owned(),
            })
        })
        .collect();
    devices.sort_by(|left, right| left.name.cmp(&right.name).then(left.id.cmp(&right.id)));
    devices.dedup_by(|left, right| left.id == right.id);
    Ok(devices)
}

fn choose_output(selected: Option<&str>) -> Result<cpal::Device> {
    let host = cpal::default_host();
    // Bind the stream to a concrete endpoint so a disconnect cannot move its audio.
    let id = match selected {
        Some(id) => id.to_owned(),
        None => host
            .default_output_device()
            .context("没有可用的输出设备")?
            .id()
            .map_err(output_failure)?
            .to_string(),
    };
    host.output_devices()
        .map_err(output_failure)?
        .find(|device| {
            device
                .id()
                .is_ok_and(|candidate| candidate.to_string() == id)
        })
        .context("输出设备已断开")
}

impl Active {
    pub(super) fn start(
        output: OutputRequest,
        request: PlaybackRequest,
        client: Netease,
        directory: PathBuf,
        cache: AudioCache,
        events: mpsc::Sender<Event>,
    ) -> Self {
        let control = Arc::new(OutputControl::new(output.volume));
        let segment = Arc::new(Segment::new(control.cancel.child_token()));
        let (queue, jobs) = mpsc::channel(4);
        segment.activate();
        let context = AudioSourceContext {
            client,
            directory,
            cache,
            events,
        };
        // The first source needs no device format. Only PCM production must wait for it.
        let first = DecodeJob {
            segment: segment.clone(),
            input: JobInput::Initial {
                start_ms: request.start_ms,
                demand: context.client.transport.media_starting(),
                task: AbortOnDropHandle::new(tokio::spawn(prepare(
                    context.clone(),
                    request,
                    segment.clone(),
                    Priority::Playback,
                ))),
            },
        };
        let id = output.id;
        tokio::spawn(run_output(
            id,
            control.clone(),
            output.device,
            first,
            jobs,
            context,
        ));
        Self {
            id,
            control,
            segment,
            frame_check_until: None,
            queue,
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn stage(&self, request: PlaybackRequest) -> Option<Arc<Segment>> {
        let segment = Arc::new(Segment::new(self.control.cancel.child_token()));
        self.queue
            .try_send(DecodeJob {
                segment: segment.clone(),
                input: JobInput::Staged(request),
            })
            .ok()?;
        Some(segment)
    }

    pub(super) fn adopt(&mut self, segment: Arc<Segment>) {
        self.segment.stop();
        segment.activate();
        self.segment = segment;
        self.frame_check_until = None;
    }

    pub fn result(&self) -> Option<Result<()>> {
        self.segment.take_result()
    }

    pub fn position(&self) -> Option<Position> {
        let &(start_ms, preview) = self.segment.start.get()?;
        let frames = self.segment.frames.load(Relaxed);
        let rate = u64::from(self.segment.rate.load(Relaxed)).max(1);
        let elapsed_ms = frames.saturating_mul(1_000) / rate;
        Some(Position {
            position_ms: start_ms.saturating_add(elapsed_ms),
            elapsed_ms,
            preview,
        })
    }

    pub fn buffering(&self) -> bool {
        self.segment.buffering.load(Relaxed) || self.segment.frames.load(Relaxed) == 0
    }

    pub(super) async fn wait_for_playback(&mut self) {
        // The decoder wakes us, not the real-time callback. Keep the deadline across
        // select! interruptions and fall back to the normal tick on a stalled device.
        while self.buffering() {
            if self
                .frame_check_until
                .is_some_and(|until| Instant::now() < until)
            {
                tokio::time::sleep(Duration::from_millis(8)).await;
            } else {
                self.segment.primed.notified().await;
                self.frame_check_until = Some(Instant::now() + Duration::from_millis(120));
            }
        }
        self.frame_check_until = None;
    }

    pub fn downloaded(&self) -> bool {
        self.segment.downloaded.get().and_then(|value| value.get()) == Some(&true)
    }

    pub fn pause(&mut self, paused: bool) {
        self.control.paused.store(paused, Relaxed);
        // A pause can interrupt the check after its notification was consumed.
        if paused && self.frame_check_until.take().is_some() && self.buffering() {
            self.segment.primed.notify_one();
        }
    }

    pub fn volume(&self, value: f32, immediate: bool) {
        self.control.volume(value, immediate);
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.control.stop();
    }
}

impl JobInput {
    async fn resolve(
        self,
        source: &AudioSourceContext,
        segment: &Arc<Segment>,
    ) -> Result<(u64, Option<MediaDemand>, Prepared)> {
        match self {
            Self::Initial {
                start_ms,
                demand,
                task,
            } => {
                let prepared = task
                    .await
                    .map_err(|_| RestartOutput("音源准备任务已停止"))??;
                Ok((start_ms, Some(demand), prepared))
            }
            Self::Staged(request) => {
                let start_ms = request.start_ms;
                let (priority, demand) = if segment.is_selected() {
                    (
                        Priority::Playback,
                        Some(source.client.transport.media_starting()),
                    )
                } else {
                    (Priority::Upcoming, None)
                };
                let prepared = prepare(source.clone(), request, segment.clone(), priority).await?;
                Ok((start_ms, demand, prepared))
            }
        }
    }
}

async fn prepare(
    source: AudioSourceContext,
    request: PlaybackRequest,
    segment: Arc<Segment>,
    priority: Priority,
) -> Result<Prepared> {
    let AudioSourceContext {
        mut client,
        directory,
        cache,
        ..
    } = source;
    client.transport = client.transport.prioritized(priority);
    let key = format!("{}-{}", request.track.id, request.quality.level());
    let generation = cache.generation();
    if let Some(source) = cache.authorized(&key)
        && let Some(file) = cache.open(&key, &source).await
        && generation == cache.generation()
    {
        if request.skip_preview && source.preview.is_some() {
            return Err(PreviewSkipped.into());
        }
        return Ok(cached_audio(file, source));
    }
    let location = client.media_url(&request.track, request.quality).await?;
    let metadata = AudioSource {
        path: location.url.path().to_owned(),
        extension: location.extension,
        preview: location.preview,
        length: location.length,
    };
    cache.authorize(&key, generation, &metadata);
    if request.skip_preview && metadata.preview.is_some() {
        return Err(PreviewSkipped.into());
    }
    if let Some(file) = cache.open(&key, &metadata).await
        && generation == cache.generation()
    {
        return Ok(cached_audio(file, metadata));
    }
    let downloaded = Arc::new(OnceLock::new());
    let (input, stop_download) = stream::open(
        MediaRequest {
            url: location.url,
            transport: location.transport,
            downloaded: downloaded.clone(),
            cache,
            key,
            source: metadata.clone(),
            segment,
        },
        directory,
    )
    .await?;
    Ok(Prepared {
        stop_download: Some(stop_download),
        input: Box::new(input),
        extension: metadata.extension,
        preview: metadata.preview,
        downloaded,
    })
}

fn cached_audio(file: std::fs::File, source: AudioSource) -> Prepared {
    Prepared {
        input: Box::new(file),
        stop_download: None,
        extension: source.extension,
        preview: source.preview,
        downloaded: Arc::new(OnceLock::from(true)),
    }
}

async fn run_output(
    id: u64,
    control: Arc<OutputControl>,
    device: Option<String>,
    first: DecodeJob,
    mut jobs: mpsc::Receiver<DecodeJob>,
    source: AudioSourceContext,
) {
    if control.cancel.is_cancelled() {
        return;
    }
    let mut open = tokio::task::spawn_blocking({
        let control = control.clone();
        move || Output::open(&choose_output(device.as_deref())?, control)
    });
    let opened = tokio::select! {
        biased;
        _ = control.cancel.cancelled() => {
            // Release the download and foreground demand even if the driver is still opening.
            drop(first);
            open.abort();
            if let Ok(Ok(output)) = open.await {
                tokio::task::spawn_blocking(move || drop(output)).await.ok();
            }
            return;
        }
        result = &mut open => result,
    };
    let result = match opened.unwrap_or_else(|_| Err(RestartOutput("音频线程已停止").into()))
    {
        Ok(mut output) => {
            let result = run_jobs(id, &control, &mut output, first, &mut jobs, &source).await;
            tokio::task::spawn_blocking(move || drop(output)).await.ok();
            result
        }
        Err(error) => {
            drop(first);
            Err(error)
        }
    };
    if let Err(error) = result
        && !control.cancel.is_cancelled()
    {
        let _ = source.events.send(Event::OutputFailed(id, error)).await;
    }
}

async fn run_jobs(
    id: u64,
    control: &OutputControl,
    output: &mut Output,
    first: DecodeJob,
    jobs: &mut mpsc::Receiver<DecodeJob>,
    source: &AudioSourceContext,
) -> Result<()> {
    let mut job = first;
    loop {
        if !job.segment.cancel.is_cancelled() {
            let producer = loop {
                if let Some(producer) = output.queue(job.segment.clone()) {
                    break Some(producer);
                }
                tokio::select! {
                    biased;
                    _ = control.cancel.cancelled() => return Ok(()),
                    error = control.failure() => return Err(error),
                    _ = job.segment.cancel.cancelled() => break None,
                    _ = tokio::time::sleep(Duration::from_millis(12)) => {}
                }
            };
            if let Some(producer) = producer {
                tokio::spawn(render_job(id, job, producer, output.rate, source.clone()));
            }
        }
        job = tokio::select! {
            biased;
            _ = control.cancel.cancelled() => return Ok(()),
            error = control.failure() => return Err(error),
            next = jobs.recv() => {
                let Some(next) = next else { return Ok(()); };
                next
            }
        };
    }
}

async fn render_job(
    id: u64,
    job: DecodeJob,
    producer: HeapProd<Frame>,
    rate: u32,
    source: AudioSourceContext,
) {
    let DecodeJob { segment, input } = job;
    segment.finish(render(id, &segment, input, &source, producer, rate).await);
    tokio::select! {
        biased;
        _ = segment.cancel.cancelled() => return,
        _ = segment.activated.notified() => {}
    }
    loop {
        let delay = segment
            .drained
            .get()
            .map(|when| when.saturating_duration_since(Instant::now()));
        if delay == Some(Duration::ZERO) {
            break;
        }
        tokio::select! {
            biased;
            _ = segment.cancel.cancelled() => return,
            _ = tokio::time::sleep(delay.unwrap_or(Duration::from_millis(12))) => {}
        }
    }
    let _ = source.events.send(Event::TrackDrained(id)).await;
}

async fn render(
    id: u64,
    signal: &Arc<Segment>,
    input: JobInput,
    source: &AudioSourceContext,
    producer: HeapProd<Frame>,
    rate: u32,
) -> Result<()> {
    let (start_ms, demand, prepared) = tokio::select! {
        biased;
        _ = signal.cancel.cancelled() => return Ok(()),
        result = input.resolve(source, signal) => result?,
    };
    let Prepared {
        mut input,
        stop_download,
        extension,
        preview,
        downloaded,
    } = prepared;
    let cached = downloaded.get() == Some(&true);
    let _ = signal.downloaded.set(downloaded);
    if cached {
        let _ = source.events.try_send(Event::SourceReady(id));
    }
    let (position_ms, offset_ms, remaining_ms) = match preview {
        Some(clip) => {
            let position = if (clip.start_ms..clip.end_ms).contains(&start_ms) {
                start_ms
            } else {
                clip.start_ms
            };
            (
                position,
                position - clip.start_ms,
                Some(clip.end_ms - position),
            )
        }
        None => (start_ms, start_ms, None),
    };
    let _ = signal.start.set((position_ms, preview));
    let streaming = stop_download.is_some();
    let mut worker = tokio::task::spawn_blocking({
        let signal = signal.clone();
        move || {
            let seek_mode = if streaming
                && offset_ms > 0
                && extension.as_deref() == Some("mp3")
                && mp3_has_constant_bitrate(input.as_mut())
                    .map_err(|error| decoder_failure(error.into(), "无法读取 MP3 信息"))?
            {
                SeekMode::Coarse
            } else {
                SeekMode::Accurate
            };
            decode(
                input,
                extension.as_deref(),
                DecodeWindow {
                    start_ms: offset_ms,
                    remaining_ms,
                    seek_mode,
                },
                rate,
                producer,
                &signal,
                demand,
            )
        }
    });
    tokio::select! {
        _ = signal.cancel.cancelled() => {
            if let Some(stop_download) = stop_download {
                stop_download.cancel();
            }
            let _ = worker.await;
            Ok(())
        }
        result = &mut worker => result.map_err(|_| RestartOutput("音频线程已停止"))?,
    }
}

fn decode(
    input: Box<dyn MediaSource>,
    extension: Option<&str>,
    window: DecodeWindow,
    rate: u32,
    mut producer: HeapProd<Frame>,
    signal: &Segment,
    mut demand: Option<MediaDemand>,
) -> Result<()> {
    let DecodeWindow {
        start_ms,
        remaining_ms,
        seek_mode,
    } = window;
    let input = MediaSourceStream::new(input, Default::default());
    let mut hint = Hint::new();
    if let Some(extension) = extension {
        hint.with_extension(extension);
    }
    let mut format = symphonia::default::get_probe()
        .probe(&hint, input, FormatOptions::default(), Default::default())
        .map_err(|error| decoder_failure(error, "无法识别音频格式"))?;
    let track = format
        .default_track(TrackType::Audio)
        .context("音源中没有音轨")?;
    let track_id = track.id;
    let time_base = track.time_base;
    let parameters = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .context("音频编码信息缺失")?;
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(parameters, &Default::default())
        .context("音频编码不受支持")?;
    let mut skip = None;
    if start_ms > 0 {
        let seek = format
            .seek(
                seek_mode,
                SeekTo::Time {
                    time: Time::from_millis_u64(start_ms),
                    track_id: Some(track_id),
                },
            )
            .map_err(|error| decoder_failure(error, "无法跳转到所选进度"))?;
        skip = Some((seek.required_ts, time_base));
        decoder.reset();
    }

    let mut remaining =
        remaining_ms.map_or(u64::MAX, |ms| ms.saturating_mul(u64::from(rate)) / 1_000);
    let prefill = prefill_frames(rate) as u64;
    let mut produced = 0u64;
    let mut primed_at = None;
    let mut emit = |frames: &[Frame]| {
        let count = (frames.len() as u64).min(remaining) as usize;
        let mut frames = &frames[..count];
        let mut delay = 8;
        while !frames.is_empty() && !signal.cancel.is_cancelled() {
            // Sample before pushing: the callback can consume the new frames immediately.
            let waiting_at = signal
                .buffering
                .load(Relaxed)
                .then(|| signal.frames.load(Relaxed));
            let written = producer.push_slice(frames);
            produced += written as u64;
            if let Some(consumed) = waiting_at
                && primed_at != Some(consumed)
                && produced >= consumed + prefill
            {
                demand = None;
                primed_at = Some(consumed);
                signal.primed.notify_one();
            }
            frames = &frames[written..];
            if !frames.is_empty() {
                std::thread::sleep(Duration::from_millis(if signal.started() {
                    delay
                } else {
                    50
                }));
                delay = if written > 0 { 8 } else { (delay * 2).min(48) };
            }
        }
        remaining -= count as u64;
        remaining > 0 && !signal.cancel.is_cancelled()
    };
    let mut samples: Vec<f32> = Vec::new();
    let mut stereo = Vec::new();
    let mut input_rate = 0;
    let mut resampler: Option<StereoResampler> = None;
    let mut layout = Channels::None;
    let mut weights = Vec::new();
    'packets: while !signal.cancel.is_cancelled() {
        let Some(packet) = format
            .next_packet()
            .map_err(|error| decoder_failure(error, "读取音频失败"))?
        else {
            break;
        };
        if packet.track_id != track_id {
            continue;
        }
        let buffer = match decoder.decode(&packet) {
            Ok(buffer) => buffer,
            Err(DecodeFailure::DecodeError(_)) => continue,
            Err(error) => return Err(decoder_failure(error, "音频解码失败")),
        };
        let spec = buffer.spec();
        let channels = spec.channels().count();
        if channels == 0 || spec.rate() == 0 {
            continue;
        }
        if input_rate != spec.rate() {
            if let Some(old) = &mut resampler {
                while let Some(frames) = old.tail()? {
                    if !emit(frames) {
                        break 'packets;
                    }
                }
            }
            input_rate = spec.rate();
            resampler = (input_rate != rate)
                .then(|| StereoResampler::new(input_rate, rate))
                .transpose()?;
        }
        if &layout != spec.channels() {
            layout = spec.channels().clone();
            weights = stereo_weights(&layout);
        }
        samples.clear();
        buffer.copy_to_vec_interleaved(&mut samples);
        let frames = samples.len() / channels;
        let discard = match skip {
            Some((required, Some(base))) if required > packet.pts => {
                let units = required.get().saturating_sub(packet.pts.get());
                let seconds =
                    units as f64 * f64::from(base.numer.get()) / f64::from(base.denom.get());
                (seconds * f64::from(spec.rate())).round() as usize
            }
            _ => 0,
        };
        if discard >= frames {
            continue;
        }
        skip = None;
        stereo.clear();
        stereo.extend(samples.chunks_exact(channels).skip(discard).map(|sample| {
            let frame = if weights.is_empty() {
                [sample[0], *sample.get(1).unwrap_or(&sample[0])]
            } else {
                sample
                    .iter()
                    .zip(&weights)
                    .fold([0.0; 2], |[left, right], (sample, [wl, wr])| {
                        [left + sample * wl, right + sample * wr]
                    })
            };
            frame.map(|sample| if sample.is_finite() { sample } else { 0.0 })
        }));
        if let Some(resampler) = &mut resampler {
            for &frame in &stereo {
                let frames = resampler.push(frame)?;
                if !frames.is_empty() && !emit(frames) {
                    break 'packets;
                }
            }
        } else if !emit(&stereo) {
            break 'packets;
        }
    }
    if let Some(resampler) = &mut resampler {
        while let Some(frames) = resampler.tail()? {
            if !emit(frames) {
                break;
            }
        }
    }
    ensure!(
        produced > 0 || signal.cancel.is_cancelled(),
        "音源中没有可播放的音频"
    );
    Ok(())
}

fn mp3_has_constant_bitrate(input: &mut dyn MediaSource) -> io::Result<bool> {
    const PROBE_BYTES: u64 = 52;
    let Some(length) = input.byte_len().filter(|length| *length >= PROBE_BYTES) else {
        return Ok(false);
    };
    let result = (|| {
        let mut id3 = [0; 10];
        input.read_exact(&mut id3)?;
        let start = if &id3[..3] == b"ID3" {
            let size_bytes = &id3[6..10];
            if size_bytes.iter().any(|byte| byte & 0x80 != 0) {
                return Ok(false);
            }
            let size = size_bytes
                .iter()
                .fold(0u64, |size, byte| (size << 7) | u64::from(*byte));
            let footer = u64::from(id3[3] == 4 && id3[5] & 0x10 != 0) * 10;
            10 + size + footer
        } else {
            0
        };
        if start + PROBE_BYTES > length.min(32 * 1024) {
            return Ok(false);
        }
        input.seek(SeekFrom::Start(start))?;
        let mut frame = [0; PROBE_BYTES as usize];
        input.read_exact(&mut frame)?;
        let header = u32::from_be_bytes(frame[..4].try_into().unwrap());
        if header >> 21 != 0x7ff || (header >> 17) & 3 != 1 {
            return Ok(false);
        }
        let mono = (header >> 6) & 3 == 3;
        let info = match ((header >> 19) & 3, mono) {
            (3, true) | (0 | 2, false) => 21,
            (3, false) => 36,
            (0 | 2, true) => 13,
            _ => return Ok(false),
        };
        // The frame and byte counts bound Symphonia's bitrate-based seek.
        let tag = &frame[info..];
        Ok(tag.starts_with(b"Info")
            && tag[7] & 3 == 3
            && u32::from_be_bytes(tag[8..12].try_into().unwrap()) != 0
            && u64::from(u32::from_be_bytes(tag[12..16].try_into().unwrap())) == length - start)
    })();
    input.seek(SeekFrom::Start(0))?;
    result
}

fn stereo_weights(channels: &Channels) -> Vec<Frame> {
    let Channels::Positioned(positions) = channels else {
        return Vec::new();
    };
    if channels.count() <= 2 {
        return Vec::new();
    }
    let down = std::f32::consts::FRAC_1_SQRT_2;
    let mut weights: Vec<_> = positions
        .iter()
        .map(|position| match position {
            ChannelPosition::FRONT_LEFT => [1.0, 0.0],
            ChannelPosition::FRONT_RIGHT => [0.0, 1.0],
            ChannelPosition::LFE1 | ChannelPosition::LFE2 => [0.0, 0.0],
            ChannelPosition::REAR_LEFT
            | ChannelPosition::SIDE_LEFT
            | ChannelPosition::FRONT_LEFT_CENTER
            | ChannelPosition::TOP_FRONT_LEFT
            | ChannelPosition::TOP_REAR_LEFT
            | ChannelPosition::TOP_SIDE_LEFT
            | ChannelPosition::BOTTOM_FRONT_LEFT
            | ChannelPosition::FRONT_LEFT_WIDE => [down, 0.0],
            ChannelPosition::REAR_RIGHT
            | ChannelPosition::SIDE_RIGHT
            | ChannelPosition::FRONT_RIGHT_CENTER
            | ChannelPosition::TOP_FRONT_RIGHT
            | ChannelPosition::TOP_REAR_RIGHT
            | ChannelPosition::TOP_SIDE_RIGHT
            | ChannelPosition::BOTTOM_FRONT_RIGHT
            | ChannelPosition::FRONT_RIGHT_WIDE => [0.0, down],
            _ => [down, down],
        })
        .collect();
    let left = weights.iter().map(|entry| entry[0]).sum::<f32>();
    let right = weights.iter().map(|entry| entry[1]).sum::<f32>();
    let headroom = left.max(right).max(1.0);
    for entry in &mut weights {
        *entry = entry.map(|weight| weight / headroom);
    }
    weights
}

fn decoder_failure(error: DecodeFailure, message: &'static str) -> anyhow::Error {
    if let DecodeFailure::IoError(error) = error {
        eprintln!("Longa: 音源读取：{error}");
        Interrupted::with_message("音源读取中断")
    } else {
        anyhow!(error).context(message)
    }
}

pub(super) fn output_failure(error: cpal::Error) -> anyhow::Error {
    use cpal::ErrorKind;
    eprintln!("Longa: 音频输出：{error}");
    match error.kind() {
        ErrorKind::DeviceNotAvailable | ErrorKind::DeviceChanged => anyhow!("输出设备已断开"),
        ErrorKind::PermissionDenied => anyhow!("系统拒绝了音频输出访问"),
        ErrorKind::UnsupportedConfig
        | ErrorKind::UnsupportedOperation
        | ErrorKind::InvalidInput => anyhow!("输出设备暂时无法使用当前音频格式"),
        _ => RestartOutput("音频输出中断").into(),
    }
}
