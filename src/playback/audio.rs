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
    file: StreamDownload<TempStorageProvider>,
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
    pub fn start(
        request: PlaybackRequest,
        client: Netease,
        directory: PathBuf,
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
            let result = play(&request, client, directory, worker.clone(), prefetched).await;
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

pub async fn prepare(
    client: &Netease,
    directory: PathBuf,
    song: u64,
    quality: Quality,
) -> Result<Prepared> {
    let location = client.media_url(song, quality).await?;
    let downloaded = Arc::new(OnceLock::new());
    let source = HttpMedia::create(MediaRequest {
        url: location.url,
        transport: client.transport.clone(),
        downloaded: downloaded.clone(),
    })
    .await
    .map_err(|error| error.0)?;
    let file = StreamDownload::from_stream(
        source,
        TempStorageProvider::new_in(directory),
        Settings::default()
            .prefetch_bytes(32 * 1024)
            .retry_timeout(Duration::from_secs(14)),
    )
    .await
    .map_err(|error| anyhow!("无法缓冲音频：{error}"))?;
    Ok(Prepared {
        file,
        extension: location.extension,
        preview: location.preview,
        downloaded,
    })
}

async fn play(
    request: &PlaybackRequest,
    client: Netease,
    directory: PathBuf,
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
            prepare(&client, directory, request.song, request.quality).await?
        };
        Ok::<_, anyhow::Error>((device, prepared))
    };
    let (
        device,
        Prepared {
            file,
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
    let stop_download = file.cancellation_token();
    let mut worker = tokio::task::spawn_blocking({
        let signal = signal.clone();
        move || {
            decode(
                &device,
                file,
                extension.as_deref(),
                offset_ms,
                remaining_ms,
                &signal,
            )
        }
    });
    tokio::select! {
        _ = signal.cancel.cancelled() => {
            stop_download.cancel();
            let _ = worker.await;
            Ok(())
        }
        result = &mut worker => result.map_err(|_| RestartOutput("音频线程已停止"))?,
    }
}

fn decode(
    device: &cpal::Device,
    file: StreamDownload<TempStorageProvider>,
    extension: Option<&str>,
    start_ms: u64,
    remaining_ms: Option<u64>,
    signal: &Arc<Signal>,
) -> Result<()> {
    let input = MediaSourceStream::new(Box::new(LocalBuffer(file)), Default::default());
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
    let mut remaining =
        remaining_ms.map_or(u64::MAX, |ms| ms.saturating_mul(u64::from(rate)) / 1_000);
    signal.sample_rate.store(rate, Relaxed);
    let (mut producer, consumer) = HeapRb::<[f32; 2]>::new((rate / 2) as usize).split();
    let output_error = Arc::new(OnceLock::new());
    let output = match config.sample_format() {
        SampleFormat::F32 => output::<f32>(
            device,
            config.config(),
            consumer,
            signal.clone(),
            output_error.clone(),
        ),
        SampleFormat::I16 => output::<i16>(
            device,
            config.config(),
            consumer,
            signal.clone(),
            output_error.clone(),
        ),
        SampleFormat::U16 => output::<u16>(
            device,
            config.config(),
            consumer,
            signal.clone(),
            output_error.clone(),
        ),
        SampleFormat::I32 => output::<i32>(
            device,
            config.config(),
            consumer,
            signal.clone(),
            output_error.clone(),
        ),
        SampleFormat::F64 => output::<f64>(
            device,
            config.config(),
            consumer,
            signal.clone(),
            output_error.clone(),
        ),
        _ => bail!("音频设备的采样格式不受支持"),
    }
    .map_err(output_failure)?;
    output.play().map_err(output_failure)?;

    let mut samples: Vec<f32> = Vec::new();
    let mut previous: Option<[f32; 2]> = None;
    let mut phase = 0.0f64;
    let mut decoded_any = false;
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
        let stride = f64::from(spec.rate()) / f64::from(rate);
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
            let next = [sample[0], *sample.get(1).unwrap_or(&sample[0])];
            let last = previous.replace(next).unwrap_or(next);
            while phase < 1.0 {
                if remaining == 0 {
                    break 'packets;
                }
                let fraction = phase as f32;
                let frame = [
                    last[0] + (next[0] - last[0]) * fraction,
                    last[1] + (next[1] - last[1]) * fraction,
                ];
                if !enqueue(&mut producer, frame, signal, &output_error) {
                    break;
                }
                decoded_any = true;
                remaining -= 1;
                phase += stride;
            }
            if signal.cancel.is_cancelled() || output_error.get().is_some() {
                break;
            }
            phase -= 1.0;
        }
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
    device.build_output_stream(
        config,
        move |samples: &mut [T], _| {
            let volume = f32::from_bits(signal.volume.load(Relaxed));
            let paused = signal.paused.load(Relaxed) || signal.cancel.is_cancelled();
            let mut frames = 0;
            for output in samples.chunks_mut(channels) {
                let input = if paused { None } else { buffer.try_pop() };
                if let Some([left, right]) = input {
                    frames += 1;
                    if channels == 1 {
                        output[0] = T::from_sample((left + right) * 0.5 * volume);
                    } else {
                        output[0] = T::from_sample(left * volume);
                        output[1] = T::from_sample(right * volume);
                        output[2..].fill(T::from_sample(0.0));
                    }
                } else {
                    output.fill(T::from_sample(0.0));
                }
            }
            signal.frames.fetch_add(frames, Relaxed);
            signal.buffering.store(frames == 0 && !paused, Relaxed);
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
        let _ = self
            .request
            .downloaded
            .set(result.is_ok() && outcome == StreamOutcome::Completed);
        result
    }
}
