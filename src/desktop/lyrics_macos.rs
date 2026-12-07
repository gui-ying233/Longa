use anyhow::{Context, Result};
use tao::{event_loop::EventLoopWindowTarget, window::WindowId};
use wry::{WebView, WebViewBuilder};

use super::{Frame, WindowAction, builder};
use crate::{DesktopEvent, desktop::Desktop};

pub struct Window {
    view: WebView,
    host: tao::window::Window,
}

impl Window {
    pub fn open(target: &EventLoopWindowTarget<DesktopEvent>, desktop: Desktop) -> Result<Self> {
        let host = builder(target)
            .with_transparent(true)
            .build(target)
            .context("无法打开桌面歌词窗口")?;
        let loaded = desktop.clone();
        let view = WebViewBuilder::new()
            .with_transparent(true)
            .with_incognito(true)
            .with_hotkeys_zoom(false)
            .with_html(include_str!("../../assets/desktop-lyrics.html"))
            .with_navigation_handler(|url| url == "about:blank")
            .with_on_page_load_handler(move |event, _| {
                if matches!(event, wry::PageLoadEvent::Finished) {
                    loaded.post(DesktopEvent::LyricsReady);
                }
            })
            .with_ipc_handler(move |request| {
                let action = match request.body().as_str() {
                    "drag" => WindowAction::Drag,
                    "close" => WindowAction::Close,
                    _ => return,
                };
                desktop.post(DesktopEvent::LyricsAction(action));
            })
            .build(&host)
            .context("无法初始化桌面歌词")?;
        host.set_visible(true);
        Ok(Self { view, host })
    }

    pub fn id(&self) -> WindowId {
        self.host.id()
    }

    pub fn drag(&self) {
        let _ = self.host.drag_window();
    }

    pub fn show(&self, frame: &Frame) {
        if let Ok(json) = serde_json::to_string(frame) {
            let _ = self
                .view
                .evaluate_script(&format!("window.showLyric?.({json})"));
        }
    }
}
