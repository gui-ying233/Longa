use std::{collections::BTreeMap, sync::Arc};

use serde::{Deserialize, Serialize};

pub const DEFAULT_PORT: u16 = 10_222;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Settings {
    pub theme: Theme,
    pub quality: Quality,
    pub proxy: ProxySettings,
    pub volume: Volume,
    pub mode: Mode,
    pub port: u16,
    pub http_origins: Vec<String>,
    pub shortcuts: Shortcuts,
    pub desktop_lyrics: bool,
    pub open_web_on_start: bool,
    pub output_device: Option<OutputDevice>,
    pub skip_unavailable: bool,
    pub skip_previews: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: Theme::default(),
            quality: Quality::default(),
            proxy: ProxySettings::default(),
            volume: Volume::default(),
            mode: Mode::default(),
            port: DEFAULT_PORT,
            http_origins: Vec::new(),
            shortcuts: Shortcuts::default(),
            desktop_lyrics: false,
            open_web_on_start: true,
            output_device: None,
            skip_unavailable: true,
            skip_previews: true,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct OutputDevice {
    pub id: String,
    pub name: String,
}

pub type Shortcuts = BTreeMap<ShortcutAction, Shortcut>;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShortcutAction {
    Toggle,
    Previous,
    Next,
    VolumeUp,
    VolumeDown,
    DesktopLyrics,
    Like,
    Unlike,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShortcutScope {
    #[default]
    Global,
    Web,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Shortcut {
    pub scope: ShortcutScope,
    pub code: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Standard,
    High,
    #[default]
    Lossless,
}

impl Quality {
    pub fn level(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::High => "exhigh",
            Self::Lossless => "lossless",
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct ProxySettings {
    pub mode: ProxyMode,
    pub address: String,
    pub username: String,
    pub on_demand: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyMode {
    Off,
    #[default]
    System,
    Custom,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Volume(pub f32);

impl Default for Volume {
    fn default() -> Self {
        Self(0.7)
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Order,
    Shuffle,
    RepeatAll,
    RepeatOne,
    Heart,
}

impl Mode {
    pub fn next(self) -> Self {
        match self {
            Self::Order => Self::Shuffle,
            Self::Shuffle => Self::RepeatAll,
            Self::RepeatAll => Self::RepeatOne,
            Self::RepeatOne => Self::Heart,
            Self::Heart => Self::Order,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    #[default]
    Song,
    Episode,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Artist {
    pub id: Option<u64>,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Media {
    pub id: u64,
    pub kind: MediaKind,
    pub title: String,
    pub artist: String,
    #[serde(default)]
    pub artists: Vec<Artist>,
    pub album: String,
    #[serde(default)]
    pub album_id: Option<u64>,
    pub duration_ms: u64,
    pub cover: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub region_restricted: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Collection {
    pub id: u64,
    pub title: String,
    pub detail: String,
    #[serde(default)]
    pub artists: Vec<Artist>,
    pub cover: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Source {
    Likes,
    Daily,
    Fm,
    Podcast(u64),
    Playlist(u64),
    Album(u64),
    Artist(u64),
    Search,
    Heart,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Preview {
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct RecentTrack {
    pub kind: MediaKind,
    pub id: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SavedPlayback {
    pub revision: u64,
    pub account_id: Option<u64>,
    pub source: Option<Source>,
    pub items: Arc<Vec<Media>>,
    pub index: Option<usize>,
    pub position_ms: u64,
    pub preview: Option<Preview>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recent_tracks: Vec<RecentTrack>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[default]
    Paused,
    Buffering,
    Recovering,
    Playing,
    Restarting,
}

#[derive(Clone, Debug, Default)]
pub struct Playback {
    pub account_id: Option<u64>,
    pub track: Option<Media>,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub preview: Option<Preview>,
    pub status: Status,
    pub mode: Mode,
    pub volume: Volume,
    pub muted: bool,
    pub liked: bool,
    pub likes_revision: u64,
    pub error: Option<String>,
    pub source: Option<Source>,
    pub media_active: bool,
}

impl Playback {
    pub fn playable_bounds(&self) -> (u64, u64) {
        self.preview
            .map_or((0, self.duration_ms), |clip| (clip.start_ms, clip.end_ms))
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Lyric {
    pub time_ms: Option<u64>,
    pub text: String,
    pub translation: Option<String>,
}
