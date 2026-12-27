extern crate bson;
extern crate rusqlite;

use std::{io::Cursor, str::FromStr};

use crate::{
    common::{
        AlbumInfo, ArtistInfo, DynamicPlaylist, INodeType,
        dynamic_playlist::{AutoRefresh, Ordering, Rule},
        inode::INodeInfo,
    },
    meta_providers::models::{AlbumMeta, ArtistMeta, Lyrics, LyricsParseError, Tag},
    utils::{
        format_datetime_local_tz, get_doc_cache_path, get_image_cache_path, strip_filename_linux,
    },
};
use mpd::Song as SongInfo;
use once_cell::sync::Lazy;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{Error as SqliteError, OptionalExtension, Result, Row, params};
use rustc_hash::FxHashSet;
use time::OffsetDateTime;

pub static SQLITE_POOL: Lazy<r2d2::Pool<SqliteConnectionManager>> = Lazy::new(|| {
    let manager = SqliteConnectionManager::file(get_doc_cache_path());
    let pool = r2d2::Pool::new(manager).unwrap();
    let conn = pool.get().unwrap();
    // Init schema & indices
    // Migrations
    loop {
        let user_version = conn
            .prepare("pragma user_version")
            .unwrap()
            .query_row([], |r| Ok(r.get::<usize, i32>(0)))
            .unwrap()
            .unwrap();

        println!("Local metadata DB version: {user_version}");
        match user_version {
            5 => {
                break;
            }
            4 => {
                let conn = &conn;
                // Create tag tables
                conn.execute_batch(
                    "create table if not exists `album_tags` (
    `folder_uri` VARCHAR not null,
    `tag` VARCHAR not null,
    `count` INTEGER not null default 1,
    `link` VARCHAR null,
    `last_modified` DATETIME not null default CURRENT_TIMESTAMP,
    `set_by_user` INTEGER not null default 0,
    primary key(`folder_uri`, `tag`)
);
create index if not exists `idx_album_tags_folder` on `album_tags` (
    `folder_uri`
);

create table if not exists `artist_tags` (
    `name` VARCHAR not null,
    `tag` VARCHAR not null,
    `count` INTEGER not null default 1,
    `link` VARCHAR null,
    `last_modified` DATETIME not null default CURRENT_TIMESTAMP,
    `set_by_user` INTEGER not null default 0,
    primary key(`name`, `tag`)
);
create index if not exists `idx_artist_tags_name` on `artist_tags` (
    `name`
);",
                )
                .expect("Unable to create tag tables");

                // Extract tags from existing album metadata blobs
                let albums: Vec<(String, Vec<u8>)> = conn
                    .prepare("select folder_uri, data from albums")
                    .unwrap()
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect();

                for (folder_uri, data) in albums {
                    let mut reader = Cursor::new(data);
                    if let Ok(meta) = bson::deserialize_from_document::<AlbumMeta>(
                        bson::Document::from_reader(&mut reader).unwrap_or_default(),
                    ) {
                        for tag in meta.tags {
                            conn.execute(
                                "insert into album_tags (folder_uri, tag, count, link, set_by_user) values (?1, ?2, ?3, ?4, 0)",
                                params![
                                    &folder_uri,
                                    &tag.name,
                                    tag.count.unwrap_or(1),
                                    tag.url.as_deref(),
                                ],
                            ).ok();
                        }
                    }
                }

                // Extract tags from existing artist metadata blobs
                let artists: Vec<(String, Vec<u8>)> = conn
                    .prepare("select name, data from artists")
                    .unwrap()
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect();

                for (name, data) in artists {
                    let mut reader = Cursor::new(data);
                    if let Ok(meta) = bson::deserialize_from_document::<ArtistMeta>(
                        bson::Document::from_reader(&mut reader).unwrap_or_default(),
                    ) {
                        for tag in meta.tags {
                            conn.execute(
                                "insert into artist_tags (name, tag, count, link, set_by_user) values (?1, ?2, ?3, ?4, 0)",
                                params![
                                    &name,
                                    &tag.name,
                                    tag.count.unwrap_or(1),
                                    tag.url.as_deref(),
                                ],
                            ).ok();
                        }
                    }
                }

                conn.execute_batch("pragma user_version = 5;")
                    .expect("Unable to set DB version to 5");
                break;
            }
            3 => {
                conn.execute_batch(
                    "create table if not exists `queries` (
    `name` VARCHAR not null,
    `cover_name` VARCHAR null,
    `last_modified` DATETIME not null,
    `last_queued` DATETIME null,
    `play_count` INTEGER not null,
    `bson` BLOB not null,
    `last_refresh` DATETIME null,
    `auto_refresh` VARCHAR not null,
    `limit` INTEGER null,
    primary key(`name`)
);
create unique index if not exists `query_key` on `queries` (
    `name`
);

create table if not exists `query_results` (
    `query_name` VARCHAR not null,
    `uri` VARCHAR not null
);
create index if not exists `query_results_key` on `query_results` (
    `query_name`
);

pragma user_version = 4;",
                )
                .expect("Unable to migrate DB version 3 to 4");
            }
            2 => {
                conn.execute_batch(
                    "alter table albums_history add column mbid varchar null;
alter table albums_history add column artist varchar null;
pragma user_version = 3;
",
                )
                .expect("Unable to migrate DB version 2 to 3");
            }
            1 => {
                conn.execute_batch(
                    "pragma journal_mode=WAL;
pragma user_version = 2;",
                )
                .expect("Unable to migrate DB version 1 to 2");
            }
            0 => {
                // Check if we're starting from nothing
                match conn.query_row(
                    "select name from sqlite_master where type='table' and name='albums'",
                    [],
                    |row| row.get::<usize, String>(0),
                ) {
                    Ok(_) => {
                        // Migrate album table schema: album table now accepts non-unique folder URIs
                        conn.execute_batch(
                            "begin;
-- SQLite doesn't allow dropping a constraint so, so we'll have to recreate the table
alter table albums rename to old_albums;
-- Note: the 'folder_uri' no longer has the primary key or unique constraint here.
create table if not exists `albums` (
    `folder_uri` varchar not null,
    `mbid` varchar null unique,
    `title` varchar not null,
    `artist` varchar null,
    `last_modified` datetime not null,
    `data` blob not null
);

-- Copy
insert into albums (folder_uri, mbid, title, artist, last_modified, data)
select folder_uri, mbid, title, artist, last_modified, data
from old_albums;

-- Drop old table and both indices
drop table old_albums;
drop index if exists album_mbid;
drop index if exists album_name;

-- Reindex
create unique index if not exists `album_mbid` on `albums` (
    `mbid`
);
create unique index if not exists `album_name` on `albums` (
    `title`, `artist`
);

-- Create new tables
create table if not exists `songs_history` (
    `id` INTEGER not null,
    `uri` VARCHAR not null,
    `timestamp` DATETIME not null,
    primary key(`id`)
);
create index if not exists `song_history_last` on `songs_history` (`uri`, `timestamp` desc);

create table if not exists `artists_history` (
    `id` INTEGER not null,
    `name` VARCHAR not null,
    `timestamp` DATETIME not null,
    primary key(`id`)
);
create index if not exists `artists_history_last` on `artists_history` (`name`, `timestamp` desc);

create table if not exists `albums_history` (
    `id` INTEGER not null,
    `title` VARCHAR not null,
    `timestamp` DATETIME not null,
    primary key(`id`)
);
create index if not exists `albums_history_last` on `albums_history` (`title`, `timestamp` desc);

create table if not exists `images` (
    `key` VARCHAR not null,
    `is_thumbnail` INTEGER not null,
    `filename` VARCHAR not null,
    `last_modified` DATETIME not null,
    primary key (`key`, `is_thumbnail`)
);
create unique index if not exists `image_key` on `images` (
    `key`,
    `is_thumbnail`
);

pragma user_version = 1;
end;",
                        )
                        .expect("Unable to migrate DB version 0 to 1");
                    }
                    Err(SqliteError::QueryReturnedNoRows) => {
                        // Starting from scratch
                        println!("Initialising local metadata DB...");
                        conn.execute_batch(
                            "begin;
create table if not exists `albums` (
    `folder_uri` VARCHAR not null,
    `mbid` VARCHAR null unique,
    `title` VARCHAR not null,
    `artist` VARCHAR null,
    `last_modified` DATETIME not null,
    `data` BLOB not null
);
create unique index if not exists `album_mbid` on `albums` (
    `mbid`
);
create unique index if not exists `album_name` on `albums` (
    `title`, `artist`
);

create table if not exists `artists` (
    `name` VARCHAR not null unique,
    `mbid` VARCHAR null unique,
    `last_modified` DATETIME not null,
    `data` BLOB not null,
    primary key (`name`)
);
create unique index if not exists `artist_mbid` on `artists` (`mbid`);
create unique index if not exists `artist_name` on `artists` (`name`);

create table if not exists `songs` (
    `uri` VARCHAR not null unique,
    `lyrics` VARCHAR not null,
    `synced` BOOL not null,
    `last_modified` DATETIME not null,
    primary key(`uri`)
);
create unique index if not exists `song_uri` on `songs` (`uri`);

create table if not exists `songs_history` (
    `id` INTEGER not null,
    `uri` VARCHAR not null,
    `timestamp` DATETIME not null,
    primary key(`id`)
);
create index if not exists `song_history_last` on `songs_history` (`uri`, `timestamp` desc);

create table if not exists `artists_history` (
    `id` INTEGER not null,
    `name` VARCHAR not null,
    `timestamp` DATETIME not null,
    primary key(`id`)
);
create index if not exists `artists_history_last` on `artists_history` (`name`, `timestamp` desc);

create table if not exists `albums_history` (
    `id` INTEGER not null,
    `title` VARCHAR not null,
    `mbid` VARCHAR null,
    `artist` VARCHAR null,
    `timestamp` DATETIME not null,
    primary key(`id`)
);
create index if not exists `albums_history_last` on `albums_history` (`title`, `timestamp` desc);

create table if not exists `images` (
    `key` VARCHAR not null,
    `is_thumbnail` INTEGER not null,
    `filename` VARCHAR not null,
    `last_modified` DATETIME not null,
    primary key (`key`, `is_thumbnail`)
);
create unique index if not exists `image_key` on `images` (
    `key`,
    `is_thumbnail`
);

create table if not exists `queries` (
    `name` VARCHAR not null,
    `cover_name` VARCHAR null,
    `last_modified` DATETIME not null,
    `last_queued` DATETIME null,
    `play_count` INTEGER not null,
    `bson` BLOB not null,
    `last_refresh` DATETIME null,
    `auto_refresh` VARCHAR not null,
    `limit` INTEGER null,
    primary key(`name`)
);
create unique index if not exists `query_key` on `queries` (
    `name`
);

create table if not exists `query_results` (
    `query_name` VARCHAR not null,
    `uri` VARCHAR not null
);
create index if not exists `query_results_key` on `query_results` (
    `query_name`
);

create table if not exists `album_tags` (
    `folder_uri` VARCHAR not null,
    `tag` VARCHAR not null,
    `count` INTEGER not null default 1,
    `link` VARCHAR null,
    `last_modified` DATETIME not null default CURRENT_TIMESTAMP,
    `set_by_user` INTEGER not null default 0,
    primary key(`folder_uri`, `tag`)
);
create index if not exists `idx_album_tags_folder` on `album_tags` (
    `folder_uri`
);

create table if not exists `artist_tags` (
    `name` VARCHAR not null,
    `tag` VARCHAR not null,
    `count` INTEGER not null default 1,
    `link` VARCHAR null,
    `last_modified` DATETIME not null default CURRENT_TIMESTAMP,
    `set_by_user` INTEGER not null default 0,
    primary key(`name`, `tag`)
);
create index if not exists `idx_artist_tags_name` on `artist_tags` (
    `name`
);

pragma journal_mode=WAL;
pragma user_version = 5;
end;
",
                        )
                        .expect("Unable to init metadata SQLite DB");
                    }
                    e => {
                        panic!("SQLite database error: {e:?}");
                    }
                }
            }
            _ => {}
        }
    }

    pool
});

#[derive(Debug)]
pub enum Error {
    BytesToDoc,
    DocToObject,
    ObjectToDoc(bson::error::Error),
    DocToBytes(bson::error::Error),
    Db(SqliteError),
    Pool(r2d2::Error),
    InsufficientKey,
    KeyAlreadyExists,
    Filesystem,
    DoNotRetry, // Empty placeholder found, don't do it again
}

#[derive(Debug, Copy, Clone, Default)]
pub enum TagsInsertMode {
    /// Do not remove existing tags
    #[default]
    Append,
    /// Remove all existing tags before writing new ones
    Delsert,
    /// Only remove metadata-supplied tags before writing. Useful for refreshing
    ///  metadata without affecting user-set tags.
    DelsertMetaSupplied,
}

impl From<SqliteError> for Error {
    fn from(value: rusqlite::Error) -> Self {
        Self::Db(value)
    }
}

pub struct AlbumMetaRow {
    // folder_uri: String,
    // mbid: Option<String>,
    // title: String,
    // artist: Option<String>,
    // last_modified: OffsetDateTime,
    data: Vec<u8>, // BSON
}

impl TryInto<AlbumMeta> for AlbumMetaRow {
    type Error = Error;
    fn try_into(self) -> Result<AlbumMeta, Self::Error> {
        let mut reader = Cursor::new(self.data);
        bson::deserialize_from_document(
            bson::Document::from_reader(&mut reader).map_err(|_| Error::BytesToDoc)?,
        )
        .map_err(|_| Error::DocToObject)
    }
}

impl TryFrom<&Row<'_>> for AlbumMetaRow {
    type Error = SqliteError;
    fn try_from(row: &Row) -> std::result::Result<Self, Self::Error> {
        Ok(Self {
            // folder_uri: row.get(0)?,
            // mbid: row.get(1)?,
            // title: row.get(2)?,
            // artist: row.get(3)?,
            // last_modified: row.get(4)?,
            data: row.get(0)?,
        })
    }
}

pub struct ArtistMetaRow {
    // name: String,
    // mbid: Option<String>,
    // last_modified: OffsetDateTime,
    data: Vec<u8>, // BSON
}

impl TryInto<ArtistMeta> for ArtistMetaRow {
    type Error = Error;
    fn try_into(self) -> Result<ArtistMeta, Self::Error> {
        let mut reader = Cursor::new(self.data);
        bson::deserialize_from_document(
            bson::Document::from_reader(&mut reader).map_err(|_| Error::BytesToDoc)?,
        )
        .map_err(|_| Error::DocToObject)
    }
}

impl TryFrom<&Row<'_>> for ArtistMetaRow {
    type Error = SqliteError;
    fn try_from(row: &Row) -> std::result::Result<Self, Self::Error> {
        Ok(Self {
            // name: row.get(0)?,
            // mbid: row.get(1)?,
            // last_modified: row.get(2)?,
            data: row.get(0)?,
        })
    }
}

pub struct LyricsRow {
    // uri: String,
    lyrics: String,
    synced: bool,
    // last_modified: OffsetDateTime,
}

impl TryInto<Lyrics> for LyricsRow {
    type Error = LyricsParseError;
    fn try_into(self) -> std::result::Result<Lyrics, Self::Error> {
        if self.synced {
            Ok(Lyrics::try_from_synced_lrclib_str(&self.lyrics)?)
        } else {
            Ok(Lyrics::try_from_plain_lrclib_str(&self.lyrics)?)
        }
    }
}

impl TryFrom<&Row<'_>> for LyricsRow {
    type Error = SqliteError;
    fn try_from(row: &Row) -> std::result::Result<Self, Self::Error> {
        Ok(Self {
            // uri: row.get(0)?,
            lyrics: row.get(0)?,
            synced: row.get(1)?,
            // last_modified: row.get(3)?,
        })
    }
}

pub fn get_album_meta_last_modified(
    title: &str,
    mbid: Option<&str>,
    artist: Option<&str>,
) -> Result<Option<OffsetDateTime>, Error> {
    let query: Result<OffsetDateTime, SqliteError>;
    let conn = SQLITE_POOL.get().unwrap();
    if let Some(mbid) = mbid {
        query = conn
            .prepare("select last_modified from albums where mbid = ?1")
            .unwrap()
            .query_row(params![mbid], |r| r.get(0));
    } else if let (title, Some(artist)) = (title, artist) {
        query = conn
            .prepare("select last_modified from albums where title = ?1 and artist = ?2")
            .unwrap()
            .query_row(params![title, artist], |r| r.get(0));
    } else {
        return Ok(None);
    }
    match query {
        Ok(dt) => Ok(Some(dt)),
        Err(SqliteError::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(Error::Db(e)),
    }
}

pub fn get_album_meta(
    title: &str,
    mbid: Option<&str>,
    artist: Option<&str>,
) -> Result<Option<AlbumMeta>, Error> {
    let query: Result<AlbumMetaRow, SqliteError>;
    let conn = SQLITE_POOL.get().unwrap();
    if let Some(mbid) = mbid {
        query = conn
            .prepare("select data from albums where mbid = ?1")
            .unwrap()
            .query_row(params![mbid], |r| AlbumMetaRow::try_from(r));
    } else if let (title, Some(artist)) = (title, artist) {
        query = conn
            .prepare("select data from albums where title = ?1 and artist = ?2")
            .unwrap()
            .query_row(params![title, artist], |r| AlbumMetaRow::try_from(r));
    } else {
        return Ok(None);
    }
    match query {
        Ok(row) => {
            let res = row.try_into()?;
            Ok(Some(res))
        }
        Err(SqliteError::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(Error::Db(e)),
    }
}

pub fn get_artist_meta(name: &str, mbid: Option<&str>) -> Result<Option<ArtistMeta>, Error> {
    let query: Result<ArtistMetaRow, SqliteError>;
    let conn = SQLITE_POOL.get().unwrap();
    if let Some(mbid) = mbid {
        query = conn
            .prepare("select data from artists where mbid = ?1")
            .unwrap()
            .query_row(params![mbid], |r| ArtistMetaRow::try_from(r));
    } else {
        query = conn
            .prepare("select data from artists where name = ?1")
            .unwrap()
            .query_row(params![name], |r| ArtistMetaRow::try_from(r));
    }
    match query {
        Ok(row) => {
            let res = row.try_into()?;
            Ok(Some(res))
        }
        Err(SqliteError::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(Error::Db(e)),
    }
}

pub fn get_artist_meta_last_modified(
    name: &str,
    mbid: Option<&str>,
) -> Result<Option<OffsetDateTime>, Error> {
    let query: Result<OffsetDateTime, SqliteError>;
    let conn = SQLITE_POOL.get().unwrap();
    if let Some(mbid) = mbid {
        query = conn
            .prepare("select last_modified from artists where mbid = ?1")
            .unwrap()
            .query_row(params![mbid], |r| r.get(0));
    } else {
        query = conn
            .prepare("select last_modified from artists where name = ?1")
            .unwrap()
            .query_row(params![name], |r| r.get(0));
    }
    match query {
        Ok(dt) => Ok(Some(dt)),
        Err(SqliteError::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(Error::Db(e)),
    }
}

pub fn write_album_meta(
    album: &AlbumInfo,
    meta: &AlbumMeta,
    last_modified: Option<OffsetDateTime>,
    update_tags: bool,
) -> Result<OffsetDateTime, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let last_modified = last_modified.unwrap_or(OffsetDateTime::now_utc()); // sqlite CURRENT_TIMESTAMP also defaults to UTC
    conn.execute(
        "insert into albums (folder_uri, mbid, title, artist, last_modified, data)
        values (?1,?2,?3,?4,?5,?6)
        ON CONFLICT(mbid) DO UPDATE SET title=?3, artist=?4, data=?6, last_modified=?5
        ON CONFLICT(title, artist) DO UPDATE SET mbid=?2, data=?6, last_modified=?5
        ",
        params![
            album.get_folder_uri(),
            album.get_mbid(),
            album.get_title(),
            album.albumartists().next(),
            last_modified,
            bson::serialize_to_vec(&bson::serialize_to_document(meta).map_err(Error::ObjectToDoc)?)
                .map_err(Error::DocToBytes)?
        ],
    )
    .map_err(Error::Db)?;
    // When populating tag lists with metadata-supplied tags, take care not to remove user-set tags.
    // Also, when saving user edits to the doc, don't overwrite the tags table.
    if update_tags {
        write_album_tags(
            &album.get_folder_uri(),
            &meta.tags,
            TagsInsertMode::DelsertMetaSupplied,
        )?;
    }

    Ok(last_modified)
}

pub fn write_artist_meta(
    artist: &ArtistInfo,
    meta: &ArtistMeta,
    update_tags: bool,
) -> Result<OffsetDateTime, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let ts = OffsetDateTime::now_utc();
    conn.execute(
        "insert into artists (name, mbid, last_modified, data)
        values (?1,?2,?3,?4)
        ON CONFLICT(mbid) DO UPDATE SET name=?1, data=?4, last_modified=?3
        ON CONFLICT(name) DO UPDATE SET mbid=?2, data=?4, last_modified=?3
        ",
        params![
            &artist.name,
            &artist.mbid,
            ts.format(&time::format_description::well_known::Rfc3339)
                .map_err(|_| Error::Filesystem)?,
            bson::serialize_to_vec(&bson::serialize_to_document(meta).map_err(Error::ObjectToDoc)?)
                .map_err(Error::DocToBytes)?
        ],
    )
    .map_err(Error::Db)?;
    // When populating tag lists with metadata-supplied tags, take care not to remove user-set tags.
    if update_tags {
        write_artist_tags(
            &artist.name,
            &meta.tags,
            TagsInsertMode::DelsertMetaSupplied,
        )?;
    }
    Ok(ts)
}

pub fn write_album_tags(folder_uri: &str, tags: &[Tag], mode: TagsInsertMode) -> Result<(), Error> {
    let mut conn = SQLITE_POOL.get().unwrap();
    let tx = conn.transaction().map_err(Error::Db)?;
    match mode {
        TagsInsertMode::Delsert => {
            tx.execute(
                "delete from album_tags where folder_uri = ?1",
                params![folder_uri],
            )
            .map_err(Error::Db)?;
        }
        TagsInsertMode::DelsertMetaSupplied => {
            tx.execute(
                "delete from album_tags where folder_uri = ?1 and set_by_user = 0",
                params![folder_uri],
            )
            .map_err(Error::Db)?;
        }
        _ => {}
    }
    for tag in tags.iter() {
        tx.execute(
            "insert into album_tags (folder_uri, tag, count, link, last_modified, set_by_user)
             values (?1, ?2, ?3, ?4, CURRENT_TIMESTAMP, ?5)",
            params![
                folder_uri,
                &tag.name,
                tag.count.unwrap_or(1),
                tag.url.as_deref(),
                if tag.set_by_user { 1 } else { 0 }
            ],
        )
        .map_err(Error::Db)?;
    }
    tx.commit().map_err(Error::Db)?;
    Ok(())
}

pub fn write_artist_tags(name: &str, tags: &[Tag], mode: TagsInsertMode) -> Result<(), Error> {
    let mut conn = SQLITE_POOL.get().unwrap();
    let tx = conn.transaction().map_err(Error::Db)?;
    match mode {
        TagsInsertMode::Delsert => {
            tx.execute("delete from artist_tags where name = ?1", params![name])
                .map_err(Error::Db)?;
        }
        TagsInsertMode::DelsertMetaSupplied => {
            tx.execute(
                "delete from artist_tags where name = ?1 and set_by_user = 0",
                params![name],
            )
            .map_err(Error::Db)?;
        }
        _ => {}
    }
    for tag in tags.iter() {
        tx.execute(
            "insert into artist_tags (name, tag, count, link, last_modified, set_by_user)
             values (?1, ?2, ?3, ?4, CURRENT_TIMESTAMP, ?5)",
            params![
                name,
                &tag.name,
                tag.count.unwrap_or(1),
                tag.url.as_deref(),
                if tag.set_by_user { 1 } else { 0 }
            ],
        )
        .map_err(Error::Db)?;
    }
    tx.commit().map_err(Error::Db)?;
    Ok(())
}

pub fn find_album_tags(folder_uri: &str) -> Result<Vec<Tag>, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let mut query = conn
        .prepare("select tag, \"count\", link, set_by_user from album_tags where folder_uri = ?1")
        .unwrap();
    let tags: Vec<Tag> = query
        .query_map(params![folder_uri], |row| {
            Ok(Tag {
                name: row.get::<usize, String>(0)?,
                count: Some(row.get::<usize, i32>(1)?),
                url: row.get::<usize, Option<String>>(2)?,
                set_by_user: row.get::<usize, bool>(3)?,
            })
        })
        .map_err(Error::Db)?
        .map(|r| r.unwrap())
        .collect();
    Ok(tags)
}

pub fn album_has_any_of_tags(
    folder_uri: &str,
    query_tags: &FxHashSet<String>,
) -> Result<bool, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let mut query = conn
        .prepare("select tag from album_tags where folder_uri = ?1")
        .unwrap();
    Ok(query
        .query_map(params![folder_uri], |row| row.get::<usize, String>(0))
        .map_err(Error::Db)?
        .any(|row| {
            row.ok()
                .is_some_and(|tag_name| query_tags.contains(&tag_name))
        }))
}

pub fn find_artist_tags(name: &str) -> Result<Vec<Tag>, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let mut query = conn
        .prepare("select tag, \"count\", link, set_by_user from artist_tags where name = ?1")
        .unwrap();
    let tags: Vec<Tag> = query
        .query_map(params![name], |row| {
            Ok(Tag {
                name: row.get::<usize, String>(0)?,
                count: Some(row.get::<usize, i32>(1)?),
                url: row.get::<usize, Option<String>>(2)?,
                set_by_user: row.get::<usize, bool>(3)?,
            })
        })
        .map_err(Error::Db)?
        .map(|r| r.unwrap())
        .collect();
    Ok(tags)
}

pub fn artist_has_any_of_tags(name: &str, query_tags: &FxHashSet<String>) -> Result<bool, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let mut query = conn
        .prepare("select tag from artist_tags where name = ?1")
        .unwrap();
    Ok(query
        .query_map(params![name], |row| row.get::<usize, String>(0))
        .map_err(Error::Db)?
        .any(|row| {
            row.ok()
                .is_some_and(|tag_name| query_tags.contains(&tag_name))
        }))
}

/// Get distinct album tags and their counts
pub async fn distinct_album_tags() -> Result<Vec<Tag>, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let mut query = conn
        .prepare("select tag, sum(count) as count from album_tags group by tag order by count desc")
        .unwrap();
    let tags: Vec<Tag> = query
        .query_map(params![], |row| {
            Ok(Tag {
                name: row.get::<usize, String>(0)?,
                count: Some(row.get::<usize, i32>(1)?),
                url: None,
                set_by_user: false, // don't care
            })
        })
        .map_err(Error::Db)?
        .map(|r| r.unwrap())
        .collect();
    Ok(tags)
}

/// Get distinct album tags and their counts
pub async fn distinct_artist_tags() -> Result<Vec<Tag>, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let mut query = conn
        .prepare(
            "select tag, sum(count) as count from artist_tags group by tag order by count desc",
        )
        .unwrap();
    let tags: Vec<Tag> = query
        .query_map(params![], |row| {
            Ok(Tag {
                name: row.get::<usize, String>(0)?,
                count: Some(row.get::<usize, i32>(1)?),
                url: None,
                set_by_user: false, // don't care
            })
        })
        .map_err(Error::Db)?
        .map(|r| r.unwrap())
        .collect();
    Ok(tags)
}

pub fn find_lyrics(uri: &str) -> Result<Option<Lyrics>, Error> {
    let query: Result<LyricsRow, SqliteError>;
    let conn = SQLITE_POOL.get().unwrap();
    query = conn
        .prepare("select lyrics, synced from songs where uri = ?1")
        .unwrap()
        .query_row(params![uri], |r| LyricsRow::try_from(r));
    match query {
        Ok(row) => {
            if !row.lyrics.is_empty() {
                let res = row.try_into().map_err(|_| Error::DocToObject)?;
                Ok(Some(res))
            } else {
                Err(Error::DoNotRetry)
            }
        }
        Err(SqliteError::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(Error::Db(e)),
    }
}

pub fn write_lyrics(song: &SongInfo, lyrics: Option<&Lyrics>) -> Result<(), Error> {
    let mut conn = SQLITE_POOL.get().map_err(Error::Pool)?;
    let tx = conn.transaction().map_err(Error::Db)?;
    tx.execute("delete from songs where uri = ?1", params![&song.file])
        .map_err(Error::Db)?;
    tx.execute(
        "insert into songs (uri, lyrics, synced, last_modified) values (?1,?2,?3,?4)",
        params![
            &song.file,
            &lyrics.map_or(String::from(""), |ly| ly.to_string()),
            lyrics.map_or(false, |ly| ly.synced),
            OffsetDateTime::now_utc()
        ],
    )
    .map_err(Error::Db)?;
    tx.commit().map_err(Error::Db)?;
    Ok(())
}

/// Fast path to check for disk cache availability without actually loading the path into RAM.
pub fn has_image_by_key(key: &str, prefix: Option<&str>) -> Result<bool, Error> {
    let query: Result<usize, SqliteError>;
    let conn = SQLITE_POOL.get().unwrap();
    let final_key = if let Some(prefix) = prefix {
        &format!("{prefix}:{key}")
    } else {
        key
    };
    query = conn
        .prepare("select count(*) from images where key = ?1 limit 1")
        .unwrap()
        .query_row(params![final_key], |r| r.get::<usize, usize>(0));
    match query {
        Ok(count) => Ok(count > 0),
        Err(SqliteError::QueryReturnedNoRows) => Ok(false),
        Err(e) => Err(Error::Db(e)),
    }
}

pub fn find_image_by_key(
    key: &str,
    prefix: Option<&str>,
    is_thumbnail: bool,
) -> Result<Option<String>, Error> {
    let query: Result<String, SqliteError>;
    let conn = SQLITE_POOL.get().unwrap();
    let final_key = if let Some(prefix) = prefix {
        &format!("{prefix}:{key}")
    } else {
        key
    };
    query = conn
        .prepare("select filename from images where key = ?1 and is_thumbnail = ?2")
        .unwrap()
        .query_row(params![final_key, is_thumbnail as i32], |r| {
            r.get::<usize, String>(0)
        });
    match query {
        Ok(filename) => Ok(Some(filename)),
        Err(SqliteError::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(Error::Db(e)),
    }
}

/// Convenience wrapper for looking up covers. Automatically falls back to folder-level cover if possible.
pub fn find_cover_by_uri(track_uri: &str, is_thumbnail: bool) -> Result<Option<String>, Error> {
    if let Some(filename) = find_image_by_key(track_uri, None, is_thumbnail)? {
        Ok(Some(filename))
    } else {
        let folder_uri = strip_filename_linux(track_uri);
        if let Some(filename) = find_image_by_key(folder_uri, None, is_thumbnail)? {
            Ok(Some(filename))
        } else {
            Ok(None)
        }
    }
}

pub fn register_image_key(
    key: &str,
    prefix: Option<&'static str>,
    filename: Option<&str>,
    is_thumbnail: bool,
) -> Result<(), Error> {
    let mut conn = SQLITE_POOL.get().unwrap();
    let tx = conn.transaction().map_err(Error::Db)?;

    let final_key = if let Some(prefix) = prefix {
        &format!("{prefix}:{key}")
    } else {
        key
    };

    tx.execute(
        "delete from images where key = ?1 and is_thumbnail = ?2",
        params![final_key, is_thumbnail as i32],
    )
    .map_err(Error::Db)?;

    tx.execute(
        "insert into images (key, is_thumbnail, filename, last_modified) values (?1,?2,?3,?4)",
        params![
            final_key,
            is_thumbnail as i32,
            // Callers should interpret empty names as "tried but didn't find anything, don't try again"
            filename.unwrap_or(""),
            OffsetDateTime::now_utc()
        ],
    )
    .map_err(Error::Db)?;
    tx.commit().map_err(Error::Db)?;
    Ok(())
}

pub fn unregister_image_key(
    key: &str,
    prefix: Option<&'static str>,
    is_thumbnail: bool,
) -> Result<(), Error> {
    let mut conn = SQLITE_POOL.get().unwrap();
    let tx = conn.transaction().map_err(Error::Db)?;
    let final_key = if let Some(prefix) = prefix {
        &format!("{prefix}:{key}")
    } else {
        key
    };
    tx.execute(
        "delete from images where key = ?1 and is_thumbnail = ?2",
        params![final_key, is_thumbnail as i32],
    )
    .map_err(Error::Db)?;
    tx.commit().map_err(Error::Db)?;
    Ok(())
}

pub fn add_to_history(song: &SongInfo) -> Result<(), Error> {
    let mut conn = SQLITE_POOL.get().unwrap();
    let tx = conn.transaction().map_err(Error::Db)?;
    let ts = OffsetDateTime::now_utc();
    tx.execute(
        "insert into songs_history (uri, timestamp) values (?1, ?2)",
        params![&song.file, &ts],
    )
    .map_err(Error::Db)?;
    if let Some(album) = song.album.as_deref() {
        tx.execute(
            "insert into albums_history (title, mbid, artist, timestamp) values (?1, ?2, ?3, ?4)",
            params![
                album,
                song.album_mbid.as_deref(),
                song.albumartists.get(0).as_deref(),
                &ts
            ],
        )
        .map_err(Error::Db)?;
    }
    for artist in song.artists.iter() {
        tx.execute(
            "insert into artists_history(name, timestamp) values (?1, ?2)",
            params![artist, &ts],
        )
        .map_err(Error::Db)?;
    }
    tx.commit().map_err(Error::Db)?;
    Ok(())
}

/// Get URIs of up to N last listened to songs.
pub fn get_last_n_songs(n: u32) -> Result<Vec<(String, OffsetDateTime)>, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let mut query = conn
        .prepare(
            "
select uri, max(timestamp) as last_played
from songs_history
group by uri order by last_played desc limit ?1",
        )
        .unwrap();
    let res = query
        .query_map(params![n], |r| {
            Ok((
                r.get::<usize, String>(0)?,
                r.get::<usize, OffsetDateTime>(1)?,
            ))
        })
        .map_err(Error::Db)?
        .map(|r| r.unwrap());

    Ok(res.collect())
}

/// Get (title, artist, mbid)s of up to N last listened to albums.
pub fn get_last_n_albums(n: u32) -> Result<Vec<(String, Option<String>, Option<String>)>, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let mut query = conn
        .prepare(
            "
select title, artist, mbid, max(timestamp) as last_played
from albums_history
group by title order by last_played desc limit ?1",
        )
        .unwrap();
    let res = query
        .query_map(params![n], |r| {
            Ok((
                r.get::<usize, String>(0)?,
                r.get::<usize, Option<String>>(1)?,
                r.get::<usize, Option<String>>(2)?,
            ))
        })
        .map_err(Error::Db)?
        .map(|r| r.unwrap());

    Ok(res.collect())
}

/// Get names of up to N last listened to artists.
pub fn get_last_n_artists(n: u32) -> Result<Vec<String>, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let mut query = conn
        .prepare(
            "
select name, max(timestamp) as last_played
from artists_history
group by name order by last_played desc limit ?1",
        )
        .unwrap();
    let res = query
        .query_map(params![n], |r| r.get::<usize, String>(0))
        .map_err(Error::Db)?
        .map(|r| r.unwrap());

    Ok(res.collect())
}

pub fn clear_history() -> Result<(), Error> {
    let mut conn = SQLITE_POOL.get().unwrap();
    let tx = conn.transaction().map_err(Error::Db)?;
    tx.execute("delete from songs_history", [])
        .map_err(Error::Db)?;
    tx.execute("delete from albums_history", [])
        .map_err(Error::Db)?;
    tx.execute("delete from artists_history", [])
        .map_err(Error::Db)?;
    tx.commit().map_err(Error::Db)?;
    Ok(())
}

pub fn clear_all_images() -> Result<(), Error> {
    // Delete all image files
    let img_path = get_image_cache_path();
    if img_path.exists() {
        std::fs::remove_dir_all(&img_path).map_err(|_| Error::Filesystem)?;
        std::fs::create_dir(&img_path).map_err(|_| Error::Filesystem)?;
    }

    // Clear the images table in SQLite
    let mut conn = SQLITE_POOL.get().unwrap();
    let tx = conn.transaction().map_err(Error::Db)?;
    tx.execute("delete from images", []).map_err(Error::Db)?;
    tx.commit().map_err(Error::Db)?;
    Ok(())
}

pub fn move_image_key(old_name: &str, new_name: &str) -> Result<(), Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let mut query = conn.prepare("update images set key = ?1 where key = ?2")?;
    query
        .execute(params![new_name, old_name])
        .map(|_| ())
        .map_err(Error::Db)
}

/// Get basic information of each of the dynamic playlists. This returns INodeInfos as
/// lightweight "previews" of full DynamicPlaylist objects.
pub fn get_dynamic_playlists() -> Result<Vec<INodeInfo>, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let mut query = conn
        .prepare("select name, last_modified from queries")
        .unwrap();
    Ok(query
        .query_map([], |r| {
            Ok(INodeInfo {
                uri: r.get::<usize, String>(0)?,
                last_modified: Some(format_datetime_local_tz(r.get::<usize, OffsetDateTime>(1)?)),
                inode_type: INodeType::Playlist,
            })
        })
        .map_err(Error::Db)?
        .map(|r| r.unwrap())
        .collect::<Vec<INodeInfo>>())
}

pub fn exists_dynamic_playlist(name: &str) -> Result<bool, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let mut query = conn
        .prepare("select count(name) from queries where name = ?1")
        .unwrap();
    match query.query_one(params![name], |r| r.get::<usize, usize>(0)) {
        Ok(count) => Ok(count > 0),
        Err(SqliteError::QueryReturnedNoRows) => Ok(false),
        Err(e) => Err(Error::Db(e)),
    }
}

pub fn insert_dynamic_playlist(
    dp: &DynamicPlaylist,
    overwrite_name: Option<&str>,
) -> Result<(), Error> {
    let mut conn = SQLITE_POOL.get().unwrap();
    let tx = conn.transaction()?;

    if let Some(to_overwrite) = overwrite_name {
        // This allows us to both edit and rename an existing DP in one call
        tx.execute(
            "delete from queries where name = ?1",
            params![&to_overwrite],
        )
        .map_err(Error::Db)?;

        // Migrate image cache entry (if one exists) to new name
        if to_overwrite != dp.name
            && let Err(db_err) = tx.execute(
                "update images set key = ?1 where key = ?2",
                params![
                    &format!("dynamic_playlist:{}", dp.name),
                    &format!("dynamic_playlist:{to_overwrite}"),
                ],
            )
        {
            tx.rollback().map_err(Error::Db)?;
            return Err(Error::Db(db_err));
        }
    }

    // Bail out if current name already exists. The overwriting case should have already
    // removed the existing option in the above logic.
    // We can't use exists_dynamic_playlist() here as the check has to be part of this
    // transaction.
    let count_res = tx.query_one(
        "select count(name) from queries where name = ?1",
        params![&dp.name],
        |r| r.get::<usize, usize>(0),
    );
    match count_res {
        Ok(count) => {
            if count > 0 {
                tx.rollback().map_err(Error::Db)?;
                return Err(Error::KeyAlreadyExists);
            }
        }
        Err(SqliteError::QueryReturnedNoRows) => {}
        Err(e) => {
            return Err(Error::Db(e));
        }
    }

    let last_queued = dp
        .last_queued
        .and_then(|secs| OffsetDateTime::from_unix_timestamp(secs).ok());

    let last_refresh = dp
        .last_refresh
        .and_then(|secs| OffsetDateTime::from_unix_timestamp(secs).ok());

    tx.execute(
        "insert into queries
(name, last_modified, last_queued, play_count, bson, auto_refresh, last_refresh, `limit`)
values (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            &dp.name,
            OffsetDateTime::now_utc(),
            last_queued,
            &dp.play_count,
            bson::serialize_to_vec(&bson::doc! {
                "rules": bson::serialize_to_bson(&dp.rules).map_err(Error::ObjectToDoc)?,
                "ordering": bson::serialize_to_bson(&dp.ordering).map_err(Error::ObjectToDoc)?
            })
            .map_err(Error::DocToBytes)?,
            &dp.auto_refresh.to_str(),
            last_refresh,
            &dp.limit
        ],
    )?;

    tx.commit()?;
    Ok(())
}

pub fn cache_dynamic_playlist_results(name: &str, songs: &[SongInfo]) -> Result<(), Error> {
    let mut conn = SQLITE_POOL.get().unwrap();
    let tx = conn.transaction()?;

    //
    // Remove the previous result
    tx.execute(
        "delete from query_results where query_name = ?1",
        params![name],
    )?;
    for song in songs.iter() {
        tx.execute(
            "insert into query_results (query_name, uri) values (?1,?2)",
            params![name, song.file],
        )?;
    }
    // Update last_refresh
    tx.execute(
        "update queries set last_refresh = ?1 where name = ?2",
        params![OffsetDateTime::now_utc(), name],
    )?;

    tx.commit()?;
    Ok(())
}

pub fn get_dynamic_playlist_info(name: &str) -> Result<Option<DynamicPlaylist>, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let mut query = conn
        .prepare(
            "select
bson, name, last_queued, play_count, auto_refresh, last_refresh, `limit`
from queries where name = ?1",
        )
        .unwrap();

    query
        .query_one(params![name], |r| {
            let mut reader = Cursor::new(r.get::<usize, Vec<u8>>(0)?);
            let mut rules_and_ordering = bson::Document::from_reader(&mut reader).unwrap();
            Ok(DynamicPlaylist {
                name: r.get::<usize, String>(1)?,
                last_queued: r
                    .get::<usize, Option<OffsetDateTime>>(2)?
                    .map(|ts| ts.unix_timestamp()),
                play_count: r.get::<usize, usize>(3)?,
                rules: bson::deserialize_from_bson::<Vec<Rule>>(std::mem::take(
                    rules_and_ordering.get_mut("rules").unwrap(),
                ))
                .unwrap(),
                ordering: bson::deserialize_from_bson::<Vec<Ordering>>(std::mem::take(
                    rules_and_ordering.get_mut("ordering").unwrap(),
                ))
                .unwrap(),
                auto_refresh: AutoRefresh::from_str(&r.get::<usize, String>(4)?).unwrap(),
                last_refresh: r
                    .get::<usize, Option<OffsetDateTime>>(5)?
                    .map(|ts| ts.unix_timestamp()),
                limit: r.get::<usize, Option<u32>>(6)?,
            })
        })
        .optional()
        .map_err(Error::Db)
}

pub fn get_cached_dynamic_playlist_results(name: &str) -> Result<Vec<String>, Error> {
    let conn = SQLITE_POOL.get().unwrap();
    let mut query = conn
        .prepare("select uri from query_results where query_name = ?1")
        .unwrap();
    Ok(query
        .query_map(params![name], |r| r.get::<usize, String>(0))?
        .map(|r| r.unwrap())
        .collect::<Vec<String>>())
}

pub fn delete_dynamic_playlist(name: &str) -> Result<(), Error> {
    let mut conn = SQLITE_POOL.get().unwrap();
    let tx = conn.transaction()?;
    tx.execute("delete from queries where name = ?1", params![name])
        .map_err(Error::Db)?;

    tx.execute(
        "delete from images where key = ?1",
        params![&format!("dynamic_playlist:{name}")],
    )
    .map_err(Error::Db)?;

    tx.commit()?;
    Ok(())
}
