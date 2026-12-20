// Cache system to store album arts, artist avatars, wikis, bios,
// you name it.
// This helps avoid having to query the same thing multiple times,
// whether from MPD or from Last.fm.
// - Images are stored as resized WebP files on disk.
// - Text data is stored as BSON blobs in SQLite.
extern crate bson;
use crate::{
    client::{Error as ClientError, MpdWrapper},
    common::{AlbumInfo, ArtistInfo},
    meta_providers::{
        MetadataChain,
        models::{self, AlbumMeta},
        prelude::*,
        utils::get_best_image,
    },
    utils::{
        APP_THREAD_POOL, RegisteredImage, RegisteredImageBundle, get_app_cache_path,
        get_image_cache_path, register_image_as_failure, save_and_register_image,
        save_and_register_single_image, settings_manager,
    },
    window::EuphonicaWindow,
};
use crate::{common::DynamicPlaylist, meta_providers::models::Lyrics, utils::strip_filename_linux};
use asyncified::Asyncified;
use gio::prelude::*;
use gtk::{
    gdk::{self, Texture},
    gio,
    glib::{self, clone},
};
use image::{DynamicImage, ImageReader};
use lru::LruCache;
use mpd::song::Song as SongInfo;
use once_cell::sync::Lazy;
use std::{cmp, num::NonZeroUsize};
use std::{
    cell::RefCell,
    fmt,
    fs::create_dir_all,
    rc::Rc,
    result,
    sync::{Arc, Mutex},
};
use time::OffsetDateTime;

use super::{CacheState, sqlite};

#[derive(Debug)]
pub enum Error {
    EmptyInput,
    Download(String),
    Io,
    NotFound,
    AlreadyExists,
    UnknownFormat,
    Path,
    PriorFailure, // Failed to fetch this resource externally once (denoted by empty path in DB table).
    Sqlite(sqlite::Error),
    Client(ClientError),
    Metadata(MetadataError<()>),
    GlibError(glib::Error),
}

impl Error {
    pub fn message(&self) -> String {
        match self {
            Self::EmptyInput => "empty input".to_owned(),
            Self::Download(msg) => msg.to_owned(),
            Self::Io => "I/O error".into(),
            Self::NotFound => "resource not found".into(),
            Self::AlreadyExists => "resource already exists".into(),
            Self::UnknownFormat => "unknown resource format".into(),
            Self::Path => "invalid path".into(),
            Self::PriorFailure => "failed before".into(), // Shouldn't show this to UI
            Self::Sqlite(_) => "SQLite error".into(),     // TODO: better error message
            Self::Client(_) => "MPD error".into(),        // TODO: better error message
            Self::Metadata(e) => e.message(),
            Self::GlibError(e) => e.to_string(),
        }
    }
}

impl From<glib::Error> for Error {
    fn from(value: glib::Error) -> Self {
        if value.matches(gio::IOErrorEnum::NotFound) {
            Error::NotFound
        } else {
            Error::GlibError(value)
        }
    }
}

pub type Result<T> = result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::gdk::prelude::TextureExt;

    // SQLite and GLib cache their paths process-wide. Run with a private cache
    // without changing the environment of other tests.
    fn with_cover_cache(test: impl FnOnce()) {
        if let Some(dir) = std::env::var_os("EUPHONICA_TEST_CACHE") {
            assert_eq!(
                get_app_cache_path(),
                std::path::Path::new(&dir).join("euphonica")
            );
            create_dir_all(get_image_cache_path()).unwrap();
            test();
            return;
        }

        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--include-ignored", "--exact"])
            .arg(std::thread::current().name().unwrap())
            .env("EUPHONICA_TEST_CACHE", &dir)
            .env("XDG_CACHE_HOME", &dir)
            .env("XDG_CONFIG_HOME", &dir)
            .env("GSETTINGS_BACKEND", "memory")
            .status()
            .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(status.success());
    }

    #[test]
    fn cached_cover_prefers_folder_but_checks_track_on_miss() {
        with_cover_cache(|| {
            let uri = "album/track.flac";
            let folder = "album/";
            let lookup = || get_cached_cover(uri, false);
            let images = get_image_cache_path();
            let store = |key: &str, name: &str, size| {
                let path = images.join(name);
                DynamicImage::new_rgb8(size, size).save(path).unwrap();
                sqlite::register_image_key(key, None, Some(name), false).unwrap();
            };
            assert!(lookup().unwrap().is_none());

            register_image_as_failure(uri, None);
            assert!(matches!(lookup(), Err(Error::PriorFailure)));
            store(uri, "track.png", 2);
            assert_eq!(lookup().unwrap().unwrap().width(), 2);

            register_image_as_failure(folder, None);
            let other = get_cached_cover("album/other.flac", true).unwrap();
            assert!(other.is_none());
            assert_eq!(lookup().unwrap().unwrap().width(), 2);

            store(folder, "folder.png", 3);
            assert_eq!(lookup().unwrap().unwrap().width(), 3);

            std::fs::write(images.join("bad.png"), b"invalid").unwrap();
            sqlite::register_image_key(folder, None, Some("bad.png"), false).unwrap();
            // A folder load error should still allow a cached track cover.
            assert_eq!(lookup().unwrap().unwrap().width(), 2);
        });
    }

    #[test]
    #[ignore = "requires local MPD and EUPHONICA_EMBEDDED_URI with embedded artwork only"]
    fn live_embedded_cover_after_folder_miss() {
        with_cover_cache(|| {
            let settings = settings_manager();
            settings
                .child("client")
                .set_string("mpd-host", "127.0.0.1")
                .unwrap();
            let mpd = MpdWrapper::new();
            let cache = Cache::new(mpd.clone());
            let song = Arc::new(SongInfo {
                file: std::env::var("EUPHONICA_EMBEDDED_URI").unwrap(),
                ..Default::default()
            });
            settings
                .child("library")
                .set_boolean("optimize-embedded-cover-loading", false)
                .unwrap();
            glib::MainContext::default().block_on(async {
                mpd.clone().connect().await.unwrap();
                assert!(mpd.get_folder_cover(song.clone()).await.unwrap().is_none());
                let cover = cache.clone().get_song_cover(song.clone(), true).await;
                let texture = cover.unwrap().expect("missing embedded cover");

                // A concurrent request that skipped downloading must find the track too.
                let cached = cache
                    .handle_mpd_image_res(Some(None), song, false, true)
                    .await
                    .unwrap();
                assert_eq!(cached, Some(texture));
            });
        });
    }

    #[test]
    fn distinguishes_missing_files_from_load_failures() {
        let path = std::env::temp_dir().join(format!(
            "euphonica-invalid-texture-{}.webp",
            uuid::Uuid::new_v4().simple()
        ));

        let missing_error = Texture::from_filename(&path).err().unwrap();
        assert!(matches!(Error::from(missing_error), Error::NotFound));

        std::fs::write(&path, b"not an image").unwrap();
        let load_error = Texture::from_filename(&path).err().unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(matches!(Error::from(load_error), Error::GlibError(_)));
    }
}

#[derive(Default, Debug, Clone)]
pub enum ImageAction {
    #[default]
    Unknown,
    /// Bool flag indicates whether the current resource (playlist, album, etc)
    /// already has an image or not
    Existing(bool),
    /// Containing disk path to new image file.
    New(String),
    Clear,
}

// TODO: move into common module
#[inline]
fn set_image_internal(
    key: &str,
    key_prefix: Option<&'static str>,
    additional_keys: Option<Vec<String>>,
    filepath: &str,
) -> Result<(Texture, Texture)> {
    let dyn_img = ImageReader::open(filepath)
        .map_err(|_| Error::NotFound)?
        .decode()
        .map_err(|_| Error::UnknownFormat)?;

    let bundle = save_and_register_image(dyn_img, key, key_prefix, additional_keys);
    let hires_tex = bundle.hires.take_texture(false)?;
    let thumb_tex = bundle.thumb.take_texture(false)?;

    {
        let mut cache = IMAGE_CACHE.lock().unwrap();

        cache.put(bundle.hires.name, hires_tex.clone());
        cache.put(bundle.thumb.name, thumb_tex.clone());
    }
    Ok((hires_tex, thumb_tex))
}

#[inline]
fn clear_image_internal(key: &str, key_prefix: Option<&'static str>) -> Result<bool> {
    let mut removed: bool = false;
    if let Some(hires_name) =
        sqlite::find_image_by_key(key, key_prefix, false).map_err(Error::Sqlite)?
    {
        let mut hires_path = get_image_cache_path();
        hires_path.push(&hires_name);
        sqlite::unregister_image_key(key, key_prefix, false).map_err(Error::Sqlite)?;
        IMAGE_CACHE.lock().unwrap().pop(&hires_name);
        removed = std::fs::remove_file(hires_path).is_ok();
    }
    if let Some(thumb_name) =
        sqlite::find_image_by_key(key, key_prefix, true).map_err(Error::Sqlite)?
    {
        let mut thumb_path = get_image_cache_path();
        thumb_path.push(&thumb_name);
        sqlite::unregister_image_key(key, key_prefix, true).map_err(Error::Sqlite)?;
        IMAGE_CACHE.lock().unwrap().pop(&thumb_name);
        removed = std::fs::remove_file(thumb_path)
            .map_err(|_| Error::Io)
            .is_ok();
    }
    Ok(removed)
}

#[inline]
fn get_image_internal(
    key: &str,
    prefix: Option<&'static str>,
    thumbnail: bool,
) -> Result<Option<gdk::Texture>> {
    if let Some(filename) =
        sqlite::find_image_by_key(key, prefix, thumbnail).map_err(Error::Sqlite)?
    {
        if !filename.is_empty() {
            let tex;
            {
                // Cloning GObjects is cheap since they're just references
                tex = IMAGE_CACHE.lock().unwrap().get(&filename).cloned();
            }
            if tex.is_some() {
                Ok(tex)
            } else {
                let mut cover_path = get_image_cache_path();
                cover_path.push(&filename);
                match Texture::from_filename(&cover_path).map_err(Error::from) {
                    Ok(tex) => {
                        IMAGE_CACHE.lock().unwrap().put(filename, tex.clone());
                        Ok(Some(tex))
                    }
                    Err(Error::NotFound) => {
                        // File no longer exists (maybe user had removed it). Unregister it from DB.
                        sqlite::unregister_image_key(key, prefix, thumbnail)
                            .map_err(Error::Sqlite)?;
                        Ok(None)
                    }
                    Err(error) => Err(error),
                }
            }
        } else {
            // There is an entry, but it's an empty string. This is our indication that we've
            // failed to fetch the embedded art from MPD once before, so don't try again
            // (will not succeed unless the files have been re-tagged).
            Err(Error::PriorFailure)
        }
    } else {
        Ok(None)
    }
}

/// Prefer folder artwork, then check the track even if the folder lookup returned Ok(None).
#[inline]
fn get_cached_cover(uri: &str, thumbnail: bool) -> Result<Option<Texture>> {
    match get_image_internal(strip_filename_linux(uri), None, thumbnail) {
        Ok(Some(tex)) => Ok(Some(tex)),
        _ => get_image_internal(uri, None, thumbnail),
    }
}

#[inline]
fn read_texture_from_name(name: &str) -> Result<gdk::Texture> {
    let mut res = get_image_cache_path();
    res.push(name);

    gdk::Texture::from_filename(res).map_err(Error::from)
}

/// Fetch (or retrieve from cache) an artist logo from `logo_url`.
/// Logos are usually transparent, so the alpha channel is preserved all
/// the way through the cache.
fn get_artist_logo_internal(name: &str, logo_url: &str) -> Result<Option<Texture>> {
    // Check the DB & on-disk cache first. An empty-string entry means we've
    // failed to download the logo before, so don't try again.
    match get_image_internal(name, Some("artist_logo"), false) {
        Ok(Some(tex)) => return Ok(Some(tex)),
        Ok(None) => {}
        Err(Error::PriorFailure) => return Ok(None),
        Err(e) => return Err(e),
    }

    // Not available locally -> download & decode
    let metas = [models::ImageMeta {
        size: models::ImageSize::ExtraLarge,
        url: logo_url.to_owned(),
    }];
    let dyn_img = match get_best_image(&metas) {
        Ok(img) => img,
        Err(e) => {
            dbg!(e);
            register_image_as_failure(name, Some("artist_logo"));
            return Ok(None);
        }
    };

    if dyn_img.width() == 0 || dyn_img.height() == 0 {
        register_image_as_failure(name, Some("artist_logo"));
        return Ok(None);
    }
    let img: DynamicImage = dyn_img.into_rgba8().into();

    let file_name =
        save_and_register_single_image(&img, name, Some("artist_logo"), false, true);
    let tex = RegisteredImage {
        name: file_name,
        img: RefCell::new(Some(img)),
    }
    .take_texture(true)?;
    Ok(Some(tex))
}

#[inline]
fn download_image_from_provider(
    key: &str,
    prefix: Option<&'static str>,
    fallback_images: &[models::ImageMeta],
    thumbnail: bool,
    additional_keys: Option<Vec<String>>,
) -> Result<Option<Texture>> {
    // Always check with our DB first as a prior call might have downloaded the
    // necessary image for us.
    let maybe_file = sqlite::find_image_by_key(key, prefix, thumbnail).expect("Sqlite DB error");
    if maybe_file.as_ref().is_some_and(|s| !s.is_empty()) {
        read_texture_from_name(&maybe_file.unwrap()).map(Some)
    } else {
        match get_best_image(fallback_images) {
            Ok(dyn_img) => {
                let bundle = save_and_register_image(dyn_img, key, prefix, additional_keys);
                Ok(bundle.take_texture(thumbnail).map(Some)?)
            }
            Err(e) => {
                dbg!(e);
                register_image_as_failure(key, prefix);
                Ok(None)
            }
        }
    }
}

// In-memory image cache.
// gdk::Textures are GObjects, which by themselves are boxed reference-counted.
// This means that even if a texture is evicted from this cache, as long as there
// is a widget on screen still using it, it will not actually leave RAM.
// This cache merely holds an additional reference to each texture to keep them
// around when no widget using them are being displayed, so as to reduce disk
// thrashing while quickly scrolling through like a million albums.
// This cache's keys are the filenames themselves.

// Keeping ~1024 textures around doesn't mean there can only be 1024 on screen at any time.
// This cache merely keeps an additional strong ref alive in case a texture goes out of view.
// As long as one is in view it is held by the widget displaying it.
static IMAGE_CACHE: Lazy<Mutex<LruCache<String, Texture>>> =
    Lazy::new(|| Mutex::new(LruCache::new(NonZeroUsize::new(1024).unwrap())));

// We use an Asyncified container to queue tasks, such that two requests for the
// same texture are never run concurrently. This allows one request to cache the
// texture in-memory for all subsequent requests.
pub struct Cache {
    mpd_client: Rc<MpdWrapper>,
    meta_providers: MetadataChain,
    // Asyncified container for local operations (no delay between calls). Serves as a task queue.
    // Background tasks that shouldn't be parallelised, such as image downloads, should be run there.
    // This allows us to cleanly avoid duplicate downloads.
    local: Asyncified<()>,
    // Same as above but for operations involving API calls (should sleep after each call).
    external: Asyncified<()>,
    // Cache state object for emitting signals.
    state: CacheState,
}

impl fmt::Debug for Cache {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Cache").finish()
    }
}

impl Cache {
    pub fn new(mpd_client: Rc<MpdWrapper>) -> Rc<Self> {
        // Init folders
        create_dir_all(get_app_cache_path()).expect("ERROR: cannot create cache folders");
        create_dir_all(get_image_cache_path()).expect("ERROR: cannot create cache folders");

        let cache = Self {
            // TODO: Turn mpd_client here into a metadata provider too.
            mpd_client,
            meta_providers: glib::MainContext::default()
                .block_on(glib::spawn_future_local(async move {
                    MetadataChain::new().await
                }))
                .unwrap(),
            local: glib::MainContext::default()
                .block_on(glib::spawn_future_local(async move {
                    Asyncified::builder()
                        .channel_size(usize::MAX)
                        .build_ok(|| ())
                        .await
                }))
                .unwrap(),
            external: glib::MainContext::default()
                .block_on(glib::spawn_future_local(async move {
                    Asyncified::builder()
                        .channel_size(usize::MAX)
                        .build_ok(|| ())
                        .await
                }))
                .unwrap(),
            state: CacheState::default(),
        };

        Rc::new(cache)
    }

    pub fn get_cache_state(&self) -> CacheState {
        self.state.clone()
    }

    /// Try to get a cover image for the given song. This prioritises the folder-level
    /// cover image over embedded covers of the track.
    /// Returns a gdk::Texture from cache if available.
    /// Failing that, we'll search local storage.
    /// Still failing that, it will try to get one from MPD or external metadata providers.
    pub async fn get_song_cover(
        self: Rc<Self>,
        song: Arc<SongInfo>,
        thumbnail: bool,
    ) -> Result<Option<Texture>> {
        self.clone().get_cover_internal(song, thumbnail).await
    }

    /// Lite version of get_album_cover that only takes an example URI.
    /// Used by widgets with limited access to album metadata, such as ArtistCells.
    /// Since it does not take the full album metadata, external fetch is not supported.
    pub async fn get_album_cover_lite(
        self: Rc<Self>,
        example_uri: &str,
        thumbnail: bool,
    ) -> Result<Option<Texture>> {
        let mut placeholder = SongInfo::default();
        placeholder.file = example_uri.to_owned();
        let res = self
            .clone()
            .get_cover_internal(Arc::new(placeholder), thumbnail)
            .await;
        res
    }

    #[inline]
    async fn handle_mpd_image_res(
        &self,
        res: Option<Option<Vec<u8>>>,
        song: Arc<SongInfo>,
        optimized_load: bool,
        thumbnail: bool,
    ) -> Result<Option<gdk::Texture>> {
        match res {
            None => Ok(None),
            Some(None) => {
                // Another async call has just downloaded it => attempt DB load again
                APP_THREAD_POOL
                    .push_future(clone!(
                        #[strong]
                        song,
                        move || get_cached_cover(&song.file, thumbnail)
                    ))
                    .expect("get_cover_internal: cache threadpool error")
                    .await
                    .expect("get_cover_internal: cache threadpool error")
            }
            Some(Some(bytes)) => {
                let bundle = APP_THREAD_POOL
                    .push_future(move || -> Result<RegisteredImageBundle> {
                        Ok(save_and_register_image(
                            image::load_from_memory(&bytes).map_err(|_| Error::UnknownFormat)?,
                            if optimized_load {
                                strip_filename_linux(&song.file)
                            } else {
                                &song.file
                            },
                            None,
                            None,
                        ))
                    })
                    .expect("maybe_register_image_handle: threadpool error")
                    .await
                    .expect("maybe_register_image_handle: threadpool error")?;
                let tex = bundle.take_texture(thumbnail)?;
                IMAGE_CACHE.lock().unwrap().put(
                    if thumbnail {
                        bundle.thumb.name.to_owned()
                    } else {
                        bundle.hires.name.to_owned()
                    },
                    tex.clone(),
                );
                Ok(Some(tex))
            }
        }
    }

    /// Shared cover lookup.
    /// If `album` is provided, it is used for external metadata lookups.
    /// Sequence:
    // 1. Check by folder_key in in-mem cache.
    // 2. If not available, check by embedded_key too.
    // 3. Check by folder_key on disk. If hits, cache by folder_key.
    // 4. Check by embedded_key on disk too. If hits, cache by embedded_key.
    // 5. Try fetching cover file from MPD. If hits, cache by folder key.
    // 6. Try fetching embedded art from MPD too. If hits, cache by folder key **if embedded art optimisation is enabled**, else by embedded key.
    // 7. Try fetching from external sources. If hits, cache by folder key **if embedded art optimisation is enabled**, else by embedded key.
    // 8. If we still can't find anything then write a placeholder entry into SQLite & return None.

    #[inline]
    async fn get_cover_internal(
        self: Rc<Self>,
        song: Arc<SongInfo>,
        thumbnail: bool,
    ) -> Result<Option<Texture>> {
        let mut failed_before = false;
        let optimized_load = settings_manager()
            .child("library")
            .boolean("optimize-embedded-cover-loading");
        match APP_THREAD_POOL
            .push_future(clone!(
                #[strong]
                song,
                move || get_cached_cover(&song.file, thumbnail)
            ))
            .expect("get_cover_internal: cache threadpool error")
            .await
            .expect("get_cover_internal: cache threadpool error")
        {
            Ok(Some(tex)) => return Ok(Some(tex)),
            Ok(None) => {}
            Err(Error::PriorFailure) => failed_before = true,
            Err(e) => return Err(e),
        }

        // Subsequent steps are only performed if the full flow hasn't failed once before
        if !failed_before {
            if settings_manager()
                .child("client")
                .boolean("mpd-download-album-art")
            {
                // Step 5: MPD can succeed without returning artwork.
                match self.mpd_client.get_folder_cover(song.clone()).await {
                    Err(e) => {
                        dbg!(e);
                    }
                    Ok(res) => {
                        if let Some(tex) = self
                            .handle_mpd_image_res(res, song.clone(), optimized_load, thumbnail)
                            .await?
                        {
                            return Ok(Some(tex));
                        }
                    }
                }
                // Step 6
                match self.mpd_client.get_embedded_cover(song.clone()).await {
                    Err(e) => {
                        dbg!(e);
                    }
                    Ok(res) => {
                        if let Some(tex) = self
                            .handle_mpd_image_res(res, song.clone(), optimized_load, thumbnail)
                            .await?
                        {
                            return Ok(Some(tex));
                        }
                    }
                }
            }

            // Step 7: Go outside & scream
            if let Some(album) = AlbumInfo::from_mpd_songs(vec![song.clone()])
                && let Some(meta) = self
                    .get_album_meta(Arc::new(album), true, false, None)
                    .await?
            {
                return self
                    .external
                    .call(move |_| {
                        download_image_from_provider(
                            if optimized_load {
                                strip_filename_linux(&song.file)
                            } else {
                                &song.file
                            },
                            None,
                            &meta.0.image,
                            thumbnail,
                            None,
                        )
                    })
                    .await;
            }
        }

        Ok(None)
    }

    /// Load the specified image, resize it, load into cache then send a message to frontend.
    async fn set_image(
        &self,
        key: String,
        key_prefix: Option<&'static str>,
        additional_keys: Option<Vec<String>>,
        path: &str,
    ) -> Result<(gdk::Texture, gdk::Texture)> {
        // Assume ashpd always return filesystem spec
        let filepath = String::from(
            urlencoding::decode(if path.starts_with("file://") {
                &path[7..]
            } else {
                path
            })
            .map_err(|_| Error::Path)?,
        );
        let cloned_key = key.clone();
        let res = self
            .local
            .call(move |_| {
                let (hires, thumb) =
                    set_image_internal(&cloned_key, key_prefix, additional_keys, &filepath)?;
                Ok((hires, thumb))
            })
            .await;
        res
    }

    /// Evict the image from cache and delete from cache folder on disk.
    /// This does not by itself yeet the image from memory (UI elements will still hold refs to it).
    /// We'll need to signal to these elements to clear themselves.
    pub async fn clear_image(&self, key: String, key_prefix: Option<&'static str>) -> Result<()> {
        // Assume ashpd always return filesystem spec
        let cloned_key = key.clone();
        self.local
            .call(move |_| {
                clear_image_internal(&cloned_key, key_prefix)?;
                Ok::<(), Error>(())
            })
            .await?;
        Ok(())
    }

    /// Sets folder cover using folder-level URI.
    pub async fn set_folder_cover(
        &self,
        folder_uri: &str,
        path: &str,
        notify: bool,
    ) -> Result<(gdk::Texture, gdk::Texture)> {
        let res = self
            .set_image(folder_uri.to_owned(), None, None, path)
            .await;

        if let (Ok(texs), true) = (res.as_ref(), notify) {
            // For updates, still notify via signals to update all widgets wherever they are.
            self.get_cache_state()
                .emit_texture("album-cover-set", &folder_uri, &texs.0, &texs.1);
        }

        res
    }

    /// This will CLEAR any existing folder_key'd version from the cache such that the newly
    /// user-set version can take precedence. The same image file must be mapped to each URI
    /// individually for correctness in  mixed-layout libraries (i.e. setting one album's
    /// cover art doesn't also replace the cover arts of other albums whose tracks are in the
    /// same folder server-side).
    pub async fn set_track_cover(
        &self,
        apply_uris: Vec<String>,
        path: &str,
        notify: bool,
    ) -> Result<(gdk::Texture, gdk::Texture)> {
        if !apply_uris.is_empty() {
            let folder_uri = strip_filename_linux(apply_uris[0].as_str());
            self.clear_image(folder_uri.to_owned(), None).await?;
            let res = self
                .set_image(
                    apply_uris[0].to_owned(),
                    None,
                    Some(
                        apply_uris
                            .iter()
                            .skip(1)
                            .map(|s| s.to_owned())
                            .collect::<Vec<String>>(),
                    ),
                    path,
                )
                .await;

            if let (Ok(texs), true) = (res.as_ref(), notify) {
                // Fire once per key
                for uri in apply_uris {
                    self.get_cache_state()
                        .emit_texture("album-cover-set", &uri, &texs.0, &texs.1);
                }
            }

            res
        } else {
            Err(Error::EmptyInput)
        }
    }

    /// Clear both folder and per-track cover entries.
    pub async fn clear_album_cover(
        &self,
        folder_uri: &str,
        track_uris: Vec<String>,
        notify: bool,
    ) -> Result<()> {
        if let Ok(_) = self.clear_image(folder_uri.to_owned(), None).await {
            if notify {
                self.get_cache_state()
                    .emit_with_param("album-cover-cleared", &folder_uri);
            }
        }

        for uri in track_uris {
            if let Ok(_) = self.clear_image(uri.clone(), None).await {
                if notify {
                    self.get_cache_state()
                        .emit_with_param("album-cover-cleared", &uri);
                }
            }
        }
        Ok(())
    }

    pub async fn set_artist_avatar(
        &self,
        tag: String,
        path: &str,
        notify: bool,
    ) -> Result<(gdk::Texture, gdk::Texture)> {
        let res = self
            .set_image(tag.clone(), Some("avatar"), None, path)
            .await;

        if let (Ok(texs), true) = (res.as_ref(), notify) {
            // For updates, still notify via signals to update all widgets wherever they are.
            self.get_cache_state()
                .emit_texture("artist-avatar-set", &tag, &texs.0, &texs.1);
        }

        res
    }

    pub async fn clear_artist_avatar(&self, tag: String, notify: bool) -> Result<()> {
        let res = self.clear_image(tag.clone(), Some("avatar")).await;

        if let (Ok(_), true) = (res.as_ref(), notify) {
            self.get_cache_state()
                .emit_with_param("artist-avatar-cleared", &tag);
        }

        res
    }

    pub async fn set_playlist_cover(
        &self,
        playlist_name: String,
        path: &str,
    ) -> Result<(gdk::Texture, gdk::Texture)> {
        let res = self
            .set_image(playlist_name.clone(), Some("playlist"), None, path)
            .await;

        if let Ok(texs) = res.as_ref() {
            self.get_cache_state().emit_texture(
                "playlist-cover-set",
                &playlist_name,
                &texs.0,
                &texs.1,
            );
        }

        res
    }

    pub async fn clear_playlist_cover(&self, playlist_name: String) -> Result<()> {
        let res = self
            .clear_image(playlist_name.clone(), Some("playlist"))
            .await;

        if res.is_ok() {
            self.get_cache_state()
                .emit_with_param("playlist-cover-cleared", &playlist_name);
        }

        res
    }

    /// Function for getting & caching the latest album meta from local sources.
    /// Step 1: get both local and MPD-side last-updated timestamps.
    /// Step 2:
    ///   2a: if local is newer or MPD side is not available, return local version. Call site should show a sync button in this case.
    ///   2b: if MPD is newer or local side is not available, pull from MPD, save to local, then return with MetaSource::Mpd. Call site needs not do anything here.
    ///   2c: if both are available and equal (in sync), we'll read from local BUT return with MetaSource::Mpd, such that call site checks won't ask user to sync.
    async fn get_local_album_meta(
        &self,
        album: Arc<AlbumInfo>,
    ) -> Result<Option<(models::AlbumMeta, OffsetDateTime, models::MetaSource)>> {
        let filter_expr = album.get_filter_expression();

        let (mpd_ts, local_ts) = futures::join!(
            self.mpd_client
                .get_meta_last_modified("filter", filter_expr.clone()),
            // For reads we'll use threadpool instead of the queued asyncified (concurrent reads are okay)
            APP_THREAD_POOL
                .push_future(clone!(
                    #[strong]
                    album,
                    move || {
                        sqlite::get_album_meta_last_modified(
                            album.get_title(),
                            album.get_mbid(),
                            album.albumartists().next(),
                        )
                    }
                ))
                .expect("get_local_album_meta: threadpool error")
        );
        let mpd_ts = mpd_ts.ok().flatten();
        let local_ts = local_ts
            .expect("get_local_album_meta: threadpool error")
            .map_err(Error::Sqlite)?;

        // Handle case when both are None first; afterwards at least one side will be non-None and we can compare them directly.
        if local_ts.is_none() && mpd_ts.is_none() {
            Ok(None)
        } else {
            match local_ts.cmp(&mpd_ts) {
                cmp::Ordering::Greater => {
                    // 2a
                    APP_THREAD_POOL
                        .push_future(clone!(
                            #[strong]
                            album,
                            move || {
                                sqlite::get_album_meta(
                                    album.get_title(),
                                    album.get_mbid(),
                                    album.albumartists().next(),
                                )
                            }
                        ))
                        .expect("get_local_album_meta: threadpool error")
                        .await
                        .expect("get_local_album_meta: threadpool error")
                        .map(|om| om.map(|m| (m, local_ts.unwrap(), models::MetaSource::Local)))
                        .map_err(Error::Sqlite)
                }
                cmp::Ordering::Less => {
                    // 2b
                    let from_mpd = self
                        .mpd_client
                        .get_meta::<AlbumMeta>("filter", filter_expr)
                        .await
                        .map_err(Error::Client)?;

                    if let Some(meta) = from_mpd.to_owned() {
                        // Store locally (skip on error)
                        if let Err(e) = self
                            .local
                            .call(move |_| {
                                // Use mpd_ts such that future comparisons between this local copy and the MPD sticker version
                                // will be exactly equal (2c).
                                sqlite::write_album_meta(&album, &meta, mpd_ts, true)
                            })
                            .await
                        {
                            dbg!(e);
                        }
                    }
                    Ok(from_mpd.map(|m| (m, mpd_ts.unwrap(), models::MetaSource::Mpd)))
                }
                cmp::Ordering::Equal => {
                    // 2c
                    APP_THREAD_POOL
                        .push_future(clone!(
                            #[strong]
                            album,
                            move || {
                                sqlite::get_album_meta(
                                    album.get_title(),
                                    album.get_mbid(),
                                    album.albumartists().next(),
                                )
                            }
                        ))
                        .expect("get_local_album_meta: threadpool error")
                        .await
                        .expect("get_local_album_meta: threadpool error")
                        // Use MetaSource::Mpd to make it look like it's already backed up to MPD (well, it is)
                        .map(|om| om.map(|m| (m, local_ts.unwrap(), models::MetaSource::Mpd)))
                        .map_err(Error::Sqlite)
                }
            }
        }
    }

    pub async fn get_album_meta(
        &self,
        album: Arc<AlbumInfo>,
        external: bool,  // allow external fetching
        overwrite: bool, // overwrite existing with external if any (will also skip the exists check)
        window: Option<&EuphonicaWindow>,
    ) -> Result<Option<(models::AlbumMeta, OffsetDateTime, models::MetaSource)>> {
        if !(overwrite && external)
            && let Ok(Some(local_res)) = self.get_local_album_meta(album.clone()).await
        {
            return Ok(Some(local_res));
        }

        if external && (album.get_mbid().is_some() || album.albumartists().next().is_some()) {
            if !overwrite
                && let Ok(Some(local_res)) = self.get_local_album_meta(album.clone()).await
            {
                return Ok(Some(local_res));
            }
            if let Some(meta) = self
                .meta_providers
                .get_album_meta(album.as_ref(), None, window)
                .await
            {
                let ts =
                    sqlite::write_album_meta(&album, &meta, None, true).map_err(Error::Sqlite)?;
                Ok(Some((meta, ts, models::MetaSource::External)))
            } else {
                // Push an empty AlbumMeta to block further calls for this album.
                println!(
                    "No album meta could be found for {}. Pushing empty document...",
                    album.get_folder_uri()
                );
                sqlite::write_album_meta(&album, &models::AlbumMeta::from_key(&album), None, false)
                    .map_err(Error::Sqlite)?;
                Ok(None)
            }
        } else {
            Ok(None)
        }
    }

    /// Back up album metadata document to MPD sticker store.
    /// Uses `typ="filter"` with the album's filter expression as URI.
    /// We use two timestamps to resolve sync conflicts:
    /// - old_last_modified: the last-modified timestamp BEFORE local edits. This is compared against what's currently in the sticker DB.
    ///   Using the pre-edit timestamp facilitates detecting that we're attempting to push an edited version of an outdated copy as backup,
    ///   or other issues that may result in the local copy being generally outdated in itself. If no edit was performed (i.e. a manual sync),
    ///   use the same value as new_last_modified here.
    /// - new_last_modified: time of local edit. This will be the last_updated timestamp written to the sticker store if there is no conflict
    ///   or if overwrite_newer is true. The exact same value must then be stored in our local SQLite DB to keep it and MPD in sync.
    pub async fn backup_album_meta(
        &self,
        album: &AlbumInfo,
        meta: &models::AlbumMeta,
        old_last_modified: OffsetDateTime,
        overwrite_newer: bool,
        new_last_modified: OffsetDateTime,
    ) -> Result<()> {
        let filter_expr = album.get_filter_expression();

        if self
            .mpd_client
            .get_meta_last_modified("filter", filter_expr.clone())
            .await
            .is_ok_and(|maybe_mpdlm| {
                maybe_mpdlm.is_some_and(|mpd_last_modified| mpd_last_modified > old_last_modified)
            })
            && !overwrite_newer
        {
            return Err(Error::AlreadyExists);
        }
        self.mpd_client
            .set_meta::<AlbumMeta>("filter", filter_expr, meta, new_last_modified)
            .await
            .map_err(Error::Client)
    }

    pub fn set_album_meta(
        &self,
        album: &AlbumInfo,
        meta: &models::AlbumMeta,
        update_tags: bool,
    ) -> Result<OffsetDateTime> {
        sqlite::write_album_meta(album, meta, None, update_tags).map_err(Error::Sqlite)
    }

    pub fn set_album_tags(&self, folder_uri: &str, tags: &[models::Tag]) -> Result<()> {
        sqlite::write_album_tags(folder_uri, tags, sqlite::TagsInsertMode::Delsert)
            .map_err(Error::Sqlite)
    }

    pub fn get_album_tags(&self, folder_uri: &str) -> Result<Vec<models::Tag>> {
        sqlite::find_album_tags(folder_uri).map_err(Error::Sqlite)
    }

    /// Get the latest artist meta from local sources (with MPD/external fallback).
    /// Step 1: get both local and MPD-side last-updated timestamps via `get_local_artist_meta`.
    /// Step 2:
    ///   2a: if local is newer or MPD side is not available, return local version. Call site should show a sync button.
    ///   2b: if MPD is newer or local side is not available, return with MetaSource::Mpd. Call site needs not do anything.
    ///   2c: if both are available and equal (in sync), return with MetaSource::Mpd so call site checks won't ask user to sync.
    /// Step 3: if no local/MPD copy and `external` is true, fetch from external providers.
    pub async fn get_artist_meta(
        &self,
        artist: Arc<ArtistInfo>,
        external: bool,
        overwrite: bool,
        window: Option<&EuphonicaWindow>,
    ) -> Result<Option<(models::ArtistMeta, OffsetDateTime, models::MetaSource)>> {
        if !(overwrite && external)
            && let Ok(Some(local_res)) = self.get_local_artist_meta(artist.clone()).await
        {
            return Ok(Some(local_res));
        }

        if external {
            // Check again since after the above await another call might have fetched this.
            if !overwrite
                && let Ok(Some(local_res)) = self.get_local_artist_meta(artist.clone()).await
            {
                return Ok(Some(local_res));
            }
            if let Some(meta) = self
                .meta_providers
                .get_artist_meta(artist.as_ref(), None, window)
                .await
            {
                let ts = sqlite::write_artist_meta(&artist, &meta, true).map_err(Error::Sqlite)?;
                Ok(Some((meta, ts, models::MetaSource::External)))
            } else {
                // Push an empty ArtistMeta to block further calls for this artist.
                println!(
                    "No artist meta could be found for {}. Pushing empty document...",
                    &artist.name
                );
                sqlite::write_artist_meta(&artist, &models::ArtistMeta::from_key(&artist), false)
                    .map_err(Error::Sqlite)?;
                Ok(None)
            }
        } else {
            Ok(None)
        }
    }

    /// Back up artist metadata document to MPD sticker store.
    /// Uses `typ="filter"` with the artist's filter expression as URI.
    /// See `backup_album_meta` for conflict resolution details.
    pub async fn backup_artist_meta(
        &self,
        artist: &ArtistInfo,
        meta: &models::ArtistMeta,
        old_last_modified: OffsetDateTime,
        overwrite_newer: bool,
        new_last_modified: OffsetDateTime,
    ) -> Result<()> {
        let filter_expr = artist.get_filter_expression();

        if self
            .mpd_client
            .get_meta_last_modified("filter", filter_expr.clone())
            .await
            .is_ok_and(|maybe_mpdlm| {
                maybe_mpdlm.is_some_and(|mpd_last_modified| mpd_last_modified > old_last_modified)
            })
            && !overwrite_newer
        {
            return Err(Error::AlreadyExists);
        }
        self.mpd_client
            .set_meta::<models::ArtistMeta>("filter", filter_expr, meta, new_last_modified)
            .await
            .map_err(Error::Client)
    }

    /// Get the latest artist meta from local sources with 3-way timestamp comparison.
    /// Mirrors `get_local_album_meta` but uses `typ="filter"` and filter expression as URI.
    async fn get_local_artist_meta(
        &self,
        artist: Arc<ArtistInfo>,
    ) -> Result<Option<(models::ArtistMeta, OffsetDateTime, models::MetaSource)>> {
        let name = artist.name.to_owned();
        let mbid = artist.mbid.clone();
        let filter_expr = artist.get_filter_expression();

        let (mpd_ts, local_ts) = futures::join!(
            self.mpd_client
                .get_meta_last_modified("filter", filter_expr.clone()),
            APP_THREAD_POOL
                .push_future(move || {
                    sqlite::get_artist_meta_last_modified(&name, mbid.as_deref())
                })
                .expect("get_local_artist_meta: threadpool error")
        );
        let mpd_ts = mpd_ts.ok().flatten();
        let local_ts = local_ts
            .expect("get_local_artist_meta: threadpool error")
            .map_err(Error::Sqlite)?;

        // Handle case when both are None first; afterwards at least one side will be non-None and we can compare them directly.
        if local_ts.is_none() && mpd_ts.is_none() {
            Ok(None)
        } else {
            match local_ts.cmp(&mpd_ts) {
                cmp::Ordering::Greater => {
                    let name = artist.name.to_owned();
                    let mbid = artist.mbid.clone();
                    APP_THREAD_POOL
                        .push_future(move || sqlite::get_artist_meta(&name, mbid.as_deref()))
                        .expect("get_local_artist_meta: threadpool error")
                        .await
                        .expect("get_local_artist_meta: threadpool error")
                        .map(|om| om.map(|m| (m, local_ts.unwrap(), models::MetaSource::Local)))
                        .map_err(Error::Sqlite)
                }
                cmp::Ordering::Less => {
                    // MPD newer => pull from MPD, save to SQLite, return MetaSource::Mpd
                    let filter_expr = artist.get_filter_expression();
                    let from_mpd = self
                        .mpd_client
                        .get_meta::<models::ArtistMeta>("filter", filter_expr)
                        .await
                        .map_err(Error::Client)?;

                    if let Some(meta) = from_mpd.as_ref() {
                        let to_local = meta.clone();
                        if let Err(e) = self
                            .local
                            .call(move |_| sqlite::write_artist_meta(&artist, &to_local, true))
                            .await
                        {
                            dbg!(e);
                        }
                    }
                    Ok(from_mpd.map(|m| (m, mpd_ts.unwrap(), models::MetaSource::Mpd)))
                }
                cmp::Ordering::Equal => {
                    // In sync
                    let name = artist.name.to_owned();
                    let mbid = artist.mbid.clone();
                    APP_THREAD_POOL
                        .push_future(move || sqlite::get_artist_meta(&name, mbid.as_deref()))
                        .expect("get_local_artist_meta: threadpool error")
                        .await
                        .expect("get_local_artist_meta: threadpool error")
                        // Use MetaSource::Mpd to make it look like it's already backed up to MPD (well, it is)
                        .map(|om| om.map(|m| (m, local_ts.unwrap(), models::MetaSource::Mpd)))
                        .map_err(Error::Sqlite)
                }
            }
        }
    }

    pub fn set_artist_meta(
        &self,
        artist: &ArtistInfo,
        meta: &models::ArtistMeta,
        update_tags: bool,
    ) -> Result<OffsetDateTime> {
        sqlite::write_artist_meta(artist, meta, update_tags).map_err(Error::Sqlite)
    }

    pub fn set_artist_tags(&self, name: &str, tags: &[models::Tag]) -> Result<()> {
        sqlite::write_artist_tags(name, tags, sqlite::TagsInsertMode::Delsert)
            .map_err(Error::Sqlite)
    }

    pub fn get_artist_tags(&self, name: &str) -> Result<Vec<models::Tag>> {
        sqlite::find_artist_tags(name).map_err(Error::Sqlite)
    }

    /// Try to get an avatar for the given artist.
    /// Returns a gdk::Texture from cache if available.
    /// Failing that, we'll search local storage.
    /// Still failing that, if `external` is true, it will try to get one from external providers.
    pub async fn get_artist_avatar(
        self: Rc<Self>,
        artist: Arc<ArtistInfo>,
        thumbnail: bool,
        external: bool,
    ) -> Result<Option<Texture>> {
        // First try to get from cache, then from local storage
        let name = artist.name.to_owned();
        let mut failed_before = false;
        match APP_THREAD_POOL
            .push_future(move || get_image_internal(&name, Some("avatar"), thumbnail))
            .expect("get_artist_avatar: threadpool error")
            .await
            .expect("get_artist_avatar: threadpool error")
        {
            Ok(Some(tex)) => {
                return Ok(Some(tex));
            }
            Ok(None) => {}
            Err(Error::PriorFailure) => {
                failed_before = true;
            }
            Err(e) => {
                return Err(e);
            }
        }
        let artist = artist.to_owned();

        // Failing the above, ask external providers
        if external
            && !failed_before
            && let Some((meta, _, _)) = self
                .get_artist_meta(artist.clone(), true, false, None)
                .await?
        {
            return self
                .external
                .call(move |_| {
                    download_image_from_provider(
                        &artist.name,
                        Some("avatar"),
                        &meta.image,
                        thumbnail,
                        None,
                    )
                })
                .await;
        }

        Ok(None)
    }

    /// Try to get a logo image for the given artist, downloaded from
    /// `logo_url` (typically sourced from TheAudioDB) and cached on disk.
    /// The returned texture preserves alpha (logos are usually transparent).
    pub async fn get_artist_logo(
        self: Rc<Self>,
        name: String,
        logo_url: String,
    ) -> Result<Option<Texture>> {
        APP_THREAD_POOL
            .push_future(move || get_artist_logo_internal(&name, &logo_url))
            .expect("get_artist_logo: threadpool error")
            .await
            .expect("get_artist_logo: threadpool error")
    }

    pub async fn get_playlist_cover(
        &self,
        playlist_name: String,
        is_dynamic_playlist: bool,
        thumbnail: bool,
    ) -> Result<Option<gdk::Texture>> {
        APP_THREAD_POOL
            .push_future(move || {
                let prefix = Some(if is_dynamic_playlist {
                    "dynamic_playlist"
                } else {
                    "playlist"
                });
                get_image_internal(&playlist_name, prefix, thumbnail)
            })
            .expect("get_playlist_cover: threadpool error")
            .await
            .expect("get_playlist_cover: threadpool error")
    }

    pub async fn insert_dynamic_playlist(
        &self,
        dp: DynamicPlaylist,
        cover_action: ImageAction,
        overwrite_name: Option<String>,
    ) -> Result<()> {
        let new_name = dp.name.to_owned();
        let current_cover_key = overwrite_name.clone().unwrap_or_else(|| new_name.clone());
        let is_clear = matches!(cover_action, ImageAction::Clear);
        let cover_action = cover_action.clone();
        let res = self
            .local
            .call(move |_| -> Result<Option<(Texture, Texture)>> {
                // If updating an existing DP, use old name first. SQLite code will migrate it for us.
                let should_overwrite = overwrite_name.is_some();
                let current_cover_key = overwrite_name.unwrap_or_else(|| dp.name.to_owned());
                let new_cover_result: Option<(Texture, Texture)> = match cover_action {
                    ImageAction::Clear => {
                        clear_image_internal(&current_cover_key, Some("dynamic_playlist"))?;
                        None
                    }
                    ImageAction::New(path) => Some(set_image_internal(
                        &current_cover_key,
                        Some("dynamic_playlist"),
                        None,
                        &path,
                    )?),
                    _ => None,
                };

                sqlite::insert_dynamic_playlist(
                    &dp,
                    if should_overwrite {
                        Some(&current_cover_key)
                    } else {
                        None
                    },
                )
                .map_err(Error::Sqlite)?;

                Ok(new_cover_result)
            })
            .await?;

        if let Some(texs) = res {
            // After sqlite::insert_dynamic_playlist, the cover key is always dp.name
            // (the migration renames old_key -> new_key). Emit under the new name.
            self.get_cache_state().emit_texture(
                "dynamic-playlist-cover-set",
                &new_name,
                &texs.0,
                &texs.1,
            );
        } else if is_clear {
            self.get_cache_state()
                .emit_with_param("dynamic-playlist-cover-cleared", &current_cover_key);
        }

        Ok(())
    }

    pub async fn get_lyrics(
        &self,
        song: Arc<SongInfo>,
        external: bool,
        overwrite: bool, // only effective when external == true
        window: Option<&EuphonicaWindow>,
    ) -> Result<Option<Lyrics>> {
        if !overwrite & !external {
            match self
                .local
                .call(clone!(
                    #[strong]
                    song,
                    move |_| sqlite::find_lyrics(&song.file)
                ))
                .await
            {
                Ok(Some(lyrics)) => {
                    return Ok(Some(lyrics));
                }
                Ok(None) => {
                    // Nothing found (haven't tried) => allow function to continue
                }
                Err(e) => {
                    // Includes the "do not retry case". Caller of get_lyrics() should display a "re-fetch" button.
                    return Err(Error::Sqlite(e));
                }
            }
        }

        if external {
            println!("Fetching new lyrics...");
            let res = self.meta_providers.get_lyrics(song.clone(), window).await;
            sqlite::write_lyrics(&song, res.as_ref()).map_err(Error::Sqlite)?;
            Ok(res)
        } else {
            Ok(None)
        }
    }

    pub async fn clear_image_cache(&self) -> Result<()> {
        self.local
            .call(move |_| sqlite::clear_all_images().map_err(Error::Sqlite))
            .await
    }
}
