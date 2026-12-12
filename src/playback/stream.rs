use std::{
    io::{self, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    task::{Context, Poll},
    time::Duration,
};

use anyhow::{Result, anyhow, ensure};
use axum::body::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt, stream};
use reqwest::{
    StatusCode,
    header::{ACCEPT_ENCODING, CONTENT_RANGE, CONTENT_TYPE, HeaderMap, RANGE, REFERER},
};
use stream_download::{
    Settings, StreamDownload,
    source::{ContentLength, DecodeError, SourceStream, StreamOutcome},
    storage::{StorageProvider, StorageReader, StorageWriter, temp::TempStorageProvider},
};
use symphonia::core::io::MediaSource;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::network::{Interrupted, Priority, Resource, Transport, retryable_status};

use super::{
    cache::{AudioCache, AudioSource, CacheBuffer},
    output::Segment,
};

const MAX_MEDIA_BYTES: u64 = 768 * 1024 * 1024;
const MAX_MEDIA_RECONNECTS: u8 = 2;
const CACHE_READ_BYTES: u64 = 128 * 1024;

pub(super) struct MediaRequest {
    pub url: Url,
    pub transport: Transport,
    pub downloaded: Arc<OnceLock<bool>>,
    pub cache: AudioCache,
    pub key: String,
    pub source: AudioSource,
    pub segment: Arc<Segment>,
}

pub(super) async fn open(
    request: MediaRequest,
    directory: PathBuf,
) -> Result<(LocalBuffer, CancellationToken)> {
    let stream = HttpMedia::create(request).await.map_err(|error| error.0)?;
    let interrupted = stream.interrupted.clone();
    let cache = stream.buffer.clone();
    let storage = match &cache {
        Some(buffer) => DownloadStorage::Cache(buffer.clone()),
        None => DownloadStorage::Temp(TempStorageProvider::new_in(directory)),
    };
    let file = StreamDownload::from_stream(
        stream,
        storage,
        Settings::default()
            .prefetch_bytes(0)
            .retry_timeout(Duration::from_secs(14)),
    )
    .await
    .map_err(|error| anyhow!("无法缓冲音频：{error}"))?;
    let cancellation = file.cancellation_token();
    Ok((
        LocalBuffer {
            file,
            interrupted,
            cache,
            position: 0,
            downloaded_position: 0,
        },
        cancellation,
    ))
}

pub(super) struct LocalBuffer {
    file: StreamDownload<DownloadStorage>,
    interrupted: Arc<AtomicBool>,
    cache: Option<Arc<CacheBuffer>>,
    position: u64,
    downloaded_position: u64,
}

impl Read for LocalBuffer {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let length = self.file.content_length();
        if buf.is_empty() || length.is_some_and(|len| self.position >= len) {
            return Ok(0);
        }
        if self.position != self.downloaded_position {
            let position = self.position;
            if position > 0 && length.is_some_and(|len| position == len - 1) {
                self.file.seek(SeekFrom::Start(position - 1))?;
                self.file.read_exact(&mut [0])?;
            } else {
                self.file.seek(SeekFrom::Start(position))?;
            }
            self.downloaded_position = position;
        }
        let read = self.file.read(buf)?;
        let end = self.position + read as u64;
        if (read == 0 && (length.is_some() || self.interrupted.load(Relaxed)))
            || self
                .cache
                .as_ref()
                .is_some_and(|cache| cache.span(self.position, end) != (true, end))
        {
            return Err(io::Error::other("音源传输中断"));
        }
        self.downloaded_position += read as u64;
        self.position = self.downloaded_position;
        Ok(read)
    }
}

impl Seek for LocalBuffer {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let length = self.file.content_length();
        let position = match position {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => length.and_then(|len| len.checked_add_signed(offset)),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "音源字节位置无效"))?;
        self.position = length.map_or(position, |len| len.min(position));
        Ok(self.position)
    }
}

impl MediaSource for LocalBuffer {
    fn is_seekable(&self) -> bool {
        self.file.content_length().is_some()
    }

    fn byte_len(&self) -> Option<u64> {
        self.file.content_length()
    }
}

enum DownloadStorage {
    Cache(Arc<CacheBuffer>),
    Temp(TempStorageProvider),
}

impl StorageProvider for DownloadStorage {
    type Reader = Box<dyn StorageReader + Sync>;
    type Writer = Box<dyn StorageWriter>;

    fn into_reader_writer(self, length: Option<u64>) -> io::Result<(Self::Reader, Self::Writer)> {
        match self {
            Self::Cache(buffer) => Ok((
                Box::new(buffer.reader()?),
                Box::new(CacheWriter {
                    buffer,
                    position: 0,
                }),
            )),
            Self::Temp(provider) => {
                let (reader, writer) = provider.into_reader_writer(length)?;
                Ok((Box::new(reader), Box::new(writer)))
            }
        }
    }
}

struct CacheWriter {
    buffer: Arc<CacheBuffer>,
    position: u64,
}

impl Write for CacheWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.buffer.write(self.position, bytes)?;
        self.position += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for CacheWriter {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.position = match position {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.buffer.len().checked_add_signed(offset),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "音源字节位置无效"))?;
        Ok(self.position)
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        Ok(self.position)
    }
}

type DataStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

struct HttpMedia {
    request: Arc<MediaRequest>,
    buffer: Option<Arc<CacheBuffer>>,
    size: Option<u64>,
    stream: Mutex<DataStream>,
    interrupted: Arc<AtomicBool>,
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
        expected_size: Option<u64>,
    ) -> Result<(DataStream, Option<u64>)> {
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
        let transport = if request.segment.is_selected() {
            request.transport.prioritized(Priority::Playback)
        } else {
            request.transport.clone()
        };
        let reply = transport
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
        ensure!(
            matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT),
            "音源连接失败（{}）",
            status.as_u16(),
        );
        let mime = reply
            .response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|type_| type_.to_str().ok())
            .unwrap_or("");
        ensure!(
            !mime.starts_with("text/") && !mime.contains("json"),
            "音源返回了无法播放的内容"
        );
        let (size, body_start, body_end) =
            Self::response_span(&reply.response, start, end, expected_size)?;
        ensure!(
            size.unwrap_or_default() <= MAX_MEDIA_BYTES
                && body_end.unwrap_or_default() <= MAX_MEDIA_BYTES,
            "音源文件过大"
        );
        let serve_start = start.unwrap_or_default();
        // A server can answer a Range request with the entire resource. Only expose
        // bytes from the requested window to the downloader.
        let serve_end = end.filter(|_| status == StatusCode::OK);
        let body = stream::try_unfold(
            (reply, body_start),
            move |(mut reply, mut offset)| async move {
                loop {
                    if serve_end.is_some_and(|end| offset >= end) {
                        return Ok(None);
                    }
                    let next = tokio::select! {
                        biased;
                        _ = reply.cancellation.cancelled() => return Err(io::Error::other("代理设置已更改")),
                        next = reply.response.chunk() => next.map_err(|error| io::Error::other(error.without_url()))?,
                    };
                    let Some(chunk) = next else {
                        if offset == body_start || body_end.is_some_and(|end| offset != end) {
                            return Err(io::Error::other("音源连接提前关闭"));
                        }
                        return Ok(None);
                    };
                    let chunk_start = offset;
                    offset += chunk.len() as u64;
                    if offset > body_end.unwrap_or(MAX_MEDIA_BYTES) {
                        return Err(io::Error::other("音源数据超出响应范围"));
                    }
                    let from = serve_start.max(chunk_start);
                    let to = serve_end.unwrap_or(offset).min(offset);
                    if from < to {
                        let bytes =
                            chunk.slice((from - chunk_start) as usize..(to - chunk_start) as usize);
                        return Ok(Some((bytes, (reply, offset))));
                    }
                }
            },
        );
        Ok((Box::pin(body), size))
    }

    fn response_span(
        response: &reqwest::Response,
        start: Option<u64>,
        end: Option<u64>,
        expected_size: Option<u64>,
    ) -> Result<(Option<u64>, u64, Option<u64>)> {
        let content_length = response.content_length();
        let incomplete = || Interrupted::with_message("音源返回的数据长度不完整");
        if response.status() != StatusCode::PARTIAL_CONTENT {
            let size = expected_size.or(content_length);
            if size == Some(0) || content_length.is_some_and(|length| Some(length) != size) {
                return Err(incomplete());
            }
            return Ok((size, 0, size));
        }

        let range = || {
            let value = response.headers().get(CONTENT_RANGE)?.to_str().ok()?;
            let (span, total) = value.strip_prefix("bytes ")?.split_once('/')?;
            let (first, last) = span.split_once('-')?;
            let first = first.parse::<u64>().ok()?;
            let end = last.parse::<u64>().ok()?.checked_add(1)?;
            let total = if total == "*" {
                None
            } else {
                Some(total.parse::<u64>().ok()?)
            };
            Some((first, end, total))
        };
        let invalid_range = || Interrupted::with_message("音源返回的续传范围不一致");
        let (first, body_end, reported_size) = range().ok_or_else(invalid_range)?;
        let size = expected_size.or(reported_size);
        if first != start.unwrap_or_default()
            || body_end <= first
            || (start.is_none() && size.is_none())
            || size.is_some_and(|length| body_end > length)
            || end.is_some_and(|end| body_end > end)
            || reported_size.is_some_and(|reported| Some(reported) != size)
            || content_length.is_some_and(|length| length != body_end - first)
        {
            return Err(invalid_range());
        }
        Ok((size, first, Some(body_end)))
    }

    fn read_span(&self, start: u64, end: Option<u64>, body: Option<DataStream>) -> DataStream {
        let request = self.request.clone();
        let buffer = self.buffer.clone();
        let size = self.size;
        let stream = stream::try_unfold((start, body), move |(mut position, mut body)| {
            let request = request.clone();
            let buffer = buffer.clone();
            async move {
                loop {
                    if let Some(response) = body.as_mut() {
                        if let Some(bytes) = response.next().await.transpose()? {
                            position += bytes.len() as u64;
                            return Ok(Some((bytes, (position, body))));
                        }
                        body = None;
                    }
                    let Some(end) = end.or(size).filter(|end| position < *end) else {
                        return Ok(None);
                    };
                    let (cached, boundary) = buffer
                        .as_ref()
                        .map_or((false, end), |buffer| buffer.span(position, end));
                    if let Some(buffer) = buffer.as_ref().filter(|_| cached) {
                        let count = (boundary - position).min(CACHE_READ_BYTES) as usize;
                        let bytes = buffer.clone().read(position, count).await?;
                        return Ok(Some((bytes, (position + count as u64, body))));
                    }
                    let whole = position == 0 && Some(boundary) == size;
                    let start = (!whole).then_some(position);
                    let range_end = (Some(boundary) != size).then_some(boundary);
                    let (response, _) = Self::fetch(&request, start, range_end, size)
                        .await
                        .map_err(|error| io::Error::other(error.to_string()))?;
                    body = Some(response);
                }
            }
        });
        Box::pin(stream)
    }
}

impl Stream for HttpMedia {
    type Item = io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let media = self.get_mut();
        let chunk = media.stream.get_mut().unwrap().as_mut().poll_next(cx);
        if let Poll::Ready(Some(result)) = &chunk {
            media.interrupted.store(result.is_err(), Relaxed);
        }
        chunk
    }
}

impl SourceStream for HttpMedia {
    type Params = MediaRequest;
    type StreamCreationError = StreamError;

    async fn create(request: MediaRequest) -> Result<Self, StreamError> {
        let cached = request
            .cache
            .buffer(&request.key, &request.source, None)
            .await;
        let (size, body, buffer) = if let Some(buffer) = cached {
            (Some(buffer.len()), None, Some(buffer))
        } else {
            let (body, size) = Self::fetch(&request, None, None, request.source.length)
                .await
                .map_err(StreamError)?;
            let buffer = request
                .cache
                .buffer(&request.key, &request.source, size)
                .await;
            (size, Some(body), buffer)
        };
        let mut media = Self {
            request: Arc::new(request),
            buffer,
            size,
            stream: Mutex::new(Box::pin(stream::empty())),
            interrupted: Arc::new(AtomicBool::new(false)),
            reconnects: 0,
        };
        *media.stream.get_mut().unwrap() = media.read_span(0, size, body);
        Ok(media)
    }

    fn content_length(&self) -> ContentLength {
        self.size
            .map(ContentLength::Static)
            .unwrap_or_else(ContentLength::new_unknown)
    }

    async fn seek_range(&mut self, start: u64, end: Option<u64>) -> io::Result<()> {
        if self.interrupted.load(Relaxed) {
            if self.reconnects >= MAX_MEDIA_RECONNECTS {
                return Err(io::Error::other("音源连接多次中断"));
            }
            self.reconnects += 1;
        }
        let end = end.filter(|end| *end > start);
        // StreamDownload wakes a waiting seek on the first write after prefetch.
        let mut first = true;
        let stream = self
            .read_span(start, end, None)
            .map_ok(move |mut bytes| {
                let prefix =
                    (std::mem::take(&mut first) && bytes.len() > 1).then(|| bytes.split_to(1));
                stream::iter(prefix.into_iter().chain(std::iter::once(bytes)).map(Ok))
            })
            .try_flatten();
        *self.stream.get_mut().unwrap() = Box::pin(stream);
        Ok(())
    }

    async fn reconnect(&mut self, position: u64) -> io::Result<()> {
        self.interrupted.store(true, Relaxed);
        if self.size.is_none() || self.seek_range(position, None).await.is_err() {
            *self.stream.get_mut().unwrap() = Box::pin(stream::empty());
        }
        Ok(())
    }

    fn supports_seek(&self) -> bool {
        self.size.is_some()
    }

    async fn on_finish(
        &mut self,
        result: io::Result<()>,
        outcome: StreamOutcome,
    ) -> io::Result<()> {
        if let Some(buffer) = self.buffer.clone()
            && let Ok(Err(error)) = tokio::task::spawn_blocking(move || buffer.checkpoint()).await
        {
            eprintln!("Longa: 无法记录音源缓存进度：{error:#}");
        }
        let cached = self.buffer.as_ref().map(|buffer| buffer.complete());
        let result = result.and_then(|()| {
            if self.interrupted.load(Relaxed) || cached == Some(false) {
                return Err(io::Error::other("音源传输中断"));
            }
            Ok(())
        });
        let complete = cached.unwrap_or(result.is_ok() && outcome == StreamOutcome::Completed);
        let _ = self.request.downloaded.set(complete);
        result
    }
}
