use std::{
    collections::HashSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use rand::seq::SliceRandom;
use tokio::sync::{mpsc, oneshot, watch};

pub mod audio;

use crate::{
    library::{
        Library,
        netease::{MediaUnavailable, Netease},
    },
    model::{Media, MediaKind, Mode, Playback, SavedPlayback, Source, Status, Volume},
    network::Interrupted,
    storage::Storage,
};

use self::audio::{Active, PlaybackRequest};

pub enum Action {
    Play(Source, Arc<Vec<Media>>, usize),
    Toggle,
    Next,
    Previous,
    Seek(u64),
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
    Feed(u64, Source, Result<Vec<Media>>),
}

type Request = (Action, oneshot::Sender<Result<()>>);

#[derive(Clone)]
pub struct Player {
    commands: mpsc::Sender<Request>,
    changes: watch::Receiver<Playback>,
    likes: Arc<std::sync::Mutex<LikeState>>,
}

#[derive(Default)]
struct LikeState {
    revision: u64,
    ids: HashSet<u64>,
}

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
        let likes = Arc::new(std::sync::Mutex::new(LikeState::default()));
        let actor = Actor {
            storage,
            netease,
            library,
            directory,
            queue,
            state,
            publish,
            audio_tx,
            async_tx,
            likes: likes.clone(),
            audio: None,
            epoch: 0,
            feed_epoch: 0,
            feed_pending: false,
            waiting_for_feed: false,
            shuffle: Vec::new(),
            history: Vec::new(),
            skip_budget: 0,
            seeded: false,
            last_saved: Instant::now(),
            retry_at: None,
            retry_count: 0,
            last_audio_progress: Instant::now(),
        };
        tokio::spawn(actor.run(receive_commands, receive_audio, receive_async));
        Self {
            commands,
            changes,
            likes,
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

    pub fn update_like(&self, track: u64, liked: bool) {
        let mut cache = self.likes.lock().unwrap();
        cache.revision = cache.revision.wrapping_add(1);
        if liked {
            cache.ids.insert(track);
        } else {
            cache.ids.remove(&track);
        }
    }
}

struct Actor {
    storage: Storage,
    netease: Netease,
    library: Library,
    directory: PathBuf,
    queue: SavedPlayback,
    state: Playback,
    publish: watch::Sender<Playback>,
    audio_tx: mpsc::Sender<audio::Event>,
    async_tx: mpsc::Sender<AsyncEvent>,
    likes: Arc<std::sync::Mutex<LikeState>>,
    audio: Option<Active>,
    epoch: u64,
    feed_epoch: u64,
    feed_pending: bool,
    waiting_for_feed: bool,
    shuffle: Vec<usize>,
    history: Vec<usize>,
    skip_budget: usize,
    seeded: bool,
    last_saved: Instant,
    retry_at: Option<Instant>,
    retry_count: usize,
    last_audio_progress: Instant,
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
                    self.publish();
                    let _ = reply.send(result);
                    if quit { return; }
                }
                Some(event) = audio_events.recv() => self.audio_finished(event),
                Some(event) = async_events.recv() => self.resolve(event),
                Ok(()) = account.changed() => {
                    let id = *account.borrow_and_update();
                    if self.queue.account_id != id {
                        self.switch_account(id);
                    }
                    self.refresh_account(id);
                }
                _ = ticks.tick() => {
                    let was_liked = self.state.liked;
                    self.update_liked();
                    if self.retry_at.is_some_and(|deadline| deadline <= Instant::now()) {
                        self.start();
                        self.publish();
                    } else if self.audio.is_some() {
                        let previous_preview = self.state.preview;
                        self.read_clock();
                        if self.state.status != Status::Paused {
                            if self.last_audio_progress.elapsed() >= Duration::from_secs(45) {
                                self.schedule_recovery(Interrupted::with_message("播放连接超时"));
                            }
                            if self.last_saved.elapsed() >= Duration::from_secs(5) {
                                self.save();
                            }
                            self.publish();
                        } else if previous_preview != self.state.preview || was_liked != self.state.liked {
                            self.publish();
                        }
                    } else if was_liked != self.state.liked {
                        self.publish();
                    }
                }
            }
        }
    }

    fn apply(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Play(source, items, index) => {
                ensure!(index < items.len(), "曲目已更新，请刷新列表");
                self.cancel_feed();
                if self.state.mode == Mode::Heart {
                    self.set_mode(Mode::Order)?;
                }
                self.queue.items = items.as_ref().clone();
                self.queue.source = Some(source);
                self.queue.index = None;
                self.shuffle.clear();
                self.history.clear();
                self.seeded = false;
                self.skip_budget = 0;
                self.select(index, false, true);
            }
            Action::Toggle => {
                self.state.error = None;
                if self.waiting_for_feed {
                    self.waiting_for_feed = false;
                    self.state.status = Status::Paused;
                } else if self.state.status != Status::Paused {
                    self.read_clock();
                    self.retry_at = None;
                    self.state.status = Status::Paused;
                    if let Some(audio) = &self.audio {
                        audio.pause(true);
                    }
                    self.save();
                } else if let Some(audio) = &self.audio {
                    self.state.status = Status::Playing;
                    self.last_audio_progress = Instant::now();
                    audio.pause(false);
                } else {
                    ensure!(self.state.track.is_some(), "请先选择一首歌曲");
                    let (start, end) = self.state.playable_bounds();
                    if end > 0 && self.state.position_ms >= end {
                        self.state.position_ms = start;
                    }
                    self.retry_count = 0;
                    self.start();
                }
            }
            Action::Next => {
                self.skip_budget = 0;
                self.advance(false);
            }
            Action::Previous => {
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
                    self.select(previous, false, true);
                }
            }
            Action::Seek(ms) => {
                ensure!(self.state.track.is_some(), "当前没有曲目");
                let playing = self.state.status != Status::Paused;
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
            Action::Volume(volume) => self.set_volume(volume)?,
            Action::VolumeStep(delta) => self.set_volume(self.state.volume.0 + delta)?,
            Action::ToggleMute => {
                self.state.muted = !self.state.muted;
                if let Some(audio) = &self.audio {
                    audio.volume(self.effective_volume());
                }
            }
            Action::CycleMode => {
                let next = self.state.mode.next();
                self.set_mode(next)?;
                self.state.error = None;
                if next == Mode::Heart {
                    let waiting = self.waiting_for_feed;
                    self.cancel_feed();
                    self.waiting_for_feed = waiting;
                    self.fetch_feed(Source::Heart);
                } else if self.queue.source == Some(Source::Heart) {
                    self.queue.source = None;
                    self.cancel_feed();
                    self.save();
                } else if self.feed_pending && self.queue.source != Some(Source::Fm) {
                    self.cancel_feed();
                }
            }
            Action::RetryFeed => {
                self.state.error = None;
                if self.state.mode == Mode::Heart {
                    self.fetch_feed(Source::Heart);
                } else if self.queue.source == Some(Source::Fm) {
                    self.fetch_feed(Source::Fm);
                }
            }
            Action::Settings { reconnect, restart } => {
                let preferences = self.storage.settings();
                let was_active = self.state.status != Status::Paused;
                self.read_clock();
                self.state.mode = preferences.mode;
                self.state.volume = preferences.volume;
                if self.state.mode != Mode::Heart && self.queue.source == Some(Source::Heart) {
                    self.queue.source = None;
                    self.cancel_feed();
                }
                if reconnect || restart {
                    self.drop_audio();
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
                    audio.volume(self.effective_volume());
                }
            }
            Action::Quit => {
                self.read_clock();
                self.drop_audio();
                self.save();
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
            audio.volume(self.effective_volume());
        }
        Ok(())
    }

    fn set_mode(&mut self, mode: Mode) -> Result<()> {
        self.storage
            .change_settings(|settings| settings.mode = mode)?;
        self.state.mode = mode;
        self.shuffle.clear();
        self.history.clear();
        Ok(())
    }

    fn read_clock(&mut self) {
        if let Some(audio) = &self.audio {
            if let Some(position) = audio.position() {
                let last_position = self.state.position_ms;
                self.state.preview = position.preview;
                let (_, end) = self.state.playable_bounds();
                self.state.position_ms = if end == 0 {
                    position.position_ms
                } else {
                    position.position_ms.min(end)
                };
                if self.state.position_ms != last_position {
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
        self.last_audio_progress = Instant::now();
        self.epoch = self.epoch.wrapping_add(1);
        let preferences = self.storage.settings();
        self.audio = Some(Active::start(
            PlaybackRequest {
                epoch: self.epoch,
                song: track.id,
                start_ms: self.state.position_ms,
                volume: self.effective_volume(),
                quality: preferences.quality,
                output_device: preferences.output_device.map(|device| device.id),
            },
            self.netease.clone(),
            self.directory.clone(),
            self.audio_tx.clone(),
        ));
        self.state.status = if self.retry_count > 0 {
            Status::Recovering
        } else {
            Status::Buffering
        };
        self.state.error = None;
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

    fn select(&mut self, index: usize, remember: bool, play: bool) {
        self.drop_audio();
        self.retry_count = 0;
        if remember && let Some(previous) = self.queue.index.filter(|previous| *previous != index) {
            self.history.push(previous);
        }
        self.queue.index = Some(index);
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
            self.start();
            self.prefetch();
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
        }
    }

    fn drop_audio(&mut self) {
        self.audio = None;
        self.retry_at = None;
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn advance(&mut self, natural: bool) {
        let Some(index) = self.queue.index else {
            return;
        };
        if natural && self.state.mode == Mode::RepeatOne {
            self.select(index, false, true);
            return;
        }
        if let Some(source @ (Source::Fm | Source::Heart)) = self.queue.source.clone() {
            if index + 1 < self.queue.items.len() {
                self.select(index + 1, true, true);
            } else {
                self.drop_audio();
                self.waiting_for_feed = true;
                self.state.status = Status::Buffering;
                self.fetch_feed(source);
            }
            return;
        }
        let next = match self.state.mode {
            Mode::Shuffle => {
                if self.shuffle.is_empty() {
                    self.shuffle = (0..self.queue.items.len())
                        .filter(|candidate| *candidate != index)
                        .collect();
                    self.shuffle.shuffle(&mut rand::rng());
                }
                self.shuffle.pop()
            }
            Mode::RepeatAll if !self.queue.items.is_empty() => {
                Some((index + 1) % self.queue.items.len())
            }
            _ => (index + 1 < self.queue.items.len()).then_some(index + 1),
        };
        if let Some(next) = next {
            self.select(next, true, true);
        } else if natural {
            self.drop_audio();
            self.state.status = Status::Paused;
            let (_, end) = self.state.playable_bounds();
            if end > 0 {
                self.state.position_ms = end;
            }
            self.save();
        }
    }

    fn audio_finished(&mut self, audio::Event::Finished(epoch, result): audio::Event) {
        if epoch != self.epoch {
            return;
        }
        self.read_clock();
        if let Err(error) = &result
            && (error.is::<Interrupted>() || error.is::<audio::RestartOutput>())
        {
            self.schedule_recovery(result.unwrap_err());
            self.publish();
            return;
        }
        let paused = self.state.status == Status::Paused;
        self.drop_audio();
        match result {
            Ok(()) if !paused => {
                self.skip_budget = 4;
                self.advance(true);
            }
            Ok(()) => {}
            Err(error) => {
                self.state.status = Status::Paused;
                self.state.error = Some(error.to_string());
                if self.skip_budget > 0 && error.is::<MediaUnavailable>() {
                    self.skip_budget -= 1;
                    self.advance(false);
                }
            }
        }
        self.save();
        self.publish();
    }

    fn cancel_feed(&mut self) {
        self.feed_epoch = self.feed_epoch.wrapping_add(1);
        self.feed_pending = false;
        self.waiting_for_feed = false;
    }

    fn prefetch(&mut self) {
        if self
            .queue
            .index
            .is_some_and(|index| index + 2 >= self.queue.items.len())
            && let Some(source @ (Source::Fm | Source::Heart)) = &self.queue.source
        {
            self.fetch_feed(source.clone());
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
        let seed = self
            .state
            .track
            .as_ref()
            .filter(|media| media.kind == MediaKind::Song)
            .map(|media| media.id);
        tokio::spawn(async move {
            let result = if source == Source::Heart {
                client.heart(seed).await
            } else {
                client.songs(&source).await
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
        self.seeded = false;
        self.shuffle.clear();
        self.history.clear();
        let mut likes = self.likes.lock().unwrap();
        likes.revision = likes.revision.wrapping_add(1);
        likes.ids.clear();
        drop(likes);
        self.queue = SavedPlayback {
            account_id: id,
            ..SavedPlayback::default()
        };
        self.state.track = None;
        self.state.position_ms = 0;
        self.state.duration_ms = 0;
        self.state.preview = None;
        self.state.status = Status::Paused;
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
                self.queue.items = vec![track];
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
                    self.queue.items = items.as_ref().clone();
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

    fn accept_feed(&mut self, source: Source, result: Result<Vec<Media>>) {
        let result = result.and_then(|items| {
            let switching = self.queue.source.as_ref() != Some(&source);
            let offset = if switching {
                self.queue.index.map_or(0, |index| index + 1)
            } else {
                self.queue.items.len()
            };
            let start = if switching {
                offset.saturating_sub(1)
            } else {
                offset.saturating_sub(80)
            };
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
            self.queue.items.truncate(offset);
            self.queue.items.extend(items);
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
                    self.waiting_for_feed = false;
                }
            }
        }
    }

    fn update_liked(&mut self) {
        self.state.liked = self.state.track.as_ref().is_some_and(|track| {
            track.kind == MediaKind::Song && self.likes.lock().unwrap().ids.contains(&track.id)
        });
    }

    fn publish(&mut self) {
        self.state.source = self.queue.source.clone();
        self.update_liked();
        self.publish.send_replace(self.state.clone());
    }

    fn save(&mut self) {
        self.queue.position_ms = self.state.position_ms;
        self.queue.preview = self.state.preview;
        if let Err(error) = self.storage.save_playback(&self.queue) {
            eprintln!("Longa: {error:#}");
        }
        self.last_saved = Instant::now();
    }
}
