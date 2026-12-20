use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use cbc::cipher::{BlockModeEncrypt, KeyInit, KeyIvInit, block_padding::Pkcs7};
use futures_util::{StreamExt, TryStreamExt, stream};
use md5::{Digest, Md5};
use num_bigint::BigUint;
use rand::seq::IndexedRandom;
use reqwest::header::{COOKIE, HeaderMap, REFERER, SET_COOKIE, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{
    model::{Artist, Collection, Lyric, Media, MediaKind, Preview, Quality, Source},
    network::{Interrupted, NoSystemProxy, Transport, retryable_status},
    storage::credentials,
};

const SITE: &str = "https://music.163.com";
const INTERFACE: &str = "https://interface.music.163.com";

#[derive(Clone, Debug)]
pub struct SignInRequired;
impl std::fmt::Display for SignInRequired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("请登录网易云音乐")
    }
}
impl std::error::Error for SignInRequired {}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Profile {
    pub id: u64,
    pub name: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Session {
    profile: Profile,
    cookie: String,
}

#[derive(Clone, Default, Serialize)]
pub struct QrState {
    pub status: QrStatus,
    pub image: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QrStatus {
    #[default]
    Idle,
    Waiting,
    Scanned,
    Confirmed,
    Expired,
    Failed,
}

#[derive(Clone)]
pub struct Netease {
    pub transport: Transport,
    inner: Arc<Inner>,
}

struct Inner {
    session: Mutex<Option<Session>>,
    changes: watch::Sender<Option<u64>>,
    qr: watch::Sender<QrState>,
    qr_work: tokio::sync::Mutex<CancellationToken>,
    device_id: String,
}

enum Protocol {
    Web,
    WebIos,
    Eapi(&'static str),
}

impl Protocol {
    const APP: Self = Self::Eapi(INTERFACE);
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Catalog<T = Collection> {
    pub items: Vec<T>,
    pub more: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum CatalogKind {
    Podcasts,
    Playlists,
    CreatedPlaylists,
    Albums,
    ArtistAlbums(u64),
}

pub const SEARCH_LIMIT: usize = 30;
pub const MAX_SEARCH_RESULTS: usize = 300;
pub const ARTIST_TRACKS_LIMIT: usize = 75;

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchKind {
    #[default]
    Songs,
    Albums,
    Playlists,
    Artists,
}

pub enum SearchItems {
    Songs(Vec<Media>),
    Collections(Vec<Collection>),
}

pub struct StreamLocation {
    pub url: Url,
    pub transport: Transport,
    pub extension: Option<String>,
    pub preview: Option<Preview>,
    pub length: Option<u64>,
}

#[derive(Debug)]
pub enum MediaUnavailable {
    NoSource,
    NotFound,
    Region,
}

impl std::fmt::Display for MediaUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoSource | Self::NotFound => "暂无可播音源",
            Self::Region => "这首歌在当前地区不可播放",
        })
    }
}

impl std::error::Error for MediaUnavailable {}

impl Netease {
    pub fn new(transport: Transport) -> Result<Self> {
        let session: Option<Session> = match credentials::read(credentials::ACCOUNT) {
            Ok(Some(raw)) => serde_json::from_str(&raw).ok(),
            Ok(None) => None,
            Err(error) => {
                eprintln!("Longa: 无法读取账号凭据：{error}");
                None
            }
        };
        let (changes, _) = watch::channel(session.as_ref().map(|value| value.profile.id));
        let (qr, _) = watch::channel(QrState::default());
        Ok(Self {
            transport,
            inner: Arc::new(Inner {
                session: Mutex::new(session),
                changes,
                qr,
                qr_work: tokio::sync::Mutex::new(CancellationToken::new()),
                device_id: token(24)?,
            }),
        })
    }

    pub fn profile(&self) -> Option<Profile> {
        self.inner
            .session
            .lock()
            .unwrap()
            .as_ref()
            .map(|value| value.profile.clone())
    }

    pub fn subscribe(&self) -> watch::Receiver<Option<u64>> {
        self.inner.changes.subscribe()
    }

    pub fn qr(&self) -> QrState {
        self.inner.qr.borrow().clone()
    }

    fn session(&self) -> Option<Session> {
        self.inner.session.lock().unwrap().clone()
    }

    fn account(&self) -> Result<Session> {
        self.session().ok_or_else(|| SignInRequired.into())
    }

    fn save_session(&self, session: Option<Session>) -> Result<()> {
        match &session {
            Some(session) => {
                credentials::write(credentials::ACCOUNT, &serde_json::to_string(session)?)
                    .context("无法保存网易云凭据")?;
            }
            None => credentials::delete(credentials::ACCOUNT).context("无法清除网易云凭据")?,
        }
        let account = session.as_ref().map(|value| value.profile.id);
        *self.inner.session.lock().unwrap() = session;
        self.inner.changes.send_replace(account);
        Ok(())
    }

    pub async fn import_cookie(&self, pasted: &str) -> Result<Profile> {
        let mut work = self.inner.qr_work.lock().await;
        let session = self.verify_cookie(clean_cookie(pasted)?).await?;
        self.save_session(Some(session.clone()))?;
        work.cancel();
        *work = CancellationToken::new();
        self.inner.qr.send_replace(QrState::default());
        Ok(session.profile)
    }

    pub async fn logout(&self) -> Result<()> {
        let mut work = self.inner.qr_work.lock().await;
        work.cancel();
        *work = CancellationToken::new();
        self.inner.qr.send_replace(QrState::default());
        let previous = self.session();
        self.save_session(None)?;
        if let Some(previous) = previous {
            let client = self.clone();
            tokio::spawn(async move {
                let _ = client
                    .call(
                        Protocol::APP,
                        "/api/logout",
                        json!({}),
                        Some(&previous.cookie),
                    )
                    .await;
            });
        }
        Ok(())
    }

    pub async fn start_qr(&self) -> Result<QrState> {
        let mut work = self.inner.qr_work.lock().await;
        work.cancel();
        *work = CancellationToken::new();
        let cancellation = work.clone();
        let response = self
            .call(
                Protocol::APP,
                "/api/login/qrcode/unikey",
                json!({"type": 3}),
                None,
            )
            .await?;
        let key = response
            .get("unikey")
            .and_then(Value::as_str)
            .context("网易云未返回二维码")?
            .to_owned();
        let mut target = Url::parse("https://music.163.com/login")?;
        target.query_pairs_mut().append_pair("codekey", &key);
        let image = format!(
            "data:image/png;base64,{}",
            STANDARD.encode(qr_image(target.as_str())?)
        );
        self.set_qr(QrStatus::Waiting, Some(image.clone()), None);
        let client = self.clone();
        tokio::spawn(async move {
            if let Err(error) = client.poll_qr(key, image, cancellation.clone()).await
                && !cancellation.is_cancelled()
            {
                client.set_qr(QrStatus::Failed, None, Some(error.to_string()));
            }
        });
        Ok(self.qr())
    }

    fn set_qr(&self, status: QrStatus, image: Option<String>, error: Option<String>) {
        self.inner.qr.send_replace(QrState {
            status,
            image,
            error,
        });
    }

    async fn poll_qr(
        &self,
        key: String,
        image: String,
        cancellation: CancellationToken,
    ) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            let result = tokio::select! {
                _ = cancellation.cancelled() => return Ok(()),
                result = async {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    self.request(
                        Protocol::APP, "/api/login/qrcode/client/login",
                        json!({"key": key, "type": 3}), None,
                    ).await
                } => result?,
            };
            if cancellation.is_cancelled() {
                return Ok(());
            }
            let (body, cookies) = result;
            if Instant::now() >= deadline || number(&body["code"]) == Some(800) {
                self.set_qr(QrStatus::Expired, None, None);
                return Ok(());
            }
            match number(&body["code"]) {
                Some(801) => self.set_qr(QrStatus::Waiting, Some(image.clone()), None),
                Some(802) => self.set_qr(QrStatus::Scanned, Some(image.clone()), None),
                Some(803) => {
                    let values = cookies
                        .iter()
                        .filter_map(|value| value.split(';').next())
                        .collect::<Vec<_>>()
                        .join("; ");
                    let cookie = clean_cookie(&values)
                        .or_else(|_| clean_cookie(body["cookie"].as_str().unwrap_or("")))
                        .context("扫码授权后未收到登录凭据")?;
                    let session = self.verify_cookie(cookie).await?;
                    let _work = self.inner.qr_work.lock().await;
                    if !cancellation.is_cancelled() {
                        self.save_session(Some(session))?;
                        self.set_qr(QrStatus::Confirmed, None, None);
                    }
                    return Ok(());
                }
                _ => bail!("网易云暂时无法确认扫码状态，请重新生成二维码"),
            }
        }
    }

    async fn verify_cookie(&self, cookie: String) -> Result<Session> {
        let result = self
            .call(
                Protocol::Web,
                "/api/nuser/account/get",
                json!({}),
                Some(&cookie),
            )
            .await?;
        let profile = &result["profile"];
        let id = number(&profile["userId"])
            .filter(|id| *id != 0)
            .context("登录凭据已失效，请重新登录")?;
        let name = text(&profile["nickname"])
            .unwrap_or("网易云音乐")
            .to_owned();
        Ok(Session {
            profile: Profile { id, name },
            cookie,
        })
    }

    pub async fn liked_ids(&self) -> Result<Vec<u64>> {
        let user = self.account()?;
        self.liked_ids_for(&user).await
    }

    async fn liked_ids_for(&self, user: &Session) -> Result<Vec<u64>> {
        let body = self
            .call(
                Protocol::APP,
                "/api/song/like/get",
                json!({"uid": user.profile.id}),
                Some(&user.cookie),
            )
            .await?;
        Ok(body["ids"]
            .as_array()
            .context("网易云未返回喜欢曲目的编号")?
            .iter()
            .filter_map(number)
            .collect())
    }

    pub async fn set_like(&self, account: u64, id: u64, like: bool) -> Result<()> {
        let user = self.account()?;
        ensure!(user.profile.id == account, "账号已切换，请刷新列表");
        let (response, _) = self
            .request(
                Protocol::APP,
                "/api/song/like",
                json!({"trackId": id, "userid": user.profile.id, "like": like}),
                Some(&user.cookie),
            )
            .await?;
        check_response_code(response_code(&response).context("网易云未确认喜欢操作")?)
    }

    async fn user_playlists(&self, user: &Session, offset: usize) -> Result<Value> {
        self.call(
            Protocol::Web,
            "/api/user/playlist",
            json!({"uid": user.profile.id, "limit": 50, "offset": offset, "includeVideo": false}),
            Some(&user.cookie),
        )
        .await
    }

    async fn likes_playlist(&self, user: &Session) -> Result<u64> {
        self.user_playlists(user, 0).await?["playlist"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| {
                number(&item["specialType"]) == Some(5)
                    && playlist_owner(item) == Some(user.profile.id)
            })
            .and_then(|item| number(&item["id"]))
            .context("找不到你的喜欢歌单")
    }

    pub async fn newest_like(&self) -> Result<Option<Media>> {
        let user = self.account()?;
        let ids = self.ordered_liked_ids(&user).await?;
        let Some(id) = ids.first().copied() else {
            return Ok(None);
        };
        Ok(self
            .details(vec![id], Some(&user.cookie))
            .await?
            .into_iter()
            .next())
    }

    async fn ordered_liked_ids(&self, user: &Session) -> Result<Vec<u64>> {
        let playlist = async {
            let pid = self.likes_playlist(user).await?;
            self.playlist_refs(pid, Some(&user.cookie), true).await
        };
        let (mut playlist, likes) = tokio::try_join!(playlist, self.liked_ids_for(user))?;
        let mut seen = HashSet::with_capacity(playlist.len().max(likes.len()));
        playlist.retain(|id| seen.insert(*id));
        let mut ordered: Vec<_> = likes.into_iter().filter(|id| seen.insert(*id)).collect();
        ordered.extend(playlist);
        Ok(ordered)
    }

    pub(super) async fn liked_tracks(&self, previous: &[Media]) -> Result<Vec<Media>> {
        let user = self.account()?;
        let ids = self.ordered_liked_ids(&user).await?;
        let mut details: HashMap<_, _> = self
            .details(ids.clone(), Some(&user.cookie))
            .await?
            .into_iter()
            .map(|track| (track.id, track))
            .collect();
        let cached: HashMap<_, _> = previous.iter().map(|track| (track.id, track)).collect();
        Ok(ids
            .into_iter()
            .filter_map(|id| {
                let cached = cached.get(&id).copied();
                let Some(mut track) = details.remove(&id) else {
                    return cached.cloned();
                };
                if let Some(old) = cached
                    && let (Some(current), Some(previous)) = (&track.cover, &old.cover)
                    && current != previous
                    && super::artwork::same_artwork(current, previous)
                {
                    track.cover.clone_from(&old.cover);
                }
                Some(track)
            })
            .collect())
    }

    pub async fn songs(&self, source: &Source) -> Result<Vec<Media>> {
        let user = self.session();
        let cookie = user.as_ref().map(|user| user.cookie.as_str());
        if user.is_none()
            && !matches!(
                source,
                Source::Playlist(_) | Source::Album(_) | Source::Artist(_)
            )
        {
            return Err(SignInRequired.into());
        }
        let tracks = match source {
            Source::Likes => return self.liked_tracks(&[]).await,
            Source::Playlist(pid) => {
                return self
                    .details(self.playlist_refs(*pid, cookie, false).await?, cookie)
                    .await;
            }
            Source::Daily => self.daily_songs(cookie).await?,
            Source::Fm => {
                let body = self
                    .call(Protocol::Web, "/api/v1/radio/get", json!({}), cookie)
                    .await?;
                rows(&body["data"])
                    .iter()
                    .filter_map(|value| song(unwrapped_song(value)))
                    .collect()
            }
            Source::Album(id) => {
                let body = self
                    .call(
                        Protocol::Web,
                        &format!("/api/v1/album/{id}"),
                        json!({}),
                        cookie,
                    )
                    .await?;
                rows(&body["songs"]).iter().filter_map(song).collect()
            }
            Source::Podcast(id) => {
                let mut episodes = Vec::new();
                loop {
                    let body = self.call(Protocol::Eapi(SITE), "/api/v1/dj/program/byradio",
                        json!({"radioId": id, "limit": 50, "offset": episodes.len(), "asc": false}), cookie).await?;
                    let batch = rows(&body["programs"]);
                    let offset = episodes.len();
                    episodes.extend(batch.iter().map(episode));
                    if !body["more"].as_bool().unwrap_or(false)
                        || batch.is_empty()
                        || offset >= 9_950
                    {
                        break;
                    }
                }
                episodes.into_iter().flatten().collect()
            }
            Source::Artist(_) | Source::Search | Source::Heart => {
                bail!("这个播放列表由当前队列提供")
            }
        };
        Ok(tracks)
    }

    async fn daily_songs(&self, cookie: Option<&str>) -> Result<Vec<Media>> {
        let mut tracks = self.daily_batch(cookie).await?;
        for delay in [200, 500] {
            if tracks.len() >= super::DAILY_TRACKS {
                break;
            }
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let Ok(candidate) = self.daily_batch(cookie).await else {
                break;
            };
            if candidate.len() > tracks.len() {
                tracks = candidate;
            }
        }
        Ok(tracks)
    }

    async fn daily_batch(&self, cookie: Option<&str>) -> Result<Vec<Media>> {
        let body = self
            .call(
                Protocol::WebIos,
                "/api/v3/discovery/recommend/songs",
                json!({"afresh": false}),
                cookie,
            )
            .await?;
        let songs = body["data"]["dailySongs"]
            .as_array()
            .filter(|songs| !songs.is_empty())
            .context("网易云未返回每日推荐列表")?;
        songs
            .iter()
            .map(|track| song(track).context("网易云返回了不完整的每日推荐曲目"))
            .collect()
    }

    pub async fn search(
        &self,
        query: &str,
        kind: SearchKind,
        offset: usize,
    ) -> Result<(SearchItems, Option<usize>)> {
        let (kind_code, field, count) = match kind {
            SearchKind::Songs => (1, "songs", "songCount"),
            SearchKind::Albums => (10, "albums", "albumCount"),
            SearchKind::Playlists => (1000, "playlists", "playlistCount"),
            SearchKind::Artists => (100, "artists", "artistCount"),
        };
        let user = self.session();
        let body = self
            .call(
                Protocol::APP,
                "/api/cloudsearch/pc",
                json!({"s": query, "type": kind_code, "limit": SEARCH_LIMIT, "offset": offset, "total": true}),
                user.as_ref().map(|user| user.cookie.as_str()),
            )
            .await?;
        let result = &body["result"];
        let batch = rows(&result[field]);
        let next = offset + SEARCH_LIMIT;
        let has_more = !batch.is_empty()
            && next < MAX_SEARCH_RESULTS
            && number(&result[count])
                .map_or(batch.len() >= SEARCH_LIMIT, |total| total > next as u64);
        let items = match kind {
            SearchKind::Songs => SearchItems::Songs(batch.iter().filter_map(song).collect()),
            SearchKind::Albums | SearchKind::Playlists | SearchKind::Artists => {
                SearchItems::Collections(batch.iter().filter_map(search_collection).collect())
            }
        };
        Ok((items, has_more.then_some(next)))
    }

    pub async fn song_details(&self, ids: Vec<u64>) -> Result<Vec<Media>> {
        let user = self.session();
        self.details(ids, user.as_ref().map(|user| user.cookie.as_str()))
            .await
    }

    pub async fn artist_tracks(&self, id: u64, offset: usize) -> Result<Catalog<Media>> {
        let user = self.session();
        let body = self
            .call(
                Protocol::APP,
                "/api/v1/artist/songs",
                json!({"id": id, "private_cloud": "false", "work_type": 1,
                "order": "hot", "limit": ARTIST_TRACKS_LIMIT, "offset": offset}),
                user.as_ref().map(|user| user.cookie.as_str()),
            )
            .await?;
        let batch = rows(&body["songs"]);
        Ok(Catalog {
            items: batch.iter().filter_map(song).collect(),
            more: !batch.is_empty() && has_more(&body),
        })
    }

    pub async fn heart(&self, previous_seed: Option<u64>) -> Result<(u64, Vec<Media>)> {
        let user = self.account()?;
        let (pid, mut likes) =
            tokio::try_join!(self.likes_playlist(&user), self.liked_ids_for(&user))?;
        if likes.len() > 1
            && let Some(previous) = previous_seed
        {
            likes.retain(|id| *id != previous);
        }
        let seed = *likes
            .choose(&mut rand::rng())
            .context("先喜欢一首歌，再开启心动模式")?;
        let body = self.call(Protocol::APP, "/api/playmode/intelligence/list",
            json!({"songId": seed, "playlistId": pid, "startMusicId": seed, "type": "fromPlayOne", "count": 1}),
            Some(&user.cookie)).await?;
        let items: Vec<_> = rows(&body["data"])
            .iter()
            .filter_map(|value| song(unwrapped_song(value)))
            .collect();
        ensure!(!items.is_empty(), "暂时没有心动推荐");
        Ok((seed, items))
    }

    async fn playlist_refs(
        &self,
        pid: u64,
        cookie: Option<&str>,
        newest: bool,
    ) -> Result<Vec<u64>> {
        let body = self
            .call(
                Protocol::APP,
                "/api/v6/playlist/detail",
                json!({"id": pid, "n": 100_000, "s": 0}),
                cookie,
            )
            .await?;
        let playlist = &body["playlist"];
        ensure!(playlist.is_object(), "网易云未返回歌单详情");
        let mut items: Vec<_> = rows(&playlist["trackIds"])
            .iter()
            .filter_map(|value| {
                Some((
                    number(&value["id"]).or_else(|| number(value))?,
                    number(&value["at"]).unwrap_or_default(),
                ))
            })
            .collect();
        if items.is_empty() {
            items = rows(&playlist["tracks"])
                .iter()
                .filter_map(|value| Some((number(&value["id"])?, 0)))
                .collect();
        }
        if newest {
            let mut dated: Vec<_> = items
                .iter()
                .copied()
                .filter(|&(_, time)| time != 0)
                .collect();
            dated.sort_by_key(|&(_, timestamp)| std::cmp::Reverse(timestamp));
            for (slot, track) in items.iter_mut().filter(|(_, time)| *time != 0).zip(dated) {
                *slot = track;
            }
        }
        Ok(items.into_iter().map(|(id, _)| id).collect())
    }

    async fn details(&self, ids: Vec<u64>, cookie: Option<&str>) -> Result<Vec<Media>> {
        let batches: Vec<_> = ids.chunks(150).map(<[u64]>::to_vec).collect();
        let calls = stream::iter(batches.into_iter().map(|batch| async move {
            let queries: Vec<_> = batch.iter().map(|id| json!({"id": id})).collect();
            let body = self
                .call(
                    Protocol::Web,
                    "/api/v3/song/detail",
                    json!({"c": serde_json::to_string(&queries)?}),
                    cookie,
                )
                .await?;
            let restricted: HashSet<_> = rows(&body["privileges"])
                .iter()
                .filter(|privilege| privilege["toast"].as_bool() == Some(true))
                .filter_map(|privilege| number(&privilege["id"]))
                .collect();
            let by_id: std::collections::HashMap<_, _> = rows(&body["songs"])
                .iter()
                .filter_map(song)
                .map(|mut media| {
                    media.region_restricted |= restricted.contains(&media.id);
                    (media.id, media)
                })
                .collect();
            Ok::<Vec<Media>, anyhow::Error>(
                batch
                    .iter()
                    .filter_map(|id| by_id.get(id).cloned())
                    .collect(),
            )
        }));
        let batches: Vec<_> = calls.buffered(3).try_collect().await?;
        Ok(batches.into_iter().flatten().collect())
    }

    pub async fn catalog(&self, kind: CatalogKind, offset: usize) -> Result<Catalog> {
        let user = self.session();
        let cookie = user.as_ref().map(|user| user.cookie.as_str());
        if user.is_none() && !matches!(kind, CatalogKind::ArtistAlbums(_)) {
            return Err(SignInRequired.into());
        }
        let (body, field) = match kind {
            CatalogKind::Podcasts => (
                self.call(
                    Protocol::Web,
                    "/api/djradio/get/subed",
                    json!({"limit": 30, "offset": offset, "total": true}),
                    cookie,
                )
                .await?,
                "djRadios",
            ),
            CatalogKind::Albums => (
                self.call(
                    Protocol::Web,
                    "/api/album/sublist",
                    json!({"limit": 30, "offset": offset, "total": true}),
                    cookie,
                )
                .await?,
                "data",
            ),
            CatalogKind::Playlists | CatalogKind::CreatedPlaylists => (
                self.user_playlists(user.as_ref().ok_or(SignInRequired)?, offset)
                    .await?,
                "playlist",
            ),
            CatalogKind::ArtistAlbums(id) => (
                self.call(
                    Protocol::Web,
                    &format!("/api/artist/albums/{id}"),
                    json!({"limit": 30, "offset": offset, "total": true}),
                    cookie,
                )
                .await?,
                "hotAlbums",
            ),
        };
        let account = user.as_ref().map(|user| user.profile.id);
        let items = rows(&body[field])
            .iter()
            .filter(|item| match kind {
                CatalogKind::CreatedPlaylists => {
                    playlist_owner(item) == account && number(&item["specialType"]) != Some(5)
                }
                CatalogKind::Playlists => {
                    item["subscribed"].as_bool().unwrap_or(false) || playlist_owner(item) != account
                }
                _ => true,
            })
            .filter_map(|value| {
                let credit = text(&value["creator"]["nickname"])
                    .or_else(|| text(&value["dj"]["nickname"]))
                    .or_else(|| text(&value["artist"]["name"]))
                    .unwrap_or_default();
                Some(Collection {
                    id: number(&value["id"])?,
                    title: text(&value["name"])?.to_owned(),
                    detail: credit.to_owned(),
                    artists: artist_credits(value),
                    cover: cover(value),
                })
            })
            .collect();
        Ok(Catalog {
            items,
            more: has_more(&body),
        })
    }

    pub async fn lyrics(&self, id: u64) -> Result<Vec<Lyric>> {
        let user = self.session();
        let body = self.call(Protocol::APP, "/api/song/lyric/v1",
            json!({"id": id, "cp": false, "tv": 0, "lv": 0, "rv": 0, "kv": 0, "yv": 0, "ytv": 0, "yrv": 0}),
            user.as_ref().map(|user| user.cookie.as_str())).await?;
        let original = text(&body["lrc"]["lyric"]).unwrap_or_default();
        let translation = parse_lyric(text(&body["tlyric"]["lyric"]).unwrap_or_default());
        let translations: std::collections::HashMap<_, _> = translation
            .into_iter()
            .filter_map(|line| Some((line.time_ms?, line.text)))
            .collect();
        let mut lines = parse_lyric(original);
        for line in &mut lines {
            line.translation = line
                .time_ms
                .and_then(|time| translations.get(&time))
                .cloned();
        }
        Ok(lines)
    }

    pub async fn media_url(&self, track: &Media, quality: Quality) -> Result<StreamLocation> {
        let user = self.session();
        let cookie = user.as_ref().map(|user| user.cookie.as_str());
        let result = self.lookup_media_url(track.id, quality, cookie).await;
        let Some(unavailable) = result
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<MediaUnavailable>())
        else {
            return result;
        };
        let restricted = track.region_restricted || matches!(unavailable, MediaUnavailable::Region);
        if track.kind != MediaKind::Song
            || (!restricted && !matches!(unavailable, MediaUnavailable::NotFound))
        {
            return result;
        }
        let reason = if restricted {
            MediaUnavailable::Region
        } else {
            MediaUnavailable::NotFound
        };
        let Some(transport) = self.transport.for_on_demand_retry() else {
            return Err(reason.into());
        };
        let proxy = Self {
            transport,
            inner: self.inner.clone(),
        };
        proxy
            .lookup_media_url(track.id, quality, cookie)
            .await
            .map_err(|error| {
                if error.is::<NoSystemProxy>() {
                    error.context(reason)
                } else {
                    error
                }
            })
    }

    async fn lookup_media_url(
        &self,
        id: u64,
        quality: Quality,
        cookie: Option<&str>,
    ) -> Result<StreamLocation> {
        let levels = [
            Some(quality),
            (quality != Quality::Standard).then_some(Quality::Standard),
        ];
        let mut preview = None;
        let mut not_found = true;
        for quality in levels.into_iter().flatten() {
            let response = self.request(Protocol::APP, "/api/song/enhance/player/url/v1",
                json!({"ids": format!("[{id}]"), "level": quality.level(), "encodeType": "flac"}),
                cookie).await;
            let body = match response {
                Ok((body, _)) => body,
                Err(_) if preview.is_some() => break,
                Err(error) => return Err(error),
            };
            if restricted_region(&body) {
                return Err(MediaUnavailable::Region.into());
            }
            if let Some(code) = response_code(&body)
                && let Err(error) = check_response_code(code)
            {
                if preview.is_some() {
                    break;
                }
                return Err(error);
            }
            let Some(item) = rows(&body["data"]).first() else {
                not_found = false;
                continue;
            };
            if restricted_region(item) {
                return Err(MediaUnavailable::Region.into());
            }
            let Some(url) = text(&item["url"]) else {
                not_found &= response_code(&body) == Some(200)
                    && response_code(item) == Some(404)
                    && ["message", "msg"]
                        .iter()
                        .all(|&key| text(&body[key]).is_none() && text(&item[key]).is_none());
                continue;
            };
            not_found = false;
            let window = &item["freeTrialInfo"];
            let excerpt = if window.is_null() {
                None
            } else if let (Some(start_ms), Some(end_ms)) = (
                number(&window["start"]).and_then(|seconds| seconds.checked_mul(1000)),
                number(&window["end"]).and_then(|seconds| seconds.checked_mul(1000)),
            ) && start_ms < end_ms
            {
                Some(Preview { start_ms, end_ms })
            } else {
                continue;
            };
            let location = StreamLocation {
                url: Url::parse(url).context("网易云返回了无效的音源地址")?,
                transport: self.transport.clone(),
                extension: text(&item["type"]).map(str::to_owned),
                preview: excerpt,
                length: if excerpt.is_none() {
                    number(&item["size"]).filter(|size| *size > 0)
                } else {
                    None
                },
            };
            if location.preview.is_none() {
                return Ok(location);
            }
            preview.get_or_insert(location);
        }
        preview.ok_or_else(|| {
            if not_found {
                MediaUnavailable::NotFound.into()
            } else {
                MediaUnavailable::NoSource.into()
            }
        })
    }

    async fn call(
        &self,
        protocol: Protocol,
        path: &str,
        data: Value,
        cookie: Option<&str>,
    ) -> Result<Value> {
        let (body, _) = self.request(protocol, path, data, cookie).await?;
        if let Some(code) = response_code(&body) {
            check_response_code(code)?;
        }
        Ok(body)
    }

    async fn request(
        &self,
        protocol: Protocol,
        path: &str,
        mut data: Value,
        cookie: Option<&str>,
    ) -> Result<(Value, Vec<String>)> {
        let mut headers = HeaderMap::new();
        let csrf = cookie
            .and_then(|cookie| cookie_value(cookie, "__csrf"))
            .unwrap_or("");
        let session_cookie = cookie.unwrap_or_default();
        let suffix = path.strip_prefix("/api").context("网易云接口路径无效")?;
        data["e_r"] = json!(false);
        headers.insert(REFERER, format!("{SITE}/").parse()?);
        let (url, form) = match protocol {
            Protocol::Web | Protocol::WebIos => {
                headers.insert(USER_AGENT, "Mozilla/5.0 AppleWebKit/537.36 Longa".parse()?);
                let os = if matches!(protocol, Protocol::WebIos) {
                    "ios"
                } else {
                    "pc"
                };
                headers.insert(
                    COOKIE,
                    format!(
                        "os={os}; deviceId={}; {session_cookie}",
                        self.inner.device_id
                    )
                    .parse()?,
                );
                data["csrf_token"] = json!(csrf);
                (format!("{SITE}/weapi{suffix}"), weapi(&data)?)
            }
            Protocol::Eapi(domain) => {
                headers.insert(USER_AGENT, "Mozilla/5.0 Longa".parse()?);
                let mut device = json!({
                    "os": "pc", "appver": "3.1.17.204416",
                    "osver": "Microsoft-Windows-10-Professional-build-19045-64bit",
                    "channel": "netease", "versioncode": "140",
                    "deviceId": self.inner.device_id, "__csrf": csrf,
                    "requestId": format!("{}_{}", epoch_ms(), token(2)?),
                });
                if let Some(value) = cookie_value(session_cookie, "MUSIC_U") {
                    device["MUSIC_U"] = json!(value);
                }
                let header = device
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(key, value)| (key, value.as_str().unwrap_or_default()))
                    .map(|(key, value)| {
                        format!(
                            "{key}={}",
                            url::form_urlencoded::byte_serialize(value.as_bytes())
                                .collect::<String>()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                headers.insert(COOKIE, header.parse()?);
                data["header"] = device;
                (format!("{domain}/eapi{suffix}"), eapi(path, &data)?)
            }
        };
        let response = self
            .transport
            .post_form(Url::parse(&url)?, headers, form)
            .await?;
        let status = response.response.status();
        if retryable_status(status) {
            return Err(Interrupted::with_message(format!(
                "网易云暂时无法响应（HTTP {}）",
                status.as_u16()
            )));
        }
        ensure!(status.is_success(), "网易云响应 HTTP {}", status.as_u16());
        let cookies = response
            .response
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok().map(str::to_owned))
            .collect();
        let bytes = response.bytes(20 * 1024 * 1024).await?;
        let body = serde_json::from_slice(&bytes).context("网易云返回了无法读取的响应")?;
        Ok((body, cookies))
    }
}

fn restricted_region(body: &Value) -> bool {
    body["privilege"]["toast"].as_bool() == Some(true)
        || ["message", "msg"].iter().any(|&key| {
            text(&body[key]).is_some_and(|message| {
                let message = message.to_ascii_lowercase();
                [
                    "所在的地区",
                    "所在地区",
                    "当前地区",
                    "your region",
                    "your country",
                ]
                .iter()
                .any(|region| message.contains(region))
                    && [
                        "无法播放",
                        "不可播放",
                        "不能播放",
                        "无法使用",
                        "不可用",
                        "not available",
                        "unavailable",
                    ]
                    .iter()
                    .any(|restriction| message.contains(restriction))
            })
        })
}

fn response_code(body: &Value) -> Option<i64> {
    let code = &body["code"];
    code.as_i64().or_else(|| code.as_str()?.parse().ok())
}

fn check_response_code(code: i64) -> Result<()> {
    match code {
        200 => Ok(()),
        301 | 401 => Err(SignInRequired.into()),
        -460 | 460 => bail!("网易云风控拦截了这次请求（{code}）"),
        -462 => bail!("网易云要求完成安全验证（{code}）"),
        408 | 429 | 500..=599 => Err(Interrupted::with_message(format!(
            "网易云暂时无法响应（{code}）"
        ))),
        _ => bail!("网易云请求失败（{code}）"),
    }
}

fn clean_cookie(pasted: &str) -> Result<String> {
    let pasted = pasted.trim();
    let cookie = cookie_value(pasted, "MUSIC_U").context("请输入含 MUSIC_U 的网易云 Cookie")?;
    let safe = |value: &str| {
        !value.is_empty()
            && value.len() < 2048
            && value
                .bytes()
                .all(|b| (0x21..=0x7e).contains(&b) && !matches!(b, b';' | b',' | b'"' | b'\\'))
    };
    ensure!(safe(cookie), "Cookie 格式无效");
    let mut result = format!("MUSIC_U={cookie}");
    if let Some(csrf) =
        cookie_value(pasted, "__csrf").filter(|csrf| safe(csrf) && csrf.len() <= 128)
    {
        result.push_str(&format!("; __csrf={csrf}"));
    }
    Ok(result)
}

fn cookie_value<'a>(cookie: &'a str, name: &str) -> Option<&'a str> {
    cookie
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find_map(|(key, value)| (key == name && !value.is_empty()).then_some(value))
}

pub fn token(bytes: usize) -> Result<String> {
    let mut value = vec![0; bytes];
    getrandom::fill(&mut value).map_err(|_| anyhow!("无法生成安全的随机值"))?;
    Ok(hex::encode(value))
}

fn epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn weapi(data: &Value) -> Result<Vec<(&'static str, String)>> {
    type AesCbc = cbc::Encryptor<aes::Aes128>;
    let secret = token(8)?;
    let iv = b"0102030405060708";
    let first = AesCbc::new_from_slices(b"0CoJUm6Qyw8W8jud", iv)
        .unwrap()
        .encrypt_padded_vec::<Pkcs7>(&serde_json::to_vec(data)?);
    let encoded = STANDARD.encode(first);
    let second = AesCbc::new_from_slices(secret.as_bytes(), iv)
        .unwrap()
        .encrypt_padded_vec::<Pkcs7>(encoded.as_bytes());
    let reversed: Vec<_> = secret.bytes().rev().collect();
    static MODULUS: OnceLock<BigUint> = OnceLock::new();
    let modulus = MODULUS.get_or_init(|| {
        BigUint::parse_bytes(
            concat!(
                "e0b509f6259df8642dbc35662901477df22677ec152b5ff68ace615bb7b725152",
                "b3ab17a876aea8a5aa76d2e417629ec4ee341f56135fccf695280104e0312ecbd",
                "a92557c93870114af6c9d05c4f7f0c3685b7a46bee255932575cce10b424d813c",
                "fe4875d3e82047b97ddef52741d546b8e289dc6935b3ece0462db0a22b8e7"
            )
            .as_bytes(),
            16,
        )
        .unwrap()
    });
    let encrypted = BigUint::from_bytes_be(&reversed).modpow(&BigUint::from(65_537u32), modulus);
    Ok(vec![
        ("params", STANDARD.encode(second)),
        ("encSecKey", format!("{encrypted:0256x}")),
    ])
}

fn eapi(path: &str, body: &Value) -> Result<Vec<(&'static str, String)>> {
    type AesEcb = ecb::Encryptor<aes::Aes128>;
    let body = serde_json::to_string(body)?;
    let digest = Md5::digest(format!("nobody{path}use{body}md5forencrypt"));
    let message = format!(
        "{path}-36cd479b6b5-{body}-36cd479b6b5-{}",
        hex::encode(digest)
    );
    let encrypted = AesEcb::new_from_slice(b"e82ckenh8dichen8")
        .unwrap()
        .encrypt_padded_vec::<Pkcs7>(message.as_bytes());
    Ok(vec![("params", hex::encode_upper(encrypted))])
}

fn qr_image(text: &str) -> Result<Vec<u8>> {
    let qr = qrcode::QrCode::new(text.as_bytes()).map_err(|_| anyhow!("无法生成二维码"))?;
    let width = qr.width();
    let scale = 5;
    let side = (width + 8) * scale;
    let mut pixels = vec![255u8; side * side];
    for y in 0..width {
        for x in 0..width {
            if qr[(x, y)] == qrcode::Color::Dark {
                let left = (x + 4) * scale;
                let top = (y + 4) * scale;
                for row in top..top + scale {
                    pixels[row * side + left..row * side + left + scale].fill(0);
                }
            }
        }
    }
    let mut image = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut image, side as u32, side as u32);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header()?.write_image_data(&pixels)?;
    }
    Ok(image)
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn playlist_owner(item: &Value) -> Option<u64> {
    number(&item["userId"]).or_else(|| number(&item["creator"]["userId"]))
}

fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn cover(value: &Value) -> Option<String> {
    [
        "picUrl",
        "coverImgUrl",
        "coverUrl",
        "avatarUrl",
        "img1v1Url",
    ]
    .into_iter()
    .find_map(|key| text(&value[key]))
    .map(str::to_owned)
}

fn has_more(value: &Value) -> bool {
    value["more"]
        .as_bool()
        .or_else(|| value["hasMore"].as_bool())
        .unwrap_or(false)
}

fn artist(value: &Value) -> Option<Artist> {
    Some(Artist {
        id: number(&value["id"]).filter(|id| *id > 0),
        name: text(&value["name"])?.to_owned(),
    })
}

fn artist_credits(value: &Value) -> Vec<Artist> {
    let artists = value.get("ar").unwrap_or(&value["artists"]);
    let mut credits: Vec<_> = rows(artists).iter().filter_map(artist).collect();
    if credits.is_empty() {
        credits.extend(artist(&value["artist"]));
    }
    credits
}

fn unwrapped_song(value: &Value) -> &Value {
    for key in ["songInfo", "song", "songData"] {
        if value[key].is_object() {
            return &value[key];
        }
    }
    value
}

fn song(song: &Value) -> Option<Media> {
    let artists = artist_credits(song);
    let album = song.get("al").unwrap_or(&song["album"]);
    Some(Media {
        id: number(&song["id"])?,
        kind: MediaKind::Song,
        title: text(&song["name"])?.to_owned(),
        artist: artists
            .iter()
            .map(|artist| artist.name.as_str())
            .collect::<Vec<_>>()
            .join(" / "),
        artists,
        album: text(&album["name"]).unwrap_or_default().to_owned(),
        album_id: number(&album["id"]).filter(|id| *id > 0),
        duration_ms: number(&song["dt"])
            .or_else(|| number(&song["duration"]))
            .unwrap_or_default(),
        cover: cover(album).or_else(|| cover(song)),
        region_restricted: song["privilege"]["toast"].as_bool() == Some(true),
    })
}

fn search_collection(value: &Value) -> Option<Collection> {
    let detail = text(&value["artist"]["name"])
        .or_else(|| text(&value["creator"]["nickname"]))
        .unwrap_or_default();
    Some(Collection {
        id: number(&value["id"])?,
        title: text(&value["name"])?.to_owned(),
        detail: detail.to_owned(),
        artists: artist_credits(value),
        cover: cover(value),
    })
}

fn episode(value: &Value) -> Option<Media> {
    let main = &value["mainSong"];
    let radio = text(&value["radio"]["name"]).unwrap_or_default();
    Some(Media {
        id: number(&main["id"])?,
        kind: MediaKind::Episode,
        title: text(&value["name"])
            .or_else(|| text(&main["name"]))?
            .to_owned(),
        artist: text(&value["dj"]["nickname"]).unwrap_or(radio).to_owned(),
        artists: Vec::new(),
        album: radio.to_owned(),
        album_id: None,
        duration_ms: number(&value["duration"])
            .or_else(|| number(&main["duration"]))
            .unwrap_or_default(),
        cover: cover(value).or_else(|| cover(&value["radio"])),
        region_restricted: false,
    })
}

fn parse_lyric(value: &str) -> Vec<Lyric> {
    let offset: i64 = value
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("[offset:")?
                .strip_suffix(']')?
                .parse()
                .ok()
        })
        .unwrap_or_default();
    let mut lines = Vec::new();
    for line in value.lines() {
        let mut remaining = line.trim();
        if remaining.starts_with('{') {
            if let Some(line) = parse_credit(remaining) {
                lines.push(line);
            }
            continue;
        }
        let mut times = Vec::new();
        while let Some(tagged) = remaining.strip_prefix('[') {
            let Some((tag, rest)) = tagged.split_once(']') else {
                break;
            };
            let Some(time) = lyric_time(tag) else { break };
            times.push(time.saturating_add_signed(offset));
            remaining = rest;
        }
        if remaining.trim().is_empty() || (times.is_empty() && remaining.starts_with('[')) {
            continue;
        }
        lines.extend(
            if times.is_empty() {
                vec![None]
            } else {
                times.into_iter().map(Some).collect()
            }
            .into_iter()
            .map(|time_ms| Lyric {
                time_ms,
                text: remaining.trim().to_owned(),
                translation: None,
            }),
        );
    }
    lines.sort_by_key(|line| line.time_ms);
    lines
}

fn parse_credit(json: &str) -> Option<Lyric> {
    let credit: Value = serde_json::from_str(json).ok()?;
    let time_ms = number(&credit["t"])?;
    let text: String = rows(&credit["c"])
        .iter()
        .filter_map(|part| part["tx"].as_str())
        .collect();
    if text.trim().is_empty() {
        return None;
    }
    Some(Lyric {
        time_ms: Some(time_ms),
        text: text.trim().to_owned(),
        translation: None,
    })
}

fn lyric_time(value: &str) -> Option<u64> {
    let (minutes, seconds) = value.split_once(':')?;
    let (seconds, tail) = seconds.split_once(['.', ':']).unwrap_or((seconds, ""));
    let minutes = minutes.parse::<u64>().ok()?;
    let seconds = seconds.parse::<u64>().ok()?;
    if seconds >= 60 || !tail.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let millis = tail
        .bytes()
        .chain([b'0'; 3])
        .take(3)
        .fold(0, |acc, digit| acc * 10 + u64::from(digit - b'0'));
    minutes
        .checked_mul(60_000)?
        .checked_add(seconds * 1_000 + millis)
}
