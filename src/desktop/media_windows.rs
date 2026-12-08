use std::ffi::c_void;

use anyhow::{Context, Result};
use axum::body::Bytes;
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    Media::{
        MediaPlaybackStatus, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
        SystemMediaTransportControls, SystemMediaTransportControlsButton as Button,
        SystemMediaTransportControlsButtonPressedEventArgs,
        SystemMediaTransportControlsDisplayUpdater, SystemMediaTransportControlsTimelineProperties,
    },
    Storage::Streams::{DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference},
    Win32::{
        Foundation::HWND,
        System::WinRT::{
            ISystemMediaTransportControlsInterop, RO_INIT_MULTITHREADED, RO_INIT_SINGLETHREADED,
            RO_INIT_TYPE, RoInitialize, RoUninitialize,
        },
    },
    core::{HSTRING, factory},
};

use crate::playback::Action;

use super::{Frame, Handler};

pub type Artwork = RandomAccessStreamReference;

struct Apartment;

impl Apartment {
    fn open(model: RO_INIT_TYPE) -> Result<Self> {
        unsafe { RoInitialize(model)? };
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

pub async fn prepare_artwork(bytes: Bytes) -> Option<Artwork> {
    tokio::task::spawn_blocking(move || {
        let _apartment = Apartment::open(RO_INIT_MULTITHREADED)?;
        let stream = InMemoryRandomAccessStream::new()?;
        let writer = DataWriter::CreateDataWriter(&stream)?;
        writer.WriteBytes(&bytes)?;
        writer.StoreAsync()?.join()?;
        writer.DetachStream()?;
        stream.Seek(0)?;
        Ok::<_, anyhow::Error>(RandomAccessStreamReference::CreateFromStream(&stream)?)
    })
    .await
    .ok()?
    .ok()
}

pub struct Session {
    controls: SystemMediaTransportControls,
    display: SystemMediaTransportControlsDisplayUpdater,
    timeline: SystemMediaTransportControlsTimelineProperties,
    artwork: Option<Artwork>,
    buttons: Option<i64>,
    position: Option<i64>,
    playing: Option<bool>,
    _apartment: Apartment,
}

impl Session {
    pub fn new(hwnd: Option<*mut c_void>, handler: Handler) -> Result<Self> {
        let hwnd = HWND(hwnd.context("找不到媒体控件使用的托盘窗口")?);
        let apartment = Apartment::open(RO_INIT_SINGLETHREADED)?;
        let interop =
            factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
        let controls: SystemMediaTransportControls = unsafe { interop.GetForWindow(hwnd)? };
        let mut session = Self {
            display: controls.DisplayUpdater()?,
            timeline: SystemMediaTransportControlsTimelineProperties::new()?,
            controls,
            artwork: None,
            buttons: None,
            position: None,
            playing: None,
            _apartment: apartment,
        };
        let buttons = {
            let handler = handler.clone();
            TypedEventHandler::<
                SystemMediaTransportControls,
                SystemMediaTransportControlsButtonPressedEventArgs,
            >::new(move |_, event| {
                let Some(event) = event.as_ref() else {
                    return Ok(());
                };
                let action = match event.Button()? {
                    Button::Play => Action::SetPlaying(true),
                    Button::Pause => Action::SetPlaying(false),
                    Button::Stop => Action::Stop,
                    Button::Next => Action::Next,
                    Button::Previous => Action::Previous,
                    _ => return Ok(()),
                };
                handler(action);
                Ok(())
            })
        };
        session.buttons = Some(session.controls.ButtonPressed(&buttons)?);
        let position = TypedEventHandler::<
            SystemMediaTransportControls,
            PlaybackPositionChangeRequestedEventArgs,
        >::new(move |_, event| {
            if let Some(event) = event.as_ref() {
                let time = event.RequestedPlaybackPosition()?.whole_millis().max(0) as u64;
                handler(Action::MediaSeek(time));
            }
            Ok(())
        });
        session.position = Some(
            session
                .controls
                .PlaybackPositionChangeRequested(&position)?,
        );
        session.controls.SetIsEnabled(false)?;
        Ok(session)
    }

    pub fn artwork(&mut self, artwork: Option<Artwork>) {
        self.artwork = artwork;
    }

    pub fn publish(&mut self, frame: &Frame, metadata: bool) -> Result<()> {
        if self.playing.is_none() {
            self.controls.SetIsEnabled(true)?;
            self.controls.SetIsPlayEnabled(true)?;
            self.controls.SetIsPauseEnabled(true)?;
            self.controls.SetIsStopEnabled(true)?;
            self.controls.SetIsNextEnabled(true)?;
            self.controls.SetIsPreviousEnabled(true)?;
        }
        if metadata {
            self.display.ClearAll()?;
            self.display.SetType(MediaPlaybackType::Music)?;
            let music = self.display.MusicProperties()?;
            music.SetTitle(&HSTRING::from(&frame.title))?;
            music.SetArtist(&HSTRING::from(&frame.artist))?;
            music.SetAlbumTitle(&HSTRING::from(&frame.album))?;
            if let Some(artwork) = &self.artwork {
                self.display.SetThumbnail(artwork)?;
            }
            self.display.Update()?;
            let duration = timeline_time(frame.duration);
            self.timeline.SetStartTime(TimeSpan::default())?;
            self.timeline.SetMinSeekTime(TimeSpan::default())?;
            self.timeline.SetEndTime(duration)?;
            self.timeline.SetMaxSeekTime(duration)?;
        }
        if self.playing != Some(frame.playing) {
            self.controls.SetPlaybackStatus(if frame.playing {
                MediaPlaybackStatus::Playing
            } else {
                MediaPlaybackStatus::Paused
            })?;
            self.playing = Some(frame.playing);
        }
        self.timeline.SetPosition(timeline_time(frame.position))?;
        self.controls.UpdateTimelineProperties(&self.timeline)?;
        Ok(())
    }

    pub fn clear(&mut self) -> Result<()> {
        self.artwork = None;
        self.playing = None;
        self.controls.SetIsEnabled(false)?;
        self.controls
            .SetPlaybackStatus(MediaPlaybackStatus::Closed)?;
        self.display.ClearAll()?;
        self.display.Update()?;
        Ok(())
    }
}

fn timeline_time(milliseconds: u64) -> TimeSpan {
    TimeSpan::from_millis(milliseconds.try_into().unwrap_or(i64::MAX))
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.clear();
        if let Some(token) = self.buttons.take() {
            let _ = self.controls.RemoveButtonPressed(token);
        }
        if let Some(token) = self.position.take() {
            let _ = self.controls.RemovePlaybackPositionChangeRequested(token);
        }
    }
}
