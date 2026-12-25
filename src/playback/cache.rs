use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant, SystemTime},
};

use axum::body::Bytes;
use serde::{Deserialize, Serialize};

use crate::{model::Preview, storage::save_json};

const MAX_BYTES: u64 = 512 * 1024 * 1024;
const MAX_TRACKS: usize = 8;
const ACCESS_FRESH: Duration = Duration::from_secs(4 * 60 * 60);
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct AudioSource {
    pub path: String,
    pub extension: Option<String>,
    pub preview: Option<Preview>,
    #[serde(default)]
    pub length: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    source: AudioSource,
    length: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ranges: Option<Vec<Range<u64>>>,
}

#[derive(Clone)]
pub(super) struct AudioCache(Arc<Cache>);

struct Cache {
    root: PathBuf,
    files: Mutex<HashMap<PathBuf, Weak<CacheBuffer>>>,
    access: Mutex<Access>,
}

#[derive(Default)]
struct Access {
    generation: u64,
    tracks: HashMap<String, (AudioSource, Instant)>,
}

impl AudioCache {
    pub fn new(root: PathBuf) -> Self {
        Self(Arc::new(Cache {
            root,
            files: Mutex::default(),
            access: Mutex::default(),
        }))
    }

    pub fn generation(&self) -> u64 {
        self.0.access.lock().unwrap().generation
    }

    pub fn reset_access(&self) {
        let mut access = self.0.access.lock().unwrap();
        access.generation = access.generation.wrapping_add(1);
        access.tracks.clear();
    }

    pub fn authorized(&self, key: &str) -> Option<AudioSource> {
        let access = self.0.access.lock().unwrap();
        let (source, checked) = access.tracks.get(key)?;
        (checked.elapsed() < ACCESS_FRESH).then(|| source.clone())
    }

    pub fn authorize(&self, key: &str, generation: u64, source: &AudioSource) {
        let mut access = self.0.access.lock().unwrap();
        if generation != access.generation {
            return;
        }
        if access.tracks.len() >= 128 && !access.tracks.contains_key(key) {
            access
                .tracks
                .retain(|_, (_, checked)| checked.elapsed() < ACCESS_FRESH);
            if let Some(oldest) = access
                .tracks
                .iter()
                .min_by_key(|(_, (_, checked))| *checked)
                .map(|(key, _)| key.clone())
                .filter(|_| access.tracks.len() >= 128)
            {
                access.tracks.remove(&oldest);
            }
        }
        access
            .tracks
            .insert(key.to_owned(), (source.clone(), Instant::now()));
    }

    pub async fn open(&self, key: &str, source: &AudioSource) -> Option<File> {
        let cache = self.clone();
        let entry = self.entry(key, source);
        let source = source.clone();
        tokio::task::spawn_blocking(move || {
            let files = cache.0.files.lock().unwrap();
            if let Some(buffer) = files.get(&entry).and_then(Weak::upgrade) {
                return (buffer.record.matches(&source) && buffer.complete())
                    .then(|| buffer.reader().ok())
                    .flatten();
            }
            let (record, file) = Record::open(&entry, &source)?;
            record.ranges.is_none().then_some(file)
        })
        .await
        .ok()
        .flatten()
    }

    pub async fn buffer(
        &self,
        key: &str,
        source: &AudioSource,
        length: Option<u64>,
    ) -> Option<Arc<CacheBuffer>> {
        let cache = self.clone();
        let entry = self.entry(key, source);
        let mut source = source.clone();
        source.length = length.or(source.length);
        match tokio::task::spawn_blocking(move || cache.open_buffer(entry, source, length)).await {
            Ok(Ok(buffer)) => buffer,
            Ok(Err(error)) => {
                eprintln!("Longa: 无法缓存音源：{error:#}");
                None
            }
            Err(_) => None,
        }
    }

    pub async fn checkpoint(&self) {
        let buffers: Vec<_> = self
            .0
            .files
            .lock()
            .unwrap()
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        if !buffers.is_empty() {
            let _ = tokio::task::spawn_blocking(move || {
                for buffer in buffers {
                    if let Err(error) = buffer.checkpoint() {
                        eprintln!("Longa: 无法记录音源缓存进度：{error:#}");
                    }
                }
            })
            .await;
        }
    }

    fn entry(&self, key: &str, source: &AudioSource) -> PathBuf {
        let variant = if source.preview.is_some() {
            "preview"
        } else {
            "full"
        };
        self.0.root.join(format!("{key}-{variant}"))
    }

    fn open_buffer(
        &self,
        entry: PathBuf,
        source: AudioSource,
        create_length: Option<u64>,
    ) -> anyhow::Result<Option<Arc<CacheBuffer>>> {
        let mut files = self.0.files.lock().unwrap();
        if let Some(buffer) = files.get(&entry).and_then(Weak::upgrade) {
            return Ok(buffer.record.matches(&source).then_some(buffer));
        }
        let (mut record, dirty) = if let Some((record, _)) = Record::open(&entry, &source) {
            (record, false)
        } else if let Some(length) = create_length.filter(|length| (1..=MAX_BYTES).contains(length))
        {
            fs::create_dir_all(&entry)?;
            match fs::remove_file(entry.join("source.json")) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
                _ => {}
            }
            (
                Record {
                    source,
                    length,
                    ranges: Some(Vec::new()),
                },
                true,
            )
        } else {
            return Ok(None);
        };
        record.source.length = Some(record.length);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(dirty)
            .truncate(dirty)
            .open(entry.join("audio"))?;
        let ranges = match record.ranges.take() {
            Some(ranges) => ranges,
            None => std::iter::once(0..record.length).collect(),
        };
        let buffer = Arc::new(CacheBuffer {
            entry: entry.clone(),
            record,
            state: Mutex::new(BufferState {
                file,
                ranges,
                dirty,
                saved: Instant::now(),
            }),
        });
        if dirty {
            buffer.checkpoint()?;
        }
        files.retain(|_, buffer| buffer.strong_count() > 0);
        files.insert(entry.clone(), Arc::downgrade(&buffer));
        if let Err(error) = self.trim(&files, &entry) {
            eprintln!("Longa: 无法清理音源缓存：{error:#}");
        }
        Ok(Some(buffer))
    }

    fn trim(&self, files: &HashMap<PathBuf, Weak<CacheBuffer>>, keep: &Path) -> io::Result<()> {
        let mut entries: Vec<_> = fs::read_dir(&self.0.root)?
            .filter_map(|entry| {
                let entry = entry.ok()?;
                if !entry.file_type().ok()?.is_dir() {
                    return None;
                }
                let path = entry.path();
                let info = File::open(path.join("source.json")).ok()?;
                let size = serde_json::from_reader::<_, Record>(BufReader::new(&info))
                    .ok()?
                    .length;
                let info = info.metadata().ok()?;
                Some((path, info.modified().ok(), size))
            })
            .collect();
        entries.sort_unstable_by_key(|(path, used, _)| (path == keep, *used));
        let mut bytes: u64 = entries.iter().map(|(_, _, size)| size).sum();
        let mut count = entries.len();
        for (path, _, size) in entries {
            if count <= MAX_TRACKS && bytes <= MAX_BYTES {
                break;
            }
            if path != keep
                && files
                    .get(&path)
                    .is_none_or(|buffer| buffer.strong_count() == 0)
                && fs::remove_dir_all(path).is_ok()
            {
                count -= 1;
                bytes -= size;
            }
        }
        Ok(())
    }
}

impl Record {
    fn matches(&self, source: &AudioSource) -> bool {
        self.source.path == source.path
            && self.source.extension == source.extension
            && self.source.preview == source.preview
            && source.length.or(self.source.length) == Some(self.length)
    }

    fn open(entry: &Path, source: &AudioSource) -> Option<(Self, File)> {
        let metadata = File::open(entry.join("source.json")).ok()?;
        let record: Record = serde_json::from_reader(BufReader::new(&metadata)).ok()?;
        if !record.matches(source) || !(1..=MAX_BYTES).contains(&record.length) {
            return None;
        }
        let file = File::open(entry.join("audio")).ok()?;
        let size = file.metadata().ok()?.len();
        let valid = if let Some(ranges) = &record.ranges {
            size <= record.length
                && ranges
                    .iter()
                    .all(|span| span.start < span.end && span.end <= size)
                && ranges.windows(2).all(|pair| pair[0].end < pair[1].start)
        } else {
            size == record.length
        };
        if !valid {
            return None;
        }
        let _ = metadata.set_modified(SystemTime::now());
        Some((record, file))
    }
}

pub(super) struct CacheBuffer {
    entry: PathBuf,
    record: Record,
    state: Mutex<BufferState>,
}

struct BufferState {
    file: File,
    ranges: Vec<Range<u64>>,
    dirty: bool,
    saved: Instant,
}

impl CacheBuffer {
    pub fn len(&self) -> u64 {
        self.record.length
    }

    pub fn complete(&self) -> bool {
        self.state.lock().unwrap().ranges.first() == Some(&(0..self.len()))
    }

    pub fn reader(&self) -> io::Result<File> {
        File::open(self.entry.join("audio"))
    }

    pub fn span(&self, position: u64, end: u64) -> (bool, u64) {
        let state = self.state.lock().unwrap();
        let index = state.ranges.partition_point(|range| range.end <= position);
        match state.ranges.get(index) {
            Some(range) if range.start <= position => (true, end.min(range.end)),
            Some(range) => (false, end.min(range.start)),
            None => (false, end),
        }
    }

    pub async fn read(self: Arc<Self>, start: u64, size: usize) -> io::Result<Bytes> {
        tokio::task::spawn_blocking(move || {
            let mut state = self.state.lock().unwrap();
            state.file.seek(SeekFrom::Start(start))?;
            let mut bytes = vec![0; size];
            state.file.read_exact(&mut bytes)?;
            Ok(Bytes::from(bytes))
        })
        .await?
    }

    pub fn write(&self, position: u64, bytes: &[u8]) -> io::Result<usize> {
        let end = position.saturating_add(bytes.len() as u64);
        if end > self.len() {
            return Err(io::Error::other("音源数据超出文件范围"));
        }
        let mut state = self.state.lock().unwrap();
        let first = state.ranges.partition_point(|range| range.end < position);
        if state
            .ranges
            .get(first)
            .is_some_and(|range| range.start <= position && end <= range.end)
        {
            return Ok(bytes.len());
        }
        state.file.seek(SeekFrom::Start(position))?;
        let written = state.file.write(bytes)?;
        if written != 0 {
            let end = position + written as u64;
            let last = state.ranges.partition_point(|range| range.start <= end);
            let mut span = position..end;
            if first < last {
                span.start = span.start.min(state.ranges[first].start);
                span.end = span.end.max(state.ranges[last - 1].end);
            }
            state.ranges.splice(first..last, std::iter::once(span));
            state.dirty = true;
        }
        if state.saved.elapsed() >= CHECKPOINT_INTERVAL
            && let Err(error) = self.save_ranges(&mut state)
        {
            eprintln!("Longa: 无法记录音源缓存进度：{error:#}");
            state.saved = Instant::now();
        }
        Ok(written)
    }

    pub fn checkpoint(&self) -> anyhow::Result<()> {
        self.save_ranges(&mut self.state.lock().unwrap())
    }

    fn save_ranges(&self, state: &mut BufferState) -> anyhow::Result<()> {
        if state.dirty {
            state.file.sync_data()?;
            let complete = state.ranges.first() == Some(&(0..self.len()));
            save_json(
                &self.entry,
                "source.json",
                &Record {
                    source: self.record.source.clone(),
                    length: self.len(),
                    ranges: (!complete).then(|| state.ranges.clone()),
                },
            )?;
            state.dirty = false;
            state.saved = Instant::now();
        }
        Ok(())
    }
}
