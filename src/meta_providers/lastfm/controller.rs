extern crate bson;

use std::time::SystemTime;

use gtk::prelude::*;
use reqwest::{blocking::Client, header::USER_AGENT};

use super::models::{LastfmAlbumResponse, LastfmArtistResponse};
use super::{
    super::{MetadataProvider, models, prelude::*},
    PROVIDER_KEY,
};
use crate::{
    config::APPLICATION_USER_AGENT,
    meta_providers::{
        base::{AlbumKey, ArtistKey},
        lastfm::models::LastfmErrorResponse,
    },
    secrets::{SecretKind, get_secret},
    utils::meta_provider_settings,
};
use mpd::song::Song as SongInfo;

pub const API_ROOT: &str = "http://ws.audioscrobbler.com/2.0";

/// Read the Last.fm API key from the credential store.
///
/// Returns None both when no key has been configured and when the credential store
/// could not be reached, since neither case leaves us able to make a request. These
/// providers always run on their own thread, so blocking on the lookup is fine.
fn get_api_key() -> Option<String> {
    match get_secret(SecretKind::LastfmApiKey) {
        Ok(maybe_key) => maybe_key.filter(|key| !key.is_empty()),
        Err(e) => {
            println!("[Last.fm] Unable to read the API key from the credential store: {e}");
            None
        }
    }
}

pub struct LastfmWrapper {
    client: Client,
    last_request_time: SystemTime,
}

impl MetadataProvider for LastfmWrapper {
    fn new() -> Self {
        Self {
            client: Client::new(),
            last_request_time: SystemTime::now(),
        }
    }

    /// Get album metadata from Last.fm.
    fn get_album_meta(
        &mut self,
        key: &mut AlbumKey,
        existing: Option<models::AlbumMeta>,
    ) -> MetadataResult<Option<models::AlbumMeta>> {
        if meta_provider_settings(PROVIDER_KEY).boolean("enabled") {
            // get_lastfm will only return Some(resp) if status code is 200
            // Bail out if there is no API key specified.
            if let Some(api_key) = get_api_key() {
                let mut params: Vec<(&str, &str)> = Vec::new();
                if let Some(id) = key.mbid.as_ref() {
                    params.push(("mbid", id));
                } else if let (name, Some(artist)) = (&key.title, &key.albumartist) {
                    params.push(("album", name));
                    params.push(("artist", artist));
                } else {
                    return Err(MetadataError::InsufficientKey(existing));
                }
                sleep_between_requests(self.last_request_time);
                println!("[Last.fm] Calling `album.getInfo` with query {params:?}");
                self.last_request_time = SystemTime::now();
                let mut res = self
                    .client
                    .get(API_ROOT)
                    .query(&[
                        ("format", "json"),
                        ("method", "album.getInfo"),
                        ("api_key", api_key.as_ref()),
                    ])
                    .query(&params)
                    .header(USER_AGENT, APPLICATION_USER_AGENT)
                    .send();
                if res.is_ok() {
                    res = res.unwrap().error_for_status();
                }
                match res {
                    Ok(response) => {
                        // Might still be a Last.fm error
                        if let Ok(text) = response.text() {
                            match serde_json::from_str::<LastfmAlbumResponse>(&text) {
                                Ok(parsed) => {
                                    // Some preprocessing is needed.
                                    // Might have to put the mbid back in, as Last.fm won't return
                                    // it if we queried using it in the first place.
                                    let mut new: models::AlbumMeta = parsed.album.into();
                                    if let Some(id) = key.mbid.as_ref() {
                                        new.mbid = Some(id.to_owned());
                                    }
                                    // Override album & artist names in case the returned values
                                    // are slightly different (casing, apostrophes, etc.), else
                                    // we won't be able to query it back using our own tags.
                                    if let Some(artist) = &key.albumartist {
                                        new.artist = Some(artist.to_owned());
                                    }
                                    if new.name != key.title {
                                        new.name = key.title.to_owned();
                                    }
                                    // If there is existing data, merge new data to it
                                    Ok(Some(if let Some(old) = existing {
                                        old.merge(new)
                                    } else {
                                        new
                                    }))
                                }
                                Err(_) => {
                                    match serde_json::from_str::<LastfmErrorResponse>(&text) {
                                        Ok(err_resp) => match err_resp.error {
                                            29 => Err(MetadataError::RateLimit(existing)),
                                            4 | 9 | 10 | 26 => {
                                                Err(MetadataError::Credential(existing))
                                            }
                                            11 | 16 => Err(MetadataError::Temporary(existing)),
                                            _ => Err(MetadataError::Other(existing)),
                                        },
                                        Err(_) => Err(MetadataError::Parse(existing)),
                                    }
                                }
                            }
                        } else {
                            Err(MetadataError::Parse(existing))
                        }
                    }
                    Err(e) => Err(MetadataError::Reqwest(existing, e)),
                }
            } else {
                Err(MetadataError::Credential(existing))
            }
        } else {
            Ok(existing)
        }
    }

    /// Get artist metadata from Last.fm.
    /// Note that Last.fm no longer supports fetching artist images (URLs will always return
    /// a white star on grey background placeholder). For this reason, we will not parse
    /// artist image URLs.
    fn get_artist_meta(
        &mut self,
        key: &mut ArtistKey,
        existing: std::option::Option<models::ArtistMeta>,
    ) -> MetadataResult<Option<models::ArtistMeta>> {
        if meta_provider_settings(PROVIDER_KEY).boolean("enabled") {
            // get_lastfm will only return Some(resp) if status code is 200
            // Bail out if there is no API key specified.
            if let Some(api_key) = get_api_key() {
                let mut params: Vec<(&str, &str)> = Vec::new();
                if let Some(id) = key.mbid.as_ref() {
                    params.push(("mbid", id));
                } else {
                    params.push(("artist", &key.name))
                }
                sleep_between_requests(self.last_request_time);
                println!("[Last.fm] Calling `artist.getInfo` with query {params:?}");
                self.last_request_time = SystemTime::now();
                let mut res = self
                    .client
                    .get(API_ROOT)
                    .query(&[
                        ("format", "json"),
                        ("method", "artist.getinfo"),
                        ("api_key", api_key.as_ref()),
                    ])
                    .query(&params)
                    .header(USER_AGENT, APPLICATION_USER_AGENT)
                    .send();

                if res.is_ok() {
                    res = res.unwrap().error_for_status();
                }
                match res {
                    Ok(response) => {
                        // Might still be a Last.fm error
                        if let Ok(text) = response.text() {
                            match serde_json::from_str::<LastfmArtistResponse>(&text) {
                                Ok(parsed) => {
                                    // Some preprocessing is needed.
                                    // Might have to put the mbid back in, as Last.fm won't return
                                    // it if we queried using it in the first place.
                                    let mut new: models::ArtistMeta = parsed.artist.into();
                                    if let Some(id) = key.mbid.as_ref() {
                                        new.mbid = Some(id.to_owned());
                                    }
                                    // Override artist name in case the returned values
                                    // are slightly different (casing, apostrophes, etc.), else
                                    // we won't be able to query it back using our own tags.
                                    if new.name != key.name {
                                        new.name = key.name.to_owned();
                                    }
                                    Ok(Some(if let Some(old) = existing {
                                        old.merge(new)
                                    } else {
                                        new
                                    }))
                                }
                                Err(_) => {
                                    match serde_json::from_str::<LastfmErrorResponse>(&text) {
                                        Ok(err_resp) => match err_resp.error {
                                            29 => Err(MetadataError::RateLimit(existing)),
                                            4 | 9 | 10 | 26 => {
                                                Err(MetadataError::Credential(existing))
                                            }
                                            11 | 16 => Err(MetadataError::Temporary(existing)),
                                            _ => Err(MetadataError::Other(existing)),
                                        },
                                        Err(_) => Err(MetadataError::Parse(existing)),
                                    }
                                }
                            }
                        } else {
                            Err(MetadataError::Parse(existing))
                        }
                    }
                    Err(e) => Err(MetadataError::Reqwest(existing, e)),
                }
            } else {
                Err(MetadataError::Credential(existing))
            }
        } else {
            Ok(existing)
        }
    }

    /// Last.fm does not provide lyrics.
    fn get_lyrics(&mut self, _key: &SongInfo) -> MetadataResult<Option<models::Lyrics>> {
        Ok(None)
    }
}
