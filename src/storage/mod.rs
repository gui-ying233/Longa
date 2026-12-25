use std::{
    fs::{self, File, OpenOptions},
    io::{BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::model::{Preview, RecentTrack, SavedPlayback, Settings};

pub mod credentials;

const JSON_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub struct Storage {
    root: PathBuf,
    settings: Arc<Mutex<Settings>>,
}

#[derive(Deserialize, Serialize)]
struct Playhead {
    revision: u64,
    position_ms: u64,
    preview: Option<Preview>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    recent_tracks: Vec<RecentTrack>,
}

impl Storage {
    pub fn open() -> Result<(Self, Option<File>)> {
        let dirs = directories::ProjectDirs::from("io.github", "gui-ying233", "Longa")
            .context("无法找到 Longa 的数据目录")?;
        let root = dirs.data_local_dir().to_owned();
        fs::create_dir_all(&root)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("instance.lock"))?;
        let lock = match lock.try_lock() {
            Ok(()) => Some(lock),
            Err(std::fs::TryLockError::WouldBlock) => None,
            Err(error) => return Err(error).context("无法锁定 Longa 的数据目录"),
        };
        let settings = read_json(&root.join("settings.json")).unwrap_or_default();
        Ok((
            Self {
                root,
                settings: Arc::new(Mutex::new(settings)),
            },
            lock,
        ))
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    pub fn change_settings(&self, update: impl FnOnce(&mut Settings)) -> Result<Settings> {
        let mut settings = self.settings.lock().unwrap();
        let mut next = settings.clone();
        update(&mut next);
        if *settings != next {
            self.save("settings.json", &next)?;
            *settings = next;
        }
        Ok(settings.clone())
    }

    pub fn playback(&self) -> SavedPlayback {
        let mut playback: SavedPlayback =
            read_json(&self.root.join("playback.json")).unwrap_or_default();
        if playback.revision != 0
            && let Some(playhead) = read_json::<Playhead>(&self.root.join("playhead.json"))
            && playhead.revision == playback.revision
        {
            playback.position_ms = playhead.position_ms;
            playback.preview = playhead.preview;
            if !playhead.recent_tracks.is_empty() {
                playback.recent_tracks = playhead.recent_tracks;
            }
        }
        playback
    }

    pub fn save_playback(&self, playback: &SavedPlayback) -> Result<()> {
        self.save("playback.json", playback)
    }

    pub fn save_playhead(
        &self,
        revision: u64,
        position_ms: u64,
        preview: Option<Preview>,
        recent_tracks: &[RecentTrack],
    ) -> Result<()> {
        self.save(
            "playhead.json",
            &Playhead {
                revision,
                position_ms,
                preview,
                recent_tracks: recent_tracks.to_vec(),
            },
        )
    }

    pub fn library_cache<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        read_json(&self.root.join("library-cache").join(key))
    }

    pub fn save_library_cache(&self, key: &str, value: &impl Serialize) -> Result<()> {
        let directory = self.root.join("library-cache");
        fs::create_dir_all(&directory)?;
        save_json(&directory, key, value)
    }

    pub fn artwork_cache_dir(&self) -> PathBuf {
        self.root.join("artwork-cache")
    }

    pub fn audio_cache_dir(&self) -> PathBuf {
        self.root.join("audio-cache")
    }

    pub fn update_report_path(&self) -> PathBuf {
        self.root.join("update-report.json")
    }

    pub fn temporary_dir(&self) -> Result<PathBuf> {
        let dir = self.root.join("buffers");
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn save(&self, name: &str, value: &impl Serialize) -> Result<()> {
        save_json(&self.root, name, value)
    }
}

pub(crate) fn save_json(directory: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    {
        let mut writer = BufWriter::with_capacity(JSON_BUFFER_BYTES, file.as_file_mut());
        serde_json::to_writer(&mut writer, value)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }
    file.as_file().sync_all()?;
    file.persist(directory.join(name))
        .with_context(|| format!("无法保存 {name}"))?;
    Ok(())
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let file = File::open(path).ok()?;
    match serde_json::from_reader(BufReader::with_capacity(JSON_BUFFER_BYTES, file)) {
        Ok(value) => Some(value),
        Err(error) => {
            eprintln!("Longa: {}: {error}", path.file_name()?.to_string_lossy());
            None
        }
    }
}
