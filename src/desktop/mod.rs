use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use global_hotkey::{GlobalHotKeyManager, hotkey::HotKey};
use serde::Serialize;
use tao::{
    event_loop::{EventLoopProxy, EventLoopWindowTarget},
    window::WindowId,
};
use tokio::{
    runtime::Handle,
    sync::{oneshot, watch},
};

use crate::{
    DesktopEvent,
    library::Library,
    model::{MediaKind, Shortcut, ShortcutAction, ShortcutScope, Shortcuts},
    playback::{Action, Player},
    storage::Storage,
};

mod autostart;
pub mod browser;
pub mod lyrics;
pub mod media;
pub mod update;

#[derive(Clone)]
pub struct Desktop {
    events: EventLoopProxy<DesktopEvent>,
    lyrics_visible: watch::Sender<bool>,
}

pub enum Request {
    Status,
    ApplyShortcuts(Shortcuts),
    Lyrics(bool),
    Startup(bool),
    Trigger(Shortcut),
    Reset,
}

#[derive(Serialize)]
pub struct Status {
    pub desktop_lyrics: bool,
    pub auto_start: autostart::State,
    pub shortcut_error: Option<String>,
}

pub struct Controller {
    desktop: Desktop,
    storage: Storage,
    player: Player,
    library: Library,
    io: Handle,
    registered: Bindings,
    shortcut_error: Option<String>,
    lyrics: Option<lyrics::Window>,
    latest: Option<lyrics::Frame>,
    media: Option<media::Session>,
}

impl Desktop {
    pub fn new(events: EventLoopProxy<DesktopEvent>) -> Self {
        Self {
            events,
            lyrics_visible: watch::channel(false).0,
        }
    }

    pub fn subscribe_lyrics_visibility(&self) -> watch::Receiver<bool> {
        self.lyrics_visible.subscribe()
    }

    pub async fn request(&self, request: Request) -> Result<Status> {
        let (send, read) = oneshot::channel();
        self.post(DesktopEvent::Configure(request, send))
            .then_some(())
            .context("桌面服务已停止")?;
        read.await.context("桌面服务已停止")?
    }

    pub fn post(&self, event: DesktopEvent) -> bool {
        self.events.send_event(event).is_ok()
    }
}

impl Controller {
    pub fn new(
        desktop: Desktop,
        storage: Storage,
        player: Player,
        library: Library,
        io: Handle,
    ) -> Self {
        io.spawn(follow_lyrics(
            desktop.clone(),
            player.subscribe(),
            library.clone(),
            desktop.subscribe_lyrics_visibility(),
        ));
        Self {
            desktop,
            storage,
            player,
            library,
            io,
            registered: Bindings::default(),
            shortcut_error: None,
            lyrics: None,
            latest: None,
            media: None,
        }
    }

    pub fn initialize(&mut self, target: &EventLoopWindowTarget<DesktopEvent>) {
        let preferences = self.storage.settings();
        self.shortcut_error = self
            .registered
            .apply(&preferences.shortcuts)
            .err()
            .map(|error| error.to_string());
        if preferences.desktop_lyrics
            && let Err(error) = self.show_lyrics(true, target)
        {
            eprintln!("Longa: 桌面歌词：{error:#}");
        }
    }

    pub fn initialize_media(&mut self, hwnd: Option<*mut std::ffi::c_void>) {
        match media::Session::new(hwnd, self.player.clone(), self.io.clone()) {
            Ok(session) => {
                self.media = Some(session);
                self.io.spawn(media::follow(
                    self.desktop.clone(),
                    self.player.subscribe(),
                    self.library.clone(),
                ));
            }
            Err(error) => eprintln!("Longa: 系统媒体会话：{error:#}"),
        }
    }

    pub fn media(&mut self, update: media::Update) {
        if let Some(session) = &mut self.media
            && let Err(error) = session.update(update)
        {
            eprintln!("Longa: 系统媒体会话：{error:#}");
        }
    }

    pub fn close_media(&mut self) {
        drop(self.media.take());
    }

    pub fn handle(
        &mut self,
        request: Request,
        target: &EventLoopWindowTarget<DesktopEvent>,
    ) -> Result<Status> {
        match request {
            Request::Status => {}
            Request::ApplyShortcuts(next) => {
                let previous = self.storage.settings().shortcuts;
                self.registered.apply(&next)?;
                if let Err(error) = self
                    .storage
                    .change_settings(|settings| settings.shortcuts = next)
                {
                    self.shortcut_error = self
                        .registered
                        .apply(&previous)
                        .err()
                        .map(|error| error.to_string());
                    return Err(error);
                }
                self.shortcut_error = None;
            }
            Request::Lyrics(enabled) => self.set_lyrics(enabled, target)?,
            Request::Startup(enabled) => autostart::set(enabled)?,
            Request::Trigger(chord) => {
                let settings = self.storage.settings();
                if let Some((&action, _)) = settings
                    .shortcuts
                    .iter()
                    .find(|(_, binding)| binding.scope == ShortcutScope::Web && **binding == chord)
                {
                    self.activate(action, target)?;
                }
            }
            Request::Reset => {
                autostart::set(false)?;
                self.registered.apply(&Shortcuts::default())?;
                self.shortcut_error = None;
                self.show_lyrics(false, target)?;
            }
        }
        Ok(Status {
            desktop_lyrics: self.lyrics.is_some(),
            auto_start: autostart::status(),
            shortcut_error: self.shortcut_error.clone(),
        })
    }

    pub fn hotkey(&mut self, id: u32, target: &EventLoopWindowTarget<DesktopEvent>) {
        if let Some((_, action)) = self.registered.keys.get(&id)
            && let Err(error) = self.activate(*action, target)
        {
            eprintln!("Longa: 快捷键：{error:#}");
        }
    }

    fn activate(
        &mut self,
        action: ShortcutAction,
        target: &EventLoopWindowTarget<DesktopEvent>,
    ) -> Result<()> {
        let action = match action {
            ShortcutAction::Toggle => Action::Toggle,
            ShortcutAction::Previous => Action::Previous,
            ShortcutAction::Next => Action::Next,
            ShortcutAction::VolumeUp => Action::VolumeStep(0.05),
            ShortcutAction::VolumeDown => Action::VolumeStep(-0.05),
            ShortcutAction::DesktopLyrics => return self.set_lyrics(self.lyrics.is_none(), target),
            ShortcutAction::Like | ShortcutAction::Unlike => {
                if let Some(track) = self
                    .player
                    .snapshot()
                    .track
                    .filter(|track| track.kind == MediaKind::Song)
                {
                    let result = self
                        .player
                        .set_like(track.id, action == ShortcutAction::Like)?;
                    self.io.spawn(async move {
                        if let Ok(Err(error)) = result.await {
                            eprintln!("Longa: 快捷键：{error:#}");
                        }
                    });
                }
                return Ok(());
            }
        };
        let player = self.player.clone();
        self.io.spawn(async move {
            let _ = player.command(action).await;
        });
        Ok(())
    }

    pub fn lyrics_action(
        &mut self,
        action: lyrics::WindowAction,
        target: &EventLoopWindowTarget<DesktopEvent>,
    ) {
        match action {
            #[cfg(target_os = "macos")]
            lyrics::WindowAction::Drag => {
                if let Some(window) = &self.lyrics {
                    window.drag();
                }
            }
            lyrics::WindowAction::Close => {
                if let Err(error) = self.set_lyrics(false, target) {
                    eprintln!("Longa: 桌面歌词：{error:#}");
                }
            }
        }
    }

    pub fn owns_window(&self, id: WindowId) -> bool {
        self.lyrics.as_ref().is_some_and(|lyrics| lyrics.id() == id)
    }

    pub fn frame(&mut self, frame: lyrics::Frame) {
        self.latest = Some(frame);
        self.redraw();
    }

    pub fn redraw(&self) {
        if let (Some(window), Some(frame)) = (&self.lyrics, &self.latest) {
            window.show(frame);
        }
    }

    fn set_lyrics(
        &mut self,
        enabled: bool,
        target: &EventLoopWindowTarget<DesktopEvent>,
    ) -> Result<()> {
        let was_visible = self.lyrics.is_some();
        self.show_lyrics(enabled, target)?;
        if let Err(error) = self
            .storage
            .change_settings(|settings| settings.desktop_lyrics = enabled)
        {
            let _ = self.show_lyrics(was_visible, target);
            return Err(error);
        }
        Ok(())
    }

    fn show_lyrics(
        &mut self,
        enabled: bool,
        target: &EventLoopWindowTarget<DesktopEvent>,
    ) -> Result<()> {
        if enabled && self.lyrics.is_none() {
            self.lyrics = Some(lyrics::Window::open(target, self.desktop.clone())?);
            self.desktop.lyrics_visible.send_replace(true);
        } else if !enabled && self.lyrics.take().is_some() {
            self.latest = None;
            self.desktop.lyrics_visible.send_replace(false);
        }
        Ok(())
    }
}

#[derive(Default)]
struct Bindings {
    manager: Option<GlobalHotKeyManager>,
    keys: HashMap<u32, (HotKey, ShortcutAction)>,
}

impl Bindings {
    fn apply(&mut self, shortcuts: &Shortcuts) -> Result<()> {
        let mut seen = HashSet::new();
        let mut next = HashMap::new();
        for (&action, shortcut) in shortcuts {
            let hotkey = shortcut_key(shortcut)?;
            ensure!(seen.insert(hotkey.id()), "同一个组合键只能分配给一个操作");
            if shortcut.scope == ShortcutScope::Global {
                next.insert(hotkey.id(), (hotkey, action));
            }
        }
        if self.manager.is_none() && next.is_empty() {
            return Ok(());
        }
        if self.manager.is_none() {
            self.manager = Some(GlobalHotKeyManager::new().context("无法启用全局快捷键")?);
        }
        let manager = self.manager.as_ref().unwrap();
        let mut registered = Vec::new();
        for (&id, (hotkey, _)) in &next {
            if self.keys.contains_key(&id) {
                continue;
            }
            if let Err(error) = manager.register(*hotkey) {
                for key in registered {
                    let _ = manager.unregister(key);
                }
                return Err(error).context(format!("全局快捷键 {} 无法使用", hotkey.into_string()));
            }
            registered.push(*hotkey);
        }
        let mut removed = Vec::new();
        for (&id, (hotkey, _)) in &self.keys {
            if next.contains_key(&id) {
                continue;
            }
            if let Err(error) = manager.unregister(*hotkey) {
                for key in registered {
                    let _ = manager.unregister(key);
                }
                for key in removed {
                    let _ = manager.register(key);
                }
                return Err(error).context("无法移除先前的全局快捷键");
            }
            removed.push(*hotkey);
        }
        self.keys = next;
        Ok(())
    }
}

fn shortcut_key(shortcut: &Shortcut) -> Result<HotKey> {
    ensure!(
        !shortcut.code.is_empty()
            && shortcut.code.len() <= 30
            && shortcut
                .code
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric()),
        "无法识别这个按键"
    );
    let mut chord = String::new();
    for (on, name) in [
        (shortcut.ctrl, "Ctrl+"),
        (shortcut.alt, "Alt+"),
        (shortcut.shift, "Shift+"),
        (shortcut.meta, "Super+"),
    ] {
        if on {
            chord.push_str(name);
        }
    }
    if shortcut.scope == ShortcutScope::Global {
        ensure!(
            shortcut.ctrl
                || shortcut.alt
                || shortcut.meta
                || shortcut
                    .code
                    .strip_prefix('F')
                    .is_some_and(|number| number.parse::<u32>().is_ok())
                || shortcut.code.starts_with("Media"),
            "全局快捷键请组合 Ctrl、Alt 或 Command / Win"
        );
    }
    chord.push_str(&shortcut.code);
    chord.parse().map_err(|_| anyhow!("这个按键组合暂无法使用"))
}

async fn follow_lyrics(
    desktop: Desktop,
    player: watch::Receiver<crate::model::Playback>,
    library: Library,
    mut enabled: watch::Receiver<bool>,
) {
    let mut previous = None;
    loop {
        if !*enabled.borrow_and_update() {
            previous = None;
            if enabled.changed().await.is_err() {
                return;
            }
            continue;
        }
        let state = player.borrow().clone();
        let frame = lyrics::Frame::from_playback(&state, &library).await;
        if previous.as_ref() != Some(&frame) {
            if !desktop.post(DesktopEvent::LyricsFrame(frame.clone())) {
                return;
            }
            previous = Some(frame);
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            result = enabled.changed() => if result.is_err() { return; }
        }
    }
}
