use std::{ffi::c_void, ptr::NonNull};

use anyhow::Result;
use axum::body::Bytes;
use block2::RcBlock;
use objc2::{AnyThread, rc::Retained, runtime::AnyObject};
use objc2_app_kit::NSImage;
use objc2_foundation::{NSData, NSMutableDictionary, NSNumber, NSString};
use objc2_media_player::{
    MPChangePlaybackPositionCommandEvent, MPMediaItemArtwork, MPMediaItemPropertyAlbumTitle,
    MPMediaItemPropertyArtist, MPMediaItemPropertyArtwork, MPMediaItemPropertyPlaybackDuration,
    MPMediaItemPropertyTitle, MPNowPlayingInfoCenter, MPNowPlayingInfoPropertyElapsedPlaybackTime,
    MPNowPlayingInfoPropertyPlaybackRate, MPNowPlayingPlaybackState, MPRemoteCommand,
    MPRemoteCommandCenter, MPRemoteCommandEvent, MPRemoteCommandHandlerStatus,
};

use crate::playback::Action;

use super::{Frame, Handler};

pub type Artwork = Bytes;
type Command = Retained<MPRemoteCommand>;
type Target = Retained<AnyObject>;

pub async fn prepare_artwork(bytes: Bytes) -> Option<Artwork> {
    Some(bytes)
}

pub struct Session {
    center: Retained<MPNowPlayingInfoCenter>,
    commands: Vec<(Command, Target)>,
    info: Retained<NSMutableDictionary<NSString, AnyObject>>,
    artwork: Option<Retained<MPMediaItemArtwork>>,
    playing: Option<bool>,
}

impl Session {
    pub fn new(_: Option<*mut c_void>, handler: Handler) -> Result<Self> {
        unsafe {
            let center = MPNowPlayingInfoCenter::defaultCenter();
            let remote = MPRemoteCommandCenter::sharedCommandCenter();
            let actions: [(Command, fn() -> Action); 6] = [
                (remote.playCommand(), || Action::SetPlaying(true)),
                (remote.pauseCommand(), || Action::SetPlaying(false)),
                (remote.togglePlayPauseCommand(), || Action::Toggle),
                (remote.stopCommand(), || Action::Stop),
                (remote.nextTrackCommand(), || Action::Next),
                (remote.previousTrackCommand(), || Action::Previous),
            ];
            let mut commands: Vec<_> = actions
                .into_iter()
                .map(|(command, action)| bind(command, handler.clone(), move |_| Some(action())))
                .collect();
            commands.push(bind(
                remote.changePlaybackPositionCommand().into_super(),
                handler,
                |event| {
                    let event = event.cast::<MPChangePlaybackPositionCommandEvent>();
                    let seconds = event.as_ref().positionTime();
                    (seconds.is_finite() && seconds >= 0.0)
                        .then_some(Action::MediaSeek((seconds * 1000.0) as u64))
                },
            ));
            Ok(Self {
                center,
                commands,
                info: NSMutableDictionary::new(),
                artwork: None,
                playing: None,
            })
        }
    }

    pub fn artwork(&mut self, artwork: Option<Artwork>) {
        self.artwork = artwork.and_then(|bytes| unsafe {
            let data = NSData::with_bytes(&bytes);
            let image = NSImage::initWithData(NSImage::alloc(), &data)?;
            let size = image.size();
            let block = RcBlock::new(move |_| {
                NonNull::new(Retained::autorelease_return(image.clone())).expect("artwork")
            });
            Some(MPMediaItemArtwork::initWithBoundsSize_requestHandler(
                MPMediaItemArtwork::alloc(),
                size,
                &block,
            ))
        });
    }

    pub fn publish(&mut self, frame: &Frame, metadata: bool) -> Result<()> {
        unsafe {
            if metadata {
                self.info.removeAllObjects();
                self.info
                    .insert(MPMediaItemPropertyTitle, &NSString::from_str(&frame.title));
                self.info.insert(
                    MPMediaItemPropertyArtist,
                    &NSString::from_str(&frame.artist),
                );
                self.info.insert(
                    MPMediaItemPropertyAlbumTitle,
                    &NSString::from_str(&frame.album),
                );
                if frame.duration > 0 {
                    self.info.insert(
                        MPMediaItemPropertyPlaybackDuration,
                        &NSNumber::new_f64(frame.duration as f64 / 1000.0),
                    );
                }
                if let Some(art) = &self.artwork {
                    self.info.insert(MPMediaItemPropertyArtwork, art);
                }
            }
            self.info.insert(
                MPNowPlayingInfoPropertyElapsedPlaybackTime,
                &NSNumber::new_f64(frame.position as f64 / 1000.0),
            );
            self.info.insert(
                MPNowPlayingInfoPropertyPlaybackRate,
                &NSNumber::new_f64(if frame.playing { 1.0 } else { 0.0 }),
            );
            self.center.setNowPlayingInfo(Some(&self.info));
            if self.playing != Some(frame.playing) {
                if self.playing.is_none() {
                    for (command, _) in &self.commands {
                        command.setEnabled(true);
                    }
                }
                self.center.setPlaybackState(if frame.playing {
                    MPNowPlayingPlaybackState::Playing
                } else {
                    MPNowPlayingPlaybackState::Paused
                });
                self.playing = Some(frame.playing);
            }
        }
        Ok(())
    }

    pub fn clear(&mut self) -> Result<()> {
        self.playing = None;
        self.artwork = None;
        unsafe {
            self.center
                .setPlaybackState(MPNowPlayingPlaybackState::Stopped);
            self.center.setNowPlayingInfo(None);
            self.info.removeAllObjects();
            for (command, _) in &self.commands {
                command.setEnabled(false);
            }
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.clear();
        unsafe {
            for (command, target) in &self.commands {
                command.removeTarget(Some(target));
            }
        }
    }
}

fn bind(
    command: Command,
    handler: Handler,
    action: impl Fn(NonNull<MPRemoteCommandEvent>) -> Option<Action> + 'static,
) -> (Command, Target) {
    let block = RcBlock::new(move |event| {
        if let Some(action) = action(event) {
            handler(action);
            MPRemoteCommandHandlerStatus::Success
        } else {
            MPRemoteCommandHandlerStatus::CommandFailed
        }
    });
    unsafe {
        let target = command.addTargetWithHandler(&block);
        command.setEnabled(false);
        (command, target)
    }
}
