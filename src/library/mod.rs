use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, watch};

pub mod artwork;
pub mod netease;

use crate::{
    model::{Lyric, Media, MediaKind, Source},
    network::Interrupted,
    storage::Storage,
};

use self::netease::{Catalog, CatalogKind, Netease, SignInRequired};

const FRESH: Duration = Duration::from_secs(75);
const LYRIC_FRESH: Duration = Duration::from_secs(7 * 86_400);
const BACKOFF: Duration = Duration::from_secs(15);
const LIKE_SYNC_GRACE: Duration = Duration::from_secs(30);
const MAX_MEMORY_ENTRIES: usize = 64;
const DAILY_TRACKS: usize = 30;

#[derive(Clone)]
pub struct Library {
    pub artwork: artwork::Artwork,
    netease: Netease,
    storage: Storage,
    entries: Arc<Mutex<HashMap<Key, Entry>>>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Key(u64, Content);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum Content {
    Songs(Source),
    Catalog(CatalogKind, usize),
    ArtistTracks(u64, usize),
    Lyrics(u64),
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
enum Items {
    Songs(Arc<Vec<Media>>),
    Catalog(Arc<Catalog>),
    Lyrics(Arc<Vec<Lyric>>),
    ArtistTracks(Arc<Catalog<Media>>),
}

#[derive(Clone, Serialize, Deserialize)]
struct Snapshot {
    revision: u64,
    items: Items,
}

impl Snapshot {
    fn daily_tracks_today(&self) -> Option<&Arc<Vec<Media>>> {
        let Items::Songs(tracks) = &self.items else {
            return None;
        };
        (recommendation_day(self.revision) == recommendation_day(timestamp())).then_some(tracks)
    }
}

pub struct LibraryView<T> {
    pub data: Arc<T>,
    pub revision: u64,
    pub refreshing: bool,
    pub error: Option<String>,
}

struct Entry {
    snapshot: Option<Snapshot>,
    used: Instant,
    next_refresh: Instant,
    refreshing: bool,
    error: Option<String>,
    attempt: u64,
    changed: watch::Sender<()>,
    recent_likes: Vec<LikeChange>,
}

struct LikeChange {
    media: Media,
    liked: bool,
    until: Instant,
}

impl Library {
    pub fn new(netease: Netease, storage: Storage) -> Self {
        Self {
            artwork: artwork::Artwork::new(storage.artwork_cache_dir()),
            netease,
            storage,
            entries: Default::default(),
        }
    }

    pub async fn songs(&self, source: &Source) -> Result<Arc<Vec<Media>>> {
        Ok(self.tracks(source, false).await?.data)
    }

    pub async fn tracks(&self, source: &Source, refresh: bool) -> Result<LibraryView<Vec<Media>>> {
        let content = Content::Songs(source.clone());
        let key = Key(self.owner(&content)?, content);
        let (snapshot, refreshing, error) = self.read(key, refresh).await?;
        let Items::Songs(data) = snapshot.items else {
            unreachable!()
        };
        Ok(LibraryView {
            data,
            revision: snapshot.revision,
            refreshing,
            error,
        })
    }

    pub async fn catalog(
        &self,
        kind: CatalogKind,
        offset: usize,
        refresh: bool,
    ) -> Result<LibraryView<Catalog>> {
        let key = Key(self.account()?, Content::Catalog(kind, offset));
        let (snapshot, refreshing, error) = self.read(key, refresh).await?;
        let Items::Catalog(data) = snapshot.items else {
            unreachable!()
        };
        Ok(LibraryView {
            data,
            revision: snapshot.revision,
            refreshing,
            error,
        })
    }

    pub async fn artist_tracks(
        &self,
        id: u64,
        offset: usize,
        refresh: bool,
    ) -> Result<LibraryView<Catalog<Media>>> {
        let content = Content::ArtistTracks(id, offset);
        let key = Key(self.owner(&content)?, content);
        let (snapshot, refreshing, error) = self.read(key, refresh).await?;
        let Items::ArtistTracks(data) = snapshot.items else {
            unreachable!()
        };
        Ok(LibraryView {
            data,
            revision: snapshot.revision,
            refreshing,
            error,
        })
    }

    pub async fn first_like(&self) -> Result<Option<Media>> {
        let key = Key(self.account()?, Content::Songs(Source::Likes));
        let snapshot = {
            let mut entries = self.entries.lock().await;
            let entry = self.entry(&mut entries, &key);
            entry.snapshot.clone()
        };
        if let Some(Snapshot {
            items: Items::Songs(items),
            ..
        }) = snapshot
        {
            return Ok(items.first().cloned());
        }
        self.netease.newest_like().await
    }

    pub async fn lyrics(&self, id: u64) -> Result<Arc<Vec<Lyric>>> {
        let key = self.lyric_key(id);
        let (snapshot, _, _) = self.read(key, false).await?;
        let Items::Lyrics(lines) = snapshot.items else {
            unreachable!()
        };
        Ok(lines)
    }

    pub async fn cached_lyrics(&self, id: u64) -> Option<Arc<Vec<Lyric>>> {
        let key = self.lyric_key(id);
        let mut entries = self.entries.lock().await;
        match &self.entry(&mut entries, &key).snapshot.as_ref()?.items {
            Items::Lyrics(lines) => Some(lines.clone()),
            _ => None,
        }
    }

    pub async fn prefetch_details(&self, track: &Media) {
        use crate::network::Resource;
        let background = self.prefetched();
        let artwork = async {
            if let Some(id) = self.artwork.identify(track.cover.as_deref()) {
                let _ = self.artwork.get(&id, &background.netease.transport).await;
            }
        };
        let lyrics = async {
            if track.kind == MediaKind::Song
                && let Ok(_permit) = background.netease.transport.prefetch(Resource::Api).await
            {
                let _ = background.lyrics(track.id).await;
            }
        };
        tokio::join!(artwork, lyrics);
    }

    pub fn prefetched(&self) -> Self {
        let mut library = self.clone();
        library.netease.transport = library
            .netease
            .transport
            .prioritized(crate::network::Priority::Prefetch);
        library
    }

    pub async fn artwork_bytes(&self, id: &str) -> Option<axum::body::Bytes> {
        let transport = self
            .netease
            .transport
            .prioritized(crate::network::Priority::Prefetch);
        self.artwork
            .get(id, &transport)
            .await
            .ok()
            .flatten()
            .map(|image| image.bytes)
    }

    fn lyric_key(&self, id: u64) -> Key {
        Key(self.account().unwrap_or_default(), Content::Lyrics(id))
    }

    fn owner(&self, content: &Content) -> Result<u64> {
        match content {
            Content::Lyrics(_)
            | Content::ArtistTracks(..)
            | Content::Songs(Source::Album(_) | Source::Playlist(_))
            | Content::Catalog(CatalogKind::ArtistAlbums(_), _) => {
                Ok(self.account().unwrap_or_default())
            }
            _ => self.account(),
        }
    }

    fn account(&self) -> Result<u64> {
        self.netease
            .profile()
            .map(|value| value.id)
            .ok_or_else(|| SignInRequired.into())
    }

    fn entry<'a>(&self, entries: &'a mut HashMap<Key, Entry>, key: &Key) -> &'a mut Entry {
        if !entries.contains_key(key) {
            while entries.len() >= MAX_MEMORY_ENTRIES {
                let oldest = entries
                    .iter()
                    .filter(|(_, entry)| !entry.refreshing && entry.changed.receiver_count() == 0)
                    .min_by_key(|(_, entry)| entry.used)
                    .map(|(key, _)| key.clone());
                let Some(oldest) = oldest else { break };
                entries.remove(&oldest);
            }
        }
        let entry = entries.entry(key.clone()).or_insert_with(|| Entry {
            snapshot: self.storage.library_cache(&key.filename()).or_else(|| {
                if key.1 != Content::Songs(Source::Likes) {
                    return None;
                }
                let queue = self.storage.playback();
                (queue.account_id == Some(key.0)
                    && queue.source == Some(Source::Likes)
                    && queue.items.len() > 1)
                    .then(|| Snapshot {
                        revision: timestamp(),
                        items: Items::Songs(queue.items),
                    })
            }),
            next_refresh: Instant::now(),
            used: Instant::now(),
            refreshing: false,
            error: None,
            attempt: 0,
            changed: watch::channel(()).0,
            recent_likes: Vec::new(),
        });
        entry.used = Instant::now();
        entry
    }

    async fn read(&self, key: Key, mut force: bool) -> Result<(Snapshot, bool, Option<String>)> {
        loop {
            ensure!(self.owner(&key.1)? == key.0, "账号已切换，请重新打开曲库");
            let mut entries = self.entries.lock().await;
            let entry = self.entry(&mut entries, &key);
            let daily = key.1 == Content::Songs(Source::Daily);
            let today = entry
                .snapshot
                .as_ref()
                .filter(|_| daily)
                .and_then(Snapshot::daily_tracks_today);
            let complete = today.is_some_and(|tracks| tracks.len() >= DAILY_TRACKS);
            let new_day = daily && entry.snapshot.is_some() && today.is_none();
            let due = Instant::now() >= entry.next_refresh || (new_day && entry.error.is_none());
            if !entry.refreshing && (force || (!complete && due)) {
                entry.refreshing = true;
                entry.error = None;
                entry.attempt = entry.attempt.wrapping_add(1);
                let attempt = entry.attempt;
                let library = self.clone();
                let key = key.clone();
                let previous = entry.snapshot.clone();
                tokio::spawn(async move { library.refresh(key, attempt, previous).await });
            }
            force = false;
            if let Some(snapshot) = &entry.snapshot
                && (!new_day || !entry.refreshing)
            {
                return Ok((snapshot.clone(), entry.refreshing, entry.error.clone()));
            }
            if let Some(error) = &entry.error {
                return Err(anyhow!(error.clone()));
            }
            let mut changed = entry.changed.subscribe();
            drop(entries);
            changed.changed().await?;
        }
    }

    async fn refresh(&self, key: Key, attempt: u64, previous: Option<Snapshot>) {
        let mut current = self.fetch(&key.1, previous.as_ref()).await;
        if current
            .as_ref()
            .is_err_and(|error| error.is::<Interrupted>())
        {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let same_attempt = self
                .entries
                .lock()
                .await
                .get(&key)
                .is_some_and(|entry| entry.attempt == attempt);
            if same_attempt && self.owner(&key.1).ok() == Some(key.0) {
                current = self.fetch(&key.1, previous.as_ref()).await;
            }
        }
        let mut entries = self.entries.lock().await;
        let Some(entry) = entries
            .get_mut(&key)
            .filter(|entry| entry.attempt == attempt)
        else {
            return;
        };
        entry.refreshing = false;
        if self.owner(&key.1).ok() != Some(key.0) {
            entry.next_refresh = Instant::now();
        } else {
            match current {
                Ok(mut items) => {
                    if let Items::Songs(tracks) = &mut items
                        && key.1 == Content::Songs(Source::Likes)
                    {
                        entry.reconcile_likes(Arc::make_mut(tracks));
                    }
                    if entry.snapshot.as_ref().is_none_or(|snapshot| {
                        snapshot.items != items
                            || (key.1 == Content::Songs(Source::Daily)
                                && snapshot.daily_tracks_today().is_none())
                    }) {
                        let snapshot = Snapshot {
                            revision: revision(entry),
                            items,
                        };
                        entry.snapshot = Some(snapshot);
                    }
                    if let Some(snapshot) = &entry.snapshot
                        && let Err(error) =
                            self.storage.save_library_cache(&key.filename(), snapshot)
                    {
                        eprintln!("Longa: {error:#}");
                    }
                    entry.error = None;
                    let fresh = if matches!(key.1, Content::Lyrics(_)) {
                        LYRIC_FRESH
                    } else {
                        FRESH
                    };
                    entry.next_refresh = Instant::now() + fresh;
                }
                Err(error) => {
                    entry.error = Some(error.to_string());
                    entry.next_refresh = Instant::now() + BACKOFF;
                }
            }
        }
        entry.changed.send_replace(());
    }

    async fn fetch(&self, key: &Content, previous: Option<&Snapshot>) -> Result<Items> {
        Ok(match key {
            Content::Songs(Source::Likes) => {
                let cached = match previous.map(|snapshot| &snapshot.items) {
                    Some(Items::Songs(tracks)) => tracks.as_slice(),
                    _ => &[],
                };
                Items::Songs(Arc::new(self.netease.liked_tracks(cached).await?))
            }
            Content::Songs(Source::Daily) => {
                let tracks = self.netease.songs(&Source::Daily).await?;
                Items::Songs(match previous.and_then(Snapshot::daily_tracks_today) {
                    Some(cached) if cached.len() >= tracks.len() => cached.clone(),
                    _ => Arc::new(tracks),
                })
            }
            Content::Songs(source) => Items::Songs(Arc::new(self.netease.songs(source).await?)),
            Content::Catalog(kind, offset) => {
                Items::Catalog(Arc::new(self.netease.catalog(*kind, *offset).await?))
            }
            Content::Lyrics(id) => Items::Lyrics(Arc::new(self.netease.lyrics(*id).await?)),
            Content::ArtistTracks(id, offset) => {
                Items::ArtistTracks(Arc::new(self.netease.artist_tracks(*id, *offset).await?))
            }
        })
    }

    pub async fn record_like(&self, account: u64, media: &Media, liked: bool) {
        let key = Key(account, Content::Songs(Source::Likes));
        let mut entries = self.entries.lock().await;
        if self.account().ok() != Some(account) {
            return;
        }
        let entry = self.entry(&mut entries, &key);
        entry.stale();
        let now = Instant::now();
        entry
            .recent_likes
            .retain(|change| change.media.id != media.id && change.until > now);
        let change = LikeChange {
            media: media.clone(),
            liked,
            until: now + LIKE_SYNC_GRACE,
        };
        if let Some(Snapshot {
            items: Items::Songs(items),
            ..
        }) = &entry.snapshot
        {
            let mut songs = items.as_ref().clone();
            if liked {
                songs.retain(|track| track.id != media.id);
            }
            change.apply(&mut songs);
            let snapshot = Snapshot {
                revision: revision(entry),
                items: Items::Songs(Arc::new(songs)),
            };
            if let Err(error) = self.storage.save_library_cache(&key.filename(), &snapshot) {
                eprintln!("Longa: {error:#}");
            }
            entry.snapshot = Some(snapshot);
        }
        entry.recent_likes.push(change);
    }

    pub async fn invalidate(&self) {
        self.entries
            .lock()
            .await
            .values_mut()
            .for_each(Entry::stale);
    }
}

impl Entry {
    fn reconcile_likes(&mut self, tracks: &mut Vec<Media>) {
        let now = Instant::now();
        self.recent_likes.retain(|change| change.until > now);
        for change in &self.recent_likes {
            change.apply(tracks);
        }
    }

    fn stale(&mut self) {
        self.refreshing = false;
        self.next_refresh = Instant::now();
        self.error = None;
        self.attempt = self.attempt.wrapping_add(1);
        self.changed.send_replace(());
    }
}

impl LikeChange {
    fn apply(&self, tracks: &mut Vec<Media>) {
        if self.liked {
            if !tracks.iter().any(|track| track.id == self.media.id) {
                tracks.insert(0, self.media.clone());
            }
        } else {
            tracks.retain(|track| track.id != self.media.id);
        }
    }
}

impl Key {
    fn filename(&self) -> String {
        if self.1 == Content::Songs(Source::Daily) {
            return format!("{}-daily-mobile.json", self.0);
        }
        let hash = Sha256::digest(format!("{:?}", self.1));
        format!("{}-{}.json", self.0, hex::encode(hash))
    }
}

fn revision(entry: &Entry) -> u64 {
    let time = timestamp();
    entry.snapshot.as_ref().map_or(time, |snapshot| {
        time.max(snapshot.revision.saturating_add(1))
    })
}

fn recommendation_day(timestamp_ms: u64) -> u64 {
    const DAY_MS: u64 = 86_400_000;
    const RESET_UTC_MS: u64 = 22 * 3_600_000;
    timestamp_ms.saturating_add(DAY_MS - RESET_UTC_MS) / DAY_MS
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
