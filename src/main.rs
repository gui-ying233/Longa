#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod desktop;
mod library;
mod model;
mod network;
mod playback;
mod storage;
mod web;

use std::{io::Cursor, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use tao::{
    event::{Event, StartCause, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
};
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem},
};

use crate::{
    desktop::{Controller, Desktop},
    library::{Library, netease::Netease},
    network::Transport,
    playback::Player,
    storage::{Storage, credentials},
    web::Web,
};

enum DesktopEvent {
    Open,
    RequestExit,
    Exit,
    Configure(
        desktop::Request,
        tokio::sync::oneshot::Sender<Result<desktop::Status>>,
    ),
    HotKey(u32),
    LyricsAction(desktop::lyrics::WindowAction),
    LyricsFrame(desktop::lyrics::Frame),
    Media(desktop::media::Update),
    #[cfg(target_os = "macos")]
    LyricsReady,
}

const TRAY_QUIT: &str = "quit-longa";

fn main() {
    if let Err(error) = run() {
        eprintln!("Longa: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    if desktop::update::helper()? {
        return Ok(());
    }
    let updated = desktop::update::restarted();
    let (storage, instance) = Storage::open()?;
    let Some(_instance) = instance else {
        return Ok(());
    };
    let preferences = storage.settings();
    let preferred_port = updated
        .as_ref()
        .map_or(preferences.port, |update| update.port);
    let listener = web::bind_local(preferred_port, None)?.context("无法打开本地端口")?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let workers = std::thread::available_parallelism()
        .map_or(2, usize::from)
        .clamp(2, 4);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(16)
        .enable_all()
        .build()?;
    let guard = runtime.enter();
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let password = if preferences.proxy.mode == model::ProxyMode::Custom
        && !preferences.proxy.username.is_empty()
    {
        credentials::read(credentials::PROXY).unwrap_or_default()
    } else {
        None
    };
    let transport = Transport::new(&preferences.proxy, password.as_deref());
    let netease = Netease::new(transport)?;
    let library = Library::new(netease.clone(), storage.clone());
    let player = Player::new(
        storage.clone(),
        netease.clone(),
        library.clone(),
        storage.temporary_dir()?,
    );
    if let Some(update) = &updated {
        let resume = update.resume && player.snapshot().track.is_some();
        let muted = update.muted;
        let player = player.clone();
        tokio::spawn(async move {
            if muted {
                let _ = player.command(playback::Action::ToggleMute).await;
            }
            if resume {
                let _ = player.command(playback::Action::Toggle).await;
            }
        });
    }

    let event_loop = EventLoopBuilder::<DesktopEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    let event_loop = {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        let mut event_loop = event_loop;
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
        event_loop.set_dock_visibility(false);
        event_loop
    };
    let io = runtime.handle().clone();
    let mut update_stage = updated.map(|update| update.stage);
    let desktop = Desktop::new(event_loop.create_proxy());
    let mut controller = Controller::new(
        desktop.clone(),
        storage.clone(),
        player.clone(),
        library.clone(),
        io.clone(),
    );
    let hotkeys = desktop.clone();
    global_hotkey::GlobalHotKeyEvent::set_event_handler(Some(
        move |event: global_hotkey::GlobalHotKeyEvent| {
            if event.state == global_hotkey::HotKeyState::Pressed {
                hotkeys.post(DesktopEvent::HotKey(event.id));
            }
        },
    ));
    let exit = event_loop.create_proxy();
    let web = Web::new(
        port,
        storage,
        netease,
        library,
        player,
        desktop,
        move || {
            let _ = exit.send_event(DesktopEvent::Exit);
        },
    );
    web.serve(listener);
    drop(guard);
    let open = event_loop.create_proxy();
    let quit = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(Arc::new(move |event| {
        if event.id.0 == TRAY_QUIT {
            let _ = quit.send_event(DesktopEvent::RequestExit);
        }
    })));
    #[cfg(target_os = "macos")]
    let reopen = open.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if matches!(
            event,
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
        ) {
            let _ = open.send_event(DesktopEvent::Open);
        }
    }));

    let open_on_start =
        preferences.open_web_on_start || std::env::args_os().any(|argument| argument == "--open");
    let icon = tray_icon()?;
    let mut tray = None;
    let mut last_click = None::<std::time::Instant>;
    event_loop.run(move |event, target, control| {
        *control = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) => {
                controller.initialize(target);
                let quit = MenuItem::with_id(TRAY_QUIT, "退出 Longa", true, None);
                let mut builder = TrayIconBuilder::new().with_tooltip("Longa");
                match Menu::with_items(&[&quit]) {
                    Ok(menu) => {
                        builder = builder
                            .with_menu(Box::new(menu))
                            .with_menu_on_left_click(false);
                    }
                    Err(error) => eprintln!("Longa: 无法创建托盘菜单：{error}"),
                }
                #[cfg(target_os = "macos")]
                let builder = builder.with_icon_templated(icon.clone());
                #[cfg(windows)]
                let builder = builder.with_icon(icon.clone());
                match builder.build() {
                    Ok(icon) => tray = Some(icon),
                    Err(error) => eprintln!("Longa: 无法打开原生托盘：{error}"),
                }
                #[cfg(windows)]
                let media_window = tray.as_ref().map(|icon| icon.window_handle());
                #[cfg(target_os = "macos")]
                let media_window = None;
                controller.initialize_media(media_window);
                let just_updated = update_stage.is_some();
                if let Some(stage) = update_stage.take() {
                    io.spawn_blocking(move || desktop::update::cleanup(&stage));
                }
                if open_on_start || tray.is_none() {
                    let web = web.clone();
                    if just_updated {
                        // Give the existing WebUI time to rejoin before opening a tab.
                        io.spawn(async move {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            let _ = tokio::task::spawn_blocking(move || open_web(&web)).await;
                        });
                    } else {
                        io.spawn_blocking(move || open_web(&web));
                    }
                }
            }
            Event::UserEvent(DesktopEvent::Open) => {
                let now = std::time::Instant::now();
                if last_click.is_none_or(|previous| {
                    now.duration_since(previous) > Duration::from_millis(350)
                }) {
                    last_click = Some(now);
                    let web = web.clone();
                    io.spawn_blocking(move || open_web(&web));
                }
            }
            #[cfg(target_os = "macos")]
            Event::Reopen { .. } => {
                let _ = reopen.send_event(DesktopEvent::Open);
            }
            Event::UserEvent(DesktopEvent::RequestExit) => {
                let web = web.clone();
                io.spawn(async move {
                    if let Err(error) = web.request_quit().await {
                        eprintln!("Longa: {error}");
                    }
                });
            }
            Event::UserEvent(DesktopEvent::Exit) => {
                controller.close_media();
                drop(tray.take());
                *control = ControlFlow::Exit;
            }
            Event::UserEvent(DesktopEvent::Configure(request, reply)) => {
                let _ = reply.send(controller.handle(request, target));
            }
            Event::UserEvent(DesktopEvent::HotKey(id)) => controller.hotkey(id, target),
            Event::UserEvent(DesktopEvent::LyricsAction(action)) => {
                controller.lyrics_action(action, target)
            }
            Event::UserEvent(DesktopEvent::LyricsFrame(frame)) => controller.frame(frame),
            Event::UserEvent(DesktopEvent::Media(update)) => controller.media(update),
            #[cfg(target_os = "macos")]
            Event::UserEvent(DesktopEvent::LyricsReady) => controller.redraw(),
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } if controller.owns_window(window_id) => {
                controller.lyrics_action(desktop::lyrics::WindowAction::Close, target);
            }
            _ => {}
        }
        let _runtime = &runtime;
        let _held_instance = &_instance;
    })
}

fn open_web(web: &Web) {
    if let Err(error) = web.open_browser() {
        eprintln!("Longa: 无法打开 WebUI：{error}");
    }
}

fn tray_icon() -> Result<Icon> {
    #[cfg(target_os = "macos")]
    let image = include_bytes!("../assets/tray-mac.png");
    #[cfg(windows)]
    let image = include_bytes!("../assets/tray-win.png");
    let mut reader = png::Decoder::new(Cursor::new(image)).read_info()?;
    let mut bytes = vec![0; reader.output_buffer_size().context("图标数据无效")?];
    let info = reader.next_frame(&mut bytes)?;
    bytes.truncate(info.buffer_size());
    Ok(Icon::from_rgba(bytes, info.width, info.height)?)
}
