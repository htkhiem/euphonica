//! Secrets that Euphonica keeps in the system credential store (Secret Service).
//!
//! Everything lives under a single libsecret schema (our application ID), with the
//! individual secrets told apart by a `type` attribute. That means one keyring entry
//! per `SecretKind`, all of them clearly attributed to Euphonica in credential store
//! front-ends such as Seahorse.

use gtk::{gio::Cancellable, glib::Error as GError};
use libsecret::*;
use std::collections::HashMap;

use crate::config::APPLICATION_ID;

/// A secret Euphonica stores on the user's behalf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKind {
    /// Password used to authenticate with MPD.
    MpdPassword,
    /// API key used by the Last.fm metadata provider.
    LastfmApiKey,
    /// API key used by TheAudioDB metadata provider.
    TheAudioDbApiKey,
}

impl SecretKind {
    /// The `type` attribute value identifying this secret within our schema.
    ///
    /// These end up in the keyring itself, so changing one orphans every secret
    /// already stored under the old value.
    fn attribute(&self) -> &'static str {
        match self {
            Self::MpdPassword => "mpd",
            Self::LastfmApiKey => "lastfm",
            Self::TheAudioDbApiKey => "theaudiodb",
        }
    }

    /// Label shown for this secret by credential store front-ends.
    fn label(&self) -> &'static str {
        match self {
            Self::MpdPassword => "Euphonica MPD password",
            Self::LastfmApiKey => "Euphonica Last.fm API key",
            Self::TheAudioDbApiKey => "Euphonica TheAudioDB API key",
        }
    }
}

fn get_schema() -> Schema {
    let mut attributes = HashMap::new();
    attributes.insert("type", SchemaAttributeType::String);

    Schema::new(APPLICATION_ID, SchemaFlags::NONE, attributes)
}

fn get_attributes(kind: SecretKind) -> HashMap<&'static str, &'static str> {
    let mut attributes = HashMap::new();
    attributes.insert("type", kind.attribute());

    attributes
}

/// Look a secret up, blocking the calling thread until the credential store replies.
///
/// Only use this off the main thread. An error here means the credential store itself
/// could not be reached (no running secret service, locked keyring, etc), as opposed to
/// `Ok(None)`, which means it replied but has nothing stored for this secret.
pub fn get_secret(kind: SecretKind) -> Result<Option<String>, GError> {
    match libsecret::password_lookup_sync(
        Some(&get_schema()),
        get_attributes(kind),
        Cancellable::NONE,
    )
    .map(|gs| gs.map(|gs| gs.to_string()))
    {
        Ok(res) => Ok(res),
        Err(ge) => Err(dbg!(ge)),
    }
}

/// Look a secret up without blocking.
pub async fn get_secret_async(kind: SecretKind) -> Result<Option<String>, GError> {
    match libsecret::password_lookup_future(Some(&get_schema()), get_attributes(kind)).await {
        Ok(secret) => Ok(secret.map(|gs| gs.as_str().to_owned())),
        Err(ge) => {
            // Raised when there is no secret service at all. Treat it the same as an
            // empty credential store, since there is nothing for the user to unlock.
            if ge.message().eq("The name is not activatable") {
                Ok(None)
            } else {
                Err(dbg!(ge))
            }
        }
    }
}

/// Store a secret, or clear it from the credential store when given `None`.
pub async fn set_secret(kind: SecretKind, value: Option<&str>) -> Result<(), GError> {
    let schema = get_schema();
    let attributes = get_attributes(kind);

    if let Some(value) = value {
        match libsecret::password_store_future(Some(&schema), attributes, None, kind.label(), value)
            .await
        {
            Ok(()) => Ok(()),
            Err(ge) => Err(dbg!(ge)),
        }
    } else {
        match libsecret::password_clear_future(Some(&schema), attributes).await {
            Ok(()) => Ok(()),
            Err(ge) => Err(dbg!(ge)),
        }
    }
}
