use std::{
    collections::HashMap,
    convert::Infallible,
    net::{Ipv4Addr, TcpListener},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header, uri::Authority},
    middleware::{self, Next},
    response::{IntoResponse, Response, Sse, sse::Event},
    routing::{get, post},
};
use futures_util::StreamExt;
use rust_embed::RustEmbed;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_stream::wrappers::WatchStream;
use tokio_util::{io::ReaderStream, sync::CancellationToken};
use url::Url;

use crate::{
    desktop::{self, Desktop, browser::Tabs},
    library::{
        Library,
        netease::{
            ARTIST_TRACKS_LIMIT, CatalogKind, MAX_SEARCH_RESULTS, Netease, QrState, SEARCH_LIMIT,
            SearchItems, SearchKind, SignInRequired, token,
        },
    },
    model::{
        Artist, Collection, DEFAULT_PORT, Media, MediaKind, OutputDevice, Playback, ProxyMode,
        ProxySettings, Quality, Settings, Shortcut, Shortcuts, Source, Status, Theme,
    },
    network::{Resource, Transport},
    playback::{Action, Player, audio},
    storage::{Storage, credentials},
};

#[derive(RustEmbed)]
#[folder = "dist/"]
struct Frontend;

const RELEASE_API: &str = "https://api.github.com/repos/gui-ying233/Longa/releases/latest";
const MAX_ARTIST_RESULTS: usize = 10_000;

#[derive(Clone)]
pub struct Web {
    origin: Arc<str>,
    listener: Listener,
    active: Arc<Mutex<Listener>>,
    storage: Storage,
    netease: Netease,
    library: Library,
    player: Player,
    routes: Arc<Mutex<Sessions>>,
    settings_gate: Arc<tokio::sync::Mutex<()>>,
    update: Arc<Mutex<Option<UpdateAsset>>>,
    update_progress: Arc<Mutex<UpdateProgress>>,
    desktop: Desktop,
    quit: Arc<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
struct Sessions {
    tickets: HashMap<String, Instant>,
    browsers: HashMap<String, Instant>,
}

impl Sessions {
    fn refresh_browser<'a>(&mut self, headers: &'a HeaderMap, now: Instant) -> Option<&'a str> {
        let token = headers
            .get(header::AUTHORIZATION)?
            .to_str()
            .ok()?
            .strip_prefix("Bearer ")?;
        let expires = self.browsers.get_mut(token)?;
        if *expires <= now {
            self.browsers.remove(token);
            return None;
        }
        *expires = now + Duration::from_secs(7 * 86_400);
        Some(token)
    }
}

#[derive(Clone)]
struct Listener {
    port: u16,
    tabs: Tabs,
    moved: tokio::sync::watch::Sender<u16>,
    stop: CancellationToken,
}

impl Listener {
    fn new(port: u16) -> Self {
        Self {
            port,
            tabs: Tabs::default(),
            moved: tokio::sync::watch::channel(port).0,
            stop: CancellationToken::new(),
        }
    }
}

pub fn bind_local(start: u16, existing: Option<u16>) -> Result<Option<TcpListener>> {
    // Browsers omit or reject these HTTP ports before connecting (Fetch §2.9).
    const BLOCKED: &[u16] = &[
        1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101,
        102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389,
        427, 465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601, 636,
        989, 990, 993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566, 6665,
        6666, 6667, 6668, 6669, 6679, 6697, 10080,
    ];
    let start = if start == 0 { DEFAULT_PORT } else { start };
    for port in start..=u16::MAX {
        if BLOCKED.contains(&port) {
            continue;
        }
        if existing == Some(port) {
            return Ok(None);
        }
        match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(listener) => return Ok(Some(listener)),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                ) => {}
            Err(error) => return Err(error).context("无法打开本地端口"),
        }
    }
    bail!("找不到可用的本地端口")
}

fn web_origin(port: u16) -> String {
    if port == 80 {
        "http://127.0.0.1".into()
    } else {
        format!("http://127.0.0.1:{port}")
    }
}

impl Web {
    pub fn new(
        port: u16,
        storage: Storage,
        netease: Netease,
        library: Library,
        player: Player,
        desktop: Desktop,
        quit: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let listener = Listener::new(port);
        Self {
            origin: web_origin(port).into(),
            active: Arc::new(Mutex::new(listener.clone())),
            listener,
            storage,
            netease,
            library,
            player,
            routes: Default::default(),
            settings_gate: Default::default(),
            update: Default::default(),
            update_progress: Default::default(),
            desktop,
            quit: Arc::new(quit),
        }
    }

    pub fn open_browser(&self) -> Result<()> {
        let listener = self.active.lock().unwrap().clone();
        listener.tabs.open(&web_origin(listener.port))
    }

    pub(crate) async fn request_quit(&self) -> Result<(), WebError> {
        if self.update_progress.lock().unwrap().running() {
            return Err(WebError(StatusCode::CONFLICT, "正在更新 Longa".into()));
        }
        self.player.command(Action::Quit).await?;
        let quit = self.quit.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            quit();
        });
        Ok(())
    }

    pub fn serve(&self, listener: tokio::net::TcpListener) {
        let router = self.router();
        let stop = self.listener.stop.clone();
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router)
                .with_graceful_shutdown(stop.cancelled_owned())
                .await
            {
                eprintln!("Longa: 本地 WebUI 服务已停止：{error}");
            }
        });
    }

    fn prepare_port(&self, preferred: u16) -> Result<Option<tokio::net::TcpListener>> {
        let current = self.active.lock().unwrap().port;
        let Some(listener) = bind_local(preferred, Some(current))? else {
            return Ok(None);
        };
        listener.set_nonblocking(true)?;
        Ok(Some(tokio::net::TcpListener::from_std(listener)?))
    }

    fn install_port(&self, prepared: Option<tokio::net::TcpListener>) -> Result<u16> {
        let Some(socket) = prepared else {
            return Ok(self.active.lock().unwrap().port);
        };
        let port = socket.local_addr()?.port();
        let mut next = self.clone();
        next.origin = web_origin(port).into();
        next.listener = Listener::new(port);
        next.routes = Default::default();
        next.serve(socket);
        let previous = std::mem::replace(&mut *self.active.lock().unwrap(), next.listener.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            previous.moved.send_replace(port);
            tokio::time::sleep(Duration::from_millis(500)).await;
            previous.stop.cancel();
        });
        Ok(port)
    }

    fn issue_ticket(&self) -> Result<String> {
        let ticket = token(32)?;
        let mut sessions = self.routes.lock().unwrap();
        sessions.tickets.retain(|_, until| *until > Instant::now());
        if sessions.tickets.len() >= 32 {
            sessions.tickets.clear();
        }
        sessions
            .tickets
            .insert(ticket.clone(), Instant::now() + Duration::from_secs(90));
        Ok(ticket)
    }

    fn router(&self) -> Router {
        let protected = Router::new()
            .route("/state", get(snapshot))
            .route("/events", get(events))
            .route("/player", post(player))
            .route("/library/{kind}", get(library))
            .route("/search", get(search))
            .route("/artwork/{id}", get(artwork))
            .route("/lyrics/{id}", get(lyrics))
            .route("/account", get(account))
            .route("/account/qr", get(qr_state).post(start_qr))
            .route("/account/cookie", post(import_cookie))
            .route("/account/logout", post(logout))
            .route("/settings", post(settings))
            .route("/settings/output-devices", get(output_devices))
            .route("/settings/port", post(set_port))
            .route("/settings/desktop", get(desktop_status).post(set_desktop))
            .route("/settings/shortcuts", post(set_shortcuts))
            .route("/shortcuts/trigger", post(trigger_shortcut))
            .route("/settings/reset", post(reset))
            .route("/settings/restart", post(restart))
            .route("/settings/update", get(check_update).post(begin_update))
            .route("/settings/update/progress", get(update_progress))
            .route("/settings/download", get(download_update))
            .route("/quit", post(quit))
            .route_layer(middleware::from_fn_with_state(self.clone(), authorized));
        Router::new()
            .nest("/api", protected.route("/session", post(exchange)))
            .fallback(frontend)
            .layer(DefaultBodyLimit::max(16 * 1024))
            .layer(middleware::from_fn_with_state(self.clone(), boundary))
            .with_state(self.clone())
    }

    fn track(&self, track: &Media) -> Track {
        Track {
            id: track.id.to_string(),
            kind: track.kind,
            title: track.title.clone(),
            artist: track.artist.clone(),
            artists: track.artists.iter().map(artist_credit).collect(),
            album: track.album.clone(),
            album_id: track.album_id.map(|id| id.to_string()),
            duration_ms: track.duration_ms,
            artwork: self.library.artwork.identify(track.cover.as_deref()),
        }
    }

    fn collection(&self, item: &Collection) -> Value {
        json!({
            "id": item.id.to_string(), "title": item.title, "detail": item.detail,
            "artists": item.artists.iter().map(artist_credit).collect::<Vec<_>>(),
            "artwork": self.library.artwork.identify(item.cover.as_deref()),
        })
    }

    fn playback(&self, state: &Playback) -> Value {
        json!({
            "track": state.track.as_ref().map(|track| self.track(track)),
            "position_ms": state.position_ms, "duration_ms": state.duration_ms,
            "preview": state.preview,
            "status": state.status, "volume": state.volume, "muted": state.muted, "mode": state.mode,
            "liked": state.liked, "error": state.error,
            "source": state.source.as_ref().map(source_name),
            "profile": self.netease.profile(),
        })
    }
}

#[derive(Serialize)]
struct Track {
    id: String,
    kind: MediaKind,
    title: String,
    artist: String,
    artists: Vec<Value>,
    album: String,
    album_id: Option<String>,
    duration_ms: u64,
    artwork: Option<String>,
}

fn artist_credit(artist: &Artist) -> Value {
    json!({"name": artist.name, "id": artist.id.map(|id| id.to_string())})
}

pub(crate) struct WebError(StatusCode, String);

impl std::fmt::Display for WebError {
    fn fmt(&self, formatted: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatted.write_str(&self.1)
    }
}

impl From<anyhow::Error> for WebError {
    fn from(error: anyhow::Error) -> Self {
        let code = if error.downcast_ref::<SignInRequired>().is_some() {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::BAD_GATEWAY
        };
        Self(code, error.to_string())
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

type WebResult<T> = std::result::Result<T, WebError>;

async fn boundary(State(web): State<Web>, request: Request, next: Next) -> Response {
    let expected = web.origin.strip_prefix("http://").unwrap();
    let headers = request.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok());
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|origin| origin.to_str().ok());
    let read = request.method() == Method::GET || request.method() == Method::HEAD;
    let local_alias = host.is_some_and(|value| {
        value == format!("localhost:{}", web.listener.port)
            || (web.listener.port == 80 && value == "localhost")
    });
    let local_host =
        host == Some(expected) || (web.listener.port == 80 && host == Some("127.0.0.1:80"));
    let proxy_host = if local_host || local_alias {
        headers
            .get("x-forwarded-host")
            .and_then(|value| value.to_str().ok())
    } else {
        host
    };
    let proxied = (read || origin.is_some())
        && proxy_host.is_some_and(|host| proxy_origin(&web, host, origin));
    if !proxied && read && local_alias {
        let path = request
            .uri()
            .path_and_query()
            .map_or("/", |path| path.as_str());
        return axum::response::Redirect::temporary(&format!("{}{path}", web.origin))
            .into_response();
    }
    let local = local_host && (read && origin.is_none() || origin == Some(web.origin.as_ref()));
    if !local && !proxied {
        return WebError(
            StatusCode::FORBIDDEN,
            "请从 WebUI 的同源地址连接 Longa".into(),
        )
        .into_response();
    }
    let active = web.active.lock().unwrap().port;
    if web.listener.port != active {
        if !proxied && read && !request.uri().path().starts_with("/api/") {
            let path = request
                .uri()
                .path_and_query()
                .map_or("/", |path| path.as_str());
            return axum::response::Redirect::temporary(&format!("{}{path}", web_origin(active)))
                .into_response();
        }
        return WebError(StatusCode::GONE, "Longa 的本地地址已更改".into()).into_response();
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob: data:; font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'; object-src 'none'",
    ));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

fn proxy_origin(web: &Web, host: &str, origin: Option<&str>) -> bool {
    let Ok(authority) = host.parse::<Authority>() else {
        return false;
    };
    if host.contains('@') {
        return false;
    }
    let Some(origin) = origin else {
        return true;
    };
    // A TLS-terminating proxy can pass Host through without adding forwarding headers.
    let scheme = if origin.starts_with("https://") {
        "https"
    } else {
        "http"
    };
    let Ok(address) = Url::parse(&format!("{scheme}://{authority}")) else {
        return false;
    };
    origin == address.origin().ascii_serialization()
        && (scheme == "https"
            || web
                .storage
                .settings()
                .http_origins
                .iter()
                .any(|saved| saved == origin))
}

async fn authorized(State(web): State<Web>, request: Request, next: Next) -> Response {
    let valid = web
        .routes
        .lock()
        .unwrap()
        .refresh_browser(request.headers(), Instant::now())
        .is_some();
    if !valid {
        return WebError(StatusCode::UNAUTHORIZED, "会话已结束，请刷新页面".into()).into_response();
    }
    next.run(request).await
}

#[derive(Deserialize)]
struct Pairing {
    ticket: String,
}

async fn exchange(
    State(web): State<Web>,
    headers: HeaderMap,
    Json(pairing): Json<Pairing>,
) -> WebResult<Json<Value>> {
    let mut sessions = web.routes.lock().unwrap();
    let now = Instant::now();
    if sessions
        .tickets
        .remove(&pairing.ticket)
        .is_none_or(|until| until <= now)
    {
        return Err(WebError(
            StatusCode::UNAUTHORIZED,
            "这个页面的打开链接已失效".into(),
        ));
    }
    if let Some(previous) = sessions.refresh_browser(&headers, now) {
        return Ok(Json(json!({"token": previous})));
    }
    let token = token(32)?;
    sessions.browsers.retain(|_, until| *until > now);
    if sessions.browsers.len() >= 64
        && let Some(oldest) = sessions
            .browsers
            .iter()
            .min_by_key(|(_, expires)| **expires)
            .map(|(token, _)| token.clone())
    {
        sessions.browsers.remove(&oldest);
    }
    sessions
        .browsers
        .insert(token.clone(), now + Duration::from_secs(7 * 86_400));
    Ok(Json(json!({"token": token})))
}

async fn frontend(State(web): State<Web>, request: Request) -> Response {
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let path = request.uri().path().trim_start_matches('/');
    if path == "api" || path.starts_with("api/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = if path.is_empty() || (!path.starts_with("assets/") && !path.contains('.')) {
        "index.html"
    } else {
        path
    };
    let Some(file) = Frontend::get(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if path == "index.html" {
        let Ok(html) = String::from_utf8(file.data.into_owned()) else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        return match web.issue_ticket() {
            Ok(ticket) => (
                [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                html.replacen("__LONGA_TICKET__", &ticket, 1),
            )
                .into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
    }
    let mime = match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("png") => "image/png",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    };
    let cache_control = if path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=3600"
    };
    cached_asset(
        request.headers(),
        mime,
        Bytes::from_owner(file.data),
        &file.metadata.sha256_hash(),
        cache_control,
    )
}

fn cached_asset(
    request: &HeaderMap,
    mime: &'static str,
    data: Bytes,
    digest: &[u8],
    cache_control: &'static str,
) -> Response {
    let etag = format!("\"{}\"", hex::encode(digest));
    let unchanged = request
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim))
        .any(|value| value == "*" || value.trim_start_matches("W/") == etag);
    let mut response = if unchanged {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, mime)], data).into_response()
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    response
        .headers_mut()
        .insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
    response
}

async fn snapshot(State(web): State<Web>) -> Json<Value> {
    let playback = web.player.snapshot();
    let lyrics = match &playback.track {
        Some(track) if track.kind == MediaKind::Song => web.library.cached_lyrics(track.id).await,
        _ => None,
    };
    Json(json!({
        "playback": web.playback(&playback),
        "lyrics": lyrics,
        "settings": web.storage.settings(),
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

#[derive(Deserialize)]
struct EventClient {
    tab: Option<u8>,
}

async fn events(
    State(web): State<Web>,
    Query(client): Query<EventClient>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let (presence, focus) = if client.tab == Some(1) {
        let agent = headers
            .get(header::USER_AGENT)
            .and_then(|item| item.to_str().ok())
            .unwrap_or("");
        let (presence, focus) = web.listener.tabs.connected(agent.to_owned());
        (Some(presence), focus)
    } else {
        (None, tokio::sync::watch::channel(()).1)
    };
    let requested = WatchStream::from_changes(focus)
        .map(|()| Ok::<Event, Infallible>(Event::default().event("focus").data("null")));
    let stop = web.listener.stop.clone().cancelled_owned();
    let moved = WatchStream::from_changes(web.listener.moved.subscribe())
        .map(|port| Ok::<Event, Infallible>(Event::default().event("port").data(port.to_string())));
    let desktop_lyrics =
        WatchStream::new(web.desktop.subscribe_lyrics_visibility()).map(|enabled| {
            Ok::<Event, Infallible>(
                Event::default()
                    .event("desktop-lyrics")
                    .data(enabled.to_string()),
            )
        });
    let updates = WatchStream::new(web.player.subscribe()).map(move |state| {
        let _page = &presence;
        Ok::<Event, Infallible>(Event::default().data(web.playback(&state).to_string()))
    });
    let signals = futures_util::stream::select(requested, moved);
    let signals = futures_util::stream::select(signals, desktop_lyrics);
    let feed = futures_util::stream::select(updates, signals).take_until(stop);
    Sse::new(feed).keep_alive(axum::response::sse::KeepAlive::default())
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PlayerCommand {
    Play {
        source: String,
        id: Option<String>,
        track: Option<String>,
        through: Option<usize>,
    },
    PlaySearch {
        tracks: Vec<String>,
        track: String,
    },
    Toggle,
    Next,
    Previous,
    Seek {
        position_ms: u64,
    },
    Volume {
        value: f32,
    },
    ToggleMute,
    CycleMode,
    RetryFeed,
    Like {
        track: String,
        like: bool,
    },
}

async fn player(
    State(web): State<Web>,
    Json(command): Json<PlayerCommand>,
) -> WebResult<Json<Value>> {
    let account = web.netease.profile().map(|profile| profile.id);
    let action = match command {
        PlayerCommand::Play {
            source,
            id,
            track,
            through,
        } => {
            let source = parse_source(&source, id.as_deref())?;
            let items = match &source {
                Source::Fm => Arc::new(web.netease.songs(&source).await?),
                Source::Artist(id) => {
                    let through = through.unwrap_or_default();
                    validate_artist_offset(through)?;
                    let mut tracks = Vec::new();
                    let mut seen = std::collections::HashSet::new();
                    for offset in (0..=through).step_by(ARTIST_TRACKS_LIMIT) {
                        let page = web.library.artist_tracks(*id, offset, false).await?.data;
                        tracks.extend(
                            page.items
                                .iter()
                                .filter(|track| seen.insert(track.id))
                                .cloned(),
                        );
                        if !page.more {
                            break;
                        }
                    }
                    Arc::new(tracks)
                }
                _ => web.library.songs(&source).await?,
            };
            play_queue(source, items, track.as_deref())?
        }
        PlayerCommand::PlaySearch { tracks, track } => {
            if tracks.len() > MAX_SEARCH_RESULTS || !tracks.contains(&track) {
                return Err(WebError(StatusCode::BAD_REQUEST, "搜索结果已失效".into()));
            }
            let mut seen = std::collections::HashSet::new();
            let ids = tracks
                .iter()
                .map(|id| id.parse::<u64>())
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|_| WebError(StatusCode::BAD_REQUEST, "曲目编号无效".into()))?
                .into_iter()
                .filter(|id| *id > 0 && seen.insert(*id))
                .collect();
            let items = Arc::new(web.netease.song_details(ids).await?);
            play_queue(Source::Search, items, Some(&track))?
        }
        PlayerCommand::Toggle => Action::Toggle,
        PlayerCommand::Next => Action::Next,
        PlayerCommand::Previous => Action::Previous,
        PlayerCommand::Seek { position_ms } => Action::Seek(position_ms),
        PlayerCommand::Volume { value } => Action::Volume(value),
        PlayerCommand::ToggleMute => Action::ToggleMute,
        PlayerCommand::CycleMode => Action::CycleMode,
        PlayerCommand::RetryFeed => Action::RetryFeed,
        PlayerCommand::Like { track, like } => {
            let id = track
                .parse()
                .map_err(|_| WebError(StatusCode::BAD_REQUEST, "曲目编号无效".into()))?;
            let playback = web.player.snapshot();
            let Some(media) = playback
                .track
                .filter(|media| media.id == id && media.kind == MediaKind::Song)
            else {
                return Err(WebError(StatusCode::CONFLICT, "当前曲目已切换".into()));
            };
            let owner = web.netease.set_like(id, like).await?;
            if web.netease.profile().map(|profile| profile.id) != Some(owner) {
                return Err(WebError(
                    StatusCode::CONFLICT,
                    "账号已切换，请刷新列表".into(),
                ));
            }
            web.player.update_like(id, like);
            web.library.record_like(owner, &media, like).await;
            return Ok(Json(json!({"liked": like})));
        }
    };
    if matches!(&action, Action::Play(..))
        && account != web.netease.profile().map(|profile| profile.id)
    {
        return Err(WebError(
            StatusCode::CONFLICT,
            "账号已切换，请刷新列表".into(),
        ));
    }
    web.player.command(action).await?;
    Ok(Json(web.playback(&web.player.snapshot())))
}

fn play_queue(source: Source, items: Arc<Vec<Media>>, track: Option<&str>) -> WebResult<Action> {
    if items.is_empty() {
        return Err(WebError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "这里暂时没有可播放的曲目".into(),
        ));
    }
    let index = if let Some(track) = track {
        let id = track.parse::<u64>().ok();
        items
            .iter()
            .position(|item| Some(item.id) == id)
            .ok_or_else(|| WebError(StatusCode::CONFLICT, "列表已更新，请刷新后重试".into()))?
    } else {
        0
    };
    Ok(Action::Play(source, items, index))
}

fn parse_source(kind: &str, id: Option<&str>) -> WebResult<Source> {
    let id = || parse_id(id);
    Ok(match kind {
        "likes" => Source::Likes,
        "daily" => Source::Daily,
        "fm" => Source::Fm,
        "playlist" => Source::Playlist(id()?),
        "album" => Source::Album(id()?),
        "artist" => Source::Artist(id()?),
        "podcast" => Source::Podcast(id()?),
        _ => return Err(WebError(StatusCode::NOT_FOUND, "找不到列表".into())),
    })
}

fn parse_id(id: Option<&str>) -> WebResult<u64> {
    id.and_then(|id| id.parse().ok())
        .filter(|id| *id > 0)
        .ok_or_else(|| WebError(StatusCode::BAD_REQUEST, "列表编号无效".into()))
}

fn validate_artist_offset(offset: usize) -> WebResult<()> {
    if offset >= MAX_ARTIST_RESULTS || !offset.is_multiple_of(ARTIST_TRACKS_LIMIT) {
        return Err(WebError(StatusCode::BAD_REQUEST, "歌手曲目页码无效".into()));
    }
    Ok(())
}

fn source_name(source: &Source) -> &'static str {
    match source {
        Source::Likes => "likes",
        Source::Daily => "daily",
        Source::Fm => "fm",
        Source::Playlist(_) => "playlist",
        Source::Album(_) => "album",
        Source::Artist(_) => "artist",
        Source::Podcast(_) => "podcast",
        Source::Search => "search",
        Source::Heart => "heart",
    }
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
    #[serde(default)]
    kind: SearchKind,
    #[serde(default)]
    offset: usize,
}

async fn search(
    State(web): State<Web>,
    Query(query): Query<SearchQuery>,
    headers: HeaderMap,
) -> WebResult<Json<Value>> {
    let text = query.q.trim();
    if text.is_empty() || text.chars().count() > 120 {
        return Err(WebError(
            StatusCode::BAD_REQUEST,
            "请输入 1 到 120 个字符的关键词".into(),
        ));
    }
    if query.offset >= MAX_SEARCH_RESULTS || !query.offset.is_multiple_of(SEARCH_LIMIT) {
        return Err(WebError(StatusCode::BAD_REQUEST, "搜索页码无效".into()));
    }
    let mut client = web.netease.clone();
    let _permit = if is_prefetch(&headers) {
        client.transport = client
            .transport
            .prioritized(crate::network::Priority::Prefetch);
        Some(
            client
                .transport
                .prefetch(crate::network::Resource::Api)
                .await?,
        )
    } else {
        None
    };
    let (results, next) = client.search(text, query.kind, query.offset).await?;
    let items = match results {
        SearchItems::Songs(songs) => {
            json!(songs.iter().map(|item| web.track(item)).collect::<Vec<_>>())
        }
        SearchItems::Collections(collections) => {
            json!(
                collections
                    .iter()
                    .map(|item| web.collection(item))
                    .collect::<Vec<_>>()
            )
        }
    };
    Ok(Json(json!({"items": items, "next": next})))
}

#[derive(Deserialize)]
struct Page {
    id: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
    #[serde(default)]
    refresh: bool,
}

async fn library(
    State(web): State<Web>,
    Path(kind): Path<String>,
    Query(page): Query<Page>,
    headers: HeaderMap,
) -> WebResult<Json<Value>> {
    let background = is_prefetch(&headers) && !page.refresh;
    let (library, _permit) = if background {
        (
            web.library.prefetched(),
            Some(
                web.netease
                    .transport
                    .prefetch(crate::network::Resource::Api)
                    .await?,
            ),
        )
    } else {
        (web.library.clone(), None)
    };
    let offset = page.offset.unwrap_or_default();
    let catalog = match kind.as_str() {
        "podcasts" => Some((CatalogKind::Podcasts, 30)),
        "playlists" => Some((CatalogKind::Playlists, 50)),
        "created_playlists" => Some((CatalogKind::CreatedPlaylists, 50)),
        "albums" => Some((CatalogKind::Albums, 30)),
        "artist_albums" => Some((CatalogKind::ArtistAlbums(parse_id(page.id.as_deref())?), 30)),
        _ => None,
    };
    if let Some((catalog, limit)) = catalog {
        let result = library.catalog(catalog, offset, page.refresh).await?;
        let items: Vec<_> = result
            .data
            .items
            .iter()
            .map(|item| web.collection(item))
            .collect();
        return Ok(Json(
            json!({"items": items, "next": result.data.more.then_some(offset.saturating_add(limit)),
                "revision": result.revision, "refreshing": result.refreshing, "refresh_error": result.error}),
        ));
    }
    let source = parse_source(&kind, page.id.as_deref())?;
    if let Source::Artist(id) = source {
        validate_artist_offset(offset)?;
        let result = library.artist_tracks(id, offset, page.refresh).await?;
        let items: Vec<_> = result
            .data
            .items
            .iter()
            .map(|track| web.track(track))
            .collect();
        let next = offset + ARTIST_TRACKS_LIMIT;
        return Ok(Json(
            json!({"items": items, "next": (result.data.more && next < MAX_ARTIST_RESULTS).then_some(next),
            "revision": result.revision, "refreshing": result.refreshing, "refresh_error": result.error}),
        ));
    }
    let result = library.tracks(&source, page.refresh).await?;
    let tracks = &result.data;
    let page_size = if source == Source::Likes {
        page.limit.unwrap_or(75).max(1)
    } else {
        75
    };
    let limit = offset.saturating_add(page_size);
    let items: Vec<_> = tracks
        .iter()
        .skip(offset)
        .take(page_size)
        .map(|track| web.track(track))
        .collect();
    Ok(Json(
        json!({"items": items, "next": (tracks.len() > limit).then_some(limit),
            "revision": result.revision, "refreshing": result.refreshing, "refresh_error": result.error}),
    ))
}

async fn artwork(
    State(web): State<Web>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> WebResult<Response> {
    let transport = &web.netease.transport;
    let transport = if is_prefetch(&headers) {
        transport.prioritized(crate::network::Priority::Prefetch)
    } else {
        transport.clone()
    };
    let image = web
        .library
        .artwork
        .get(&id, &transport)
        .await?
        .ok_or_else(|| WebError(StatusCode::NOT_FOUND, "找不到封面".into()))?;
    let mut response = cached_asset(
        &headers,
        image.mime,
        image.bytes,
        &image.digest,
        "private, max-age=86400",
    );
    response
        .headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Authorization"));
    Ok(response)
}

fn is_prefetch(headers: &HeaderMap) -> bool {
    headers
        .get("x-longa-prefetch")
        .is_some_and(|value| value == "1")
}

async fn lyrics(
    State(web): State<Web>,
    Path(id): Path<u64>,
) -> WebResult<Json<Arc<Vec<crate::model::Lyric>>>> {
    Ok(Json(web.library.lyrics(id).await?))
}

async fn account(State(web): State<Web>) -> Json<Value> {
    Json(json!({"profile": web.netease.profile()}))
}

async fn qr_state(State(web): State<Web>) -> Json<QrState> {
    Json(web.netease.qr())
}

async fn start_qr(State(web): State<Web>) -> WebResult<Json<QrState>> {
    Ok(Json(web.netease.start_qr().await?))
}

#[derive(Deserialize)]
struct CookieLogin {
    cookie: String,
}

async fn import_cookie(
    State(web): State<Web>,
    Json(data): Json<CookieLogin>,
) -> WebResult<Json<Value>> {
    let profile = web.netease.import_cookie(&data.cookie).await?;
    web.library.invalidate().await;
    Ok(Json(json!({"profile": profile})))
}

async fn logout(State(web): State<Web>) -> WebResult<Json<Value>> {
    web.netease.logout().await?;
    web.library.invalidate().await;
    Ok(Json(json!({"profile": null})))
}

#[derive(Deserialize)]
struct Preferences {
    theme: Option<Theme>,
    quality: Option<Quality>,
    output_device: Option<String>,
    open_web_on_start: Option<bool>,
    http_origins: Option<Vec<String>>,
    proxy: Option<ProxySettings>,
    proxy_password: Option<String>,
}

async fn settings(
    State(web): State<Web>,
    Json(data): Json<Preferences>,
) -> WebResult<Json<Settings>> {
    let _gate = web.settings_gate.lock().await;
    let current = web.storage.settings();
    let http_origins = data.http_origins.map(normalize_http_origins).transpose()?;
    let output_device = match data.output_device.as_deref() {
        None => current.output_device.clone(),
        Some("") => None,
        Some(id)
            if current
                .output_device
                .as_ref()
                .is_some_and(|device| device.id == id) =>
        {
            current.output_device.clone()
        }
        Some(id) => Some(
            list_output_devices()
                .await?
                .into_iter()
                .find(|device| device.id == id)
                .ok_or_else(|| WebError(StatusCode::BAD_REQUEST, "输出设备已断开".into()))?,
        ),
    };
    let requested_proxy = data.proxy.is_some();
    let mut proxy = data.proxy.unwrap_or_else(|| current.proxy.clone());
    proxy.address = proxy.address.trim().to_owned();
    proxy.username = proxy.username.trim().to_owned();
    let old_secret = if requested_proxy
        && current.proxy.mode == ProxyMode::Custom
        && !current.proxy.username.is_empty()
    {
        credentials::read(credentials::PROXY)?
    } else {
        None
    };
    let password =
        if requested_proxy && proxy.mode == ProxyMode::Custom && !proxy.username.is_empty() {
            data.proxy_password
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    (proxy == current.proxy)
                        .then(|| old_secret.clone())
                        .flatten()
                })
        } else {
            None
        };
    if requested_proxy {
        Transport::validate_custom(&proxy, password.as_deref())?;
    }
    let reconnect = requested_proxy && (current.proxy != proxy || old_secret != password);
    if old_secret != password {
        store_proxy_secret(password.as_deref())?;
    }
    let saved = web.storage.change_settings(|settings| {
        if let Some(theme) = data.theme {
            settings.theme = theme;
        }
        if let Some(quality) = data.quality {
            settings.quality = quality;
        }
        if let Some(enabled) = data.open_web_on_start {
            settings.open_web_on_start = enabled;
        }
        if let Some(origins) = http_origins {
            settings.http_origins = origins;
        }
        settings.output_device = output_device;
        if requested_proxy {
            settings.proxy = proxy;
        }
    });
    if saved.is_err() && old_secret != password {
        let _ = store_proxy_secret(old_secret.as_deref());
    }
    let saved = saved?;
    if reconnect {
        web.netease
            .transport
            .replace(&saved.proxy, password.as_deref())?;
    }
    web.player
        .command(Action::Settings {
            reconnect: reconnect
                || current.quality != saved.quality
                || current.output_device != saved.output_device,
            restart: false,
        })
        .await?;
    Ok(Json(saved))
}

fn normalize_http_origins(entries: Vec<String>) -> WebResult<Vec<String>> {
    let invalid = || {
        WebError(
            StatusCode::BAD_REQUEST,
            "请输入完整的 HTTP 地址，地址中可包含端口".into(),
        )
    };
    let mut origins = Vec::new();
    for entry in entries {
        let url = Url::parse(entry.trim()).map_err(|_| invalid())?;
        if url.scheme() != "http"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid());
        }
        let origin = url.origin().ascii_serialization();
        if !origins.contains(&origin) {
            origins.push(origin);
        }
    }
    Ok(origins)
}

async fn output_devices() -> WebResult<Json<Vec<OutputDevice>>> {
    Ok(Json(list_output_devices().await?))
}

async fn list_output_devices() -> Result<Vec<OutputDevice>> {
    tokio::task::spawn_blocking(audio::output_devices)
        .await?
        .context("无法读取音频输出设备")
}

fn store_proxy_secret(password: Option<&str>) -> Result<()> {
    match password {
        Some(password) => credentials::write(credentials::PROXY, password),
        None => credentials::delete(credentials::PROXY),
    }
    .context("无法保存代理凭据")
}

async fn desktop_status(State(web): State<Web>) -> WebResult<Json<desktop::Status>> {
    Ok(Json(web.desktop.request(desktop::Request::Status).await?))
}

#[derive(Deserialize)]
#[serde(tag = "setting", rename_all = "snake_case")]
enum DesktopPreference {
    Lyrics { enabled: bool },
    Startup { enabled: bool },
}

async fn set_desktop(
    State(web): State<Web>,
    Json(data): Json<DesktopPreference>,
) -> WebResult<Json<desktop::Status>> {
    let _gate = web.settings_gate.lock().await;
    let request = match data {
        DesktopPreference::Lyrics { enabled } => desktop::Request::Lyrics(enabled),
        DesktopPreference::Startup { enabled } => desktop::Request::Startup(enabled),
    };
    Ok(Json(web.desktop.request(request).await?))
}

async fn set_shortcuts(
    State(web): State<Web>,
    Json(bindings): Json<Shortcuts>,
) -> WebResult<Json<Settings>> {
    let _gate = web.settings_gate.lock().await;
    web.desktop
        .request(desktop::Request::ApplyShortcuts(bindings))
        .await
        .map_err(|error| WebError(StatusCode::CONFLICT, error.to_string()))?;
    Ok(Json(web.storage.settings()))
}

async fn trigger_shortcut(
    State(web): State<Web>,
    Json(chord): Json<Shortcut>,
) -> WebResult<Json<Value>> {
    web.desktop
        .request(desktop::Request::Trigger(chord))
        .await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct PortPreference {
    port: u16,
}

async fn set_port(
    State(web): State<Web>,
    Json(preference): Json<PortPreference>,
) -> WebResult<Json<Value>> {
    if preference.port == 0 {
        return Err(WebError(
            StatusCode::BAD_REQUEST,
            "请输入 1 到 65535 之间的端口".into(),
        ));
    }
    let _gate = web.settings_gate.lock().await;
    let prepared = web.prepare_port(preference.port)?;
    web.storage
        .change_settings(|settings| settings.port = preference.port)?;
    Ok(Json(json!({"port": web.install_port(prepared)?})))
}

#[derive(Serialize)]
struct ResetSettings {
    #[serde(flatten)]
    settings: Settings,
    active_port: u16,
}

async fn reset(State(web): State<Web>) -> WebResult<Json<ResetSettings>> {
    let _gate = web.settings_gate.lock().await;
    let defaults = Settings::default();
    let prepared = web.prepare_port(defaults.port)?;
    web.desktop.request(desktop::Request::Reset).await?;
    let saved = web
        .storage
        .change_settings(|settings| *settings = defaults)?;
    web.netease.transport.replace(&saved.proxy, None)?;
    *web.update.lock().unwrap() = None;
    web.player
        .command(Action::Settings {
            reconnect: true,
            restart: false,
        })
        .await?;
    store_proxy_secret(None)?;
    let active_port = web.install_port(prepared)?;
    Ok(Json(ResetSettings {
        settings: saved,
        active_port,
    }))
}

async fn restart(State(web): State<Web>) -> WebResult<Json<Value>> {
    let _gate = web.settings_gate.lock().await;
    let settings = web.storage.settings();
    let password =
        if settings.proxy.mode == ProxyMode::Custom && !settings.proxy.username.is_empty() {
            credentials::read(credentials::PROXY)?
        } else {
            None
        };
    web.netease
        .transport
        .replace(&settings.proxy, password.as_deref())?;
    web.library.invalidate().await;
    web.player
        .command(Action::Settings {
            reconnect: true,
            restart: true,
        })
        .await?;
    Ok(Json(json!({"ok": true})))
}

async fn quit(State(web): State<Web>) -> WebResult<Json<Value>> {
    web.request_quit().await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Clone)]
struct UpdateAsset {
    name: String,
    version: String,
    url: Url,
    digest: Option<String>,
}

#[derive(Clone, Default, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum UpdateProgress {
    #[default]
    Idle,
    Downloading,
    Preparing,
    Restarting,
    Updated {
        version: String,
    },
    Failed {
        error: String,
    },
}

impl UpdateProgress {
    fn running(&self) -> bool {
        matches!(self, Self::Downloading | Self::Preparing | Self::Restarting)
    }
}

async fn check_update(State(web): State<Web>) -> WebResult<Json<Value>> {
    *web.update.lock().unwrap() = None;
    let url = Url::parse(RELEASE_API).context("发布地址无效")?;
    let reply = web
        .netease
        .transport
        .get(Resource::Release, url, HeaderMap::new())
        .await?;
    if reply.response.status() == StatusCode::NOT_FOUND {
        return Ok(Json(json!({"status": "not_published"})));
    }
    if !reply.response.status().is_success() {
        return Err(WebError(
            StatusCode::BAD_GATEWAY,
            format!("更新服务器响应 HTTP {}", reply.response.status().as_u16()),
        ));
    }
    let bytes = reply.bytes(2 * 1024 * 1024).await?;
    let release: Value = serde_json::from_slice(&bytes).context("无法读取发布信息")?;
    let tag = release["tag_name"].as_str().context("发布缺少版本")?;
    let version = Version::parse(tag.trim_start_matches('v')).context("发布版本格式无效")?;
    let current = Version::parse(env!("CARGO_PKG_VERSION")).context("本机版本格式无效")?;
    if version <= current {
        *web.update.lock().unwrap() = None;
        return Ok(Json(
            json!({"status": "current", "version": version.to_string()}),
        ));
    }
    let suffix = if cfg!(windows) {
        "windows-x64-setup.exe"
    } else {
        "mac-universal.dmg"
    };
    let name = format!("Longa-{version}-{suffix}");
    let asset = release["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|asset| asset["name"].as_str() == Some(&name))
        .and_then(|asset| {
            Some(UpdateAsset {
                name,
                version: version.to_string(),
                url: Url::parse(asset["browser_download_url"].as_str()?).ok()?,
                digest: asset["digest"]
                    .as_str()
                    .and_then(|digest| digest.strip_prefix("sha256:"))
                    .map(str::to_owned),
            })
        });
    let available = asset.is_some();
    *web.update.lock().unwrap() = asset;
    Ok(Json(
        json!({"status": "available", "version": version.to_string(), "download": available}),
    ))
}

fn available_update(web: &Web) -> WebResult<UpdateAsset> {
    web.update
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| WebError(StatusCode::NOT_FOUND, "请先检查更新".into()))
}

async fn begin_update(State(web): State<Web>) -> WebResult<(StatusCode, Json<UpdateProgress>)> {
    let asset = available_update(&web)?;
    if !asset.digest.as_ref().is_some_and(|digest| {
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) {
        return Err(WebError(
            StatusCode::BAD_GATEWAY,
            "发布缺少可验证的 SHA-256 校验值".into(),
        ));
    }
    {
        let mut progress = web.update_progress.lock().unwrap();
        if progress.running() {
            return Ok((StatusCode::ACCEPTED, Json(progress.clone())));
        }
        *progress = UpdateProgress::Downloading;
    }
    tokio::spawn(async move {
        if let Err(error) = apply_update(&web, asset).await {
            *web.update_progress.lock().unwrap() = UpdateProgress::Failed { error: error.1 };
        }
    });
    Ok((StatusCode::ACCEPTED, Json(UpdateProgress::Downloading)))
}

async fn apply_update(web: &Web, asset: UpdateAsset) -> WebResult<()> {
    let executable = tokio::task::spawn_blocking(desktop::update::installed_executable)
        .await
        .context("无法确认 Longa 的安装位置")??;
    let report = web.storage.update_report_path();
    match std::fs::remove_file(&report) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => {
            return Err(anyhow::Error::from(error)
                .context("无法清除旧的更新记录")
                .into());
        }
    }
    let package = verified_update(web, &asset).await?;
    let checksum = asset.digest.context("发布缺少更新校验值")?;
    *web.update_progress.lock().unwrap() = UpdateProgress::Preparing;
    let player = web.player.clone();
    let port = web.active.lock().unwrap().port;
    let helper = tokio::task::spawn_blocking(move || {
        desktop::update::launch(
            executable,
            package.path(),
            &checksum,
            report,
            asset.version,
            port,
            move || {
                let state = player.snapshot();
                (
                    matches!(
                        state.status,
                        Status::Playing | Status::Buffering | Status::Recovering
                    ),
                    state.muted,
                )
            },
        )
    })
    .await
    .context("无法准备安装包")??;
    web.player.command(Action::Quit).await?;
    helper.detach();
    *web.update_progress.lock().unwrap() = UpdateProgress::Restarting;
    tokio::time::sleep(Duration::from_millis(500)).await;
    (web.quit)();
    Ok(())
}

async fn update_progress(State(web): State<Web>) -> Json<UpdateProgress> {
    let progress = web.update_progress.lock().unwrap().clone();
    if matches!(progress, UpdateProgress::Idle)
        && let Some(report) = desktop::update::report(&web.storage.update_report_path())
    {
        if let Some(error) = report.error {
            return Json(UpdateProgress::Failed { error });
        }
        if report.version == env!("CARGO_PKG_VERSION") {
            return Json(UpdateProgress::Updated {
                version: report.version,
            });
        }
    }
    Json(progress)
}

async fn verified_update(web: &Web, asset: &UpdateAsset) -> WebResult<tempfile::NamedTempFile> {
    let mut reply = web
        .netease
        .transport
        .get(Resource::Release, asset.url.clone(), HeaderMap::new())
        .await?;
    if !reply.response.status().is_success() {
        return Err(WebError(
            StatusCode::BAD_GATEWAY,
            "无法下载更新安装包".into(),
        ));
    }
    let package = tempfile::Builder::new()
        .suffix(if cfg!(windows) { ".exe" } else { ".dmg" })
        .tempfile()
        .context("无法创建更新文件")?;
    let mut file = tokio::fs::File::from_std(package.reopen().context("无法打开更新文件")?);
    let cancellation = reply.cancellation.clone();
    let transfer = async {
        let mut digest = Sha256::new();
        let mut count = 0;
        loop {
            let chunk = tokio::time::timeout(Duration::from_secs(30), reply.response.chunk())
                .await
                .context("等待更新下载超时")?
                .map_err(|error| error.without_url())
                .context("更新下载中断")?;
            let Some(chunk) = chunk else { break };
            count += chunk.len();
            if count > 192 * 1024 * 1024 {
                bail!("更新文件过大");
            }
            digest.update(&chunk);
            file.write_all(&chunk).await.context("无法保存更新文件")?;
        }
        file.flush().await.context("无法保存更新文件")?;
        Ok::<_, anyhow::Error>(hex::encode(digest.finalize()))
    };
    let digest = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err(WebError(StatusCode::CONFLICT, "下载时网络设置已更改".into())),
        result = transfer => result?,
    };
    if let Some(expected) = &asset.digest
        && !digest.eq_ignore_ascii_case(expected)
    {
        return Err(WebError(StatusCode::BAD_GATEWAY, "更新文件校验失败".into()));
    }
    Ok(package)
}

async fn download_update(State(web): State<Web>) -> WebResult<Response> {
    let asset = available_update(&web)?;
    let package = verified_update(&web, &asset).await?;
    let file = tokio::fs::File::from_std(package.reopen().context("无法打开更新文件")?);
    let stream = ReaderStream::new(file).map(move |chunk| {
        let _package = &package;
        chunk
    });
    let disposition = format!("attachment; filename=\"{}\"", asset.name);
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}
