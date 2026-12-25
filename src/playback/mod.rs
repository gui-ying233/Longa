use std::{
    collections::HashSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use rand::seq::SliceRandom;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_util::task::AbortOnDropHandle;

pub mod audio;
mod cache;
mod output;
mod resample;
mod stream;

use crate::{
    library::{
        Library,
        netease::{MediaUnavailable, Netease, SignInRequired},
    },
    model::{Media, MediaKind, Mode, Playback, RecentTrack, SavedPlayback, Source, Status, Volume},
    network::Interrupted,
    storage::Storage,
};

use self::audio::{Active, OutputRequest, PlaybackRequest};
use self::cache::AudioCache;
use self::output::Segment;

const MAX_RECENT_TRACKS: usize = 20;
const MAX_CONSECUTIVE_FEED_SKIPS: usize = 16;

pub enum Action {
    Play(Source, Arc<Vec<Media>>, usize),
    Toggle,
    SetPlaying(bool),
    Stop,
    Next,
    Previous,
    Seek(u64),
    MediaSeek(u64),
    Volume(f32),
    VolumeStep(f32),
    ToggleMute,
    CycleMode,
    RetryFeed,
    Settings { reconnect: bool, restart: bool },
    Quit,
}

enum AsyncEvent {
    Seed(Option<u64>, Result<Option<Media>>),
    Queue(Option<u64>, Result<Arc<Vec<Media>>>),
    Likes(Option<u64>, u64, Result<Vec<u64>>),
    Credits(Option<u64>, u64, Vec<Media>),
    Feed(u64, Source, Result<FeedBatch>),
}

struct FeedBatch {
    seed: Option<u64>,
    items: Vec<Media>,
}

type Request = (Action, oneshot::Sender<Result<()>>);

#[derive(Clone)]
pub struct Player {
    commands: mpsc::Sender<Request>,
    changes: watch::Receiver<Playback>,
    like_requests: mpsc::Sender<LikeRequest>,
}

#[derive(Default)]
struct LikeState {
    account: Option<u64>,
    revision: u64,
    ids: HashSet<u64>,
}

struct LikeRequest {
    account: u64,
    media: Media,
    liked: bool,
    reply: oneshot::Sender<Result<()>>,
}

#[derive(Debug)]
pub struct LikeConflict(&'static str);

impl std::fmt::Display for LikeConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for LikeConflict {}

impl Player {
    pub fn new(storage: Storage, netease: Netease, library: Library, directory: PathBuf) -> Self {
        let account_id = netease.profile().map(|profile| profile.id);
        let mut queue = storage.playback();
        if queue.account_id != account_id
            || queue.index.is_some_and(|index| index >= queue.items.len())
        {
            queue = SavedPlayback {
                account_id,
                ..SavedPlayback::default()
            };
        }
        let preferences = storage.settings();
        let track = queue
            .index
            .and_then(|index| queue.items.get(index).cloned());
        let state = Playback {
            account_id,
            mode: preferences.mode,
            volume: preferences.volume,
            position_ms: queue.position_ms,
            duration_ms: track.as_ref().map_or(0, |track| track.duration_ms),
            preview: queue
                .preview
                .filter(|clip| track.is_some() && clip.start_ms < clip.end_ms),
            track,
            source: queue.source.clone(),
            ..Playback::default()
        };
        let (publish, changes) = watch::channel(state.clone());
        let (commands, receive_commands) = mpsc::channel(32);
        let (audio_tx, receive_audio) = mpsc::channel(16);
        let (async_tx, receive_async) = mpsc::channel(16);
        let likes = Arc::new(std::sync::Mutex::new(LikeState {
            account: account_id,
            ..LikeState::default()
        }));
        let likes_changed = Arc::new(Notify::new());
        let (like_requests, receive_likes) = mpsc::channel(8);
        tokio::spawn(run_likes(
            receive_likes,
            netease.clone(),
            library.clone(),
            likes.clone(),
            likes_changed.clone(),
        ));
        let audio_cache = AudioCache::new(storage.audio_cache_dir());
        let actor = Actor {
            storage,
            netease,
            library,
            directory,
            audio_cache,
            queue,
            state,
            publish,
            audio_tx,
            async_tx,
            likes,
            likes_changed,
            audio: None,
            upcoming: None,
            epoch: 0,
            feed_epoch: 0,
            feed_pending: false,
            waiting_for_feed: false,
            heart_seed: None,
            shuffle: Vec::new(),
            history: Vec::new(),
            skip_recent_in_shuffle: true,
            skipped: HashSet::new(),
            queued_selection: false,
            skip_previews: preferences.skip_previews,
            seeded: false,
            last_saved: Instant::now(),
            retry_at: None,
            retry_count: 0,
            last_audio_progress: Instant::now(),
            audio_elapsed: 0,
            paused_since: None,
        };
        tokio::spawn(actor.run(receive_commands, receive_audio, receive_async));
        Self {
            commands,
            changes,
            like_requests,
        }
    }

    pub async fn command(&self, action: Action) -> Result<()> {
        let (send, receive) = oneshot::channel();
        self.commands
            .send((action, send))
            .await
            .map_err(|_| anyhow!("播放服务已停止"))?;
        receive.await.context("播放服务已停止")?
    }

    pub fn snapshot(&self) -> Playback {
        self.changes.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Playback> {
        self.changes.clone()
    }

    pub fn set_like(&self, track: u64, liked: bool) -> Result<oneshot::Receiver<Result<()>>> {
        let state = self.changes.borrow();
        let media = state
            .track
            .as_ref()
            .filter(|media| media.id == track && media.kind == MediaKind::Song)
            .ok_or(LikeConflict("当前曲目已切换"))?
            .clone();
        let account = state.account_id.ok_or(SignInRequired)?;
        let (reply, receive) = oneshot::channel();
        self.like_requests
            .try_send(LikeRequest {
                account,
                media,
                liked,
                reply,
            })
            .map_err(|_| anyhow!("暂时无法提交喜欢操作，请稍后重试"))?;
        Ok(receive)
    }
}

async fn run_likes(
    mut requests: mpsc::Receiver<LikeRequest>,
    netease: Netease,
    library: Library,
    likes: Arc<std::sync::Mutex<LikeState>>,
    changed: Arc<Notify>,
) {
    while let Some(LikeRequest {
        account,
        media,
        liked,
        reply,
    }) = requests.recv().await
    {
        let result = netease.set_like(account, media.id, liked).await;
        if netease.profile().map(|profile| profile.id) != Some(account) {
            let _ = reply.send(Err(LikeConflict("账号已切换，请刷新列表").into()));
            continue;
        }
        if result.is_ok() {
            library.record_like(account, &media, liked).await;
            let mut cache = likes.lock().unwrap();
            if cache.account == Some(account) {
                cache.revision = cache.revision.wrapping_add(1);
                if liked {
                    cache.ids.insert(media.id);
                } else {
                    cache.ids.remove(&media.id);
                }
                changed.notify_one();
            }
        }
        let _ = reply.send(result);
    }
}

struct Upcoming {
    index: usize,
    song: u64,
    segment: Arc<Segment>,
    _details: AbortOnDropHandle<()>,
}

struct Actor {
    storage: Storage,
    netease: Netease,
    library: Library,
    directory: PathBuf,
    audio_cache: AudioCache,
    queue: SavedPlayback,
    state: Playback,
    publish: watch::Sender<Playback>,
    audio_tx: mpsc::Sender<audio::Event>,
    async_tx: mpsc::Sender<AsyncEvent>,
    likes: Arc<std::sync::Mutex<LikeState>>,
    likes_changed: Arc<Notify>,
    audio: Option<Active>,
    upcoming: Option<Upcoming>,
    epoch: u64,
    feed_epoch: u64,
    feed_pending: bool,
    waiting_for_feed: bool,
    heart_seed: Option<u64>,
    shuffle: Vec<usize>,
    history: Vec<usize>,
    skip_recent_in_shuffle: bool,
    skipped: HashSet<usize>,
    queued_selection: bool,
    skip_previews: bool,
    seeded: bool,
    last_saved: Instant,
    retry_at: Option<Instant>,
    retry_count: usize,
    last_audio_progress: Instant,
    audio_elapsed: u64,
    paused_since: Option<Instant>,
}

impl Actor {
    async fn run(
        mut self,
        mut commands: mpsc::Receiver<Request>,
        mut audio_events: mpsc::Receiver<audio::Event>,
        mut async_events: mpsc::Receiver<AsyncEvent>,
    ) {
        let mut account = self.netease.subscribe();
        self.refresh_account(*account.borrow_and_update());
        self.prefetch_lyrics();
        let mut ticks = tokio::time::interval(Duration::from_millis(400));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                Some((command, reply)) = commands.recv() => {
                    let quit = matches!(command, Action::Quit);
                    let result = self.apply(command);
                    let quit = quit && result.is_ok();
                    if quit {
                        self.audio_cache.checkpoint().await;
                    }
                    self.publish();
                    let _ = reply.send(result);
                    if quit { return; }
                }
                Some(event) = audio_events.recv() => self.audio_event(event),
                _ = async {
                    if let Some(audio) = &mut self.audio {
                        audio.wait_for_playback().await;
                    }
                }, if self.audio.is_some() && matches!(self.state.status, Status::Buffering | Status::Recovering) => {
                    self.settle_handoff(false);
                    self.read_clock();
                    self.publish();
                }
                Some(event) = async_events.recv() => self.resolve(event),
                _ = self.likes_changed.notified() => self.publish(),
                Ok(()) = account.changed() => {
                    let id = *account.borrow_and_update();
                    self.audio_cache.reset_access();
                    if self.queue.account_id != id {
                        self.switch_account(id);
                    }
                    self.refresh_account(id);
                }
                _ = ticks.tick(), if self.audio.is_some() || self.retry_at.is_some() => {
                    self.settle_handoff(false);
                    if self.retry_at.is_some_and(|deadline| deadline <= Instant::now()) {
                        self.start();
                        self.publish();
                    } else if self.audio.is_some() {
                        let previous_preview = self.state.preview;
                        self.read_clock();
                        if self.paused_since.is_some_and(|paused| paused.elapsed() >= Duration::from_secs(20)) {
                            self.drop_audio();
                            self.save();
                            self.publish();
                        } else if self.state.status != Status::Paused {
                            if self.last_audio_progress.elapsed() >= Duration::from_secs(45) {
                                self.schedule_recovery(Interrupted::with_message("播放连接超时"));
                            }
                            if self.last_saved.elapsed() >= Duration::from_secs(5) {
                                self.checkpoint();
                            }
                            self.publish();
                        } else if previous_preview != self.state.preview {
                            self.publish();
                        }
                    }
                    self.prefetch_next();
                }
            }
        }
    }

    fn apply(&mut self, action: Action) -> Result<()> {
        let discard = matches!(
            action,
            Action::Play(..)
                | Action::Previous
                | Action::Seek(_)
                | Action::MediaSeek(_)
                | Action::Stop
                | Action::CycleMode
                | Action::Settings {
                    reconnect: true,
                    ..
                }
                | Action::Settings { restart: true, .. }
                | Action::Quit
        );
        self.settle_handoff(discard);
        match action {
            Action::Play(source, items, index) => {
                ensure!(index < items.len(), "曲目已更新，请刷新列表");
                self.cancel_feed();
                if self.state.mode == Mode::Heart {
                    self.set_mode(Mode::Order)?;
                }
                self.queue.items = items;
                self.queue.source = Some(source);
                self.queue.index = None;
                self.reset_shuffle();
                self.seeded = false;
                self.skipped.clear();
                self.select(index, false, true);
            }
            Action::SetPlaying(playing) => {
                if playing != (self.state.status != Status::Paused) {
                    self.apply(Action::Toggle)?;
                }
            }
            Action::Stop => {
                self.read_clock();
                self.cancel_feed();
                self.drop_audio();
                self.state.status = Status::Paused;
                self.state.media_active = false;
                self.state.error = None;
                self.save();
            }
            Action::Toggle => {
                self.state.error = None;
                if self.waiting_for_feed {
                    if self.state.status == Status::Paused {
                        self.retry_feed();
                    } else {
                        self.waiting_for_feed = false;
                        self.state.status = Status::Paused;
                    }
                } else if self.state.status != Status::Paused {
                    self.read_clock();
                    self.retry_at = None;
                    self.state.status = Status::Paused;
                    if let Some(audio) = &mut self.audio {
                        audio.pause(true);
                        self.paused_since = Some(Instant::now());
                    }
                    self.save();
                } else if let Some(audio) = &mut self.audio {
                    self.paused_since = None;
                    self.last_audio_progress = Instant::now();
                    audio.pause(false);
                    self.state.status = Status::Buffering;
                    self.read_clock();
                } else {
                    ensure!(self.state.track.is_some(), "请先选择一首歌曲");
                    let (start, end) = self.state.playable_bounds();
                    if end > 0 && self.state.position_ms >= end {
                        self.state.position_ms = start;
                    }
                    self.skipped.clear();
                    self.queued_selection = false;
                    self.retry_count = 0;
                    self.start();
                }
            }
            Action::Next => {
                self.skipped.clear();
                self.advance(false);
            }
            Action::Previous => {
                self.skipped.clear();
                if self.state.mode == Mode::Shuffle
                    && let Some(index) = self.history.pop()
                {
                    if let Some(current) = self.queue.index {
                        self.shuffle.push(current);
                    }
                    self.select(index, false, true);
                } else if let Some(index) = self.queue.index {
                    let previous = index.checked_sub(1).unwrap_or_else(|| {
                        if self.state.mode == Mode::RepeatAll {
                            self.queue.items.len().saturating_sub(1)
                        } else {
                            0
                        }
                    });
                    if self.state.mode == Mode::Shuffle {
                        self.shuffle.retain(|&candidate| candidate != previous);
                    }
                    self.select(previous, false, true);
                }
            }
            Action::Seek(ms) => {
                ensure!(self.state.track.is_some(), "当前没有曲目");
                let playing = self.state.status != Status::Paused;
                self.read_clock();
                self.drop_audio();
                self.retry_count = 0;
                let (start, end) = self.state.playable_bounds();
                self.state.position_ms = ms.clamp(start, end.saturating_sub(1).max(start));
                self.state.error = None;
                if playing {
                    self.start();
                }
                self.save();
            }
            Action::MediaSeek(ms) => {
                self.apply(Action::Seek(
                    self.state.playable_bounds().0.saturating_add(ms),
                ))?;
            }
            Action::Volume(volume) => self.set_volume(volume)?,
            Action::VolumeStep(delta) => self.set_volume(self.state.volume.0 + delta)?,
            Action::ToggleMute => {
                self.state.muted = !self.state.muted;
                if let Some(audio) = &self.audio {
                    audio.volume(self.effective_volume(), true);
                }
            }
            Action::CycleMode => {
                self.skipped.clear();
                let next = self.state.mode.next();
                self.set_mode(next)?;
                self.state.error = None;
                if next == Mode::Heart {
                    let waiting = self.waiting_for_feed;
                    self.cancel_feed();
                    self.heart_seed = None;
                    self.waiting_for_feed = waiting;
                    self.retry_feed();
                } else if self.queue.source == Some(Source::Heart) {
                    self.queue.source = None;
                    self.cancel_feed();
                    self.save();
                } else if self.feed_pending && self.queue.source != Some(Source::Fm) {
                    self.cancel_feed();
                }
            }
            Action::RetryFeed => {
                self.retry_feed();
            }
            Action::Settings { reconnect, restart } => {
                let preferences = self.storage.settings();
                if self.skip_previews != preferences.skip_previews {
                    self.settle_handoff(true);
                    self.skip_previews = preferences.skip_previews;
                }
                let was_active = self.state.status != Status::Paused;
                self.read_clock();
                self.state.mode = preferences.mode;
                self.state.volume = preferences.volume;
                if self.state.mode != Mode::Heart && self.queue.source == Some(Source::Heart) {
                    self.queue.source = None;
                    self.cancel_feed();
                }
                if reconnect || restart {
                    self.audio_cache.reset_access();
                    self.drop_audio();
                    self.upcoming = None;
                    self.retry_count = 0;
                    self.cancel_feed();
                    self.save();
                    if restart {
                        self.state.status = Status::Restarting;
                        self.publish();
                    }
                    self.state.error = None;
                    if was_active && self.state.track.is_some() {
                        self.start();
                    } else {
                        self.state.status = Status::Paused;
                    }
                } else if let Some(audio) = &self.audio {
                    audio.volume(self.effective_volume(), false);
                }
            }
            Action::Quit => {
                self.read_clock();
                self.persist()?;
                self.drop_audio();
            }
        }
        Ok(())
    }

    fn set_volume(&mut self, volume: f32) -> Result<()> {
        ensure!(volume.is_finite(), "音量无效");
        let volume = Volume(volume.clamp(0.0, 1.0));
        self.storage
            .change_settings(|settings| settings.volume = volume)?;
        self.state.volume = volume;
        if let Some(audio) = &self.audio {
            audio.volume(self.effective_volume(), false);
        }
        Ok(())
    }

    fn set_mode(&mut self, mode: Mode) -> Result<()> {
        self.settle_handoff(true);
        self.storage
            .change_settings(|settings| settings.mode = mode)?;
        self.state.mode = mode;
        self.reset_shuffle();
        Ok(())
    }

    fn read_clock(&mut self) {
        if let Some(audio) = &self.audio {
            if let Some(position) = audio.position() {
                self.state.preview = position.preview;
                let (_, end) = self.state.playable_bounds();
                self.state.position_ms = if end == 0 {
                    position.position_ms
                } else {
                    position.position_ms.min(end)
                };
                if position.elapsed_ms != self.audio_elapsed {
                    self.skipped.clear();
                    if self.audio_elapsed == 0
                        && position.elapsed_ms > 0
                        && let Some(track) = &self.state.track
                    {
                        let track = RecentTrack {
                            kind: track.kind,
                            id: track.id,
                        };
                        let recent = &mut self.queue.recent_tracks;
                        if recent.last() != Some(&track) {
                            recent.retain(|entry| *entry != track);
                            recent.push(track);
                            recent.drain(..recent.len().saturating_sub(MAX_RECENT_TRACKS));
                        }
                    }
                    self.audio_elapsed = position.elapsed_ms;
                    self.last_audio_progress = Instant::now();
                    if position.elapsed_ms >= 5_000 {
                        self.retry_count = 0;
                    }
                }
            }
            if self.state.status != Status::Paused {
                self.state.status = if audio.buffering() {
                    if self.retry_count > 0 {
                        Status::Recovering
                    } else {
                        Status::Buffering
                    }
                } else {
                    Status::Playing
                };
            }
        }
    }

    fn start(&mut self) {
        let Some(track) = self.state.track.as_ref() else {
            return;
        };
        self.audio = None;
        self.retry_at = None;
        self.paused_since = None;
        self.audio_elapsed = 0;
        self.last_audio_progress = Instant::now();
        self.epoch = self.epoch.wrapping_add(1);
        let preferences = self.storage.settings();
        self.audio = Some(Active::start(
            OutputRequest {
                id: self.epoch,
                volume: self.effective_volume(),
                device: preferences.output_device.map(|device| device.id),
            },
            PlaybackRequest {
                track: track.clone(),
                start_ms: self.state.position_ms,
                quality: preferences.quality,
                skip_preview: self.queued_selection && self.skip_previews,
            },
            self.netease.clone(),
            self.directory.clone(),
            self.audio_cache.clone(),
            self.audio_tx.clone(),
        ));
        self.state.media_active = true;
        self.state.status = if self.retry_count > 0 {
            Status::Recovering
        } else {
            Status::Buffering
        };
        self.state.error = None;
        self.prefetch_feed();
    }

    fn effective_volume(&self) -> f32 {
        if self.state.muted {
            0.0
        } else {
            self.state.volume.0
        }
    }

    fn schedule_recovery(&mut self, error: anyhow::Error) {
        let active = self.state.status != Status::Paused;
        self.drop_audio();
        let delays = [400, 1_200, 3_000, 7_000, 15_000];
        if let Some(delay) = delays.get(self.retry_count).filter(|_| active) {
            self.retry_count += 1;
            self.retry_at = Some(Instant::now() + Duration::from_millis(*delay));
            self.state.status = Status::Recovering;
            self.state.error = None;
        } else {
            self.state.status = Status::Paused;
            self.state.error = Some(error.to_string());
        }
        self.save();
    }

    fn select(&mut self, index: usize, queued: bool, play: bool) {
        self.read_clock();
        let pending = self.upcoming.take().filter(|next| {
            (play || next.segment.started())
                && next.index == index
                && self
                    .queue
                    .items
                    .get(index)
                    .is_some_and(|track| track.id == next.song)
        });
        if let (Some(audio), Some(pending)) = (&mut self.audio, pending) {
            audio.adopt(pending.segment);
            if play {
                self.paused_since = None;
                audio.pause(false);
            }
            self.audio_elapsed = 0;
            self.last_audio_progress = Instant::now();
        } else {
            self.drop_audio();
        }
        self.retry_count = 0;
        if queued
            && self.state.mode == Mode::Shuffle
            && let Some(previous) = self
                .queue
                .index
                .filter(|previous| *previous != index && !self.skipped.contains(previous))
        {
            self.history.push(previous);
        }
        self.queue.index = Some(index);
        self.queued_selection = queued;
        self.state.track = self.queue.items.get(index).cloned();
        self.state.position_ms = 0;
        self.state.preview = None;
        self.state.error = None;
        self.state.status = Status::Paused;
        self.state.duration_ms = self
            .state
            .track
            .as_ref()
            .map_or(0, |track| track.duration_ms);
        if play {
            if self.audio.is_some() {
                self.state.status = Status::Buffering;
                self.read_clock();
                self.prefetch_feed();
            } else {
                self.start();
            }
        } else if self.audio.is_some() {
            self.read_clock();
        }
        self.prefetch_lyrics();
        self.save();
    }

    fn prefetch_lyrics(&self) {
        if let Some(track) = self
            .state
            .track
            .as_ref()
            .filter(|track| track.kind == MediaKind::Song)
        {
            let library = self.library.clone();
            let id = track.id;
            tokio::spawn(async move {
                let _ = library.lyrics(id).await;
            });
            if track.artists.is_empty()
                && (!track.artist.is_empty() || !track.album.is_empty() && track.album_id.is_none())
            {
                let client = self.netease.clone();
                let events = self.async_tx.clone();
                let account = self.queue.account_id;
                tokio::spawn(async move {
                    if let Ok(items) = client.song_details(vec![id]).await {
                        let _ = events.send(AsyncEvent::Credits(account, id, items)).await;
                    }
                });
            }
        }
    }

    fn drop_audio(&mut self) {
        self.upcoming = None;
        self.audio = None;
        self.retry_at = None;
        self.paused_since = None;
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn advance(&mut self, natural: bool) -> bool {
        if self.queue.index.is_none() {
            return false;
        }
        if let Some(next) = self.next_index(natural) {
            if natural || !self.skipped.is_empty() {
                self.stage(next);
            }
            if self.feed_source().is_none() && self.state.mode == Mode::Shuffle {
                self.shuffle.pop();
            }
            self.select(next, true, true);
            return true;
        } else if let Some(source) = self.feed_source() {
            self.drop_audio();
            self.waiting_for_feed = true;
            self.state.status = Status::Buffering;
            self.state.error = None;
            self.fetch_feed(source);
            return true;
        } else if natural {
            self.drop_audio();
            self.state.status = Status::Paused;
            self.state.media_active = false;
            let (_, end) = self.state.playable_bounds();
            if end > 0 {
                self.state.position_ms = end;
            }
            self.save();
        }
        false
    }

    fn next_index(&mut self, natural: bool) -> Option<usize> {
        let index = self.queue.index?;
        let count = self.queue.items.len();
        let available = |candidate: &usize| !self.skipped.contains(candidate);
        if natural && self.state.mode == Mode::RepeatOne {
            return Some(index);
        }
        if let Some(source) = self.feed_source() {
            return (self.queue.source.as_ref() == Some(&source))
                .then(|| (index + 1..count).find(available))
                .flatten();
        }
        match self.state.mode {
            Mode::Shuffle => {
                if self.shuffle.is_empty() && self.queue.items.len() > 1 {
                    self.refill_shuffle(index);
                }
                self.shuffle.last().copied()
            }
            Mode::RepeatAll => (index + 1..count).chain(0..=index).find(available),
            _ => (index + 1..count).find(available),
        }
    }

    fn reset_shuffle(&mut self) {
        self.shuffle.clear();
        self.history.clear();
        self.skip_recent_in_shuffle = true;
    }

    fn refill_shuffle(&mut self, current: usize) {
        let other_tracks = (0..self.queue.items.len())
            .filter(|&index| index != current && !self.skipped.contains(&index));
        if std::mem::take(&mut self.skip_recent_in_shuffle) && !self.queue.recent_tracks.is_empty()
        {
            let recent: HashSet<_> = self.queue.recent_tracks.iter().copied().collect();
            self.shuffle.extend(other_tracks.clone().filter(|&index| {
                let track = &self.queue.items[index];
                !recent.contains(&RecentTrack {
                    kind: track.kind,
                    id: track.id,
                })
            }));
        }
        if self.shuffle.is_empty() {
            self.shuffle.extend(other_tracks);
        }
        self.shuffle.shuffle(&mut rand::rng());
    }

    fn prefetch_next(&mut self) {
        if !matches!(self.state.status, Status::Playing | Status::Buffering)
            || !self.audio.as_ref().is_some_and(Active::downloaded)
        {
            return;
        }
        if let Some(index) = self.next_index(true) {
            self.stage(index);
        }
    }

    fn stage(&mut self, index: usize) {
        let (Some(audio), Some(track)) = (&self.audio, self.queue.items.get(index)) else {
            return;
        };
        if let Some(upcoming) = &self.upcoming {
            if upcoming.index == index && upcoming.song == track.id {
                return;
            }
            if !upcoming.segment.cancel_pending() {
                return;
            }
        }
        let song = track.id;
        let Some(segment) = audio.stage(PlaybackRequest {
            track: track.clone(),
            start_ms: 0,
            quality: self.storage.settings().quality,
            skip_preview: self.skip_previews,
        }) else {
            return;
        };
        let library = self.library.clone();
        let track = track.clone();
        self.upcoming = Some(Upcoming {
            index,
            song,
            segment,
            _details: AbortOnDropHandle::new(tokio::spawn(async move {
                library.prefetch_details(&track).await;
            })),
        });
    }

    fn settle_handoff(&mut self, discard: bool) {
        let Some(upcoming) = &self.upcoming else {
            return;
        };
        if discard && upcoming.segment.cancel_pending() {
            self.upcoming = None;
        } else if upcoming.segment.started() {
            let index = upcoming.index;
            if self.feed_source().is_none() && self.state.mode == Mode::Shuffle {
                self.shuffle.pop();
            }
            self.select(index, true, self.state.status != Status::Paused);
        }
    }

    fn audio_event(&mut self, event: audio::Event) {
        let (id, output_error) = match event {
            audio::Event::TrackDrained(id) | audio::Event::SourceReady(id) => (id, None),
            audio::Event::OutputFailed(id, error) => (id, Some(error)),
        };
        if self.audio.as_ref().is_none_or(|audio| audio.id() != id) {
            return;
        }
        self.settle_handoff(false);
        self.read_clock();
        let result = output_error
            .map(Err)
            .or_else(|| self.audio.as_ref()?.result());
        let Some(result) = result else {
            self.publish();
            self.prefetch_next();
            return;
        };
        if let Err(error) = &result
            && (error.is::<Interrupted>() || error.is::<audio::RestartOutput>())
        {
            self.schedule_recovery(result.unwrap_err());
            self.publish();
            return;
        }
        let paused = self.state.status == Status::Paused;
        match result {
            Ok(()) if !paused => {
                self.advance(true);
            }
            Ok(()) => self.drop_audio(),
            Err(error) => {
                let preview = error.is::<audio::PreviewSkipped>();
                let skip = preview && self.skip_previews
                    || error.is::<MediaUnavailable>() && self.storage.settings().skip_unavailable;
                if !paused && preview && !self.skip_previews {
                    self.start();
                } else {
                    let advanced = !paused
                        && skip
                        && self
                            .queue
                            .index
                            .is_some_and(|index| self.skipped.insert(index))
                        && (self.feed_source().is_none()
                            || self.skipped.len() < MAX_CONSECUTIVE_FEED_SKIPS)
                        && self.advance(false);
                    if !advanced {
                        self.drop_audio();
                        self.state.status = Status::Paused;
                        self.state.media_active = false;
                        self.state.error = Some(error.to_string());
                    }
                }
            }
        }
        self.save();
        self.publish();
    }

    fn cancel_feed(&mut self) {
        self.feed_epoch = self.feed_epoch.wrapping_add(1);
        self.feed_pending = false;
        if self.waiting_for_feed {
            self.state.status = Status::Paused;
        }
        self.waiting_for_feed = false;
    }

    fn feed_source(&self) -> Option<Source> {
        if self.state.mode == Mode::Heart {
            Some(Source::Heart)
        } else if self.queue.source == Some(Source::Fm) {
            Some(Source::Fm)
        } else {
            None
        }
    }

    fn retry_feed(&mut self) {
        if let Some(source) = self.feed_source() {
            self.state.error = None;
            if self.waiting_for_feed {
                self.state.status = Status::Buffering;
            }
            self.fetch_feed(source);
        }
    }

    fn prefetch_feed(&mut self) {
        if let Some(source) = self.feed_source()
            && (self.queue.source.as_ref() != Some(&source)
                || self
                    .queue
                    .index
                    .is_some_and(|index| index + 2 >= self.queue.items.len()))
        {
            self.fetch_feed(source);
        }
    }

    fn fetch_feed(&mut self, source: Source) {
        if self.feed_pending {
            return;
        }
        self.feed_pending = true;
        self.feed_epoch = self.feed_epoch.wrapping_add(1);
        let revision = self.feed_epoch;
        let client = self.netease.clone();
        let tx = self.async_tx.clone();
        let previous_seed = self.heart_seed;
        tokio::spawn(async move {
            let result = if source == Source::Heart {
                client
                    .heart(previous_seed)
                    .await
                    .map(|(seed, items)| FeedBatch {
                        seed: Some(seed),
                        items,
                    })
            } else {
                client
                    .songs(&source)
                    .await
                    .map(|items| FeedBatch { seed: None, items })
            };
            let _ = tx.send(AsyncEvent::Feed(revision, source, result)).await;
        });
    }

    fn refresh_account(&mut self, id: Option<u64>) {
        let Some(id) = id else {
            self.likes.lock().unwrap().ids.clear();
            return;
        };
        let netease = self.netease.clone();
        let tx = self.async_tx.clone();
        let revision = self.likes.lock().unwrap().revision;
        tokio::spawn(async move {
            let _ = tx
                .send(AsyncEvent::Likes(
                    Some(id),
                    revision,
                    netease.liked_ids().await,
                ))
                .await;
        });
        if self.state.track.is_none() {
            let library = self.library.clone();
            let tx = self.async_tx.clone();
            tokio::spawn(async move {
                let _ = tx
                    .send(AsyncEvent::Seed(Some(id), library.first_like().await))
                    .await;
            });
        }
    }

    fn switch_account(&mut self, id: Option<u64>) {
        self.cancel_feed();
        self.drop_audio();
        self.upcoming = None;
        self.heart_seed = None;
        self.seeded = false;
        self.skipped.clear();
        self.reset_shuffle();
        let mut likes = self.likes.lock().unwrap();
        likes.account = id;
        likes.revision = likes.revision.wrapping_add(1);
        likes.ids.clear();
        drop(likes);
        self.queue = SavedPlayback {
            account_id: id,
            ..SavedPlayback::default()
        };
        self.state.account_id = id;
        self.state.track = None;
        self.state.position_ms = 0;
        self.state.duration_ms = 0;
        self.state.preview = None;
        self.state.status = Status::Paused;
        self.state.media_active = false;
        self.state.error = None;
        if self.state.mode == Mode::Heart {
            let _ = self.set_mode(Mode::Order);
        }
        self.publish();
    }

    fn resolve(&mut self, event: AsyncEvent) {
        match event {
            AsyncEvent::Seed(id, Ok(Some(track)))
                if id == self.queue.account_id && self.state.track.is_none() =>
            {
                self.queue.items = Arc::new(vec![track]);
                self.queue.source = Some(Source::Likes);
                self.select(0, false, false);
                self.seeded = true;
                let library = self.library.clone();
                let tx = self.async_tx.clone();
                tokio::spawn(async move {
                    let _ = tx
                        .send(AsyncEvent::Queue(id, library.songs(&Source::Likes).await))
                        .await;
                });
            }
            AsyncEvent::Queue(id, Ok(items)) if id == self.queue.account_id && self.seeded => {
                if let Some(track) = &self.state.track
                    && let Some(index) = items.iter().position(|candidate| candidate.id == track.id)
                {
                    self.queue.items = items;
                    self.queue.index = Some(index);
                    self.save();
                }
                self.seeded = false;
            }
            AsyncEvent::Likes(id, revision, Ok(ids)) if id == self.queue.account_id => {
                let mut likes = self.likes.lock().unwrap();
                if likes.revision == revision {
                    likes.ids = ids.into_iter().collect();
                }
            }
            AsyncEvent::Credits(account, id, items) if account == self.queue.account_id => {
                let Some(index) = self
                    .queue
                    .index
                    .filter(|&index| self.queue.items[index].id == id)
                else {
                    return;
                };
                let Some(details) = items.into_iter().find(|item| item.id == id) else {
                    return;
                };
                let track = &mut Arc::make_mut(&mut self.queue.items)[index];
                track.artists = details.artists;
                track.album_id = details.album_id;
                track.region_restricted = details.region_restricted;
                self.state.track = Some(track.clone());
                self.save();
            }
            AsyncEvent::Feed(revision, source, result) if revision == self.feed_epoch => {
                self.feed_pending = false;
                if source == Source::Heart && self.state.mode != Mode::Heart {
                    return;
                }
                self.accept_feed(source, result);
            }
            _ => return,
        }
        self.publish();
    }

    fn accept_feed(&mut self, source: Source, result: Result<FeedBatch>) {
        let result = result.and_then(|FeedBatch { seed, items }| {
            if seed.is_some() {
                self.heart_seed = seed;
            }
            let switching = self.queue.source.as_ref() != Some(&source);
            let offset = if switching {
                self.queue.index.map_or(0, |index| index + 1)
            } else {
                self.queue.items.len()
            };
            let start = offset.saturating_sub(80);
            let mut seen: HashSet<_> = self.queue.items[start..offset]
                .iter()
                .map(|media| media.id)
                .collect();
            let items: Vec<_> = items
                .into_iter()
                .filter(|media| seen.insert(media.id))
                .collect();
            if items.is_empty() {
                bail!("暂时没有新的推荐");
            }
            self.queue.source = Some(source);
            self.seeded = false;
            let queue = Arc::make_mut(&mut self.queue.items);
            queue.truncate(offset);
            queue.extend(items);
            Ok(())
        });
        match result {
            Ok(()) => {
                self.state.error = None;
                if self.waiting_for_feed {
                    self.waiting_for_feed = false;
                    let next = self.queue.index.map_or(0, |index| index + 1);
                    self.select(next, true, true);
                } else if self.queue.index.is_none() {
                    self.select(0, false, false);
                }
                self.save();
            }
            Err(error) => {
                self.state.error = Some(error.to_string());
                if self.waiting_for_feed {
                    self.state.status = Status::Paused;
                }
            }
        }
    }

    fn publish(&mut self) {
        self.state.source = self.queue.source.clone();
        {
            let likes = self.likes.lock().unwrap();
            self.state.likes_revision = likes.revision;
            self.state.liked = self.state.track.as_ref().is_some_and(|track| {
                track.kind == MediaKind::Song && likes.ids.contains(&track.id)
            });
        }
        self.publish.send_replace(self.state.clone());
    }

    fn save(&mut self) {
        if let Err(error) = self.persist() {
            eprintln!("Longa: {error:#}");
        }
    }

    fn persist(&mut self) -> Result<()> {
        self.queue.revision = 0;
        let mut queue = self.queue.clone();
        queue.revision = rand::random::<u64>().max(1);
        queue.position_ms = self.state.position_ms;
        queue.preview = self.state.preview;
        self.storage.save_playback(&queue)?;
        self.queue = queue;
        self.last_saved = Instant::now();
        Ok(())
    }

    fn checkpoint(&mut self) {
        if self.queue.revision == 0 {
            self.save();
            return;
        }
        self.last_saved = Instant::now();
        if let Err(error) = self.storage.save_playhead(
            self.queue.revision,
            self.state.position_ms,
            self.state.preview,
            &self.queue.recent_tracks,
        ) {
            eprintln!("Longa: {error:#}");
        }
    }
}
