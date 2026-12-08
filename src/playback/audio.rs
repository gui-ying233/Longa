use std::{
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
    },
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::body::Bytes;
use cpal::{
    FromSample, SampleFormat, SizedSample,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use futures_util::{Stream, stream};
use reqwest::{
    StatusCode,
    header::{
        ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_RANGE, CONTENT_TYPE, HeaderMap, RANGE, REFERER,
    },
};
use ringbuf::{
    HeapProd, HeapRb,
    traits::{Consumer, Observer, Producer, Split},
};
use stream_download::{
    Settings, StreamDownload,
    source::{ContentLength, DecodeError, SourceStream, StreamOutcome},
    storage::temp::TempStorageProvider,
};
use symphonia::core::{
    audio::{Channels, Position as ChannelPosition},
    errors::Error as DecodeFailure,
    formats::{FormatOptions, SeekMode, SeekTo, TrackType, probe::Hint},
    io::{MediaSource, MediaSourceStream},
    units::Time,
};
use tokio::sync::mpsc;
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use url::Url;

use crate::{
    library::netease::Netease,
    model::{OutputDevice, Preview, Quality},
    network::{Interrupted, Resource, Transport, retryable_status},
};

use super::cache::{AudioCache, AudioSource};
use super::resample::{Frame, StereoResampler};

const MAX_MEDIA_BYTES: u64 = 768 * 1024 * 1024;

pub enum Event {
    Finished(u64, Result<()>),
}

#[derive(Debug)]
pub struct RestartOutput(&'static str);

impl std::fmt::Display for RestartOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for RestartOutput {}

pub struct Active {
    signal: Arc<Signal>,
}

pub struct Prefetched {
    pub song: u64,
    pub buffer: AbortOnDropHandle<Result<Prepared>>,
    pub details: AbortOnDropHandle<()>,
}

pub struct Prepared {
    input: Box<dyn MediaSource>,
    stop_download: Option<CancellationToken>,
    extension: Option<String>,
    preview: Option<Preview>,
    downloaded: Arc<OnceLock<bool>>,
}

pub struct Position {
    pub position_ms: u64,
    pub elapsed_ms: u64,
    pub preview: Option<Preview>,
}

struct Signal {
    cancel: CancellationToken,
    paused: AtomicBool,
    buffering: AtomicBool,
    volume: AtomicU32,
    frames: AtomicU64,
    sample_rate: AtomicU32,
    start: OnceLock<(u64, Option<Preview>)>,
    downloaded: OnceLock<Arc<OnceLock<bool>>>,
}

pub struct PlaybackRequest {
    pub epoch: u64,
    pub song: u64,
    pub start_ms: u64,
    pub volume: f32,
    pub quality: Quality,
    pub output_device: Option<String>,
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
        request: PlaybackRequest,
        client: Netease,
        directory: PathBuf,
        cache: AudioCache,
        events: mpsc::Sender<Event>,
        prefetched: Option<Prefetched>,
    ) -> Self {
        let signal = Arc::new(Signal {
            cancel: CancellationToken::new(),
            paused: AtomicBool::new(false),
            buffering: AtomicBool::new(true),
            volume: AtomicU32::new(request.volume.to_bits()),
            frames: AtomicU64::new(0),
            sample_rate: AtomicU32::new(0),
            start: OnceLock::new(),
            downloaded: OnceLock::new(),
        });
        let worker = signal.clone();
        tokio::spawn(async move {
            let result = play(
                &request,
                client,
                directory,
                cache,
                worker.clone(),
                prefetched,
            )
            .await;
            if !worker.cancel.is_cancelled() {
                let _ = events.send(Event::Finished(request.epoch, result)).await;
            }
        });
        Self { signal }
    }

    pub fn position(&self) -> Option<Position> {
        let &(start_ms, preview) = self.signal.start.get()?;
        let frames = self.signal.frames.load(Relaxed);
        let rate = u64::from(self.signal.sample_rate.load(Relaxed)).max(1);
        let elapsed_ms = frames.saturating_mul(1_000) / rate;
        Some(Position {
            position_ms: start_ms.saturating_add(elapsed_ms),
            elapsed_ms,
            preview,
        })
    }

    pub fn buffering(&self) -> bool {
        self.signal.buffering.load(Relaxed)
    }

    pub fn downloaded(&self) -> bool {
        self.signal.downloaded.get().and_then(|value| value.get()) == Some(&true)
    }

    pub fn pause(&self, paused: bool) {
        self.signal.paused.store(paused, Relaxed);
    }

    pub fn volume(&self, value: f32) {
        self.signal.volume.store(value.to_bits(), Relaxed);
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.signal.cancel.cancel();
    }
}

pub(super) async fn prepare(
    client: &Netease,
    directory: PathBuf,
    cache: &AudioCache,
    song: u64,
    quality: Quality,
) -> Result<Prepared> {
    let key = format!("{song}-{}", quality.level());
    let generation = cache.generation();
    if let Some(source) = cache.authorized(&key)
        && let Some(file) = cache.open(&key, &source).await
        && generation == cache.generation()
    {
        return Ok(cached_audio(file, source));
    }
    let location = client.media_url(song, quality).await?;
    let metadata = AudioSource {
        path: location.url.path().to_owned(),
        extension: location.extension,
        preview: location.preview,
    };
    cache.authorize(&key, generation, &metadata);
    if let Some(file) = cache.open(&key, &metadata).await
        && generation == cache.generation()
    {
        return Ok(cached_audio(file, metadata));
    }
    let buffer_path = Arc::new(OnceLock::new());
    let downloaded = Arc::new(OnceLock::new());
    let source = HttpMedia::create(MediaRequest {
        url: location.url,
        transport: client.transport.clone(),
        downloaded: downloaded.clone(),
        buffer: buffer_path.clone(),
        cache: cache.clone(),
        key,
        source: metadata.clone(),
    })
    .await
    .map_err(|error| error.0)?;
    let file = StreamDownload::from_stream(
        source,
        TempStorageProvider::with_tempfile_builder(move || {
            let file = tempfile::NamedTempFile::new_in(&directory)?;
            let _ = buffer_path.set(file.path().to_owned());
            Ok(file)
        }),
        Settings::default()
            .prefetch_bytes(32 * 1024)
            .retry_timeout(Duration::from_secs(14)),
    )
    .await
    .map_err(|error| anyhow!("无法缓冲音频：{error}"))?;
    Ok(Prepared {
        stop_download: Some(file.cancellation_token()),
        input: Box::new(LocalBuffer(file)),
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

async fn play(
    request: &PlaybackRequest,
    client: Netease,
    directory: PathBuf,
    cache: AudioCache,
    signal: Arc<Signal>,
    prefetched: Option<Prefetched>,
) -> Result<()> {
    let (buffer, _details) = match prefetched {
        Some(prefetched) => (Some(prefetched.buffer), Some(prefetched.details)),
        None => (None, None),
    };
    let setup = async {
        let selected = request.output_device.clone();
        let device =
            tokio::task::spawn_blocking(move || choose_output(selected.as_deref())).await??;
        let prepared = if let Some(buffer) = buffer
            && let Ok(Ok(prepared)) = buffer.await
            && prepared.downloaded.get() != Some(&false)
        {
            prepared
        } else {
            prepare(&client, directory, &cache, request.song, request.quality).await?
        };
        Ok::<_, anyhow::Error>((device, prepared))
    };
    let (
        device,
        Prepared {
            input,
            stop_download,
            extension,
            preview,
            downloaded,
        },
    ) = tokio::select! {
        _ = signal.cancel.cancelled() => return Ok(()),
        result = setup => result?,
    };
    let _ = signal.downloaded.set(downloaded);
    let (position_ms, offset_ms, remaining_ms) = match preview {
        Some(clip) => {
            let position = if (clip.start_ms..clip.end_ms).contains(&request.start_ms) {
                request.start_ms
            } else {
                clip.start_ms
            };
            (
                position,
                position - clip.start_ms,
                Some(clip.end_ms - position),
            )
        }
        None => (request.start_ms, request.start_ms, None),
    };
    let _ = signal.start.set((position_ms, preview));
    let mut worker = tokio::task::spawn_blocking({
        let signal = signal.clone();
        move || {
            decode(
                &device,
                input,
                extension.as_deref(),
                offset_ms,
                remaining_ms,
                &signal,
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
    device: &cpal::Device,
    input: Box<dyn MediaSource>,
    extension: Option<&str>,
    start_ms: u64,
    remaining_ms: Option<u64>,
    signal: &Arc<Signal>,
) -> Result<()> {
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
                SeekMode::Accurate,
                SeekTo::Time {
                    time: Time::from_millis_u64(start_ms),
                    track_id: Some(track_id),
                },
            )
            .map_err(|error| decoder_failure(error, "无法跳转到所选进度"))?;
        skip = Some((seek.required_ts, time_base));
        decoder.reset();
    }

    let config = device.default_output_config().map_err(output_failure)?;
    let rate = config.sample_rate();
    ensure!(
        rate > 0 && config.channels() > 0,
        "音频设备给出的输出格式无效"
    );
    let mut remaining =
        remaining_ms.map_or(u64::MAX, |ms| ms.saturating_mul(u64::from(rate)) / 1_000);
    signal.sample_rate.store(rate, Relaxed);
    let (mut producer, consumer) = HeapRb::<Frame>::new((rate as usize / 4).max(4096)).split();
    let output_error = Arc::new(OnceLock::new());
    macro_rules! with_sample {
        ($sample:ty) => {
            output::<$sample>(
                device,
                config.config(),
                consumer,
                signal.clone(),
                output_error.clone(),
            )
        };
    }
    let output = match config.sample_format() {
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
    let mut started = false;
    let mut decoded_any = false;
    let prefill = (rate / 20) as usize;
    let mut emit = |frames: &[Frame]| -> Result<bool> {
        for &frame in frames {
            if remaining == 0 || !enqueue(&mut producer, frame, signal, &output_error) {
                return Ok(false);
            }
            decoded_any = true;
            remaining -= 1;
            if !started && producer.occupied_len() >= prefill {
                output.play().map_err(output_failure)?;
                started = true;
            }
        }
        Ok(true)
    };
    let mut samples: Vec<f32> = Vec::new();
    let mut input_rate = 0;
    let mut resampler: Option<StereoResampler> = None;
    let mut layout = Channels::None;
    let mut weights = Vec::new();
    'packets: while !signal.cancel.is_cancelled() && output_error.get().is_none() {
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
                    if !emit(frames)? {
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
        for sample in samples.chunks_exact(channels).skip(discard) {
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
            let frame = frame.map(|sample| if sample.is_finite() { sample } else { 0.0 });
            let frames = if let Some(resampler) = &mut resampler {
                resampler.push(frame)?
            } else {
                std::slice::from_ref(&frame)
            };
            if !emit(frames)? || signal.cancel.is_cancelled() || output_error.get().is_some() {
                break 'packets;
            }
        }
    }
    if let Some(resampler) = &mut resampler {
        while let Some(frames) = resampler.tail()? {
            if !emit(frames)? {
                break;
            }
        }
    }
    if decoded_any && !started && !signal.cancel.is_cancelled() {
        output.play().map_err(output_failure)?;
    }
    while !producer.is_empty() && !signal.cancel.is_cancelled() && output_error.get().is_none() {
        std::thread::sleep(Duration::from_millis(12));
    }
    if let Some(error) = output_error.get() {
        return Err(output_failure(error.clone()));
    }
    ensure!(
        decoded_any || signal.cancel.is_cancelled(),
        "音源中没有可播放的音频"
    );
    Ok(())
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

fn output_failure(error: cpal::Error) -> anyhow::Error {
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

fn enqueue(
    producer: &mut HeapProd<[f32; 2]>,
    frame: [f32; 2],
    signal: &Signal,
    output_error: &OnceLock<cpal::Error>,
) -> bool {
    loop {
        if signal.cancel.is_cancelled() || output_error.get().is_some() {
            return false;
        }
        if producer.try_push(frame).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn output<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut buffer: ringbuf::HeapCons<[f32; 2]>,
    signal: Arc<Signal>,
    failed: Arc<OnceLock<cpal::Error>>,
) -> Result<cpal::Stream, cpal::Error> {
    let channels = usize::from(config.channels);
    let mut frames = [[0.0; 2]; 128];
    device.build_output_stream(
        config,
        move |samples: &mut [T], _| {
            let volume = f32::from_bits(signal.volume.load(Relaxed));
            let paused = signal.paused.load(Relaxed) || signal.cancel.is_cancelled();
            let silence = T::from_sample(0.0);
            if paused {
                samples.fill(silence);
                signal.buffering.store(false, Relaxed);
                return;
            }
            let convert =
                |sample: f32| T::from_sample((sample * volume).clamp(-1.0, 1.0 - f32::EPSILON));
            let mut played = 0;
            for block in samples.chunks_mut(channels * frames.len()) {
                let read = buffer.pop_slice(&mut frames[..block.len() / channels]);
                played += read;
                block[read * channels..].fill(silence);
                for (output, &[left, right]) in block[..read * channels]
                    .chunks_exact_mut(channels)
                    .zip(&frames[..read])
                {
                    if channels == 1 {
                        output[0] = convert((left + right) * 0.5);
                        continue;
                    }
                    output[0] = convert(left);
                    output[1] = convert(right);
                    output[2..].fill(silence);
                }
            }
            signal.frames.fetch_add(played as u64, Relaxed);
            signal.buffering.store(played == 0, Relaxed);
        },
        move |error| {
            if !matches!(
                error.kind(),
                cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied
            ) {
                failed.set(error).ok();
            }
        },
        None,
    )
}

struct LocalBuffer(StreamDownload<TempStorageProvider>);
impl Read for LocalBuffer {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}
impl Seek for LocalBuffer {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.0.seek(to)
    }
}
impl MediaSource for LocalBuffer {
    fn is_seekable(&self) -> bool {
        self.0.content_length().is_some()
    }
    fn byte_len(&self) -> Option<u64> {
        self.0.content_length()
    }
}

struct MediaRequest {
    url: Url,
    transport: Transport,
    downloaded: Arc<OnceLock<bool>>,
    buffer: Arc<OnceLock<PathBuf>>,
    cache: AudioCache,
    key: String,
    source: AudioSource,
}

type DataStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

struct HttpMedia {
    request: MediaRequest,
    size: Option<u64>,
    ranges: bool,
    stream: std::sync::Mutex<DataStream>,
    reconnects: u8,
}

#[derive(Debug)]
struct StreamError(anyhow::Error);
impl std::fmt::Display for StreamError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}
impl std::error::Error for StreamError {}
impl DecodeError for StreamError {}

impl HttpMedia {
    async fn fetch(
        request: &MediaRequest,
        start: Option<u64>,
        end: Option<u64>,
    ) -> Result<(DataStream, Option<u64>, bool)> {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT_ENCODING, "identity".parse()?);
        headers.insert(REFERER, "https://music.163.com/".parse()?);
        if let Some(start) = start {
            let end = end
                .and_then(|end| end.checked_sub(1))
                .map(|end| end.to_string())
                .unwrap_or_default();
            headers.insert(RANGE, format!("bytes={start}-{end}").parse()?);
        }
        let reply = request
            .transport
            .get(Resource::Media, request.url.clone(), headers)
            .await?;
        let status = reply.response.status();
        if retryable_status(status)
            || matches!(
                status,
                StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::GONE
            )
        {
            return Err(Interrupted::with_message(format!(
                "音源暂时无法连接（HTTP {}）",
                status.as_u16()
            )));
        }
        ensure!(status.is_success(), "音源连接失败（{}）", status.as_u16());
        let headers = reply.response.headers();
        let mime = headers
            .get(CONTENT_TYPE)
            .and_then(|type_| type_.to_str().ok())
            .unwrap_or("");
        ensure!(
            !mime.starts_with("text/") && !mime.contains("json"),
            "音源返回了无法播放的内容"
        );
        let size = if let Some(start) = start {
            let range = headers
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("bytes "))
                .and_then(|value| value.split_once('/'));
            ensure!(
                reply.response.status() == StatusCode::PARTIAL_CONTENT
                    && range
                        .and_then(|(span, _)| span.split_once('-'))
                        .and_then(|(start, _)| start.parse().ok())
                        == Some(start),
                "音源不支持所需的续传位置"
            );
            range.and_then(|(_, total)| total.parse::<u64>().ok())
        } else {
            reply.response.content_length()
        };
        ensure!(size.unwrap_or_default() <= MAX_MEDIA_BYTES, "音源文件过大");
        let ranges = headers
            .get(ACCEPT_RANGES)
            .and_then(|value| value.to_str().ok())
            == Some("bytes")
            || reply.response.status() == StatusCode::PARTIAL_CONTENT;
        let body = stream::try_unfold(
            (reply, start.unwrap_or_default()),
            |(mut reply, read)| async move {
                let next = tokio::select! {
                    biased;
                    _ = reply.cancellation.cancelled() => return Err(io::Error::other("代理设置已更改")),
                    next = reply.response.chunk() => next.map_err(|error| io::Error::other(error.without_url()))?,
                };
                match next {
                    Some(chunk) if read + chunk.len() as u64 <= MAX_MEDIA_BYTES => {
                        Ok(Some((chunk.clone(), (reply, read + chunk.len() as u64))))
                    }
                    Some(_) => Err(io::Error::other("音源文件过大")),
                    None => Ok(None),
                }
            },
        );
        Ok((Box::pin(body), size, ranges))
    }
}

impl Stream for HttpMedia {
    type Item = io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut()
            .stream
            .get_mut()
            .unwrap()
            .as_mut()
            .poll_next(cx)
    }
}
impl SourceStream for HttpMedia {
    type Params = MediaRequest;
    type StreamCreationError = StreamError;

    async fn create(request: MediaRequest) -> Result<Self, StreamError> {
        let (body, size, ranges) = Self::fetch(&request, None, None)
            .await
            .map_err(StreamError)?;
        Ok(Self {
            request,
            size,
            ranges,
            stream: std::sync::Mutex::new(body),
            reconnects: 0,
        })
    }

    fn content_length(&self) -> ContentLength {
        self.size
            .map(ContentLength::Static)
            .unwrap_or_else(ContentLength::new_unknown)
    }

    async fn seek_range(&mut self, start: u64, end: Option<u64>) -> io::Result<()> {
        if Some(start) == self.size {
            *self.stream.get_mut().unwrap() = Box::pin(stream::empty());
            return Ok(());
        }
        let (body, size, _) = Self::fetch(&self.request, Some(start), end)
            .await
            .map_err(|error| io::Error::other(error.to_string()))?;
        if self.size.is_some() && size.is_some() && self.size != size {
            return Err(io::Error::other("音源在续传时已更改"));
        }
        *self.stream.get_mut().unwrap() = body;
        Ok(())
    }

    async fn reconnect(&mut self, position: u64) -> io::Result<()> {
        self.reconnects += 1;
        if self.reconnects > 2 {
            return Err(io::Error::other("音源连接多次中断"));
        }
        self.seek_range(position, None).await
    }

    fn supports_seek(&self) -> bool {
        self.ranges
    }

    async fn on_finish(
        &mut self,
        result: io::Result<()>,
        outcome: StreamOutcome,
    ) -> io::Result<()> {
        let complete = result.is_ok() && outcome == StreamOutcome::Completed;
        if complete && let Some(path) = self.request.buffer.get() {
            self.request
                .cache
                .save(&self.request.key, &self.request.source, path)
                .await;
        }
        let _ = self.request.downloaded.set(complete);
        result
    }
}
