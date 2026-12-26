pub mod album;
pub mod artist;
pub mod blend_mode;
pub mod content_stack;
pub mod content_view;
pub mod cover_fan;
pub mod dynamic_playlist;
pub mod fading_scrolled_window;
pub mod genre;
pub mod image_stack;
pub mod inode;
pub mod list_models;
pub mod marquee;
pub mod paintables;
pub mod picture_stack;
pub mod rating;
pub mod row_add_buttons;
pub mod row_edit_buttons;
pub mod song;
pub mod song_info;
pub mod song_row;
pub mod sticker;
pub mod tags;
pub mod theme_selector;

pub use album::{Album, AlbumInfo};
pub use artist::{Artist, ArtistInfo};
pub use content_stack::ContentStack;
pub use content_view::ContentView;
pub use cover_fan::CoverFan;
pub use dynamic_playlist::DynamicPlaylist;
pub use fading_scrolled_window::FadingScrolledWindow;
pub use genre::split_genre_tag;
use gtk::gio::prelude::*;
use gtk::glib;
pub use image_stack::ImageStack;
pub use inode::{INode, INodeType};
pub use marquee::Marquee;
pub use picture_stack::PictureStack;
pub use rating::Rating;
pub use row_add_buttons::RowAddButtons;
pub use row_edit_buttons::RowEditButtons;
pub use song::{QualityGrade, Song};
pub use song_info::SongInfoDialog;
pub use song_row::SongRow;
pub use sticker::Stickers;
pub use theme_selector::ThemeSelector;
use time::{Date, Month};

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, glib::Enum)]
#[enum_type(name = "EuphonicaConnectionState")]
pub enum ConnectionState {
    #[default]
    NotConnected,
    ConnectionRefused,
    SocketNotFound,
    Connecting,
    Unauthenticated, // No password, or provided password is incorrect or insufficiently privileged
    CredentialStoreError, // Internal error
    WrongPassword,   // The provided password does not match any of the configured passwords
    Connected,
}

#[derive(Clone, Copy, Eq, PartialEq, Debug, Default)]
pub enum ImageState {
    #[default]
    Empty,
    Spinner,
    Image,
}

/// Maps output plugin name to icon name
pub fn map_output_plugin_icon(plugin_name: &str) -> &'static str {
    match plugin_name {
        "alsa" => "alsa-symbolic",
        "pulse" => "pulseaudio-symbolic",
        "pipewire" => "pipewire-symbolic",
        "snapcast" => "snapcast-symbolic",
        _ => "soundcard-symbolic",
    }
}

// For use with GridViews.
pub static TEXTURE_LOAD_DELAY_MS: core::time::Duration = core::time::Duration::from_millis(50);

#[derive(Default, Clone, Copy, Debug, glib::Enum, glib::Variant, Eq, PartialEq)]
#[enum_type(name = "EuphonicaView")]
pub enum View {
    #[default]
    Recents,
    Albums,
    Artists,
    Folders,
    Songs,
    Playlists,
    DynamicPlaylists,
    Queue,
    Last, // special value, not a view
}

impl TryFrom<&str> for View {
    type Error = ();
    /// For mapping from GSettings
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "recent" => Ok(Self::Recents),
            "albums" => Ok(Self::Albums),
            "artists" => Ok(Self::Artists),
            "folders" => Ok(Self::Folders),
            "songs" => Ok(Self::Songs),
            "playlists" => Ok(Self::Playlists),
            "dyn-playlists" => Ok(Self::DynamicPlaylists),
            "queue" => Ok(Self::Queue),
            "last" => Ok(Self::Last),
            _ => Err(()),
        }
    }
}

impl TryFrom<u32> for View {
    type Error = ();
    /// For mapping from UI selection
    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Recents),
            2 => Ok(Self::Albums),
            3 => Ok(Self::Artists),
            4 => Ok(Self::Folders),
            5 => Ok(Self::Songs),
            6 => Ok(Self::Playlists),
            7 => Ok(Self::DynamicPlaylists),
            8 => Ok(Self::Queue),
            0 => Ok(Self::Last),
            _ => Err(()),
        }
    }
}

impl View {
    /// For setting into GSettings
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Recents => "recent",
            Self::Albums => "albums",
            Self::Artists => "artists",
            Self::Folders => "folders",
            Self::Songs => "songs",
            Self::Playlists => "playlists",
            Self::DynamicPlaylists => "dyn-playlists",
            Self::Queue => "queue",
            Self::Last => "last",
        }
    }

    /// For mapping to UI menu selection
    pub fn as_idx(&self) -> u32 {
        match self {
            Self::Recents => 1,
            Self::Albums => 2,
            Self::Artists => 3,
            Self::Folders => 4,
            Self::Songs => 5,
            Self::Playlists => 6,
            Self::DynamicPlaylists => 7,
            Self::Queue => 8,
            Self::Last => 0,
        }
    }
}

#[derive(Default, Clone, Copy, Debug, glib::Enum, glib::Variant, Eq, PartialEq)]
#[enum_type(name = "EuphonicaRowDoublePressAction")]
pub enum RowDoublePressAction {
    DoNothing,
    Append,
    AppendAndPlay,
    Replace,
    ReplaceAndPlay,
    #[default]
    ReplaceViewAndPlay,
}

impl TryFrom<&str> for RowDoublePressAction {
    type Error = ();
    /// For mapping from GSettings
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "do-nothing" => Ok(Self::DoNothing),
            "append" => Ok(Self::Append),
            "append-and-play" => Ok(Self::AppendAndPlay),
            "replace" => Ok(Self::Replace),
            "replace-and-play" => Ok(Self::ReplaceAndPlay),
            "replace-view-and-play" => Ok(Self::ReplaceViewAndPlay),
            _ => Err(()),
        }
    }
}

impl TryFrom<u32> for RowDoublePressAction {
    type Error = ();
    /// For mapping from UI selection
    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::DoNothing),
            1 => Ok(Self::Append),
            2 => Ok(Self::AppendAndPlay),
            3 => Ok(Self::Replace),
            4 => Ok(Self::ReplaceAndPlay),
            5 => Ok(Self::ReplaceViewAndPlay),
            _ => Err(()),
        }
    }
}

impl RowDoublePressAction {
    /// For setting into GSettings
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::DoNothing => "do-nothing",
            Self::Append => "append",
            Self::AppendAndPlay => "append-and-play",
            Self::Replace => "replace",
            Self::ReplaceAndPlay => "replace-and-play",
            Self::ReplaceViewAndPlay => "replace-view-and-play",
        }
    }

    /// For mapping to UI menu selection
    pub fn as_idx(&self) -> u32 {
        match self {
            Self::DoNothing => 0,
            Self::Append => 1,
            Self::AppendAndPlay => 2,
            Self::Replace => 3,
            Self::ReplaceAndPlay => 4,
            Self::ReplaceViewAndPlay => 5,
        }
    }

    /// Load the currently configured action from GSettings.
    pub fn from_settings() -> Self {
        let settings = crate::utils::settings_manager().child("ui");
        Self::try_from(settings.string("action-on-row-double-press").as_str()).unwrap_or_default()
    }
}

pub static DSD_EXTENSIONS: [&str; 3] = ["dsf", "dff", "wsd"];
pub static LOSSLESS_PCM_EXTENSIONS: [&str; 4] = ["flac", "alac", "wv", "ape"];

pub fn parse_date(datestr: &str) -> Option<Date> {
    // MPD uses yyyy-MM-dd but the month and day may be optional.
    let mut comps = datestr.split('-');
    let mut year_val: Option<i32> = None;
    let mut month_val: Month = Month::January;
    let mut day_val: u8 = 1;

    let year_str = comps.next()?;
    if let Ok(year) = year_str.parse::<i32>() {
        let _ = year_val.replace(year);
    } else {
        return None;
    }

    if let Some(month_str) = comps.next()
        && let Ok(month) = month_str.parse::<u8>()
        && let Ok(month_enum) = Month::try_from(month)
    {
        month_val = month_enum;
    }
    if let Some(day_str) = comps.next()
        && let Ok(day) = day_str.parse::<u8>()
    {
        day_val = day;
    }
    if let Ok(date) = Date::from_calendar_date(year_val.unwrap(), month_val, day_val) {
        return Some(date);
    }
    None
}
