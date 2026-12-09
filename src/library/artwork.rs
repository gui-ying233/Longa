use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, SystemTime},
};

use anyhow::{Result, ensure};
use axum::{body::Bytes, http::header};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use tokio::sync::OnceCell;
use url::Url;

use crate::network::{Resource, Transport};

const MAX_IMAGE: usize = 12 * 1024 * 1024;
const MAX_CACHE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_CACHE_FILES: usize = 768;

#[derive(Clone)]
pub struct Artwork(Arc<Cache>);

type Fetch = OnceCell<Option<Image>>;

struct Cache {
    directory: PathBuf,
    urls: Mutex<HashMap<String, Location>>,
    fetching: Mutex<HashMap<String, Weak<Fetch>>>,
    writes: Mutex<()>,
}

#[derive(Clone)]
struct Location {
    url: Url,
    mirrors: Vec<Url>,
}

#[derive(Clone)]
pub struct Image {
    pub mime: &'static str,
    pub bytes: Bytes,
    pub digest: [u8; 20],
}

impl Image {
    fn new(mime: &'static str, bytes: Bytes) -> Self {
        Self {
            mime,
            digest: Sha1::digest(&bytes).into(),
            bytes,
        }
    }
}

impl Artwork {
    pub fn new(directory: PathBuf) -> Self {
        Self(Arc::new(Cache {
            directory,
            urls: Mutex::default(),
            fetching: Mutex::default(),
            writes: Mutex::default(),
        }))
    }

    pub fn identify(&self, input: Option<&str>) -> Option<String> {
        let url = Url::parse(input?).ok()?;
        let key = image_key(&url);
        let mut urls = self.0.urls.lock().unwrap();
        if urls.len() >= 8192 && !urls.contains_key(&key) {
            urls.clear();
        }
        let location = urls.entry(key.clone()).or_insert_with(|| Location {
            url: url.clone(),
            mirrors: Vec::new(),
        });
        if location.url != url && location.mirrors.len() < 7 && !location.mirrors.contains(&url) {
            location.mirrors.push(url);
        }
        Some(key)
    }

    pub async fn get(&self, key: &str, transport: &Transport) -> Result<Option<Image>> {
        if !is_key(key) {
            return Ok(None);
        }
        let _permit = if transport.is_prefetch() {
            Some(transport.prefetch(Resource::Artwork).await?)
        } else {
            None
        };
        let fetch = {
            let mut fetching = self.0.fetching.lock().unwrap();
            fetching.retain(|_, entry| entry.strong_count() != 0);
            if let Some(existing) = fetching.get(key).and_then(Weak::upgrade) {
                existing
            } else {
                let next = Arc::new(Fetch::new());
                fetching.insert(key.to_owned(), Arc::downgrade(&next));
                next
            }
        };
        let image = fetch.get_or_try_init(|| self.load(key, transport)).await?;
        Ok(image.clone())
    }

    async fn load(&self, key: &str, transport: &Transport) -> Result<Option<Image>> {
        let path = self.0.directory.join(key);
        let location = self.0.urls.lock().unwrap().get(key).cloned();
        if let Some(image) = tokio::task::spawn_blocking({
            let store = self.0.clone();
            let path = path.clone();
            let known = location.clone();
            move || {
                read(&path).or_else(|| {
                    let known = known?;
                    for url in std::iter::once(known.url).chain(known.mirrors) {
                        // Previous Longa versions stored these files under a hash of the original URL.
                        let old_path = store
                            .directory
                            .join(hex::encode(Sha256::digest(url.as_str())));
                        if let Some(image) = read(&old_path) {
                            let _guard = store.writes.lock().unwrap();
                            if !path.exists() {
                                let _ = fs::rename(old_path, &path);
                            }
                            return Some(image);
                        }
                    }
                    None
                })
            }
        })
        .await?
        {
            return Ok(Some(image));
        }

        let Some(location) = location else {
            return Ok(None);
        };
        let reply = transport
            .get(Resource::Artwork, location.url, Default::default())
            .await?;
        ensure!(reply.response.status().is_success(), "暂时无法读取封面");
        let mime = reply
            .response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .and_then(mime)
            .ok_or_else(|| anyhow::anyhow!("封面格式不受支持"))?;
        let bytes = reply.bytes(MAX_IMAGE).await?;
        ensure!(!bytes.is_empty(), "封面内容为空");
        let image = Image::new(mime, bytes);
        let store = self.0.clone();
        let copy = image.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = store.writes.lock().unwrap();
            if let Err(error) = write(&store.directory, &path, &copy) {
                eprintln!("Longa: 无法缓存封面：{error}");
            }
        })
        .await?;
        Ok(Some(image))
    }
}

pub(super) fn same_artwork(left: &str, right: &str) -> bool {
    let (Ok(left), Ok(right)) = (Url::parse(left), Url::parse(right)) else {
        return false;
    };
    image_key(&left) == image_key(&right)
}

fn image_key(url: &Url) -> String {
    let mirror = url
        .host_str()
        .and_then(|host| host.strip_suffix(".music.126.net"))
        .and_then(|subdomain| subdomain.strip_prefix('p'))
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|ch| ch.is_ascii_digit()));
    if !mirror
        || !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return hex::encode(Sha1::digest(url.as_str()));
    }
    let mut canonical = url.clone();
    let _ = canonical.set_scheme("https");
    let _ = canonical.set_host(Some("p1.music.126.net"));
    canonical.set_fragment(None);
    hex::encode(Sha1::digest(canonical.as_str()))
}

fn mime(value: &str) -> Option<&'static str> {
    match value.trim() {
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/png" => Some("image/png"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        "image/avif" => Some("image/avif"),
        "image/heic" => Some("image/heic"),
        "image/heif" => Some("image/heif"),
        "image/jxl" => Some("image/jxl"),
        _ => None,
    }
}

fn is_key(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn read(path: &Path) -> Option<Image> {
    let mut file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if meta.len() > MAX_IMAGE as u64 + 32 {
        return None;
    }
    let mut payload = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_IMAGE as u64 + 32)
        .read_to_end(&mut payload)
        .ok()?;
    let split = payload.iter().take(32).position(|&byte| byte == b'\n')?;
    let mime = mime(std::str::from_utf8(&payload[..split]).ok()?)?;
    let bytes = Bytes::from(payload).slice(split + 1..);
    if bytes.is_empty() || bytes.len() > MAX_IMAGE {
        return None;
    }
    if meta
        .modified()
        .ok()
        .and_then(|time| time.elapsed().ok())
        .is_some_and(|age| age >= Duration::from_secs(1_800))
    {
        let _ = file.set_modified(SystemTime::now());
    }
    Some(Image::new(mime, bytes))
}

fn write(directory: &Path, path: &Path, image: &Image) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    writeln!(file, "{}", image.mime)?;
    file.write_all(&image.bytes)?;
    file.persist(path)?;

    let mut records: Vec<_> = fs::read_dir(directory)?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            if !is_key(entry.file_name().to_str()?) || !entry.file_type().ok()?.is_file() {
                return None;
            }
            let meta = entry.metadata().ok()?;
            Some((entry.path(), meta.len(), meta.modified().ok()))
        })
        .collect();
    let mut bytes: u64 = records.iter().map(|record| record.1).sum();
    let mut count = records.len();
    if bytes > MAX_CACHE_BYTES || count > MAX_CACHE_FILES {
        records.sort_unstable_by_key(|record| (record.0 == path, record.2));
        for (file, size, _) in records {
            if bytes <= MAX_CACHE_BYTES && count <= MAX_CACHE_FILES {
                break;
            }
            if fs::remove_file(file).is_ok() {
                bytes -= size;
                count -= 1;
            }
        }
    }
    Ok(())
}
