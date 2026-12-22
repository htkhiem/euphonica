use async_channel::{Receiver, Sender};
use gtk::gio::prelude::SettingsExt;
use mpd::{
    Channel, Client, EditAction, GroupedValues, Id, Idle, Output, Query, ReplayGain, SaveMode,
    Status, Subsystem, Term, Version,
    error::{
        Error as MpdError, ErrorCode as MpdErrorCode, ProtoError, Result as MpdResult, ServerError,
    },
    search::Window,
    song::{PosIdChange, Song as SongInfo},
};
use oneshot::Sender as OneShotSender;
use rand::seq::SliceRandom;
use resolve_path::PathResolveExt;
use rustc_hash::FxHashSet;
#[cfg(target_os = "linux")]
use std::os::{linux::net::SocketAddrExt, unix::net::SocketAddr};
use std::{
    borrow::Cow, cmp::Ordering as StdOrdering, fs::File, io::Read, net::TcpStream, ops::Range,
    os::unix::net::UnixStream, result, sync::Arc, thread, time::Duration,
};

use std::time::Instant;

use crate::{
    cache::sqlite,
    client::stream::StreamWrapper,
    common::{
        DynamicPlaylist, Stickers,
        dynamic_playlist::{Ordering, QueryLhs, Rule, StickerObjectType, StickerOperation},
        inode::INodeInfo,
    },
    player::PlaybackFlow,
    server::{ManagedMpdError, config::MpdConfig},
    utils::{self, get_standalone_config_path, strip_filename_linux},
};

use super::StickerSetMode;
use super::{BATCH_SIZE, FETCH_LIMIT, get_past_unix_timestamp, password};

/// Read timeout for the idle client's connection.
///
/// The idle thread spends most of its time blocked in wait(),
/// i.e. in a blocking read on the socket. Without a read timeout, a zombie
/// connection would block forever, stopping the idle notifications that
/// drive the player UI (issue #410).
const IDLE_TIMEOUT: Duration = Duration::from_secs(4);

fn cmp_options_nulls_last<T: Ord>(a: Option<&T>, b: Option<&T>) -> StdOrdering {
    match (a, b) {
        (Some(val_a), Some(val_b)) => val_a.cmp(val_b),
        (Some(_), None) => StdOrdering::Less,
        (None, Some(_)) => StdOrdering::Greater,
        (None, None) => StdOrdering::Equal,
    }
}

fn cmp_vecs_nulls_last<T: Ord>(a: &Vec<T>, b: &Vec<T>, reverse: bool) -> StdOrdering {
    let a_empty = a.is_empty();
    let b_empty = b.is_empty();
    if a_empty && !b_empty {
        return StdOrdering::Greater;
    } else if b_empty && !a_empty {
        return StdOrdering::Less;
    }
    if reverse { b.cmp(a) } else { a.cmp(b) }
}

// Reverse comparison, but still putting nulls last
fn reverse_cmp_options_nulls_last<T: Ord>(a: Option<&T>, b: Option<&T>) -> StdOrdering {
    match (a, b) {
        (Some(val_a), Some(val_b)) => val_a.cmp(val_b).reverse(),
        (Some(_), None) => StdOrdering::Less,
        (None, Some(_)) => StdOrdering::Greater,
        (None, None) => StdOrdering::Equal,
    }
}

/// Build and return a dynamic comparator closure.
///
/// This is highly efficient because the logic for choosing which fields to compare
/// is determined *once* when this function is called.
pub fn build_comparator(
    orderings: &[Ordering],
) -> Box<dyn Fn(&(SongInfo, Stickers), &(SongInfo, Stickers)) -> StdOrdering> {
    let orderings = orderings.to_vec();
    Box::new(
        move |a: &(SongInfo, Stickers), b: &(SongInfo, Stickers)| -> StdOrdering {
            let song_a = &a.0;
            let stickers_a = &a.1;
            let song_b = &b.0;
            let stickers_b = &b.1;
            for ordering in &orderings {
                // Determine the ordering for the current rule's field.
                // Nulls are always sorted last as it wouldn't really make sense otherwise in
                // the dynamic playlist/all songs view cases.
                let date_a = song_a.date.as_deref().or(song_a.original_date.as_deref());
                let date_b = song_b.date.as_deref().or(song_b.original_date.as_deref());
                let res = match *ordering {
                    Ordering::AscAlbumTitle => {
                        cmp_options_nulls_last(song_a.album.as_ref(), song_b.album.as_ref())
                    }
                    Ordering::DescAlbumTitle => {
                        reverse_cmp_options_nulls_last(song_a.album.as_ref(), song_b.album.as_ref())
                    }
                    Ordering::Track => {
                        let track_a = song_a.track.unwrap_or(u32::MAX);
                        let track_b = song_b.track.unwrap_or(u32::MAX);
                        track_a.cmp(&track_b)
                    }
                    Ordering::AscReleaseDate => {
                        cmp_options_nulls_last(date_a.as_ref(), date_b.as_ref())
                    }
                    Ordering::DescReleaseDate => {
                        reverse_cmp_options_nulls_last(date_a.as_ref(), date_b.as_ref())
                    }
                    Ordering::AscArtistTag => {
                        cmp_vecs_nulls_last(&song_a.artists, &song_b.artists, false)
                    }
                    Ordering::DescArtistTag => {
                        cmp_vecs_nulls_last(&song_a.artists, &song_b.artists, true)
                    }
                    Ordering::AscRating => cmp_options_nulls_last(
                        stickers_a.rating.as_ref(),
                        stickers_b.rating.as_ref(),
                    ),
                    Ordering::DescRating => reverse_cmp_options_nulls_last(
                        stickers_a.rating.as_ref(),
                        stickers_b.rating.as_ref(),
                    ),
                    Ordering::AscLastModified => {
                        cmp_options_nulls_last(song_a.last_mod.as_ref(), song_b.last_mod.as_ref())
                    }
                    Ordering::DescLastModified => reverse_cmp_options_nulls_last(
                        song_a.last_mod.as_ref(),
                        song_b.last_mod.as_ref(),
                    ),
                    Ordering::AscPlayCount => cmp_options_nulls_last(
                        stickers_a.play_count.as_ref(),
                        stickers_b.play_count.as_ref(),
                    ),
                    Ordering::DescPlayCount => reverse_cmp_options_nulls_last(
                        stickers_a.play_count.as_ref(),
                        stickers_b.play_count.as_ref(),
                    ),
                    Ordering::AscSkipCount => cmp_options_nulls_last(
                        stickers_a.skip_count.as_ref(),
                        stickers_b.skip_count.as_ref(),
                    ),
                    Ordering::DescSkipCount => reverse_cmp_options_nulls_last(
                        stickers_a.skip_count.as_ref(),
                        stickers_b.skip_count.as_ref(),
                    ),
                    Ordering::Random => unreachable!(),
                };

                if res != StdOrdering::Equal {
                    return res;
                }
                // If equal, fall through to next rule
            }

            // If all rules resulted in equality, the items are considered equal.
            std::cmp::Ordering::Equal
        },
    )
}

#[derive(Debug)]
pub enum Error {
    NoExist,
    Server(ManagedMpdError),
    Mpd(MpdError),
    Image(image::error::ImageError),
    Internal,
    Socket,
    CredentialStore,
    Tcp,
    NotConnected,
    InsufficientStickersSupportLevel, // any better name for this? not a native speaker
    PlaylistNotEnabled,
    Parse,
}

pub type Result<T> = result::Result<T, Error>;

pub type Responder<T> = OneShotSender<Result<T>>;

/// The successor to BackgroundTask.
pub enum Task {
    /// Connects to MPD. Credentials will be read from settings.
    Connect(Responder<Version>),
    /// Disconnects from MPD
    Disconnect(
        /// If true, will also terminate run.
        bool,
        Responder<()>,
    ),
    Ping(Responder<()>),
    Stats(Responder<mpd::Stats>),
    /// Send a message to the inter-client channel
    SendMessage(
        /// Content
        String,
        Responder<()>,
    ),
    GetVolume(Responder<i8>),
    SetVolume(i8, Responder<()>),
    GetOutputs(Responder<Vec<Output>>),
    SetOutput(
        /// Output ID
        u32,
        /// On or off?
        bool,
        Responder<()>,
    ),
    GetSticker(
        /// Type
        &'static str,
        /// URI
        String,
        /// Name
        Cow<'static, str>,
        Responder<String>,
    ),
    GetCommonStickers(
        /// Type
        &'static str,
        /// URI
        String,
        Responder<Stickers>,
    ),
    GetStickers(
        /// Type
        &'static str,
        /// URI
        String,
        /// Sticker names to fetch (empty = fetch all)
        Vec<Cow<'static, str>>,
        Responder<Vec<(String, String)>>,
    ),
    SetSticker(
        /// Type
        &'static str,
        /// URI
        String,
        /// Name
        Cow<'static, str>,
        /// Value
        Cow<'static, str>,
        /// Set mode (overwrite, increment, decrement)
        StickerSetMode,
        Responder<()>,
    ),
    SetStickers(
        /// Type
        &'static str,
        /// URI
        String,
        /// (name, value) pairs to set atomically
        Vec<(Cow<'static, str>, Cow<'static, str>)>,
        Responder<()>,
    ),
    DeleteSticker(
        /// Type
        &'static str,
        /// URI
        String,
        /// Name
        Cow<'static, str>,
        Responder<()>,
    ),
    DeleteStickers(
        /// Type
        &'static str,
        /// URI
        String,
        /// Sticker names to delete
        Vec<Cow<'static, str>>,
        Responder<()>,
    ),
    FindSticker(
        /// Type (e.g. "album")
        &'static str,
        /// URI (empty string = all URIs)
        String,
        /// Sticker name (e.g. "rating")
        Cow<'static, str>,
        Window,
        Responder<Vec<(String, String)>>,
    ),
    GetPlaylists(Responder<Vec<INodeInfo>>),
    LoadPlaylist(String, Responder<()>),
    SaveQueueAsPlaylist(
        /// Name to save as
        String,
        /// Save mode
        SaveMode,
        Responder<()>,
    ),
    RenamePlaylist(
        /// Old name
        String,
        /// New name
        String,
        Responder<()>,
    ),
    EditPlaylist(Vec<EditAction<'static>>, Responder<()>),
    DeletePlaylist(String, Responder<()>),
    /// Get status object from MPD. Won't automatically update queue.
    GetStatus(Responder<Status>),
    /// Get the current song at the given queue ID, if any.
    GetSongAtQueueId(Id, Responder<Option<SongInfo>>),
    SetPlaybackFlow(PlaybackFlow, Responder<()>),
    SetCrossfade(i64, Responder<()>),
    SetReplayGain(ReplayGain, Responder<()>),
    SetMixRampDb(f32, Responder<()>),
    SetMixRampDelay(f64, Responder<()>),
    SetRandom(bool, Responder<()>),
    SetConsume(bool, Responder<()>),
    Pause(bool, Responder<()>),
    Stop(Responder<()>),
    Prev(Responder<()>),
    Next(Responder<()>),
    PlayAtId(Id, Responder<()>),
    PlayAtPos(u32, Responder<()>),
    // SwapId(Id, Id, Responder<()>),
    SwapPos(u32, u32, Responder<()>),
    MoveId(
        // Id of the song being moved
        u32,
        // Desired position in queue after move
        usize,
        Responder<()>,
    ),
    // DeleteAtId(Id, Responder<()>),
    DeleteAtPos(u32, Responder<()>),
    ClearQueue(Responder<()>),
    ClearQueueExceptCurrent(Responder<()>),
    Seek(f64, Responder<()>),
    GetQueue(Window, Responder<Vec<SongInfo>>),
    GetQueueChanges(
        /// From version
        u32,
        Window,
        Responder<Vec<PosIdChange>>,
    ),
    UpdateDb(Responder<u32>),
    /// Count the number of songs in the database. This allows live progress
    /// reports during DB updates.
    GetSongCount(Responder<u32>),
    /// Get a song's embedded cover.
    /// Will try to download from MPD if one isn't already available locally.
    GetEmbeddedCover(
        /// Song
        Arc<SongInfo>,
        /// Nested Option to handle 3 outcomes:
        /// - Some(Some(Vec)): newly downloaded data
        /// - Sone(None): already in DB, skipped
        /// - None: unavailable from MPD
        Responder<Option<Option<Vec<u8>>>>,
    ),
    /// Get a song's folder cover (cover.jpg/png/webp in the same folder).
    /// Will try to download from MPD if one isn't already available locally.
    GetFolderCover(
        /// Song
        Arc<SongInfo>,
        /// Nested Option to handle 3 outcomes:
        /// - Some(Some(Vec)): newly downloaded data
        /// - Sone(None): already in DB, skipped
        /// - None: unavailable from MPD
        Responder<Option<Option<Vec<u8>>>>,
    ),
    /// Query distinct values of a tag, optionally grouped by another
    List(
        Term<'static>,
        Query<'static>,
        Option<&'static str>,
        Responder<GroupedValues>,
    ),
    Find(
        Query<'static>,
        Window,
        /// Optional list of tagtypes to limit to.
        Option<Vec<&'static str>>,
        Responder<Vec<SongInfo>>,
    ),
    /// Like Find, but returns the raw rust-mpd Song structs without parsing them
    /// into SongInfos, allowing callers to access every tag/metadata field MPD returns.
    FindRaw(Query<'static>, Window, Responder<Vec<mpd::song::Song>>),
    /// Batched version of Find.
    FindMultiple(
        Vec<(Query<'static>, Window)>,
        /// Optional list of tagtypes to limit to.
        Option<Vec<&'static str>>,
        Responder<Vec<SongInfo>>,
    ),
    LsInfo(String, Responder<Vec<INodeInfo>>),
    GetPlaylist(
        /// Playlist name
        String,
        /// Fetch window. Do NOT use when connected to clients older than v0.24.
        Option<std::ops::Range<u32>>,
        Responder<Vec<SongInfo>>,
    ),
    /// Append song at URI to queue.
    Add(String, Responder<Id>),
    /// Append multiple URIs to the queue.
    /// This utilises commandlists for better efficiency.
    AddMultiple(Vec<String>, Responder<Vec<Id>>),
    /// Append multiple URIs to the queue.
    /// This utilises commandlists for better efficiency.
    /// It also takes Arcs of SongInfos to avoid cloning strings.
    AddMultipleArc(Vec<Arc<SongInfo>>, Responder<Vec<Id>>),
    /// Insert song at URI into queue at given position.
    Insert(String, usize, Responder<usize>),
    /// Insert multiple URIs into given position on queue.
    /// This utilises commandlists for better efficiency.
    InsertMultiple(Vec<String>, usize, Responder<Vec<usize>>),
    /// Insert multiple URIs into given position on queue.
    /// This utilises commandlists for better efficiency.
    /// It also takes Arcs of SongInfos to avoid cloning strings.
    InsertMultipleArc(Vec<Arc<SongInfo>>, usize, Responder<Vec<usize>>),
    FindAdd(Query<'static>, Responder<()>),
    // ClearTagTypes(Responder<()>),
    // EnableTagTypes(
    //     /// If none, will enable all tag types
    //     Option<Vec<&'static str>>,
    //     Responder<()>,
    // ),
    ResolveDynamicPlaylist(
        /// The DP itself
        DynamicPlaylist,
        /// Cache to SQLite?
        bool,
        Responder<Vec<SongInfo>>,
    ),
    /// Get distinct genres from MPD and split them using configured delimiters/exceptions.
    /// Returns the list of split genre strings.
    ListGenres(Responder<Vec<String>>),
}

/// Asynchronous wrapper around an rust-mpd client instance.
/// This is meant to be run on a background thread. Internally
/// we remain synchronous, using a task queue to process UI
/// requests sequentially. We respond to the main thread via
/// oneshot channels to appear synchronous.
///
/// If constructed as an idle client, we will go into
/// idle mode after exhausting both queues. In this mode we will
/// listen to server-side changes, but will be unable to respond
/// to incoming tasks. To break out of idle mode, the wrapper must
/// send a WAKE message via the MPD channel given at connect time.
///
/// The design is very similar to asyncified, but implementing
/// this manually allows for custom behaviour such as going into
/// idle listener mode after clearing the task queue.
pub struct Connection {
    receiver: Receiver<Task>,
    // high_receiver: Receiver<Task<'a>>,
    client: Option<Client<StreamWrapper>>,
    /// MPD inter-client channel for communication between Euphonica connections
    wake_channel: Channel,
    /// Number of re-connections after a failed action. Setting this to 0 also
    /// disables the proactive reconnection path.
    max_retries: u32,
    retries_left: u32,
    /// Flag to indicate whether we're expected to be connected. This controls
    /// reconnection behaviour. For example, after a Disconnect, failing actions
    /// won't trigger reconnections.
    should_connect: bool,
}

impl Connection {
    pub fn new(receiver: Receiver<Task>, wake_channel: Channel, max_retries: u32) -> Self {
        Self {
            receiver,
            client: None,
            wake_channel,
            max_retries,
            retries_left: max_retries,
            should_connect: false,
        }
    }

    pub fn connect(&mut self, idle_sender: Option<Sender<Subsystem>>) -> Result<Version> {
        let settings = utils::settings_manager().child("client");
        let mut client = if settings.boolean("mpd-use-own-server") {
            // Currently hardcoded to use a Unix socket in Standalone Mode without any password.
            let config_path = get_standalone_config_path();
            let mut file = File::open(&config_path)
                .map_err(|_| Error::Server(ManagedMpdError::NotConfigured))?;
            let mut txt = String::new();
            file.read_to_string(&mut txt)
                .map_err(|_| Error::Server(ManagedMpdError::Config))?;
            let cfg = MpdConfig::try_from(txt.as_str())
                .map_err(|_| Error::Server(ManagedMpdError::Config))?;
            let path = cfg
                .bind_to_address
                .ok_or(Error::Server(ManagedMpdError::Config))?;
            let client = None;
            client.unwrap_or_else(|| {
                if let Ok(resolved) = path.try_resolve() {
                    UnixStream::connect(resolved)
                        .map_err(|_| Error::Socket)
                        .and_then(|s| {
                            mpd::Client::new(StreamWrapper::new_unix(s)).map_err(Error::Mpd)
                        })
                } else {
                    UnixStream::connect(path)
                        .map_err(|_| Error::Socket)
                        .and_then(|s| {
                            mpd::Client::new(StreamWrapper::new_unix(s)).map_err(Error::Mpd)
                        })
                }
            })?
        } else if settings.boolean("mpd-use-unix-socket") {
            let path = settings.string("mpd-unix-socket");
            let path = path.as_str();
            eprintln!("Connecting to local socket {}", &path);
            let mut client = None;
            #[cfg(target_os = "linux")]
            {
                if path.starts_with("@") {
                    client = Some(
                        path.get(1..)
                            .ok_or(Error::NoExist)
                            .and_then(|n| {
                                SocketAddr::from_abstract_name(n).map_err(|_| Error::NoExist)
                            })
                            .and_then(|a| UnixStream::connect_addr(&a).map_err(|_| Error::Socket))
                            .map(|s| StreamWrapper::new_unix(s))
                            .and_then(|s| mpd::Client::new(s).map_err(Error::Mpd)),
                    )
                }
            }
            client.unwrap_or_else(|| {
                if let Ok(resolved) = path.try_resolve() {
                    UnixStream::connect(resolved)
                        .map_err(|_| Error::Socket)
                        .and_then(|s| {
                            mpd::Client::new(StreamWrapper::new_unix(s)).map_err(Error::Mpd)
                        })
                } else {
                    UnixStream::connect(path)
                        .map_err(|_| Error::Socket)
                        .and_then(|s| {
                            mpd::Client::new(StreamWrapper::new_unix(s)).map_err(Error::Mpd)
                        })
                }
            })?
        } else {
            let addr = format!(
                "{}:{}",
                settings.string("mpd-host"),
                settings.uint("mpd-port")
            );
            eprintln!("Connecting to TCP socket {}", &addr);
            let stream = TcpStream::connect(addr).map_err(|_| Error::Tcp)?;
            if idle_sender.is_some() {
                // Idle client only: bound the blocking idle read so we won't get
                // stuck on a zombie connection.
                // Not used on Unix sockets cuz I don't think we could ever have a zombie
                // Unix socket.
                stream
                    .set_read_timeout(Some(IDLE_TIMEOUT))
                    .map_err(|_| Error::Tcp)?;
            }
            mpd::Client::new(StreamWrapper::new_tcp(stream)).map_err(Error::Mpd)?
        };

        // Doubles as a litmus test to see if we are authenticated.
        if let Err(e) = client.subscribe(&self.wake_channel).map_err(Error::Mpd) {
            let needs_password = matches!(
                &e,
                Error::Mpd(MpdError::Server(ServerError {
                    code: MpdErrorCode::Password | MpdErrorCode::Permission,
                    ..
                }))
            );
            if !needs_password {
                return Err(dbg!(e));
            }

            match password::get_mpd_password() {
                Ok(Some(password)) => {
                    if let Err(e) = client.login(&password).map_err(Error::Mpd) {
                        return Err(dbg!(e));
                    }
                    if let Err(e) = client.subscribe(&self.wake_channel).map_err(Error::Mpd) {
                        return Err(dbg!(e));
                    }
                    // eprintln!("Successfully authenticated");
                }
                Ok(None) => {
                    // Disable retry
                    self.retries_left = 0;
                    return Err(dbg!(e));
                }
                Err(_e) => {
                    return Err(Error::CredentialStore);
                }
            }
        }
        // eprintln!("Subscribed to wake channel");

        let version = client.version;
        self.client.replace(client);

        self.should_connect = true;
        // If we're the idle client, sync UI once on every connect.
        if let Some(sender) = idle_sender {
            let _ = sender.send_blocking(Subsystem::Player);
            let _ = sender.send_blocking(Subsystem::Queue);
        }
        Ok(version)
    }

    pub fn disconnect(&mut self) -> Result<()> {
        self.should_connect = false;
        if let Some(mut client) = self.client.take() {
            client.close().map_err(Error::Mpd)?;
        }
        Ok(())
    }

    /// Auto-retry wrapper around the bare client object.
    /// There are two reconnection mechanism: after a failed action (here)
    /// and at the start of every loop iteration in Self::run().
    /// Only ever called by a non-idle Connection.
    #[inline]
    fn client_then<F, T>(&mut self, then: F) -> Result<T>
    where
        F: Fn(&mut Client<StreamWrapper>) -> MpdResult<T>,
    {
        let final_res: Result<T>;
        let mut retries_left = self.max_retries;
        loop {
            match self
                .client
                .as_mut()
                .map_or(Err(Error::NotConnected), |client| {
                    then(client).map_err(Error::Mpd)
                }) {
                Ok(res) => {
                    final_res = Ok(res);
                    break;
                }
                Err(e) => match e {
                    Error::Mpd(MpdError::Io(_)) | Error::NotConnected => {
                        println!("Connection error while performing an action. Reconnecting...");
                        dbg!(&e);
                        let _ = self.disconnect();
                        if retries_left > 0 {
                            retries_left -= 1;
                            if let Err(e) = self.connect(None) {
                                eprintln!("Reconnect attempt failed: {e:?}");
                            }
                        } else {
                            final_res = Err(e);
                            break;
                        }
                    }
                    _ => {
                        final_res = Err(e);
                        break;
                    }
                },
            }
        }
        final_res
    }

    #[inline]
    fn respond_with_client<F, T>(&mut self, then: F, resp: Responder<T>)
    where
        F: Fn(&mut Client<StreamWrapper>) -> MpdResult<T>,
    {
        let _ = resp.send(self.client_then(then));
    }

    /// Downloads an image or returns an already existing image for a given uri
    /// Will resp with 2 image names (not full paths): (high res, thumb).
    /// Note to self: no prefix handling here because all images downloaded from MPD are album arts.
    /// Nested Option to handle 3 outcomes:
    /// - Some(Some(Vec)): newly downloaded data
    /// - Sone(None): already in DB, skipped
    /// - None: unavailable from MPD
    fn maybe_download_image<F>(
        &mut self,
        // Must be a full URI (not the truncated folder_uri) to avoid problems with remote connections
        example_uri: &String,
        download_func: F,
        resp: Responder<Option<Option<Vec<u8>>>>,
    ) where
        F: Fn(&mut Client<StreamWrapper>, &String) -> MpdResult<Vec<u8>>,
    {
        if sqlite::has_image_by_key(example_uri.as_str(), None).expect("sqlite error")
            || sqlite::has_image_by_key(strip_filename_linux(example_uri.as_str()), None)
                .expect("sqlite error")
        {
            let _ = resp.send(Ok(Some(None)));
            return;
        } else {
            // Not available locally => try to download
            self.respond_with_client(
                |c| {
                    match download_func(c, example_uri) {
                        Ok(bytes) => Ok(Some(Some(bytes))),
                        Err(MpdError::Proto(ProtoError::NotPair)) => {
                            // Empty output. Treat as not available.
                            Ok(None)
                        }
                        Err(MpdError::Server(ServerError {
                            code: MpdErrorCode::NoExist,
                            pos: _,
                            command: _,
                            detail: _,
                        })) => Ok(None),
                        Err(e) => Err(e),
                    }
                },
                resp,
            );
        }
    }

    fn get_uris_by_sticker(
        &mut self,
        obj: StickerObjectType,
        sticker: Cow<'static, str>,
        op: StickerOperation,
        rhs: Cow<'static, str>,
        only_in: Option<String>,
    ) -> Result<Vec<String>> {
        let mut curr_len: usize = 0;
        let mut more: bool = true;
        let only_in = only_in.unwrap_or(String::from(""));
        let mut res: Vec<String> = Vec::new();
        while more && (curr_len) < FETCH_LIMIT {
            let mut names = self.client_then(|c| {
                c.find_sticker_op(
                    obj.to_str(),
                    &only_in,
                    &sticker,
                    op.to_mpd_syntax(),
                    &rhs,
                    Window::from((curr_len as u32, (curr_len + BATCH_SIZE) as u32)),
                )
            })?;
            if !names.is_empty() {
                // If not searching directly by song (for example by album rating), further resolve to URI.
                match obj {
                    StickerObjectType::Song => {
                        // In this case the names are the URIs themselves
                        res.append(&mut names);
                        curr_len += BATCH_SIZE;
                    }
                    StickerObjectType::Playlist => {
                        // Fetch playlist contents. Don't create GObjects yet.
                        for playlist_name in names.into_iter() {
                            res.append(&mut self.client_then(|c| {
                                // Basically the same as get_playlist_song_infos but does not translate
                                // to SongInfo. Instead we pluck the URI straight from the raw mpd::Song
                                // object. Should be faster.
                                if c.version.1 < 24 {
                                    Ok(c.playlist(&playlist_name, None::<Range<u32>>)?
                                        .into_iter()
                                        .map(|s| s.file)
                                        .collect::<Vec<String>>())
                                } else {
                                    // For MPD 0.24+, use the new paged loading
                                    let mut curr_len: u32 = 0;
                                    let mut more: bool = true;
                                    let mut inner_res: Vec<String> = Vec::new();
                                    while more && (curr_len as usize) < FETCH_LIMIT {
                                        let songs = c.playlist(
                                            &playlist_name,
                                            Some(curr_len..(curr_len + BATCH_SIZE as u32)),
                                        )?;
                                        more = songs.len() >= BATCH_SIZE;
                                        if !songs.is_empty() {
                                            curr_len += songs.len() as u32;
                                            inner_res.append(
                                                &mut songs.into_iter().map(|s| s.file).collect(),
                                            );
                                        }
                                    }
                                    Ok(inner_res)
                                }
                            })?);
                        }
                    }
                    tag_type => {
                        let tag_type_str = tag_type.to_str();
                        // Fetch all songs for each tag
                        for tag_value in names.into_iter() {
                            let mut query = Query::new();
                            query.and(Term::Tag(Cow::Borrowed(tag_type_str)), tag_value);
                            let mut curr_len: usize = 0;
                            let mut more: bool = true;
                            while more && (curr_len) < FETCH_LIMIT {
                                let songs = self.client_then(|c| {
                                    c.find(
                                        &query,
                                        Window::from((
                                            curr_len as u32,
                                            (curr_len + BATCH_SIZE) as u32,
                                        )),
                                    )
                                })?;
                                if !songs.is_empty() {
                                    res.append(&mut songs.into_iter().map(|s| s.file).collect());
                                    curr_len += BATCH_SIZE;
                                } else {
                                    more = false;
                                }
                            }
                        }
                    }
                }
                curr_len += BATCH_SIZE;
            } else {
                more = false;
            }
        }
        Ok(res)
    }

    fn resolve_dynamic_playlist_rules(
        &mut self,
        dp: DynamicPlaylist,
        cache: bool,
    ) -> Result<Vec<SongInfo>> {
        // Resolve filter rules
        // First, separate the search query-based conditions from the sticker ones.
        self.client_then(|c| c.tagtypes_clear())?;
        let mut query_clauses: Vec<(QueryLhs, String)> = Vec::new();
        let mut sticker_clauses: Vec<(StickerObjectType, String, StickerOperation, String)> =
            Vec::new();
        for rule in dp.rules.into_iter() {
            match rule {
                Rule::Sticker(obj, key, op, rhs) => {
                    sticker_clauses.push((obj, key, op, rhs));
                }
                Rule::Query(lhs, rhs) => {
                    query_clauses.push((lhs, rhs));
                }
                Rule::LastModified(secs) => {
                    // Special case: query current system datetime
                    query_clauses
                        .push((QueryLhs::LastMod, get_past_unix_timestamp(secs).to_string()));
                }
            }
        }
        let mut uris: FxHashSet<String> = FxHashSet::default();
        let mut mpd_query = Query::new();
        if !query_clauses.is_empty() {
            for (lhs, rhs) in query_clauses.into_iter() {
                lhs.add_to_query(&mut mpd_query, rhs);
            }
        } else {
            // Dummy term that basically matches everything.
            mpd_query.and(Term::Base, "".to_string());
        }

        // Avoid creating GObjects right now as they can still be filtered out
        let mut curr_len: usize = 0;
        let mut more: bool = true;
        while more && (curr_len) < FETCH_LIMIT {
            let songs = self.client_then(|c| {
                c.find(
                    &mpd_query,
                    Window::from((curr_len as u32, (curr_len + BATCH_SIZE) as u32)),
                )
            })?;
            if !songs.is_empty() {
                for song in songs.into_iter() {
                    uris.insert(song.file);
                }
                curr_len += BATCH_SIZE;
            } else {
                more = false;
            }
        }

        // Get matching URIs for each sticker condition
        // TODO: Optimise sticker operations by limiting to any found URI query clause.
        for clause in sticker_clauses.into_iter() {
            let mut set = FxHashSet::default();
            match clause.1.as_str() {
                Stickers::LAST_PLAYED | Stickers::LAST_SKIPPED => {
                    // Special case: treat RHS as relative to current time
                    for uri in self.get_uris_by_sticker(
                        clause.0,
                        clause.1.into(),
                        clause.2,
                        get_past_unix_timestamp(clause.3.parse::<i64>().unwrap())
                            .to_string()
                            .into(),
                        None,
                    )? {
                        set.insert(uri);
                    }
                }
                _ => {
                    for uri in self.get_uris_by_sticker(
                        clause.0,
                        clause.1.into(),
                        clause.2,
                        clause.3.into(),
                        None,
                    )? {
                        set.insert(uri);
                    }
                }
            }
            uris.retain(move |elem| set.contains(elem));
            if uris.is_empty() {
                // Return early
                return Ok(Vec::with_capacity(0));
            }
        }

        // Then, fetch the tags and stickers needed for display and sorting.
        // These three are always needed for display.
        let mut tagtypes: Vec<&'static str> = vec!["title", "album", "artist", "albumartist"];
        for ordering in dp.ordering.iter() {
            match ordering {
                Ordering::Track => {
                    tagtypes.push("track");
                }
                Ordering::AscReleaseDate | Ordering::DescReleaseDate => {
                    tagtypes.push("originaldate");
                }
                _ => {
                    // the rest are either Random, always included (LastModified), or stickers-based
                }
            }
        }
        self.client_then(|c| c.tagtypes_enable(&tagtypes))?;

        let mut songs_stickers: Vec<(SongInfo, Stickers)> = Vec::with_capacity(uris.len());
        for uri in uris.into_iter() {
            let mut found_songs = self.client_then(|c| {
                c.find(Query::new().and(Term::File, &uri), Window::from((0, 1)))
            })?;
            if !found_songs.is_empty() {
                let song = std::mem::take(&mut found_songs[0]);
                let stickers =
                    Stickers::from_mpd_kv(self.client_then(|c| c.stickers("song", &uri))?);
                songs_stickers.push((song.into(), stickers));
            }
        }
        let songs: Vec<SongInfo>;
        if !songs_stickers.is_empty() {
            // Sort the song list now
            if dp.ordering.len() == 1 && dp.ordering[0] == Ordering::Random {
                let mut rng = rand::rng();
                songs_stickers.shuffle(&mut rng);
            } else {
                let cmp_func = build_comparator(&dp.ordering);
                songs_stickers.sort_by(cmp_func);
            }
            if let Some(limit) = dp.limit {
                songs_stickers.truncate(limit as usize);
            }
            songs = songs_stickers.into_iter().map(|tup| tup.0).collect();
            if cache && let Err(db_err) = sqlite::cache_dynamic_playlist_results(&dp.name, &songs) {
                dbg!(db_err);
            }
        } else {
            songs = Vec::with_capacity(0);
        }
        self.client_then(|c| c.tagtypes_all())?;
        Ok(songs)
    }

    pub fn run(&mut self, idle_sender: Option<Sender<Subsystem>>) -> Result<()> {
        if let Some(sender) = idle_sender {
            // This is an idle-only client. Stay in idle mode.
            // We don't handle anything other than listening to server-side changes.
            // The only Tasks we expect to receive from the main thread are Connect and Disconnect. Other tasks are ignored.
            // Since we need to maintain the connection (unlike other Connections whose connection may remain dead during periods
            // of no activity with no consequences), the reconnection logic is a bit different here.
            loop {
                let mut task = None;
                if !self.receiver.is_empty() {
                    // Instant fetch
                    task = Some(
                        self.receiver
                            .recv_blocking()
                            .expect("Unable to read from task queue"),
                    );
                } else {
                    // Receiver is empty. See if we're connected now.
                    if let Some(client) = self.client.as_mut() {
                        // If yes we can go into idle mode. Should the main thread wish to disconnect us they'll need to send
                        // a message first, or wait until idle mode times out.
                        let changes = match client.wait(&[]) {
                            Ok(c) => c,
                            // Client-side read timeout (see IDLE_TIMEOUT): the server may be alive but quiet.
                            // Send a noidle to sound things out, and if normal, formally exit this idle phase.
                            // If there's nothing else to do we'll re-enter idle mode on the next run loop.
                            // Surface like this once in a while to avoid getting stuck on zombie connections.
                            Err(MpdError::Io(io))
                                if matches!(
                                    io.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) =>
                            {
                                match client.noidle() {
                                    Ok(queued) => queued,
                                    Err(e) => {
                                        eprintln!(
                                            "[idle] noidle probe failed: {e:?}; connection dead, reconnecting"
                                        );
                                        self.client = None; // will reattempt connection on next loop
                                        continue;
                                    }
                                }
                            }
                            Err(e) => {
                                // Server-side error
                                eprintln!(
                                    "[idle] idle error: {e:?}; dropping client, continuing loop"
                                );
                                self.client = None; // will reattempt connection on next loop
                                continue;
                            }
                        };
                        for change in changes.iter() {
                            match change {
                                Subsystem::Message => {
                                    // Right now we only use messages as a way to wake an idle client connection up.
                                    // Otherwise there's nothing to act on.
                                    // However, we still need to explicitly "read" the messages from the server
                                    // otherwise no more idle notifications will be sent.
                                    let _ = client.readmessages();
                                }
                                other => {
                                    sender.send_blocking(*other).map_err(|_| Error::Internal)?;
                                }
                            }
                        }
                    } else {
                        // No client => can't go into idle mode right now. Instead we'll see if we're meant to be connected:
                        if self.should_connect {
                            // Reattempt. Unlike with the foreground client, we're not limited by max_retries here (can't leave
                            // an idle client dangling or the UI will be all weird).
                            if let Err(e) = self.connect(Some(sender.clone())) {
                                eprintln!("Reconnect attempt failed: {e:?}");
                                // Back off before retrying else this is a hot loop.
                                let retry_at = Instant::now() + Duration::from_secs(5);
                                while Instant::now() < retry_at {
                                    if !self.receiver.is_empty() {
                                        break;
                                    }
                                    thread::sleep(Duration::from_millis(100));
                                }
                                continue;
                            }
                        } else {
                            // Nothing to do: not told to connect yet, so we'll wait for that connect task from main thread.
                            task = Some(
                                self.receiver
                                    .recv_blocking()
                                    .expect("Unable to read from task queue"),
                            );
                        }
                    }
                }
                if let Some(task) = task {
                    match task {
                        Task::Connect(resp) => {
                            eprintln!("Starting idle-mode client");
                            let _ = resp.send(self.connect(Some(sender.clone())));
                        }
                        Task::Disconnect(stop, resp) => {
                            let res = self.disconnect();
                            let is_ok = res.is_ok();
                            let _ = resp.send(res);
                            if is_ok && stop {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
        } else {
            loop {
                match self
                    .receiver
                    .recv_blocking()
                    .expect("Unable to read from task queue")
                {
                    Task::Connect(resp) => {
                        let _ = resp.send(self.connect(None));
                    }
                    Task::Disconnect(stop, resp) => {
                        let res = self.disconnect();
                        let is_ok = res.is_ok();
                        let _ = resp.send(res);
                        if is_ok && stop {
                            break;
                        }
                    }
                    Task::Ping(resp) => {
                        self.respond_with_client(move |c| c.ping(), resp);
                    }
                    Task::Stats(resp) => {
                        self.respond_with_client(move |c| c.stats(), resp);
                    }
                    Task::SendMessage(content, resp) => {
                        let wake_channel = self.wake_channel.clone();
                        self.respond_with_client(
                            move |c| c.sendmessage(&wake_channel, &content),
                            resp,
                        )
                    }
                    Task::GetVolume(resp) => self.respond_with_client(|c| c.getvol(), resp),
                    Task::SetVolume(val, resp) => self.respond_with_client(|c| c.volume(val), resp),
                    Task::GetOutputs(resp) => self.respond_with_client(|c| c.outputs(), resp),
                    Task::SetOutput(id, state, resp) => {
                        self.respond_with_client(|c| c.output(id, state), resp)
                    }
                    Task::GetSticker(typ, uri, name, resp) => {
                        self.respond_with_client(|c| c.sticker(typ, &uri, &name), resp)
                    }
                    Task::GetCommonStickers(typ, uri, resp) => {
                        self.respond_with_client(
                            |c| {
                                // FIXME: currently cannot scope down, will just filter post-hoc
                                c.stickers(typ, &uri).map(Stickers::from_mpd_kv)
                            },
                            resp,
                        )
                    }
                    Task::GetStickers(typ, uri, names, resp) => {
                        let name_refs: Vec<&str> = names.iter().map(|s| s.as_ref()).collect();
                        self.respond_with_client(|c| c.get_stickers(typ, &uri, &name_refs), resp)
                    }
                    Task::SetSticker(typ, uri, name, val, mode, resp) => self.respond_with_client(
                        |c| match mode {
                            StickerSetMode::Inc => c.inc_sticker(typ, &uri, &name, &val),
                            StickerSetMode::Set => c.set_sticker(typ, &uri, &name, &val),
                            StickerSetMode::Dec => c.dec_sticker(typ, &uri, &name, &val),
                        },
                        resp,
                    ),
                    Task::SetStickers(typ, uri, names_values, resp) => {
                        let pairs: Vec<(&str, &str)> = names_values
                            .iter()
                            .map(|(name, val)| (name.as_ref(), val.as_ref()))
                            .collect();
                        self.respond_with_client(|c| c.set_stickers(typ, &uri, &pairs), resp)
                    }
                    Task::DeleteSticker(typ, uri, name, resp) => {
                        self.respond_with_client(|c| c.delete_sticker(typ, &uri, &name), resp)
                    }
                    Task::DeleteStickers(typ, uri, names, resp) => {
                        let name_refs: Vec<&str> = names.iter().map(|s| s.as_ref()).collect();
                        self.respond_with_client(|c| c.delete_stickers(typ, &uri, &name_refs), resp)
                    }
                    Task::FindSticker(typ, uri, name, window, resp) => {
                        self.respond_with_client(|c| c.find_sticker(typ, &uri, &name, window), resp)
                    }
                    Task::GetPlaylists(resp) => self.respond_with_client(
                        |c| {
                            c.playlists().map(|playlists| {
                                playlists.into_iter().map(INodeInfo::from).collect()
                            })
                        },
                        resp,
                    ),
                    Task::LoadPlaylist(name, resp) => {
                        self.respond_with_client(|c| c.load(&name, ..), resp)
                    }
                    Task::SaveQueueAsPlaylist(name, mode, resp) => {
                        self.respond_with_client(|c| c.save(&name, Some(mode)), resp)
                    }
                    Task::RenamePlaylist(old, new, resp) => {
                        // Move cover image along
                        self.respond_with_client(
                            |c| {
                                let res = c.pl_rename(&old, &new);
                                if res.is_ok() {
                                    if let Err(e) = sqlite::move_image_key(
                                        &format!("playlist:{}", old),
                                        &format!("playlist:{}", new),
                                    ) {
                                        eprintln!("[WARNING] Unable to migrate cover file: {:?}", e);
                                    }
                                }
                                res
                            },
                            resp,
                        )
                    }
                    Task::EditPlaylist(actions, resp) => {
                        self.respond_with_client(|c| c.pl_edit(&actions), resp)
                    }
                    Task::DeletePlaylist(name, resp) => {
                        self.respond_with_client(|c| c.pl_remove(&name), resp)
                    }
                    Task::GetStatus(resp) => self.respond_with_client(|c| c.status(), resp),
                    Task::GetSongAtQueueId(id, resp) => self.respond_with_client(
                        |c| {
                            c.songs(id).map(|mut songs| {
                                if !songs.is_empty() {
                                    let res = std::mem::take(&mut songs[0]);
                                    Some(res)
                                } else {
                                    None
                                }
                            })
                        },
                        resp,
                    ),
                    Task::SetPlaybackFlow(flow, resp) => self.respond_with_client(
                        |c| {
                            let repeat: bool;
                            let single: bool;
                            match flow {
                                PlaybackFlow::Sequential => {
                                    repeat = false;
                                    single = false;
                                }
                                PlaybackFlow::Repeat => {
                                    repeat = true;
                                    single = false;
                                }
                                PlaybackFlow::Single => {
                                    repeat = false;
                                    single = true;
                                }
                                PlaybackFlow::RepeatSingle => {
                                    repeat = true;
                                    single = true;
                                }
                            }
                            c.repeat(repeat).and_then(|_| c.single(single))
                        },
                        resp,
                    ),
                    Task::SetCrossfade(fade, resp) => {
                        self.respond_with_client(|c| c.crossfade(fade), resp)
                    }
                    Task::SetReplayGain(mode, resp) => {
                        self.respond_with_client(|c| c.replaygain(mode), resp)
                    }
                    Task::SetMixRampDb(db, resp) => {
                        self.respond_with_client(|c| c.mixrampdb(db), resp)
                    }
                    Task::SetMixRampDelay(delay, resp) => {
                        self.respond_with_client(|c| c.mixrampdelay(delay), resp)
                    }
                    Task::SetRandom(state, resp) => {
                        self.respond_with_client(|c| c.random(state), resp)
                    }
                    Task::SetConsume(state, resp) => {
                        self.respond_with_client(|c| c.consume(state), resp)
                    }
                    Task::Pause(state, resp) => self.respond_with_client(|c| c.pause(state), resp),
                    Task::Stop(resp) => self.respond_with_client(|c| c.stop(), resp),
                    Task::Prev(resp) => self.respond_with_client(|c| c.prev(), resp),
                    Task::Next(resp) => self.respond_with_client(|c| c.next(), resp),
                    Task::PlayAtId(id, resp) => self.respond_with_client(|c| c.switch(id), resp),
                    Task::PlayAtPos(pos, resp) => self.respond_with_client(|c| c.switch(pos), resp),
                    Task::SwapPos(p1, p2, resp) => {
                        self.respond_with_client(|c| c.swap(p1, p2), resp)
                    }
                    Task::MoveId(from_id, to_pos, resp) => self
                        .respond_with_client(|c| c.shift(Id(from_id), &to_pos.to_string()), resp),
                    Task::DeleteAtPos(p, resp) => self.respond_with_client(|c| c.delete(p), resp),
                    Task::ClearQueue(resp) => self.respond_with_client(|c| c.clear(), resp),
                    Task::ClearQueueExceptCurrent(resp) => self.respond_with_client(
                        |c| {
                            let status = c.status()?;
                            if let Some(song) = status.song {
                                let pos = song.pos;
                                if pos + 1 < status.queue_len {
                                    c.delete((pos + 1)..)?;
                                }
                                if pos > 0 {
                                    c.delete(..pos)?;
                                }
                            } else {
                                c.clear()?;
                            }
                            Ok(())
                        },
                        resp,
                    ),
                    Task::Seek(pos, resp) => self.respond_with_client(|c| c.rewind(pos), resp),
                    Task::GetQueue(window, resp) => self.respond_with_client(
                        |c| {
                            c.queue(window)
                                .map(|mpd_songs| mpd_songs.into_iter().collect())
                        },
                        resp,
                    ),
                    Task::GetQueueChanges(since, window, resp) => {
                        self.respond_with_client(|c| c.changesposid(since, window), resp)
                    }
                    Task::UpdateDb(resp) => self.respond_with_client(|c| c.update(), resp),
                    Task::GetSongCount(resp) => self.respond_with_client(
                        |c| {
                            // Use the stats command instead for speed
                            Ok(c.stats()?.songs)
                        },
                        resp,
                    ),
                    Task::GetEmbeddedCover(song, resp) => self.maybe_download_image(
                        &song.file,
                        |client, uri| client.readpicture(uri),
                        resp,
                    ),
                    Task::GetFolderCover(song, resp) => self.maybe_download_image(
                        &song.file,
                        |client, uri| client.albumart(uri),
                        resp,
                    ),
                    Task::List(term, query, groupby, resp) => {
                        self.respond_with_client(|c| c.list(&term, &query, groupby), resp)
                    }
                    Task::Find(query, window, tagtypes, resp) => self.respond_with_client(
                        |c| {
                            let old_tagtypes: Option<Vec<String>> =
                                if let Some(tagtypes) = tagtypes.as_ref() {
                                    let old_tagtypes = Some(c.tagtypes()?);
                                    c.tagtypes_clear()?;
                                    if !tagtypes.is_empty() {
                                        c.tagtypes_enable(tagtypes)?;
                                    }
                                    old_tagtypes
                                } else {
                                    None
                                };
                            let res = c.find(&query, window);
                            if let Some(old_tagtypes) = old_tagtypes {
                                if !tagtypes.as_ref().is_some_and(|tt| !tt.is_empty()) {
                                    c.tagtypes_clear()?;
                                }
                                c.tagtypes_enable(
                                    old_tagtypes
                                        .iter()
                                        .map(|s| s.as_str())
                                        .collect::<Vec<&str>>()
                                        .as_ref(),
                                )?;
                            }
                            res
                        },
                        resp,
                    ),
                    Task::FindRaw(query, window, resp) => {
                        self.respond_with_client(|c| c.find(&query, window), resp)
                    }
                    Task::FindMultiple(queries_windows, tagtypes, resp) => self
                        .respond_with_client(
                            move |c| {
                                c.find_multiple(&queries_windows, tagtypes.as_deref())
                                    .map(|mpd_songs| mpd_songs.into_iter().collect())
                            },
                            resp,
                        ),
                    Task::LsInfo(path, resp) => self.respond_with_client(
                        |c| {
                            c.lsinfo(&path)
                                .map(|entries| entries.into_iter().map(INodeInfo::from).collect())
                        },
                        resp,
                    ),
                    Task::GetPlaylist(name, window, resp) => self.respond_with_client(
                        |c| {
                            c.playlist(&name, window.clone())
                                .map(|mpd_songs| mpd_songs.into_iter().collect())
                        },
                        resp,
                    ),
                    Task::Add(uri, resp) => self.respond_with_client(|c| c.push(&uri), resp),
                    Task::AddMultiple(uris, resp) => {
                        self.respond_with_client(|c| c.push_multiple(&uris), resp)
                    }
                    Task::AddMultipleArc(songs, resp) => self.respond_with_client(
                        |c| {
                            let uris = songs.iter().map(|si| &si.file).collect::<Vec<&String>>();
                            c.push_multiple(&uris)
                        },
                        resp,
                    ),
                    Task::Insert(uri, pos, resp) => {
                        self.respond_with_client(|c| c.insert(&uri, pos), resp)
                    }
                    Task::InsertMultiple(uris, pos, resp) => {
                        self.respond_with_client(|c| c.insert_multiple(&uris, pos), resp)
                    }
                    Task::InsertMultipleArc(songs, pos, resp) => self.respond_with_client(
                        |c| {
                            let uris = songs.iter().map(|si| &si.file).collect::<Vec<&String>>();
                            c.insert_multiple(&uris, pos)
                        },
                        resp,
                    ),
                    Task::FindAdd(query, resp) => {
                        self.respond_with_client(|c| c.findadd(&query), resp)
                    }
                    // Task::ClearTagTypes(resp) => {
                    //     self.respond_with_client(|c| c.tagtypes_clear(), resp)
                    // }
                    // Task::EnableTagTypes(types, resp) => self.respond_with_client(
                    //     move |c| {
                    //         if let Some(types) = types.as_deref() {
                    //             c.tagtypes_enable(types)
                    //         } else {
                    //             c.tagtypes_all()
                    //         }
                    //     },
                    //     resp,
                    // ),
                    Task::ResolveDynamicPlaylist(dp, cache, resp) => {
                        let _ = resp.send(self.resolve_dynamic_playlist_rules(dp, cache));
                    }
                    Task::ListGenres(resp) => {
                        let result = (|| -> Result<Vec<String>> {
                            let raw_genres: Vec<String> = self
                                .client_then(|c| {
                                    c.list(
                                        &Term::Tag(Cow::Borrowed(crate::common::tags::GENRE)),
                                        &Query::new(),
                                        None,
                                    )
                                })?
                                .groups
                                .into_iter()
                                .flat_map(|g| g.1.into_iter())
                                .collect();

                            let mut seen: FxHashSet<String> = FxHashSet::default();
                            for genre in raw_genres {
                                for split in crate::common::split_genre_tag(&genre) {
                                    seen.insert(split.to_owned());
                                }
                            }
                            let mut res: Vec<String> = seen.into_iter().collect();
                            res.sort_by_key(|a| a.to_lowercase());
                            Ok(res)
                        })();
                        let _ = resp.send(result);
                    }
                }
            }
        }
        Ok(())
    }
}
