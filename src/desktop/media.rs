use std::{
    ffi::c_void,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use tokio::{runtime::Handle, sync::watch};
use tokio_util::task::AbortOnDropHandle;

use crate::{
    DesktopEvent,
    library::Library,
    model::{MediaKind, Playback, Status},
    playback::{Action, Player},
};

use super::Desktop;

#[cfg(target_os = "macos")]
#[path = "media_macos.rs"]
mod native;
#[cfg(windows)]
#[path = "media_windows.rs"]
mod native;

type Handler = Arc<dyn Fn(Action) + Send + Sync>;

#[derive(Clone, PartialEq)]
pub struct Frame {
    track: (MediaKind, u64),
    title: String,
    artist: String,
    album: String,
    artwork: Option<String>,
    duration: u64,
    position: u64,
    playing: bool,
}

pub enum Update {
    Playback(Option<Frame>),
    Artwork(String, native::Artwork),
}

pub(super) struct Session {
    native: native::Session,
    last: Option<Frame>,
}

impl Session {
    pub fn new(hwnd: Option<*mut c_void>, player: Player, io: Handle) -> Result<Self> {
        let handler = Arc::new(move |action| {
            let player = player.clone();
            io.spawn(async move {
                if let Err(error) = player.command(action).await {
                    eprintln!("Longa: 系统媒体控制：{error}");
                }
            });
        });
        Ok(Self {
            native: native::Session::new(hwnd, handler)?,
            last: None,
        })
    }

    pub fn update(&mut self, update: Update) -> Result<()> {
        match update {
            Update::Playback(Some(frame)) => {
                let metadata = self
                    .last
                    .as_ref()
                    .is_none_or(|last| !last.same_media(&frame));
                if self.last.as_ref().and_then(|last| last.artwork.as_ref())
                    != frame.artwork.as_ref()
                {
                    self.native.artwork(None);
                }
                self.native.publish(&frame, metadata)?;
                self.last = Some(frame);
            }
            Update::Playback(None) => {
                if self.last.take().is_some() {
                    self.native.clear()?;
                }
            }
            Update::Artwork(id, artwork) => {
                if let Some(frame) = &self.last
                    && frame.artwork.as_ref() == Some(&id)
                {
                    self.native.artwork(Some(artwork));
                    self.native.publish(frame, true)?;
                }
            }
        }
        Ok(())
    }
}

impl Frame {
    fn build(state: &Playback, library: &Library) -> Option<Self> {
        let track = state.track.as_ref().filter(|_| state.media_active)?;
        let (start, end) = state.playable_bounds();
        let duration = end.saturating_sub(start);
        let position = state.position_ms.saturating_sub(start);
        Some(Self {
            track: (track.kind, track.id),
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            artwork: library.artwork.identify(track.cover.as_deref()),
            duration,
            position: if duration == 0 {
                position
            } else {
                position.min(duration)
            },
            playing: state.status == Status::Playing,
        })
    }

    fn same_media(&self, other: &Self) -> bool {
        self.track == other.track
            && self.title == other.title
            && self.artist == other.artist
            && self.album == other.album
            && self.artwork == other.artwork
            && self.duration == other.duration
    }

    fn changed(&self, last: &Self, elapsed: Duration) -> bool {
        !self.same_media(last)
            || self.playing != last.playing
            || self.position < last.position
            || self.position != last.position
                && (!self.playing
                    || elapsed >= Duration::from_secs(1)
                    || u128::from(self.position - last.position) > elapsed.as_millis() + 550)
    }
}

pub(super) async fn follow(
    desktop: Desktop,
    mut playback: watch::Receiver<Playback>,
    library: Library,
) {
    let mut shown: Option<Frame> = None;
    let mut sent = Instant::now();
    let mut cover: Option<String> = None;
    let mut artwork = None;
    loop {
        let frame = Frame::build(&playback.borrow_and_update(), &library);
        let changed = match (&frame, &shown) {
            (Some(frame), Some(last)) => frame.changed(last, sent.elapsed()),
            _ => frame.is_some() != shown.is_some(),
        };
        if changed {
            if !desktop.post(DesktopEvent::Media(Update::Playback(frame.clone()))) {
                return;
            }
            shown = frame.clone();
            sent = Instant::now();
        }
        let next = frame.and_then(|frame| frame.artwork);
        if cover != next {
            cover = next;
            artwork = cover.clone().map(|id| {
                let library = library.clone();
                AbortOnDropHandle::new(tokio::spawn(async move {
                    let bytes = library.artwork_bytes(&id).await?;
                    let image = native::prepare_artwork(bytes).await?;
                    Some(Update::Artwork(id, image))
                }))
            });
        }
        loop {
            tokio::select! {
                changed = playback.changed() => {
                    if changed.is_err() { return; }
                    break;
                }
                image = async { artwork.as_mut().expect("artwork request").await }, if artwork.is_some() => {
                    artwork = None;
                    if let Ok(Some(image)) = image
                        && !desktop.post(DesktopEvent::Media(image))
                    {
                        return;
                    }
                }
            }
        }
    }
}
