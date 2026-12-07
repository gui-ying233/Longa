use serde::Serialize;
use tao::{
    dpi::{LogicalPosition, LogicalSize},
    event_loop::EventLoopWindowTarget,
    window::WindowBuilder,
};

use crate::{
    DesktopEvent,
    library::Library,
    model::{MediaKind, Playback},
};

#[cfg(target_os = "macos")]
#[path = "lyrics_macos.rs"]
mod mac;
#[cfg(windows)]
#[path = "lyrics_windows.rs"]
mod windows;
#[cfg(target_os = "macos")]
pub use mac::Window;
#[cfg(windows)]
pub use windows::Window;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Frame {
    line: String,
    translation: Option<String>,
}

impl Frame {
    pub async fn from_playback(state: &Playback, library: &Library) -> Self {
        let Some(track) = &state.track else {
            return Self {
                line: "暂无歌词".into(),
                translation: None,
            };
        };
        if track.kind == MediaKind::Song
            && let Some(lines) = library.cached_lyrics(track.id).await
            && let Some(line) = lines
                .iter()
                .rfind(|line| line.time_ms.is_some_and(|time| time <= state.position_ms))
                .or_else(|| lines.first().filter(|line| line.time_ms.is_none()))
        {
            return Self {
                line: line.text.clone(),
                translation: line.translation.clone(),
            };
        }
        Self {
            line: track.title.clone(),
            translation: None,
        }
    }
}

pub enum WindowAction {
    #[cfg(target_os = "macos")]
    Drag,
    Close,
}

fn builder(target: &EventLoopWindowTarget<DesktopEvent>) -> WindowBuilder {
    let mut width = 768.0_f64;
    let height = 94.0;
    let mut builder = WindowBuilder::new()
        .with_title("Longa 桌面歌词")
        .with_always_on_top(true)
        .with_decorations(false)
        .with_maximizable(false)
        .with_minimizable(false)
        .with_resizable(false)
        .with_visible(false);
    if let Some(monitor) = target.primary_monitor() {
        let scale = monitor.scale_factor();
        let size = monitor.size().to_logical::<f64>(scale);
        let top_left = monitor.position().to_logical::<f64>(scale);
        width = width.min((size.width - 44.0).max(280.0));
        let position = LogicalPosition::new(
            top_left.x + (size.width - width) / 2.0,
            top_left.y + size.height - height - 88.0,
        );
        builder = builder.with_position(position);
    }
    builder.with_inner_size(LogicalSize::new(width, height))
}
