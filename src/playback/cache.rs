use std::{
    collections::HashMap,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use serde::{Deserialize, Serialize};

use crate::model::Preview;

const MAX_BYTES: u64 = 512 * 1024 * 1024;
const MAX_TRACKS: usize = 8;
const ACCESS_FRESH: Duration = Duration::from_secs(4 * 60 * 60);

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct AudioSource {
    pub path: String,
    pub extension: Option<String>,
    pub preview: Option<Preview>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    source: AudioSource,
    length: u64,
}

#[derive(Clone)]
pub(super) struct AudioCache(Arc<Cache>);

struct Cache {
    root: PathBuf,
    files: Mutex<()>,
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
            let _guard = cache.0.files.lock().unwrap();
            let metadata = File::open(entry.join("source.json")).ok()?;
            let record: Record = serde_json::from_reader(&metadata).ok()?;
            if record.source != source {
                return None;
            }
            let file = File::open(entry.join("audio")).ok()?;
            if file.metadata().ok()?.len() != record.length {
                return None;
            }
            let _ = metadata.set_modified(SystemTime::now());
            Some(file)
        })
        .await
        .ok()
        .flatten()
    }

    pub async fn save(&self, key: &str, source: &AudioSource, buffer: impl AsRef<Path>) {
        let cache = self.clone();
        let entry = self.entry(key, source);
        let path = buffer.as_ref().to_owned();
        let source = source.clone();
        if let Ok(Err(error)) =
            tokio::task::spawn_blocking(move || cache.write(&entry, &source, &path)).await
        {
            eprintln!("Longa: 无法缓存音源：{error}");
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

    fn write(&self, entry: &Path, source: &AudioSource, buffer: &Path) -> io::Result<()> {
        let length = buffer.metadata()?.len();
        if length == 0 || length > MAX_BYTES {
            return Ok(());
        }
        let _guard = self.0.files.lock().unwrap();
        fs::create_dir_all(&self.0.root)?;
        let stage = tempfile::tempdir_in(&self.0.root)?;
        let audio = stage.path().join("audio");
        if fs::hard_link(buffer, &audio).is_err() {
            fs::copy(buffer, audio)?;
        }
        serde_json::to_writer(
            File::create(stage.path().join("source.json"))?,
            &Record {
                source: source.clone(),
                length,
            },
        )?;
        match fs::remove_dir_all(entry) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        fs::rename(stage.path(), entry)?;
        self.trim(entry)
    }

    fn trim(&self, keep: &Path) -> io::Result<()> {
        let mut entries: Vec<_> = fs::read_dir(&self.0.root)?
            .filter_map(|entry| {
                let entry = entry.ok()?;
                if !entry.file_type().ok()?.is_dir() {
                    return None;
                }
                let path = entry.path();
                let info = path.join("source.json").metadata().ok()?;
                let size = path.join("audio").metadata().ok()?.len();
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
            if fs::remove_dir_all(path).is_ok() {
                count -= 1;
                bytes -= size;
            }
        }
        Ok(())
    }
}
