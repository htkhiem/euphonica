extern crate mpd;
use crate::{
    application::EuphonicaApplication,
    cache::{Cache, sqlite},
    client::{
        ClientState, Error as ClientError, MpdWrapper, Result as ClientResult, StickerSetMode,
    },
    common::{ConnectionState, QualityGrade, Song, Stickers},
    config::APPLICATION_ID,
    meta_providers::models::Lyrics,
    server::{INTERNAL_FIFO_FORMAT, internal_fifo_path},
    utils::{
        current_unix_timestamp, get_image_cache_path, prettify_audio_format, settings_manager,
    },
};
use async_lock::OnceCell as AsyncOnceCell;
use mpris_server::{
    LocalPlayerInterface, LocalRootInterface, LocalServer, LoopStatus, Metadata as MprisMetadata,
    PlaybackRate, PlaybackStatus as MprisPlaybackStatus, Property, Signal as MprisSignal, Time,
    TrackId, Volume,
    zbus::{self, fdo},
};

use adw::subclass::prelude::*;
use glib::{BoxedAnyObject, clone, closure_local, subclass::Signal};
use gtk::{gio, glib, prelude::*};
use mpd::{
    Output, ReplayGain, SaveMode, Subsystem,
    status::{AudioFormat, State},
};
use std::{
    cell::{Cell, OnceCell, RefCell},
    ops::Deref,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
    vec::Vec,
};

use super::fft_backends::{
    FifoFftBackend, PipeWireFftBackend,
    backend::{FftBackendExt, FftStatus},
};

const STATUS_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// RAII guard for status update lock. This ensures only one status
/// update is in flight at any time.
struct StatusUpdateGuard<'a>(&'a Cell<bool>);

impl Drop for StatusUpdateGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

#[derive(Clone, Copy, Debug, glib::Enum, PartialEq, Default)]
#[enum_type(name = "EuphonicaPlaybackState")]
pub enum PlaybackState {
    #[default]
    Stopped,
    Playing,
    Paused,
}

impl From<PlaybackState> for MprisPlaybackStatus {
    fn from(ps: PlaybackState) -> Self {
        match ps {
            PlaybackState::Stopped => Self::Stopped,
            PlaybackState::Playing => Self::Playing,
            PlaybackState::Paused => Self::Paused,
        }
    }
}

#[derive(Clone, Copy, Debug, glib::Enum, PartialEq, Default)]
#[enum_type(name = "EuphonicaPlaybackFlow")]
pub enum PlaybackFlow {
    #[default]
    Sequential, // Plays through the queue once
    Repeat,       // Loops through the queue
    Single,       // Plays one song then stops & waits for click to play next song
    RepeatSingle, // Loops current song
}

impl FftStatus {
    pub fn get_description(&self) -> &'static str {
        // TODO: translatable
        match self {
            Self::Invalid => "Invalid",
            Self::ValidNotReading => "Sleeping",
            Self::Stopping => "Stopping",
            Self::Reading => "Reading",
        }
    }
}

pub enum SwapDirection {
    Up,
    Down,
}

impl PlaybackFlow {
    pub fn from_status(st: &mpd::status::Status) -> Self {
        if st.repeat {
            if st.single {
                PlaybackFlow::RepeatSingle
            } else {
                PlaybackFlow::Repeat
            }
        } else if st.single {
            PlaybackFlow::Single
        } else {
            PlaybackFlow::Sequential
        }
    }

    pub fn icon_name(&self) -> &'static str {
        match *self {
            PlaybackFlow::Sequential => "playlist-consecutive-symbolic",
            PlaybackFlow::Repeat => "playlist-repeat-symbolic",
            PlaybackFlow::Single => "stop-sign-outline-symbolic",
            PlaybackFlow::RepeatSingle => "playlist-repeat-song-symbolic",
        }
    }

    pub fn next_in_cycle(&self) -> Self {
        match *self {
            PlaybackFlow::Sequential => PlaybackFlow::Repeat,
            PlaybackFlow::Repeat => PlaybackFlow::RepeatSingle,
            PlaybackFlow::RepeatSingle => PlaybackFlow::Single,
            PlaybackFlow::Single => PlaybackFlow::Sequential,
        }
    }

    // TODO: translatable
    pub fn description(&self) -> &'static str {
        match *self {
            PlaybackFlow::Sequential => "Sequential",
            PlaybackFlow::Repeat => "Repeat Queue",
            PlaybackFlow::Single => "Single Song",
            PlaybackFlow::RepeatSingle => "Repeat Current Song",
        }
    }
}

impl From<PlaybackFlow> for LoopStatus {
    fn from(pf: PlaybackFlow) -> Self {
        match pf {
            PlaybackFlow::RepeatSingle => Self::Track,
            PlaybackFlow::Repeat => Self::Playlist,
            PlaybackFlow::Sequential | PlaybackFlow::Single => Self::None,
        }
    }
}

impl From<LoopStatus> for PlaybackFlow {
    fn from(ls: LoopStatus) -> Self {
        match ls {
            LoopStatus::Track => PlaybackFlow::RepeatSingle,
            LoopStatus::Playlist => PlaybackFlow::Repeat,
            LoopStatus::None => PlaybackFlow::Sequential,
        }
    }
}

pub fn get_next_replaygain(curr: ReplayGain) -> ReplayGain {
    match curr {
        ReplayGain::Off => ReplayGain::Auto,
        ReplayGain::Auto => ReplayGain::Track,
        ReplayGain::Track => ReplayGain::Album,
        ReplayGain::Album => ReplayGain::Off,
    }
}

fn get_replaygain_icon_name(mode: ReplayGain) -> &'static str {
    match mode {
        ReplayGain::Off => "rg-off-symbolic",
        ReplayGain::Auto => "rg-auto-symbolic",
        ReplayGain::Track => "rg-track-symbolic",
        ReplayGain::Album => "rg-album-symbolic",
    }
}

mod imp {
    use super::*;
    use crate::{application::EuphonicaApplication, meta_providers::models::Lyrics};

    use glib::{
        ParamSpec, ParamSpecBoolean, ParamSpecChar, ParamSpecDouble, ParamSpecEnum, ParamSpecFloat,
        ParamSpecInt, ParamSpecString, ParamSpecUInt, ParamSpecUInt64,
    };

    use once_cell::sync::Lazy;

    pub struct Player {
        pub state: Cell<PlaybackState>,
        pub position: Cell<f64>,
        pub position_sampled_at: Cell<Instant>,
        pub position_sampled_while_playing: Cell<bool>,
        pub expected_next_song_id: Cell<Option<u32>>,
        pub queue_initialized: Cell<bool>,
        pub queue: gio::ListStore,
        pub lyric_lines: gtk::StringList, // Line by line for display. May be empty.
        pub lyrics: RefCell<Option<Lyrics>>,
        pub lyrics_handle: RefCell<Option<glib::JoinHandle<()>>>,
        pub queue_len: Cell<u32>,
        pub current_song: RefCell<Option<Song>>,
        // Set while update_status() is running. Concurrent runs (idle events,
        // poller, connect) are skipped rather than serialized: a skipped run's
        // trigger is picked up by the 1s poller or the next idle event, so the
        // display can lag by at most ~1s.
        pub status_update_busy: Cell<bool>,
        pub current_lyric_line: Cell<u32>,
        pub format: RefCell<Option<AudioFormat>>,
        pub bitrate: Cell<u32>,
        pub flow: Cell<PlaybackFlow>,
        pub random: Cell<bool>,
        pub consume: Cell<bool>,
        pub replaygain: Cell<ReplayGain>,
        pub crossfade: Cell<f64>,
        pub mixramp_db: Cell<f32>,
        pub mixramp_delay: Cell<f64>,
        // Rounded version, for sending to MPD.
        // Changes not big enough to cause an integer change
        // will not be sent to MPD.
        pub volume: Cell<i8>,
        pub client: OnceCell<Rc<MpdWrapper>>,
        // Direct reference to the cache object for fast path to
        // album arts (else we'd have to wait for signals, then
        // loop through the whole queue & search for songs matching
        // that album URI to update their arts).
        pub cache: OnceCell<Rc<Cache>>,
        // Handle to seekbar polling task
        pub poller_handle: RefCell<Option<glib::JoinHandle<()>>>,
        pub mpris_server: AsyncOnceCell<LocalServer<super::Player>>,
        pub mpris_enabled: Cell<bool>,
        pub pipewire_restart_between_songs: Cell<bool>,
        pub app: OnceCell<EuphonicaApplication>,
        pub supports_playlists: Cell<bool>,
        // For receiving frequency levels from FFT thread
        pub fft_backend: RefCell<Option<Rc<dyn FftBackendExt>>>,
        pub fft_status: Cell<FftStatus>,
        pub fft_data: Arc<Mutex<(Vec<f32>, Vec<f32>)>>, // Binned magnitudes, in stereo
        pub use_visualizer: Cell<bool>,
        pub fft_backend_idx: Cell<i32>,
        pub outputs: gio::ListStore,
        pub current_output: Cell<i32>, // Index of currently visible output in widgets
        pub saved_to_history: Cell<bool>,
        pub is_foreground: Cell<bool>,
        // To improve efficiency & avoid UI scroll resetting problems we'll
        // cheat by applying queue edits locally first, then send the commands
        // afterwards. This requires us to carefully skip the next updates
        // from the idle client by tracking the expected queue version after
        // performing the updates.
        // Local changes increment the expected queue version by the expected number
        // of version changes (depending on their logic) BEFORE actually sending
        // the commands to MPD.
        // On every update_status() call, if the newest version gets ahead of
        // expected_queue version, we are out of sync and must perform a refresh
        // using the old logic. Else do nothing.
        pub queue_version: Cell<u32>,
        pub expected_queue_version: Cell<u32>,
        // Used to silence idle subsystem messages about volume changes invoked by us.
        pub expected_volume_changes: Cell<u32>,
        // Simulated mute state (not MPD-side mute).
        // When muted, volume is set to 0 and saved_volume holds the previous level.
        pub saved_volume: Cell<i8>,
        // Whether the player is currently in simulated mute state.
        // Updated by toggle_mute() and synced from volume-changed signal.
        pub is_muted: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Player {
        const NAME: &'static str = "EuphonicaPlayer";
        type Type = super::Player;

        fn new() -> Self {
            // 0 = fifo
            // 1 = pipewire

            Self {
                state: Cell::new(PlaybackState::Stopped),
                position: Cell::new(0.0),
                position_sampled_at: Cell::new(Instant::now()),
                position_sampled_while_playing: Cell::new(false),
                expected_next_song_id: Cell::new(None),
                lyric_lines: gtk::StringList::new(&[]),
                lyrics: RefCell::new(None),
                lyrics_handle: RefCell::default(),
                random: Cell::new(false),
                consume: Cell::new(false),
                supports_playlists: Cell::new(false),
                replaygain: Cell::new(ReplayGain::Off),
                crossfade: Cell::new(0.0),
                mixramp_db: Cell::new(0.0),
                mixramp_delay: Cell::new(0.0),
                queue_initialized: Cell::new(false),
                queue: gio::ListStore::new::<Song>(),
                queue_len: Cell::new(0),
                current_song: RefCell::new(None),
                status_update_busy: Cell::new(false),
                current_lyric_line: Cell::default(),
                format: RefCell::new(None),
                bitrate: Cell::default(),
                flow: Cell::default(),
                client: OnceCell::new(),
                cache: OnceCell::new(),
                volume: Cell::new(0),
                poller_handle: RefCell::new(None),
                mpris_server: AsyncOnceCell::new(),
                mpris_enabled: Cell::new(false),
                pipewire_restart_between_songs: Cell::new(false),
                app: OnceCell::new(),
                fft_backend: RefCell::new(None),
                fft_status: Cell::default(),
                fft_data: Arc::new(Mutex::new((
                    vec![
                        0.0;
                        settings_manager()
                            .child("player")
                            .uint("visualizer-spectrum-bins") as usize
                    ],
                    vec![
                        0.0;
                        settings_manager()
                            .child("player")
                            .uint("visualizer-spectrum-bins") as usize
                    ],
                ))),
                use_visualizer: Cell::new(false),
                fft_backend_idx: Cell::new(0),
                outputs: gio::ListStore::new::<BoxedAnyObject>(),
                current_output: Cell::new(0),
                saved_to_history: Cell::new(false),
                is_foreground: Cell::new(false),
                queue_version: Cell::new(0),
                expected_queue_version: Cell::new(0),
                expected_volume_changes: Cell::new(0),
                saved_volume: Cell::new(0),
                is_muted: Cell::new(false),
            }
        }
    }

    impl Default for Player {
        fn default() -> Self {
            Self::new()
        }
    }

    impl ObjectImpl for Player {
        fn constructed(&self) {
            self.parent_constructed();
            self.fft_backend
                .replace(Some(self.obj().init_fft_backend()));
            let settings = settings_manager();
            // Derive which FFT backend to use on-the-fly
            let this = self.obj();
            this.select_fft_backend();
            let client_settings = settings.child("client");
            client_settings.connect_changed(Some("mpd-use-own-server"), {
                clone!(
                    #[weak]
                    this,
                    move |_, _| {
                        this.select_fft_backend();
                    }
                )
            });
            client_settings.connect_changed(Some("mpd-visualizer-pcm-source"), {
                clone!(
                    #[weak]
                    this,
                    move |_, _| {
                        this.select_fft_backend();
                    }
                )
            });

            client_settings
                .bind(
                    "pipewire-restart-between-songs",
                    this.as_ref(),
                    "pipewire-restart-between-songs",
                )
                .get_only()
                .build();

            settings
                .child("ui")
                .bind("use-visualizer", self.obj().as_ref(), "use-visualizer")
                .get_only()
                .build();

            // More robust this way
            self.queue.connect_notify_local(
                Some("n-items"),
                clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |_, _| {
                        let new_len = this.queue.n_items();
                        let old_len = this.queue_len.replace(new_len);
                        if old_len != new_len {
                            this.obj().notify("queue-len");
                        }
                    }
                ),
            );

            self.obj().maybe_start_fft_thread();
        }

        fn dispose(&self) {
            glib::spawn_future_local(clone!(
                #[weak(rename_to = this)]
                self,
                async move {
                    this.obj().maybe_stop_fft_thread().await;
                }
            ));
        }

        fn properties() -> &'static [ParamSpec] {
            static PROPERTIES: Lazy<Vec<ParamSpec>> = Lazy::new(|| {
                vec![
                    ParamSpecEnum::builder::<PlaybackState>("playback-state")
                        .read_only()
                        .build(),
                    ParamSpecEnum::builder::<PlaybackFlow>("playback-flow")
                        .read_only()
                        .build(),
                    ParamSpecString::builder("replaygain").read_only().build(), // use icon name directly to simplify implementation
                    ParamSpecDouble::builder("crossfade").build(),              // seconds
                    ParamSpecFloat::builder("mixramp-db").build(),
                    ParamSpecDouble::builder("mixramp-delay").build(), // seconds
                    ParamSpecBoolean::builder("random").build(),
                    ParamSpecBoolean::builder("consume").build(),
                    ParamSpecBoolean::builder("supports-playlists").build(),
                    ParamSpecBoolean::builder("use-visualizer").build(),
                    ParamSpecDouble::builder("position").build(),
                    ParamSpecUInt::builder("current-lyric-line")
                        .read_only()
                        .build(),
                    ParamSpecString::builder("title").read_only().build(),
                    ParamSpecString::builder("artist").read_only().build(),
                    ParamSpecString::builder("album").read_only().build(),
                    ParamSpecChar::builder("rating").read_only().build(),
                    ParamSpecUInt64::builder("duration").read_only().build(),
                    ParamSpecUInt::builder("queue-id").read_only().build(),
                    ParamSpecUInt::builder("queue-len").read_only().build(), // Always available, even when queue hasn't been fetched yet
                    ParamSpecEnum::builder::<QualityGrade>("quality-grade")
                        .read_only()
                        .build(),
                    ParamSpecUInt::builder("bitrate").read_only().build(),
                    ParamSpecEnum::builder::<FftStatus>("fft-status")
                        .read_only()
                        .build(),
                    ParamSpecString::builder("format-desc").read_only().build(),
                    ParamSpecInt::builder("fft-backend-idx").build(),
                    ParamSpecInt::builder("current-output").read_only().build(),
                    ParamSpecBoolean::builder("pipewire-restart-between-songs").build(),
                    ParamSpecBoolean::builder("is-muted").read_only().build(),
                ]
            });
            PROPERTIES.as_ref()
        }

        fn property(&self, _id: usize, pspec: &ParamSpec) -> glib::Value {
            let obj = self.obj();
            match pspec.name() {
                "playback-state" => self.state.get().to_value(),
                "playback-flow" => self.flow.get().to_value(),
                "random" => self.random.get().to_value(),
                "consume" => self.consume.get().to_value(),
                "supports-playlists" => self.supports_playlists.get().to_value(),
                "use-visualizer" => self.use_visualizer.get().to_value(),
                "crossfade" => self.crossfade.get().to_value(),
                "mixramp-db" => self.mixramp_db.get().to_value(),
                "mixramp-delay" => self.mixramp_delay.get().to_value(),
                "replaygain" => get_replaygain_icon_name(self.replaygain.get()).to_value(),
                "position" => obj.position().to_value(),
                "current-lyric-line" => self.current_lyric_line.get().to_value(),
                // These are proxies for Song properties
                "title" => obj.title().to_value(),
                "artist" => obj.artist().to_value(),
                "album" => obj.album().to_value(),
                "duration" => obj.duration().to_value(),
                "rating" => obj.rating().unwrap_or(-1).to_value(),
                "queue-len" => self.queue_len.get().to_value(),
                "queue-id" => obj.queue_id().unwrap_or(u32::MAX).to_value(),
                "quality-grade" => obj.quality_grade().to_value(),
                "bitrate" => self.bitrate.get().to_value(),
                "fft-status" => obj.fft_status().to_value(),
                "format-desc" => obj.format_desc().to_value(),
                "fft-backend-idx" => self.fft_backend_idx.get().to_value(),
                "current-output" => obj.current_output().to_value(),
                "pipewire-restart-between-songs" => {
                    self.pipewire_restart_between_songs.get().to_value()
                }
                "is-muted" => obj.is_muted().to_value(),
                _ => unimplemented!(),
            }
        }

        fn set_property(&self, _id: usize, value: &glib::Value, pspec: &ParamSpec) {
            glib::spawn_future_local(clone!(
                #[weak(rename_to = this)]
                self,
                #[strong]
                value,
                #[strong]
                pspec,
                async move {
                    let obj = this.obj();
                    match pspec.name() {
                        "crossfade" => {
                            if let Ok(v) = value.get::<f64>()
                                && let Err(e) = obj.set_crossfade(v).await
                            {
                                dbg!(e);
                            }
                        }
                        "mixramp-db" => {
                            if let Ok(v) = value.get::<f32>()
                                && let Err(e) = obj.set_mixramp_db(v).await
                            {
                                dbg!(e);
                            }
                        }
                        "mixramp-delay" => {
                            if let Ok(v) = value.get::<f64>()
                                && let Err(e) = obj.set_mixramp_delay(v).await
                            {
                                dbg!(e);
                            }
                        }
                        "position" => {
                            if let Ok(v) = value.get::<f64>() {
                                obj.set_position(v);
                            }
                        }
                        "random" => {
                            if let Ok(state) = value.get::<bool>()
                                && let Err(e) = obj.set_random(state).await
                            {
                                dbg!(e);
                            }
                            // Don't actually set the property here yet.
                            // Idle status will update it later.
                        }
                        "consume" => {
                            if let Ok(state) = value.get::<bool>()
                                && let Err(e) = obj.set_consume(state).await
                            {
                                dbg!(e);
                            }
                            // Don't actually set the property here yet.
                            // Idle status will update it later.
                        }
                        "supports-playlists" => {
                            if let Ok(state) = value.get::<bool>() {
                                this.supports_playlists.replace(state);
                                obj.notify("supports-playlists");
                            }
                        }
                        "use-visualizer" => {
                            if let Ok(state) = value.get::<bool>() {
                                this.use_visualizer.replace(state);
                                obj.notify("use-visualizer");

                                if state {
                                    // Visualiser turned on. Start FFT thread.
                                    this.obj().maybe_start_fft_thread();
                                } else {
                                    // Visualiser turned off. FFT thread should
                                    // have stopped by itthis. Join & yeet handle.
                                    this.obj().maybe_stop_fft_thread().await;
                                }
                            }
                        }
                        "fft-backend-idx" => {
                            if let Ok(new) = value.get::<i32>() {
                                let _ = this.fft_backend_idx.replace(new);

                                // For simplicity, ALWAYS restart backend regardless of whether the property actually changed or not.
                                // Some startup code paths (spaghetti ik) relies on this to start the backend. Refusing to restart
                                // might cause the FIFO backend to never start as its index is 0, which coincidentally is  the
                                // default value the Player controller was created for.
                                this.obj().maybe_stop_fft_thread().await;
                                this.fft_backend
                                    .replace(Some(this.obj().init_fft_backend()));
                                this.obj().maybe_start_fft_thread();
                                this.obj().notify("fft-backend-idx");
                            }
                        }
                        "pipewire-restart-between-songs" => {
                            if let Ok(state) = value.get::<bool>() {
                                let old = this.pipewire_restart_between_songs.replace(state);
                                if old != state {
                                    this.obj().notify("pipewire-restart-between-songs");
                                }
                            }
                        }
                        _ => unimplemented!(),
                    }
                }
            ));
        }

        fn signals() -> &'static [Signal] {
            static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
            SIGNALS.get_or_init(|| {
                vec![
                    Signal::builder("outputs-changed").build(),
                    // Reserved for EXTERNAL changes (i.e. changes made by this client won't
                    // emit this).
                    Signal::builder("volume-changed")
                        .param_types([i8::static_type()])
                        .build(),
                    Signal::builder("history-changed").build(),
                    // For simplicity we'll always use the hires version
                    Signal::builder("cover-changed").build(),
                    // Params: whether the cover changed, and whether this was an automatic
                    // transition to the next song rather than the user changing the song manually.
                    Signal::builder("song-changed")
                        .param_types([bool::static_type(), bool::static_type()])
                        .build(),
                    Signal::builder("seeked")
                        .param_types([f64::static_type()])
                        .build(),
                    Signal::builder("fft-param-changed")
                        .param_types([
                            String::static_type(),
                            String::static_type(),
                            glib::Variant::static_type(),
                        ])
                        .build(),
                ]
            })
        }
    }
}

glib::wrapper! {
    pub struct Player(ObjectSubclass<imp::Player>);
}

impl Default for Player {
    fn default() -> Self {
        glib::Object::new()
    }
}

impl Player {
    /// Figure out which FFT backend to use from the current settings then start it.
    /// If standalone, always use FIFO; else read from gsettings.
    /// The FFT thread is restarted unconditionally because the standalone toggle alone changes
    /// the FIFO path/format even when the backend index stays the same.
    fn select_fft_backend(&self) {
        let client_settings = settings_manager().child("client");
        let idx = if client_settings.boolean("mpd-use-own-server") {
            0
        } else {
            client_settings.enum_("mpd-visualizer-pcm-source")
        };
        self.set_property("fft-backend-idx", idx.to_value()); // property setter will also trigger restart
    }

    /// The effective (FIFO path, format) pair for the FIFO FFT backend.
    /// Standalone Mode uses the internally-managed FIFO and its locked format;
    /// otherwise the user's saved values are returned untouched (never written by us).
    pub fn effective_fifo_input(&self) -> (String, String) {
        let client_settings = settings_manager().child("client");
        if client_settings.boolean("mpd-use-own-server") {
            (
                internal_fifo_path().to_string_lossy().into_owned(),
                INTERNAL_FIFO_FORMAT.clone(),
            )
        } else {
            (
                client_settings.string("mpd-fifo-path").into(),
                client_settings.string("mpd-fifo-format").into(),
            )
        }
    }

    fn init_fft_backend(&self) -> Rc<dyn FftBackendExt> {
        match self.imp().fft_backend_idx.get() {
            0 => Rc::new(FifoFftBackend::new(self.clone())),
            1 => Rc::new(PipeWireFftBackend::new(self.clone())),
            _ => unimplemented!(),
        }
    }

    /// If a backend name is specified, will only get the parameter from that backend. If that
    /// backend is not the currently-active one, returns None.
    /// If no backend name is specified, will try to fetch the parameter from the currently-active backend.
    /// This is useful for universal parameters shared by all backends, though there aren't any (yet).
    pub fn get_fft_param(&self, backend_name: Option<&str>, key: &str) -> Option<glib::Variant> {
        if let Some(backend) = self.imp().fft_backend.borrow().as_ref() {
            if backend_name.is_some_and(|name| backend.name() == name) || backend_name.is_none() {
                backend.get_param(key)
            } else {
                None
            }
        } else {
            None
        }
    }

    /// If a backend name is specified, will only set the parameter for that backend. If that
    /// backend is not the currently-active one, this is a noop.
    /// If no backend name is specified, will try to set the parameter for the currently-active backend.
    /// This is useful for universal parameters shared by all backends, though there aren't any (yet).
    pub fn set_fft_param(&self, backend_name: Option<&str>, key: &str, val: glib::Variant) {
        if let Some(backend) = self.imp().fft_backend.borrow().as_ref()
            && (backend_name.is_some_and(|name| backend.name() == name) || backend_name.is_none())
        {
            backend.set_param(key, val);
        }
    }

    pub fn get_fft_backend_idx(&self) -> i32 {
        self.imp().fft_backend_idx.get()
    }

    /// Lazily get an MPRIS server. This will always be invoked near the start anyway
    /// by the initial call to update_status().
    async fn get_mpris(&self) -> zbus::Result<&LocalServer<Self>> {
        self.imp()
            .mpris_server
            .get_or_try_init(|| async {
                let server = LocalServer::new("io.github.htkhiem.Euphonica", self.clone()).await?;
                glib::spawn_future_local(server.run());
                Ok(server)
            })
            .await
    }

    fn maybe_emit_volume_changed(&self, vol: i8) {
        let curr_expected = self.imp().expected_volume_changes.get();
        if curr_expected > 0 {
            self.imp().expected_volume_changes.set(curr_expected - 1);
        } else {
            self.emit_by_name::<()>("volume-changed", &[&vol]);
        }
    }

    pub fn is_foreground(&self) -> bool {
        self.imp().is_foreground.get()
    }

    pub async fn set_is_foreground(&self, mode: bool) {
        self.imp().is_foreground.set(mode);
        // If running in foreground mode, maybe start FFT thread and seekbar polling.
        if mode {
            println!("Player controller: entering foreground mode");
            // Don't block polling: some shells' MPRIS applets have seekbars
            // self.unblock_polling();
            // self.maybe_start_polling();
            self.maybe_start_fft_thread();
        } else {
            println!("Player controller: entering background mode");
            // self.block_polling();
            // self.stop_polling();
            self.maybe_stop_fft_thread().await;
        }
    }

    // Start a thread to read raw PCM data from MPD's named pipe output, transform them
    // to the frequency domain, then return the frequency magnitudes.
    // On each FFT frame (not screen frame):
    // 1. Read app preferences.
    //    - If visualiser is disabled or stop flag is true, then stop this thread.
    //    - Else, read the specified number of samples.
    //      This may have changed from the last frame by the user.
    //    - Get the number of frequencies set by the user. Again this can be changed on-the-fly.
    // 2. Perform FFT & extrapolate to the marker frequencies.
    // 3. Send results back to main thread via the async channel.
    fn maybe_start_fft_thread(&self) {
        if self.imp().use_visualizer.get() && self.imp().is_foreground.get() {
            let output = self.imp().fft_data.clone();
            if let Some(backend) = self.imp().fft_backend.borrow().as_ref()
                && backend.clone().start(output).is_err()
            {
                eprintln!("Failed to start FFT backend");
            };
        }
    }

    async fn maybe_stop_fft_thread(&self) {
        println!("Stopping FFT backend...");
        if let Some(backend) = self.imp().fft_backend.borrow().as_ref() {
            backend.stop().await;
        }
    }

    pub async fn restart_fft_thread(&self) {
        self.maybe_stop_fft_thread().await;
        self.maybe_start_fft_thread();
    }

    pub fn fft_data(&self) -> Arc<Mutex<(Vec<f32>, Vec<f32>)>> {
        self.imp().fft_data.clone()
    }

    pub fn outputs(&self) -> gio::ListStore {
        self.imp().outputs.clone()
    }

    pub fn current_output(&self) -> i32 {
        if self.imp().outputs.n_items() > 0 {
            self.imp().current_output.get()
        } else {
            -1
        }
    }

    pub fn current_song(&self) -> Option<Song> {
        self.imp().current_song.borrow().as_ref().cloned()
    }

    #[inline]
    pub fn clear(&self) {
        self.stop_polling();
        self.imp().queue.remove_all();
        self.imp().outputs.remove_all();
        self.imp().queue_initialized.set(false);
        self.imp().queue_version.set(0);
        self.imp().expected_queue_version.set(0);
        // Queue IDs are reissued from the state file after an MPD restart, so a stale
        // current_song could match a different file's new ID.
        self.imp().current_song.take();
    }

    pub async fn populate(&self) -> ClientResult<()> {
        self.update_status().await?;
        self.update_outputs().await?;
        Ok(())
    }

    pub fn setup(
        &self,
        application: EuphonicaApplication,
        client: Rc<MpdWrapper>,
        cache: Rc<Cache>,
    ) {
        let client_state = client.clone().get_client_state();
        let _ = self.imp().client.set(client);
        let _ = self.imp().cache.set(cache);
        let _ = self.imp().app.set(application);
        // Connect to ClientState signals
        client_state.connect_notify_local(
            Some("connection-state"),
            clone!(
                #[weak(rename_to = this)]
                self,
                move |state, _| {
                    let conn_state = state.connection_state();
                    glib::spawn_future_local(clone!(
                        #[weak]
                        this,
                        async move {
                            match conn_state {
                                ConnectionState::Connected => {
                                    // Newly-connected? Get initial status.
                                    if let Err(e) = this.populate().await {
                                        dbg!(e);
                                    }
                                    // Also restart FFT backend. In Standalone Mode our server process takes some time to start,
                                    // during which attempting to start the FIFO backend will fail (unlike PipeWire, FIFO
                                    // can only be read while MPD is running).
                                    this.select_fft_backend();
                                }
                                ConnectionState::Connecting => {
                                    this.clear();
                                }
                                _ => {}
                            }
                        }
                    ));
                }
            ),
        );

        client_state
            .bind_property("supports-playlists", self, "supports-playlists")
            .sync_create()
            .build();

        client_state.connect_closure(
            "idle",
            false,
            closure_local!(
                #[weak(rename_to = this)]
                self,
                move |_: ClientState, subsys: glib::BoxedAnyObject| {
                    glib::spawn_future_local(clone!(
                        #[weak]
                        this,
                        #[upgrade_or]
                        ClientResult::Ok(()),
                        async move {
                            match subsys.borrow::<Subsystem>().deref() {
                                Subsystem::Player | Subsystem::Options => {
                                    this.update_status().await?;
                                }
                                Subsystem::Queue => {
                                    this.update_queue().await?;
                                }
                                Subsystem::Output => {
                                    this.update_outputs().await?;
                                }
                                Subsystem::Mixer => {
                                    this.maybe_emit_volume_changed(
                                        this.client()?.get_volume().await?,
                                    );
                                }
                                _ => {}
                            };
                            Ok(())
                        }
                    ));
                }
            ),
        );

        let settings = settings_manager().child("player");
        let _ = self
            .imp()
            .mpris_enabled
            .replace(settings.boolean("enable-mpris"));
        settings.connect_changed(
            Some("enable-mpris"),
            clone!(
                #[weak(rename_to = this)]
                self,
                move |settings, _| {
                    let new_state = settings.boolean("enable-mpris");
                    let _ = this.imp().mpris_enabled.replace(new_state);
                    if !new_state {
                        // Ping once to clear existing controls
                        glib::spawn_future_local(clone!(
                            #[weak]
                            this,
                            async move {
                                this.update_mpris_properties(vec![Property::Metadata(
                                    MprisMetadata::default(),
                                )])
                                .await;
                            }
                        ));
                    }
                }
            ),
        );
    }

    async fn update_mpris_properties(&self, properties: Vec<Property>) {
        match self.get_mpris().await {
            Ok(mpris) => {
                if let Err(err) = mpris.properties_changed(properties).await {
                    dbg!(err);
                }
            }
            Err(err) => {
                dbg!(err);
            }
        }
    }

    async fn seek_mpris(&self, position: f64) {
        match self.get_mpris().await {
            Ok(mpris) => {
                let pos_time = Time::from_millis((position * 1000.0).round() as i64);
                if let Err(err) = mpris.emit(MprisSignal::Seeked { position: pos_time }).await {
                    dbg!(err);
                }
            }
            Err(err) => {
                dbg!(err);
            }
        }
    }

    // Update functions
    // These all have side-effects of notifying listeners of changes to the
    // GObject properties, which in turn are read from this struct's fields.
    // Signals will be sent for properties whose values have changed, even though
    // we will be receiving updates for many properties at once.

    /// Whether the previous song had reached its end by `at`, allowing for crossfade
    /// and a status update arriving one poll late.
    fn previous_song_ran_out(&self, at: Instant, crossfade: Option<Duration>) -> bool {
        self.imp()
            .current_song
            .borrow()
            .as_ref()
            .and_then(|song| song.get_inner().duration)
            .is_some_and(|duration| {
                Duration::from_secs_f64(self.position())
                    + at.saturating_duration_since(self.imp().position_sampled_at.get())
                    + crossfade.unwrap_or_default()
                    + STATUS_POLL_INTERVAL
                    >= duration
            })
    }

    /// Main update function. MPD's protocol has a single "status" commands
    /// that returns everything at once. This update function will take what's
    /// relevant and update the GObject properties accordingly.
    pub async fn update_status(&self) -> ClientResult<()> {
        // Only one update in flight at a time. We poll every second anyway
        // while songs are playing.
        let busy: &Cell<bool> = &self.imp().status_update_busy;
        if busy.get() {
            return Ok(());
        }
        busy.set(true);
        let _guard = StatusUpdateGuard(busy);
        let status;
        if let Ok(client) = self.client() {
            status = client.get_status().await.unwrap_or_default();
        } else {
            status = mpd::Status::default();
        }
        let status_time = Instant::now();
        let expected_next_song_id = self
            .imp()
            .expected_next_song_id
            .replace(status.nextsong.map(|place| place.id.0));
        let mut mpris_changes: Vec<Property> = Vec::new();
        let mut cover_changed = None;
        let mut automatic_transition = false;
        match status.state {
            State::Play => {
                let new_state = PlaybackState::Playing;
                let old_state = self.imp().state.replace(new_state);
                self.maybe_start_polling();
                if old_state != new_state {
                    self.notify("playback-state");
                    if self.imp().mpris_enabled.get() {
                        mpris_changes.push(Property::PlaybackStatus(MprisPlaybackStatus::Playing));
                    }
                }
            }
            State::Pause => {
                let new_state = PlaybackState::Paused;
                let old_state = self.imp().state.replace(new_state);
                self.stop_polling();
                if old_state != new_state {
                    self.notify("playback-state");
                    if self.imp().mpris_enabled.get() {
                        mpris_changes.push(Property::PlaybackStatus(MprisPlaybackStatus::Paused));
                    }
                }
            }
            State::Stop => {
                let new_state = PlaybackState::Stopped;
                let old_state = self.imp().state.replace(new_state);
                self.stop_polling();
                if old_state != new_state {
                    self.notify("playback-state");
                    if self.imp().mpris_enabled.get() {
                        mpris_changes.push(Property::PlaybackStatus(MprisPlaybackStatus::Stopped));
                    }
                }
            }
        };

        let new_rg = status.replaygain.unwrap_or(ReplayGain::Off);
        let old_rg = self.imp().replaygain.replace(new_rg);
        if old_rg != new_rg {
            // These properties are affected by the "state" field.
            self.notify("replaygain");
        }

        let new_flow = PlaybackFlow::from_status(&status);
        let old_flow = self.imp().flow.replace(new_flow);
        if old_flow != new_flow {
            self.notify("playback-flow");
            if self.imp().mpris_enabled.get() {
                mpris_changes.push(Property::LoopStatus(new_flow.into()));
            }
        }

        let old_rand = self.imp().random.replace(status.random);
        if old_rand != status.random {
            self.notify("random");
            if self.imp().mpris_enabled.get() {
                mpris_changes.push(Property::Shuffle(status.random));
            }
        }

        let old_consume = self.imp().consume.replace(status.consume);
        if old_consume != status.consume {
            self.notify("consume");
        }

        let old_format = self.imp().format.replace(status.audio);
        if old_format != status.audio {
            self.notify("format-desc");
        }

        let new_bitrate = status.bitrate.unwrap_or(0);
        let old_bitrate = self.imp().bitrate.replace(new_bitrate);
        if new_bitrate != old_bitrate {
            self.notify("bitrate");
        }

        let old_mixramp_db = self.imp().mixramp_db.replace(status.mixrampdb);
        if old_mixramp_db != status.mixrampdb {
            self.notify("mixramp-db");
        }

        let new_mixramp_delay: f64;
        if let Some(dur) = status.mixrampdelay {
            new_mixramp_delay = dur.as_secs_f64();
        } else {
            new_mixramp_delay = 0.0;
        }
        let old_mixramp_delay = self.imp().mixramp_delay.replace(new_mixramp_delay);
        if old_mixramp_delay != new_mixramp_delay {
            self.notify("mixramp-delay");
        }

        let new_crossfade: f64;
        if let Some(dur) = status.crossfade {
            new_crossfade = dur.as_secs_f64();
        } else {
            new_crossfade = 0.0;
        }
        let old_crossfade = self.imp().crossfade.replace(new_crossfade);
        if old_crossfade != new_crossfade {
            self.notify("crossfade");
        }

        // Handle volume changes (might be external)
        // TODO: Find a way to somewhat responsively update volume to external
        // changes at all times rather than relying on the seekbar poller.
        let new_vol = status.volume;
        let old_vol = self.imp().volume.replace(new_vol);
        if old_vol != new_vol {
            self.maybe_emit_volume_changed(new_vol);
            if self.imp().mpris_enabled.get() {
                mpris_changes.push(Property::Volume(new_vol as f64 / 100.0));
            }
        }

        // Check if current song has changed.
        // From v1.0 onward the new Song struct doesn't have an is_playing field anymore,
        // and is-playing indication is now simply that row in the Queue View being selected.
        if let Some(new_queue_place) = status.song {
            let needs_refresh: bool;
            let prev_uri: Option<String>;
            {
                // Queue IDs are stable within a session: MPD only reissues them on
                // restart, and clear() drops current_song on (re)connect, so a
                // matching ID is the same song.
                let curr_song = self.imp().current_song.borrow();
                needs_refresh = curr_song
                    .as_ref()
                    .is_none_or(|s| s.get_queue_id() != new_queue_place.id.0);
                prev_uri = curr_song.as_ref().map(|s| s.get_uri().to_owned());
            };

            if needs_refresh {
                // Always fetch as the queue might not have been populated yet.
                match self
                    .client()?
                    .get_song_at_queue_id(new_queue_place.id, true)
                    .await
                {
                    Ok(Some(new_song)) => {
                        if let Some(prev_uri) = prev_uri {
                            // Conform to myMPD's skipCount rule but take care not to mark a song as skipped if we've
                            // already marked it as played this time (via playCount and lastPlayed).
                            // We can't use status.elapsed here as it'd be for the new song, not the old one.
                            if !self.imp().saved_to_history.get() && self.position() > 10.0 {
                                // These are optional & can fail when stickers aren't enabled.
                                // Don't use ? on their results.
                                let _ = self
                                    .client()?
                                    .set_sticker(
                                        "song",
                                        prev_uri.clone(),
                                        Stickers::SKIP_COUNT.into(),
                                        "1".into(),
                                        StickerSetMode::Inc,
                                    )
                                    .await;

                                let _ = self
                                    .client()?
                                    .set_sticker(
                                        "song",
                                        prev_uri,
                                        Stickers::LAST_SKIPPED.into(),
                                        current_unix_timestamp().to_string().into(),
                                        StickerSetMode::Set,
                                    )
                                    .await;
                            }
                        }

                        // Update stickers
                        let _ = self
                            .client()?
                            .set_sticker(
                                "song",
                                new_song.get_uri().to_owned(),
                                Stickers::LAST_PLAYED.into(),
                                current_unix_timestamp().to_string().into(),
                                StickerSetMode::Set,
                            )
                            .await;
                        // If using PipeWire visualiser, might need to restart it
                        if self.imp().pipewire_restart_between_songs.get()
                            && self
                                .imp()
                                .fft_backend
                                .borrow()
                                .as_ref()
                                .is_some_and(|backend| backend.name() == "pipewire")
                        {
                            println!("Starting PipeWire backend again after song change...");
                            self.maybe_start_fft_thread();
                        }

                        self.abort_lyrics_fetch();
                        let lyrics_handle = glib::spawn_future_local(clone!(
                            #[weak(rename_to = this)]
                            self,
                            #[strong]
                            new_song,
                            async move {
                                let result = this
                                    .imp()
                                    .cache
                                    .get()
                                    .unwrap()
                                    .get_lyrics(new_song.get_inner_arc(), true, false, None) // overwrite == false means upsert
                                    .await;
                                if !this.current_song().is_some_and(|song| {
                                    song.get_comp_id() == new_song.get_comp_id()
                                }) {
                                    return;
                                }
                                match result {
                                    Ok(lyrics) => this.update_lyrics(lyrics),
                                    Err(e) => {
                                        dbg!(e);
                                        // Prevent highlighting and seeking with timestamps from the previous song.
                                        this.update_lyrics(None);
                                    }
                                }
                            }
                        ));
                        self.imp().lyrics_handle.replace(Some(lyrics_handle));

                        // Update MPRIS side
                        if self.imp().mpris_enabled.get() {
                            mpris_changes.push(Property::Metadata(new_song.get_mpris_metadata()));
                        }

                        // From v0.99.7 onward per-track covers are also supported.
                        // Dumb workaround: If embedded art optimisation is disabled, always fire this thing.
                        cover_changed = Some(
                            !settings_manager()
                                .child("library")
                                .boolean("optimize-embedded-cover-loading")
                                || self.imp().current_song.borrow().as_ref().is_none_or(
                                    |current| current.get_folder_uri() != new_song.get_folder_uri(),
                                ),
                        );

                        // MPD's next song can also be selected manually. The previous song must
                        // have run out to confirm an automatic transition.
                        automatic_transition = self.imp().position_sampled_while_playing.get()
                            && expected_next_song_id == Some(new_queue_place.id.0)
                            && self.previous_song_ran_out(status_time, status.crossfade);

                        // We're now ready to update the UI elements
                        self.imp().current_song.replace(Some(new_song));
                        self.imp().saved_to_history.set(false);
                        self.notify("title");
                        self.notify("artist");
                        self.notify("duration");
                        self.notify("rating");
                        self.notify("quality-grade");
                        self.notify("format-desc");
                        self.notify("album");
                    }
                    Ok(None) => {
                        eprintln!(
                            "[WARNING] returned status says there is a song playing but none can be fetched. Slow connection?"
                        );
                    }
                    Err(e) => {
                        dbg!(e);
                    }
                }
            } else {
                let curr_song;
                {
                    // Don't borrow across awaits.
                    curr_song = self.current_song();
                }
                if let Some(curr_song) = curr_song {
                    // Same old song. Might want to record into playback history.
                    if !settings_manager().child("library").boolean("pause-recent") {
                        let dur = curr_song.get_duration() as f32;
                        // Conform to myMPD's standards: song must be longer than 10 seconds and played for
                        // at least 4 minutes or half of its duration, whichever comes first.
                        if dur >= 10.0
                            && let Some(new_position_dur) = status.elapsed
                            && !self.imp().saved_to_history.get()
                            && (new_position_dur.as_secs_f32() / dur >= 0.5
                                || new_position_dur.as_secs_f32() >= 240.0)
                        {
                            match sqlite::add_to_history(curr_song.get_inner()) {
                                Ok(()) => {
                                    self.emit_by_name::<()>("history-changed", &[]);
                                }
                                Err(e) => {
                                    dbg!(e);
                                }
                            }
                            if let Err(e) = self
                                .client()?
                                .set_sticker(
                                    "song",
                                    curr_song.get_uri().to_owned(),
                                    Stickers::PLAY_COUNT.into(),
                                    "1".into(),
                                    StickerSetMode::Inc,
                                )
                                .await
                            {
                                dbg!(e);
                            }

                            self.imp().saved_to_history.set(true);
                        }
                    }
                }
            }
        }
        // status responses after a "stop" command will still come with the ID of the last-played
        // song, which is not what we want.
        if status.song.is_none() || status.state == State::Stop {
            // No song is playing. Update state accordingly.
            if self.imp().current_song.take().is_some() {
                self.imp().saved_to_history.set(false);
                self.notify("title");
                self.notify("artist");
                self.notify("album");
                self.notify("rating");
                self.notify("duration");
                self.notify("queue-id");
                cover_changed = Some(true);
                // Update MPRIS side
                if self.imp().mpris_enabled.get() {
                    mpris_changes.push(Property::Metadata(
                        MprisMetadata::builder().trackid(TrackId::NO_TRACK).build(),
                    ));
                }
            }
        }

        let position = status.elapsed.map(|position| position.as_secs_f64());
        let old_position = self.set_position(position.unwrap_or_default());
        self.imp().position_sampled_at.set(status_time);
        self.imp()
            .position_sampled_while_playing
            .set(status.state == State::Play);
        if let Some(cover_changed) = cover_changed {
            self.notify("queue-id");
            self.emit_by_name::<()>("song-changed", &[&cover_changed, &automatic_transition]);
            if cover_changed {
                self.emit_by_name::<()>("cover-changed", &[]);
            }
        }

        if let Some(new) = position {
            if new != old_position && self.imp().mpris_enabled.get() {
                self.seek_mpris(new).await;
            }
            // If using PipeWire visualiser and auto-restart is enabled, stop the thread
            // just before song ends. As we poll once every second, we can't use a threshold
            // shorter than 1s.
            let secs_to_end = self.duration() as f64 - new;
            if self.imp().pipewire_restart_between_songs.get()
                && self
                    .imp()
                    .fft_backend
                    .borrow()
                    .as_ref()
                    .is_some_and(|backend| {
                        backend.name() == "pipewire"
                            && backend.status() != FftStatus::ValidNotReading
                    })
                && (0.0..2.0).contains(&secs_to_end)
            {
                self.maybe_stop_fft_thread().await; // FIXME: we can't block while running in an async loop
            }
        }
        if let Some(lyrics) = self.imp().lyrics.borrow().as_ref() {
            let new_idx = lyrics.get_line_at_timestamp(self.imp().position.get() as f32) as u32;
            let old_idx = self.imp().current_lyric_line.replace(new_idx);
            if new_idx != old_idx {
                self.notify("current-lyric-line");
            }
        }

        // We need to separately keep track of queue length here as the queue list model might
        // not have been initialised yet.
        let new_len = status.queue_len;
        let old_len = self.imp().queue_len.replace(new_len);
        if old_len != new_len {
            self.notify("queue-len");
        }
        // If new queue is shorter, truncate current queue.
        // This is because update_queue would be called before update_status, which means
        // the new length was not available to update_queue.
        let old_len = self.imp().queue.n_items();
        if old_len > new_len {
            self.imp()
                .queue
                .splice(new_len, old_len - new_len, &[] as &[Song; 0]);
        }
        if self.imp().mpris_enabled.get() {
            self.update_mpris_properties(mpris_changes).await;
        }
        Ok(())
    }

    #[inline]
    fn abort_lyrics_fetch(&self) {
        if let Some(handle) = self.imp().lyrics_handle.take() {
            handle.abort();
        }
    }

    pub fn update_lyrics(&self, lyrics: Option<Lyrics>) {
        self.imp().current_lyric_line.set(0);
        let lines = lyrics
            .as_ref()
            .map_or_else(Vec::new, Lyrics::to_plain_lines);
        self.imp()
            .lyric_lines
            .splice(0, self.imp().lyric_lines.n_items(), &lines);
        self.imp().lyrics.replace(lyrics);
        self.notify("current-lyric-line");
    }

    /// Returns true if we have lyrics for the current song and it is synced; false otherwise.
    pub fn lyrics_are_synced(&self) -> bool {
        self.imp()
            .lyrics
            .borrow()
            .as_ref()
            .is_some_and(|lyrics| lyrics.synced)
    }

    pub fn current_lyric_line(&self) -> u32 {
        self.imp().current_lyric_line.get()
    }

    pub fn n_lyric_lines(&self) -> u32 {
        self.imp().lyric_lines.n_items()
    }

    pub fn register_local_queue_changes(&self, n_changes: u32) {
        self.imp()
            .expected_queue_version
            .set(self.imp().expected_queue_version.get() + n_changes);
    }

    /// Update the queue, optionally with diffs or an entirely new queue.
    ///
    /// If replace=True, simply yeet the whole old queue. Only replace when you are giving this
    /// function ALL the songs in the new queue version. If you only have a diff, use replace = false
    /// for correct diff resolution.
    ///
    /// This function cannot detect song removals at the end of the queue since it is always called
    /// before update_status() (by MPD's idle change notifier) and as such has no way to know the
    /// new queue length. The update_status() function will instead truncate the queue to the new
    /// length for us once called.
    /// If an MPRIS server is running, it will also emit property change signals.
    pub async fn update_queue(&self) -> ClientResult<()> {
        let status = self.client()?.get_status().await?;
        let old_version = self.imp().queue_version.replace(status.queue_version);
        // The queue version counter is per-server: if MPD restarted (or the
        // server was swapped out), the new version can be LOWER than the
        // cached one. Diffs from the old version are then meaningless (and
        // queue IDs are stale), so treat this as a full re-fetch.
        let version_reset = old_version > 0 && status.queue_version < old_version;
        if status.queue_version > old_version
            && status.queue_version > self.imp().expected_queue_version.get()
            || version_reset
        {
            self.imp().expected_queue_version.set(status.queue_version);
            if old_version == 0 || version_reset {
                let queue = self.imp().queue.clone();
                self.client()?
                    .get_current_queue(clone!(
                        #[weak]
                        queue,
                        move |songs| {
                            queue.remove_all();
                            queue.extend_from_slice(&songs);
                        }
                    ))
                    .await?;
            } else {
                self.client()?
                    .get_queue_changes(
                        old_version,
                        status.queue_len,
                        clone!(
                            #[weak(rename_to = this)]
                            self,
                            move |changed_songs| {
                                this.update_queue_internal(&changed_songs);
                            }
                        ),
                    )
                    .await?;
            }
        }
        // This is only to decide whether we should show a loading spinner at the UI level or not.
        // It will never prevent refreshing the queue.
        self.imp().queue_initialized.set(true);
        Ok(())
    }

    pub fn queue_is_initialized(&self) -> bool {
        self.imp().queue_initialized.get()
    }

    fn update_queue_internal(&self, changes: &[Song]) {
        let queue = &self.imp().queue;
        if !changes.is_empty() {
            // Find queue range covered by the changes vec
            let mut max_pos: u32 = 0;
            let mut min_pos: u32 = u32::MAX;
            for song_obj in changes.iter() {
                let this_pos = song_obj.get_queue_pos();
                if this_pos < min_pos {
                    min_pos = this_pos;
                }
                if this_pos > max_pos {
                    max_pos = this_pos;
                }
            }

            // Reconstruct the queue within that range.
            let mut new_segment: Vec<glib::Object> =
                Vec::with_capacity((max_pos - min_pos + 1) as usize);
            let mut change_idx: usize = 0;
            for pos in min_pos..=max_pos {
                let this_pos = changes[change_idx].get_queue_pos();
                // eprintln!("Old pos: {}, change_idx = {}, this pos {}, song name {}", pos, change_idx, this_pos, changes[change_idx].get_name());
                if this_pos != pos {
                    if let Some(old_song) = queue.item(pos).map(|o| o.downcast::<Song>().unwrap()) {
                        new_segment.push(old_song.upcast());
                    } else {
                        panic!(
                            "Inconsistent queue state detected while updating. Please restart the app."
                        );
                    }
                } else {
                    // This position changed. Push newly received song into it.
                    // TODO: reduce cloning
                    new_segment.push(changes[change_idx].clone().upcast());
                    // eprintln!("New song pushed");
                    change_idx += 1;
                }
            }
            if queue.n_items() > 0 && min_pos < queue.n_items() {
                // Overwrite current queue with the above updated segment
                queue.splice(
                    min_pos,
                    max_pos.min(queue.n_items() - 1) - min_pos + 1,
                    &new_segment,
                );
            } else {
                queue.extend_from_slice(&new_segment);
            }
        }
    }

    pub fn client(&self) -> ClientResult<&Rc<MpdWrapper>> {
        self.imp().client.get().ok_or(ClientError::NotConnected)
    }

    async fn update_outputs(&self) -> ClientResult<()> {
        let outputs = self.client()?.get_outputs().await?;
        self.imp().outputs.remove_all();
        self.imp().outputs.extend_from_slice(
            &outputs
                .into_iter()
                .map(glib::BoxedAnyObject::new)
                .collect::<Vec<glib::BoxedAnyObject>>(),
        );
        self.emit_by_name::<()>("outputs-changed", &[]);
        Ok(())
    }

    pub async fn set_output(&self, id: u32, state: bool) -> ClientResult<()> {
        self.client()?.set_output(id, state).await
    }

    // Here we try to define getters and setters in terms of the GObject
    // properties as defined above in mod imp {} instead of the actual
    // internal fields.
    pub async fn cycle_playback_flow(&self) -> ClientResult<()> {
        let next_flow = self.imp().flow.get().next_in_cycle();
        self.client()?.set_playback_flow(next_flow).await
    }

    pub fn playback_flow(&self) -> PlaybackFlow {
        self.imp().flow.get()
    }

    pub fn replaygain(&self) -> ReplayGain {
        self.imp().replaygain.get()
    }

    pub async fn cycle_replaygain(&self) -> ClientResult<()> {
        let next_rg = get_next_replaygain(self.imp().replaygain.get());
        self.client()?.set_replaygain(next_rg).await
    }

    pub async fn set_random(&self, new: bool) -> ClientResult<()> {
        self.client()?.set_random(new).await
    }

    pub async fn set_consume(&self, new: bool) -> ClientResult<()> {
        self.client()?.set_consume(new).await
    }

    pub async fn set_crossfade(&self, new: f64) -> ClientResult<()> {
        self.client()?.set_crossfade(new).await
    }

    pub async fn set_mixramp_db(&self, new: f32) -> ClientResult<()> {
        self.client()?.set_mixramp_db(new).await
    }

    pub async fn set_mixramp_delay(&self, new: f64) -> ClientResult<()> {
        self.client()?.set_mixramp_delay(new).await
    }

    pub fn state(&self) -> PlaybackState {
        self.imp().state.get()
    }

    pub fn title(&self) -> Option<String> {
        self.current_song().map(|s| s.get_name().to_owned())
    }

    pub fn artist(&self) -> Option<String> {
        self.current_song().map(|s| s.get_artist_str().to_owned())
    }

    pub fn album(&self) -> Option<String> {
        self.current_song()
            .as_ref()
            .and_then(|s| s.get_album_title())
            .map(ToOwned::to_owned)
    }

    pub async fn current_song_cover_path(&self, thumbnail: bool) -> ClientResult<Option<PathBuf>> {
        if let Some(uri) = self.current_song().map(|s| s.get_uri().to_owned()) {
            gio::spawn_blocking(move || {
                Ok(sqlite::find_cover_by_uri(&uri, thumbnail)
                    .map_err(|_| ClientError::Internal)?
                    .and_then(|name| {
                        if !name.is_empty() {
                            let mut path = get_image_cache_path();
                            path.push(name);
                            Some(path)
                        } else {
                            None
                        }
                    }))
            })
            .await
            .unwrap()
        } else {
            Ok(None)
        }
    }

    pub fn rating(&self) -> Option<i8> {
        self.current_song().and_then(|s| s.get_rating())
    }

    pub fn quality_grade(&self) -> QualityGrade {
        self.current_song()
            .map_or(QualityGrade::Unknown, |s| s.get_quality_grade())
    }

    pub fn fft_status(&self) -> FftStatus {
        self.imp().fft_status.get()
    }

    pub fn set_fft_status(&self, new: FftStatus) {
        let old = self.imp().fft_status.replace(new);
        if old != new {
            self.notify("fft-status");
        }
    }

    pub fn format_desc(&self) -> Option<String> {
        self.imp()
            .format
            .borrow()
            .map(|f| prettify_audio_format(&f))
    }

    pub fn duration(&self) -> u64 {
        self.current_song().map_or(0, |s| s.get_duration())
    }

    pub fn mpd_volume(&self) -> i8 {
        self.imp().volume.get()
    }

    pub fn random(&self) -> bool {
        self.imp().random.get()
    }

    pub fn consume(&self) -> bool {
        self.imp().consume.get()
    }

    pub fn crossfade(&self) -> f64 {
        self.imp().crossfade.get()
    }

    pub fn queue_id(&self) -> Option<u32> {
        self.current_song().map(|s| s.get_queue_id())
    }

    pub fn queue_pos(&self) -> Option<u32> {
        self.current_song().map(|s| s.get_queue_pos())
    }

    pub fn position(&self) -> f64 {
        self.imp().position.get()
    }

    /// Set new position. Only sets the property (does not send a seek command to MPD yet).
    /// Returns the old position.
    /// To apply this new position, call seek().
    pub fn set_position(&self, new: f64) -> f64 {
        let old = self.imp().position.replace(new);
        if new != old {
            self.notify("position");
        }
        old
    }

    pub async fn seek_increment(&self, forward: bool) -> ClientResult<()> {
        let curr = self.position();
        let increment = settings_manager().child("player").double("seek-increment");
        if forward {
            // Leave 1s before end
            let end = self.duration();
            if end > 1 {
                let max_pos = end - 1;
                return self.send_seek((curr + increment).min(max_pos as f64)).await;
            }
        } else {
            return self.send_seek((curr - increment).max(0.0)).await;
        }
        Ok(())
    }

    pub async fn send_seek(&self, new_pos: f64) -> ClientResult<()> {
        self.client()?.seek_current_song(new_pos).await?;
        self.emit_by_name::<()>("seeked", &[&new_pos]);
        Ok(())
    }

    /// No cycling (too confusing with the default slide animation)
    pub fn switch_output(&self, backward: bool) {
        let outputs = &self.imp().outputs;
        let n_outputs = outputs.n_items();
        if n_outputs == 0 {
            return;
        }
        let mut curr_idx = self.imp().current_output.get();

        let n_outputs = self.imp().outputs.n_items() as i32;

        if backward && curr_idx > 0 {
            curr_idx -= 1;
        } else if !backward && curr_idx < n_outputs - 1 {
            curr_idx += 1;
        }

        self.imp().current_output.set(curr_idx);
        self.notify("current-output");
    }

    /// Toggle the current output device on/off
    pub async fn toggle_current_output(&self) -> ClientResult<()> {
        let outputs = &self.imp().outputs;
        if outputs.n_items() == 0 {
            return Ok(());
        }
        let curr_idx = self.imp().current_output.get();
        let output = outputs
            .item(curr_idx as u32)
            .and_then(|obj| obj.downcast::<glib::BoxedAnyObject>().ok())
            .map(|boxed| boxed.borrow::<Output>().clone());
        if let Some(output) = output {
            self.set_output(output.id, !output.enabled).await
        } else {
            Ok(())
        }
    }

    /// Seek to the timestamp of a lyric line
    pub async fn seek_to_lyric_line(&self, line: i32) -> ClientResult<()> {
        // Release the lyrics borrow before seek handlers run.
        let timestamp = self.imp().lyrics.borrow().as_ref().and_then(|lyrics| {
            (lyrics.synced && line >= 0 && line < lyrics.lines.len() as i32)
                .then(|| lyrics.lines[line as usize].0 as f64)
        });
        if let Some(timestamp) = timestamp {
            self.send_seek(timestamp).await?;
        }
        Ok(())
    }

    pub fn queue(&self) -> &gio::ListStore {
        &self.imp().queue
    }

    pub fn lyrics(&self) -> &gtk::StringList {
        &self.imp().lyric_lines
    }

    async fn send_play(&self) -> ClientResult<()> {
        self.client()?.pause(false).await
    }

    async fn send_pause(&self) -> ClientResult<()> {
        self.client()?.pause(true).await
    }

    /// If state is stopped, there won't be a "current song".
    /// To start playing, instead of using the "pause" command to toggle,
    /// we need to explicitly tell MPD to start playing the first song in
    /// the queue.
    pub async fn toggle_playback(&self) -> ClientResult<()> {
        match self.imp().state.get() {
            PlaybackState::Stopped => {
                // Check if queue is not empty
                if self.queue().n_items() > 0 {
                    // Start playing first song in queue.
                    self.client()?.play_at(0, false).await
                } else {
                    eprintln!("Queue is empty; nothing to play");
                    Ok(())
                }
            }
            PlaybackState::Playing => self.send_pause().await,
            PlaybackState::Paused => self.send_play().await,
        }
    }

    pub async fn prev_song(&self) -> ClientResult<()> {
        if self.imp().pipewire_restart_between_songs.get()
            && self
                .imp()
                .fft_backend
                .borrow()
                .as_ref()
                .is_some_and(|backend| {
                    backend.name() == "pipewire" && backend.status() != FftStatus::ValidNotReading
                })
        {
            self.maybe_stop_fft_thread().await;
        }
        self.client()?.prev().await
    }

    pub async fn next_song(&self) -> ClientResult<()> {
        if self.imp().pipewire_restart_between_songs.get()
            && self
                .imp()
                .fft_backend
                .borrow()
                .as_ref()
                .is_some_and(|backend| {
                    backend.name() == "pipewire" && backend.status() != FftStatus::ValidNotReading
                })
        {
            self.maybe_stop_fft_thread().await;
        }
        self.client()?.next().await
    }

    pub async fn clear_queue(&self) -> ClientResult<()> {
        self.client()?.clear_queue().await?;
        // Just to be safe: when queue is already stopped no idle subsystem update will be sent
        // for us to update the queue.
        self.imp().queue.remove_all();
        Ok(())
    }

    pub async fn clear_queue_except_current(&self) -> ClientResult<()> {
        self.client()?.clear_queue_except_current().await?;
        self.update_queue().await
    }

    pub async fn pause(&self) -> ClientResult<()> {
        self.client()?.pause(true).await
    }

    pub async fn stop(&self) -> ClientResult<()> {
        self.client()?.stop().await
    }

    pub async fn send_set_volume(&self, val: i8) -> ClientResult<()> {
        let old_vol = self.imp().volume.replace(val);
        if old_vol != val {
            // Propagate to the other knob. Technically this alerts the source knob too
            // but since the value is the same it'll be silently ignored.
            self.emit_by_name::<()>("volume-changed", &[&val]);
            self.client()?.set_volume(val).await?;
            self.imp()
                .expected_volume_changes
                .set(self.imp().expected_volume_changes.get() + 1);
        }
        Ok(())
    }

    pub fn is_muted(&self) -> bool {
        self.imp().is_muted.get()
    }

    pub fn set_is_muted(&self, state: bool) {
        let old = self.imp().is_muted.replace(state);
        if old != state {
            self.notify("is-muted");
        }
    }

    /// Simulated mute: saves current volume, sets MPD volume to 0.
    /// On toggle back, restores the saved volume.
    pub async fn toggle_mute(&self) -> ClientResult<()> {
        if self.is_muted() {
            // Unmute: restore saved volume
            let saved = self.imp().saved_volume.get();
            self.send_set_volume(saved).await?;
            self.set_is_muted(false);
        } else {
            // Mute: save current volume, set to 0
            self.imp().saved_volume.set(self.imp().volume.get());
            self.send_set_volume(0).await?;
            self.set_is_muted(true);
        }
        Ok(())
    }

    pub async fn on_song_clicked(&self, song: Song) -> ClientResult<()> {
        if self.imp().pipewire_restart_between_songs.get()
            && self
                .imp()
                .fft_backend
                .borrow()
                .as_ref()
                .is_some_and(|backend| {
                    backend.name() == "pipewire" && backend.status() != FftStatus::ValidNotReading
                })
        {
            self.maybe_stop_fft_thread().await;
        }
        self.client()?.play_at(song.get_queue_id(), true).await
    }

    /// Remove given song from queue.
    pub async fn remove_pos(&self, pos: u32) -> ClientResult<()> {
        self.register_local_queue_changes(1);
        self.queue().remove(pos);
        self.client()?.delete_at_pos(pos).await?;
        Ok(())
    }

    pub async fn swap_dir(&self, pos: u32, direction: SwapDirection) -> ClientResult<()> {
        let len = self.imp().queue.n_items();
        if len < 2 || pos >= len {
            return Ok(());
        }
        self.register_local_queue_changes(1);
        let target = self.imp().queue.item(pos).and_downcast::<Song>().unwrap();
        let wrap_to = match direction {
            SwapDirection::Up if pos == 0 => Some(len - 1),
            SwapDirection::Down if pos == len - 1 => Some(0),
            _ => None,
        };
        if let Some(to) = wrap_to {
            self.imp().queue.remove(pos);
            self.imp().queue.insert(to, &target);
            return self
                .client()?
                .move_id(target.get_queue_id(), to as usize)
                .await;
        }
        match direction {
            SwapDirection::Up => {
                let upper = self
                    .imp()
                    .queue
                    .item(pos - 1)
                    .and_downcast::<Song>()
                    .unwrap();
                self.imp().queue.splice(
                    pos - 1,
                    2,
                    &[
                        target.clone().upcast::<glib::Object>(),
                        upper.upcast::<glib::Object>(),
                    ],
                );
                self.client()?.swap_pos(pos, pos - 1).await?;
            }
            SwapDirection::Down => {
                let lower = self
                    .imp()
                    .queue
                    .item(pos + 1)
                    .and_downcast::<Song>()
                    .unwrap();
                self.imp().queue.splice(
                    pos,
                    2,
                    &[
                        lower.upcast::<glib::Object>(),
                        target.clone().upcast::<glib::Object>(),
                    ],
                );
                self.client()?.swap_pos(pos, pos + 1).await?;
            }
        }
        Ok(())
    }

    pub async fn move_to(&self, song: &Song, to_pos: u32) -> ClientResult<()> {
        self.register_local_queue_changes(1);
        // Perform local update first
        // We need to remove the item from the liststore, then add it back in.
        // After removal, if the item precedes the target pos, the target pos would
        // be one behind the original one.
        let local_new_pos = if song.get_queue_pos() < to_pos {
            to_pos - 1
        } else {
            to_pos
        };
        self.imp().queue.remove(song.get_queue_pos());
        self.imp().queue.insert(local_new_pos, song);
        self.client()?
            .move_id(song.get_queue_id(), to_pos as usize)
            .await
    }

    pub async fn save_queue(&self, name: String, save_mode: SaveMode) -> ClientResult<()> {
        self.client()?.save_queue_as_playlist(name, save_mode).await
    }

    /// Periodically poll for player progress to update seekbar.
    /// Won't start a new loop if there is already one or when polling is blocked by a seekbar.
    pub fn maybe_start_polling(&self) {
        let this = self.clone();
        if self.imp().poller_handle.borrow().is_none() {
            let poller_handle = glib::spawn_future_local(async move {
                loop {
                    // Don't poll if not playing
                    if this.imp().state.get() == PlaybackState::Playing
                        && let Err(e) = this.update_status().await
                    {
                        dbg!(e);
                    }
                    glib::timeout_future(STATUS_POLL_INTERVAL).await;
                }
            });
            self.imp().poller_handle.replace(Some(poller_handle));
        }
    }

    /// Stop poller loop. Seekbar should call this when being interacted with.
    pub fn stop_polling(&self) {
        if let Some(handle) = self.imp().poller_handle.take() {
            handle.abort();
        }
    }

    pub fn export_lyrics(&self) -> Option<String> {
        self.imp()
            .lyrics
            .borrow()
            .as_ref()
            .map(|lyrics| lyrics.to_string())
    }

    pub fn import_lyrics(&self, text: &str) {
        if let Some(curr_song) = self.current_song()
            && let Ok(lyrics) = Lyrics::try_from_synced_lrclib_str(text)
                .or_else(|_| Lyrics::try_from_plain_lrclib_str(text))
        {
            sqlite::write_lyrics(curr_song.get_inner(), Some(&lyrics))
                .expect("Unable to import lyrics into SQLite DB");
            self.abort_lyrics_fetch();
            self.update_lyrics(Some(lyrics));
        }
    }

    pub fn import_lyrics_obj(&self, lyrics: Lyrics) {
        if let Some(curr_song) = self.current_song() {
            sqlite::write_lyrics(curr_song.get_inner(), Some(&lyrics))
                .expect("Unable to import lyrics into SQLite DB");
            self.abort_lyrics_fetch();
            self.update_lyrics(Some(lyrics));
        }
    }

    pub fn clear_lyrics(&self) {
        if let Some(curr_song) = self.current_song() {
            sqlite::write_lyrics(curr_song.get_inner(), None)
                .expect("Unable to clear lyrics from DB");
            self.abort_lyrics_fetch();
            self.update_lyrics(None);
        }
    }

    pub async fn rate_current_song(&self, score: Option<i8>) -> ClientResult<()> {
        let uri;
        {
            if let Some(song) = self.current_song() {
                // Set locally first
                song.set_rating(score);
                uri = song.get_uri().to_owned();
            } else {
                return Ok(());
            }
            // End borrow
        }

        if let Some(score) = score {
            self.client()?
                .set_sticker(
                    "song",
                    uri,
                    Stickers::RATING.into(),
                    score.to_string().into(),
                    StickerSetMode::Set,
                )
                .await?;
        } else {
            self.client()?
                .delete_sticker("song", uri, Stickers::RATING.into())
                .await?;
        }
        self.notify("rating");

        Ok(())
    }
}

impl LocalRootInterface for Player {
    async fn raise(&self) -> fdo::Result<()> {
        self.imp().app.get().unwrap().raise_window();
        Ok(())
    }

    async fn quit(&self) -> fdo::Result<()> {
        self.imp().app.get().unwrap().quit();
        Ok(())
    }

    async fn can_quit(&self) -> fdo::Result<bool> {
        Ok(true)
    }

    async fn fullscreen(&self) -> fdo::Result<bool> {
        Ok(self.imp().app.get().unwrap().is_fullscreen())
    }

    async fn set_fullscreen(&self, fullscreen: bool) -> zbus::Result<()> {
        // Very funny, why is this returning a zbus result instead of fdo?
        self.imp().app.get().unwrap().set_fullscreen(fullscreen);
        Ok(())
    }

    async fn can_set_fullscreen(&self) -> fdo::Result<bool> {
        Ok(true)
    }

    async fn can_raise(&self) -> fdo::Result<bool> {
        Ok(true)
    }

    async fn has_track_list(&self) -> fdo::Result<bool> {
        // TODO
        Ok(false)
    }

    async fn identity(&self) -> fdo::Result<String> {
        Ok(APPLICATION_ID.to_string())
    }

    async fn desktop_entry(&self) -> fdo::Result<String> {
        Ok(APPLICATION_ID.to_string())
    }

    async fn supported_uri_schemes(&self) -> fdo::Result<Vec<String>> {
        Ok(vec![])
    }

    async fn supported_mime_types(&self) -> fdo::Result<Vec<String>> {
        Ok(vec![])
    }
}

impl LocalPlayerInterface for Player {
    async fn next(&self) -> fdo::Result<()> {
        self.next_song()
            .await
            .map_err(|_| fdo::Error::Failed("internal".to_string()))
    }

    async fn previous(&self) -> fdo::Result<()> {
        self.prev_song()
            .await
            .map_err(|_| fdo::Error::Failed("internal".to_string()))
    }

    async fn play(&self) -> fdo::Result<()> {
        self.toggle_playback()
            .await
            .map_err(|_| fdo::Error::Failed("internal".to_string()))
    }

    async fn pause(&self) -> fdo::Result<()> {
        self.send_pause()
            .await
            .map_err(|_| fdo::Error::Failed("internal".to_string()))
    }

    async fn play_pause(&self) -> fdo::Result<()> {
        self.toggle_playback()
            .await
            .map_err(|_| fdo::Error::Failed("internal".to_string()))
    }

    async fn stop(&self) -> fdo::Result<()> {
        self.client()
            .map_err(|_| fdo::Error::ZBus(zbus::Error::InterfaceNotFound))?
            .stop()
            .await
            .map_err(|_| fdo::Error::Failed("internal".to_string()))
    }

    async fn seek(&self, offset: Time) -> fdo::Result<()> {
        let curr_pos = self.imp().position.get();
        let new_pos = curr_pos + (offset.as_millis() as f64 / 1000.0);
        self.send_seek(new_pos)
            .await
            .map_err(|_| fdo::Error::Failed("internal".to_string()))
    }

    /// Use MPD's queue ID to construct track_id in this format:
    /// io/github/htkhiem/Euphonica/<queue_id>
    async fn set_position(&self, track_id: TrackId, position: Time) -> fdo::Result<()> {
        let should_seek;
        {
            should_seek = self.current_song().is_some_and(|s| {
                track_id.as_str().split("/").last().unwrap() == s.get_queue_id().to_string()
            });
            // End borrow
        }
        if should_seek {
            self.send_seek(position.as_millis() as f64 / 1000.0)
                .await
                .map_err(|_| fdo::Error::Failed("internal".to_string()))
        } else {
            Err(fdo::Error::Failed(
                "Song has already changed or player is in the Stopped state".to_owned(),
            ))
        }
    }

    async fn open_uri(&self, _uri: String) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported(
            "Euphonica currently does not support playing local files via MPD".to_owned(),
        ))
    }

    async fn playback_status(&self) -> fdo::Result<MprisPlaybackStatus> {
        Ok(self.imp().state.get().into())
    }

    async fn loop_status(&self) -> fdo::Result<LoopStatus> {
        Ok(self.imp().flow.get().into())
    }

    async fn set_loop_status(&self, loop_status: LoopStatus) -> zbus::Result<()> {
        let flow: PlaybackFlow = loop_status.into();
        self.client()
            .map_err(|_| zbus::Error::InterfaceNotFound)?
            .set_playback_flow(flow)
            .await
            .map_err(|_| zbus::Error::InvalidReply)
    }

    async fn rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(PlaybackRate::from(1.0))
    }

    async fn set_rate(&self, _rate: PlaybackRate) -> zbus::Result<()> {
        Err(zbus::Error::from(fdo::Error::NotSupported(
            "Euphonica currently does not support changing playback rate".to_owned(),
        )))
    }

    async fn shuffle(&self) -> fdo::Result<bool> {
        Ok(self.imp().random.get())
    }

    async fn set_shuffle(&self, shuffle: bool) -> zbus::Result<()> {
        self.set_random(shuffle)
            .await
            .map_err(|_| zbus::Error::InvalidReply)
    }

    async fn metadata(&self) -> fdo::Result<MprisMetadata> {
        if let Some(song) = self.current_song() {
            Ok(song.get_mpris_metadata())
        } else {
            Ok(MprisMetadata::builder().trackid(TrackId::NO_TRACK).build())
        }
    }

    async fn volume(&self) -> fdo::Result<Volume> {
        Ok(self.imp().volume.get() as f64 / 100.0)
    }

    async fn set_volume(&self, volume: Volume) -> zbus::Result<()> {
        self.send_set_volume((volume * 100.0).round() as i8)
            .await
            .map_err(|_| zbus::Error::InvalidReply)
    }

    async fn position(&self) -> fdo::Result<Time> {
        Ok(Time::from_millis(
            (self.imp().position.get() * 1000.0).round() as i64,
        ))
    }

    async fn minimum_rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(PlaybackRate::from(1.0))
    }

    async fn maximum_rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(PlaybackRate::from(1.0))
    }

    async fn can_go_next(&self) -> fdo::Result<bool> {
        Ok(self.imp().mpris_enabled.get())
    }

    async fn can_go_previous(&self) -> fdo::Result<bool> {
        Ok(self.imp().mpris_enabled.get())
    }

    async fn can_play(&self) -> fdo::Result<bool> {
        Ok(self.imp().mpris_enabled.get())
    }

    async fn can_pause(&self) -> fdo::Result<bool> {
        Ok(self.imp().mpris_enabled.get())
    }

    async fn can_seek(&self) -> fdo::Result<bool> {
        Ok(self.imp().mpris_enabled.get())
    }

    async fn can_control(&self) -> fdo::Result<bool> {
        Ok(self.imp().mpris_enabled.get())
    }
}
