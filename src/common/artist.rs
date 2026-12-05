use crate::common::tags;
use crate::utils::mpd_args_to_string;
use crate::utils::{ARTIST_DELIM_AUTOMATON, ARTIST_DELIM_EXCEPTION_AUTOMATON};
use aho_corasick::Match;
use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use mpd::Song as SongInfo;
use mpd::search::Operation;
use mpd::{Query, Term};
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;

/// Unlike Album, an Artist entity still keeps its own data.
/// This is because of the many-to-many relationships between Songs and Artists making things
/// complicated, unlike the many-to-one relationships of Songs -> Albums.
#[derive(Debug, Clone, PartialEq)]
pub struct ArtistInfo {
    pub name: String,
    pub sort_tag: Option<String>,
    pub mbid: Option<String>,
    /// NOT the "source-of-truth" for genres; only for filtering convenience.
    /// Genres as a concept are attached to albums. "Artist genres" here usually mean "the genres found in their albums".
    /// Not guaranteed to be exhaustive. Inclusion of a genre is dependent on the code that generated this artist info,
    /// and may be random.
    pub genres: FxHashSet<String>,
    pub example_uris: Vec<String>, // Example song URIs for visualisation purposes. Each should belong to a different album.
    pub is_composer: bool,
    pub is_albumartist: bool,
    pub example_song: Arc<SongInfo>,
}

impl ArtistInfo {
    pub fn new(
        name: &str,
        sort_tag: Option<&str>,
        is_composer: bool,
        is_albumartist: bool,
        example_song: Arc<SongInfo>,
    ) -> Self {
        Self {
            name: name.to_owned(),
            sort_tag: sort_tag.map(|s| s.to_owned()),
            mbid: None,
            genres: FxHashSet::default(),
            example_uris: Vec::with_capacity(0),
            is_composer,
            is_albumartist,
            example_song,
        }
    }

    /// Destructively pull artist data from a cloned Song, creating one or more Artist objects.
    /// One clone is still needed, as the artist objects themselves have to hold references
    /// to an example song object. That clone will then serve as their shared example.
    /// Fields not exclusive to each individual (genres and example_uris), are NOT collected.
    /// Insert them yourself after-the-fact.
    /// TODO: candidate for moving to wrapper.rs since this is just too specific to that one's
    /// use case.
    pub fn take_from_song(mut song: mpd::song::Song, generate_albumartists: bool) -> Vec<Self> {
        let mut res: Vec<Self> = Vec::new();
        let example_clone = Arc::new(song.clone());
        let mut sort_tags = std::mem::take(if generate_albumartists {
            &mut song.albumartistsorts
        } else {
            &mut song.artistsorts
        });
        let mbids = std::mem::take(if generate_albumartists {
            &mut song.albumartist_mbids
        } else {
            &mut song.artist_mbids
        });
        let names = std::mem::take(if generate_albumartists {
            &mut song.albumartists
        } else {
            &mut song.artists
        });
        for (i, (name, mbid)) in split_artist_tag(&names, &mbids).into_iter().enumerate() {
            res.push(ArtistInfo {
                name: name.to_owned(),
                sort_tag: sort_tags.get_mut(i).map(std::mem::take),
                mbid: mbid.map(ToOwned::to_owned),
                genres: FxHashSet::default(),
                example_uris: Vec::with_capacity(0),
                is_composer: false,
                is_albumartist: generate_albumartists,
                example_song: example_clone.clone(),
            });
        }
        res
    }

    /// Non-destructively create one or more Artist objects from a Song.
    /// This requires copies of multiple strings.
    /// Fields not exclusive to each individual (genres and example_uris), are NOT collected.
    /// Insert them yourself after-the-fact.
    pub fn copy_from_song(song: Arc<mpd::song::Song>, generate_albumartists: bool) -> Vec<Self> {
        let mut res: Vec<Self> = Vec::new();
        let sort_tags = if generate_albumartists {
            &song.albumartistsorts
        } else {
            &song.artistsorts
        };
        let mbids = if generate_albumartists {
            &song.albumartist_mbids
        } else {
            &song.artist_mbids
        };
        let names = if generate_albumartists {
            &song.albumartists
        } else {
            &song.artists
        };
        for (i, (name, mbid)) in split_artist_tag(names, mbids).into_iter().enumerate() {
            res.push(ArtistInfo {
                name: name.to_owned(),
                sort_tag: sort_tags.get(i).map(ToOwned::to_owned),
                mbid: mbid.map(ToOwned::to_owned),
                genres: FxHashSet::default(),
                example_uris: Vec::with_capacity(0),
                is_composer: false,
                is_albumartist: generate_albumartists,
                example_song: song.clone(),
            });
        }
        res
    }

    /// Get something to serve as this artist's internal ID for
    /// filtering/comparison purposes.
    /// If an artist has a MusicBrainz ID, use it. If not, fall
    /// back to their readable name.
    pub fn get_comp_id(&self) -> &str {
        self.get_mbid().unwrap_or(self.get_name())
    }

    #[inline]
    pub fn get_name(&self) -> &str {
        self.name.as_str()
    }

    #[inline]
    pub fn get_mbid(&self) -> Option<&str> {
        self.mbid.as_deref()
    }

    /// Get MPD filter expression to find all songs by this artist.
    /// Main use is as this artist's identifier within MPD's stickers DB.
    /// Yes, you can attach stickers to filter expressions. Totally
    /// not spaghetti code.
    pub fn get_filter_expression(&self) -> String {
        let mut q = Query::new();
        if let Some(mbid) = self.mbid.as_deref() {
            q.and(
                Term::Tag(if self.is_albumartist {
                    tags::ALBUMARTIST_MBID.into()
                } else {
                    tags::ARTIST_MBID.into()
                }),
                mbid.to_owned(),
            );
        } else {
            q.and_with_op(
                Term::Tag(if self.is_albumartist {
                    tags::ALBUMARTIST.into()
                } else {
                    tags::ARTIST.into()
                }),
                Operation::Contains,
                self.name.to_owned(),
            );
        }
        mpd_args_to_string(&q)
    }

    /// Add genres as discovered from albums, maintaining uniqueness.
    /// Useful at page init time when we fetch all the artists.
    pub fn insert_genres(&mut self, more_genres: &[String]) {
        for genre in more_genres {
            // Clone only what's not already in
            if !self.genres.contains(genre) {
                let _ = self.genres.insert(genre.clone());
            }
        }
    }
}

impl Default for ArtistInfo {
    fn default() -> Self {
        ArtistInfo {
            name: "Untitled Artist".to_owned(),
            sort_tag: None,
            mbid: None,
            genres: FxHashSet::default(),
            example_uris: Vec::with_capacity(0),
            is_composer: false,
            is_albumartist: false,
            example_song: Arc::default(),
        }
    }
}

/// Utility function to create a list of ArtistInfo objects from a MusicBrainz Artist tag.
/// Can be used with AlbumArtist tag too, but NOT with with ArtistSort or AlbumArtistSort tags.
/// Internally, we rely on two passes of the Aho-Corasick algorithm, with the first used to
/// pick up "exceptions" and the second to locate delimiters.
/// The "exceptions" pass is necessary due to some artist names having delimiter-like
/// substrings. Examples: the ampersand (&) is a popular delimiter, but then Simon & Garfunkel
/// exists; likewise, the forward slash (/) is sometimes also used, but what about AC/DC?
pub fn parse_mb_artist_tag(input: &str) -> Vec<&str> {
    let mut buffer: String = input.to_owned();
    // println!("Original buffer len: {}", buffer.len());
    if let (Some(exc_ac), Some(delim_ac)) = (
        &*ARTIST_DELIM_EXCEPTION_AUTOMATON.read().unwrap(),
        &*ARTIST_DELIM_AUTOMATON.read().unwrap(),
    ) {
        // Step 1: extract exceptions out first
        // Keep each name's byte offset so exceptions can be put back in tag order.
        let mut found_artists: Vec<(usize, &str)> = Vec::new();
        for mat in exc_ac.find_iter(input) {
            // Remove from buffer. Should now cause a reallocation since we are not
            // using any extra storage.
            let start = mat.start();
            let end = mat.end();
            if let Some(name) = input.get(start..end) {
                found_artists.push((start, name));
                let len = end - start;
                buffer.replace_range(start..end, &" ".repeat(len));
            }
            // println!("Buffer is now: {buffer}");
        }

        // Step 2: split the remaining buffer. Here we again make use of the
        // Aho-Corasick algorithm to find all delimiters.
        let matched_delims = delim_ac.find_iter(&buffer).collect::<Vec<Match>>();
        if matched_delims.is_empty() {
            // In case no delimiter is found but there are artists detected by exception rules
            // in the above pass, return those exceptions.
            if !found_artists.is_empty() {
                return found_artists.into_iter().map(|(_, name)| name).collect();
            }
            // Else return the whole string
            vec![input]
            // Incorrect outputs are due to unspecified delimiters.
        } else {
            // Take note to check for "blankness" using the buffer, but return slices
            // of input, since buffer will go out of scope after this function concludes.
            let first_range = 0..matched_delims[0].start();
            if buffer
                .get(first_range.clone())
                .is_some_and(|substr| !substr.trim().is_empty())
                && let Some(artist) = input.get(first_range).map(|name| name.trim())
            {
                found_artists.push((0, artist));
            }
            for i in 1..(matched_delims.len()) {
                let between_range = matched_delims[i - 1].end()..matched_delims[i].start();
                // println!("Between: `{between_range:?}`");
                if buffer
                    .get(between_range.clone())
                    .is_some_and(|substr| !substr.trim().is_empty())
                    && let Some(artist) = input.get(between_range.clone()).map(|name| name.trim())
                {
                    found_artists.push((between_range.start, artist));
                }
            }
            let last_range = matched_delims.last().unwrap().end().min(buffer.len())..;
            if !buffer[last_range.clone()].trim().is_empty() {
                found_artists.push((last_range.start, input[last_range].trim()));
            }
            // MBIDs are paired with names by position, so the order must match the tag.
            found_artists.sort_unstable_by_key(|(offset, _)| *offset);
            found_artists.into_iter().map(|(_, name)| name).collect()
        }
    } else {
        vec![input]
    }
}

/// Individual MBIDs from an MBID tag. ID3v2.3 can't store several values in one frame,
/// so taggers such as Picard join them with "/" (or ";"). MBIDs never contain either.
fn split_mbids(mbids: &[String]) -> impl Iterator<Item = &str> {
    mbids
        .iter()
        .flat_map(|mbid| mbid.split(['/', ';']))
        .map(str::trim)
        .filter(|mbid| !mbid.is_empty())
}

/// Split artist tag values into individual names, each paired with its MusicBrainz ID
/// when that pairing is unambiguous.
///
/// MusicBrainz taggers write one MBID per credited artist. With one MBID per tag value,
/// each value is a single artist and is not split further, so "Tyler, The Creator" stays
/// whole. Otherwise the values are split on the configured delimiters, and MBIDs are
/// attached only if the split gives exactly one name per MBID. Pairing them up anyway
/// would give one artist's MBID to another artist's name.
pub fn split_artist_tag<'a>(
    names: &'a [String],
    mbids: &'a [String],
) -> Vec<(&'a str, Option<&'a str>)> {
    let mbids: Vec<&str> = split_mbids(mbids).collect();
    if !mbids.is_empty() && names.len() == mbids.len() {
        return names
            .iter()
            .zip(mbids)
            .map(|(name, mbid)| (name.trim(), Some(mbid)))
            .collect();
    }
    let split: Vec<&str> = names.iter().flat_map(|s| parse_mb_artist_tag(s)).collect();
    if split.len() == mbids.len() {
        split.into_iter().zip(mbids.into_iter().map(Some)).collect()
    } else {
        split.into_iter().map(|name| (name, None)).collect()
    }
}

/// Fold artists that have no MBID into the artist of the same name that has one, so an
/// artist whose MBID is missing from some tracks (or from some formats, as MPD doesn't
/// read it from every one) is listed once. A name carried by several MBIDs belongs to
/// several distinct artists, so name-only entries for it are left alone.
pub fn merge_name_only_artists(
    artists: Vec<ArtistInfo>,
    max_example_uris: usize,
) -> Vec<ArtistInfo> {
    // Name -> index of the only artist with an MBID under that name (None if several).
    let mut by_name: FxHashMap<String, Option<usize>> = FxHashMap::default();
    for (i, artist) in artists.iter().enumerate() {
        if artist.mbid.is_some() {
            by_name
                .entry(artist.name.clone())
                .and_modify(|idx| *idx = None)
                .or_insert(Some(i));
        }
    }

    let mut slots: Vec<Option<ArtistInfo>> = artists.into_iter().map(Some).collect();
    for i in 0..slots.len() {
        let target = match &slots[i] {
            Some(artist) if artist.mbid.is_none() => by_name.get(&artist.name).copied().flatten(),
            _ => None,
        };
        if let Some(target) = target {
            let artist = slots[i].take().unwrap();
            let existing = slots[target].as_mut().unwrap();
            existing.genres.extend(artist.genres);
            for uri in artist.example_uris {
                if existing.example_uris.len() >= max_example_uris {
                    break;
                }
                if !existing.example_uris.contains(&uri) {
                    existing.example_uris.push(uri);
                }
            }
        }
    }
    slots.into_iter().flatten().collect()
}

mod imp {
    use super::*;
    use glib::{ParamSpec, ParamSpecString};
    use gtk::glib::ParamSpecObject;
    use once_arc::OnceArc;
    use once_cell::sync::Lazy;

    #[derive(Default, Debug)]
    pub struct Artist {
        pub info: OnceArc<ArtistInfo>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Artist {
        const NAME: &'static str = "EuphonicaArtist";
        type Type = super::Artist;

        fn new() -> Self {
            Self {
                info: OnceArc::new(),
            }
        }
    }

    impl ObjectImpl for Artist {
        fn properties() -> &'static [ParamSpec] {
            static PROPERTIES: Lazy<Vec<ParamSpec>> = Lazy::new(|| {
                vec![
                    ParamSpecString::builder("name").read_only().build(),
                    ParamSpecString::builder("sortable-name")
                        .read_only()
                        .build(),
                    ParamSpecObject::builder::<glib::BoxedAnyObject>("example-uris")
                        .read_only()
                        .build(),
                ]
            });
            PROPERTIES.as_ref()
        }

        fn property(&self, _id: usize, pspec: &ParamSpec) -> glib::Value {
            let obj = self.obj();
            match pspec.name() {
                "name" => obj.get_name().to_value(),
                "sortable-name" => obj.get_sortable_name().to_value(),
                "example-uris" => {
                    glib::BoxedAnyObject::new(obj.get_inner().example_uris.clone()).to_value()
                }
                _ => unimplemented!(),
            }
        }
    }
}

glib::wrapper! {
    pub struct Artist(ObjectSubclass<imp::Artist>);
}

impl Artist {
    pub fn get_inner(&self) -> &ArtistInfo {
        self.imp()
            .info
            .get(std::sync::atomic::Ordering::Relaxed)
            .unwrap()
    }

    pub fn get_inner_arc(&self) -> Arc<ArtistInfo> {
        self.imp()
            .info
            .load(std::sync::atomic::Ordering::Relaxed)
            .unwrap()
    }

    pub fn get_name(&self) -> &str {
        &self.get_inner().name
    }

    pub fn get_sortable_name(&self) -> &str {
        let info = self.get_inner();
        info.sort_tag.as_deref().unwrap_or(info.name.as_str())
    }

    pub fn get_mbid(&self) -> Option<&str> {
        self.get_inner().mbid.as_deref()
    }

    pub fn is_composer(&self) -> bool {
        self.get_inner().is_composer
    }

    pub fn get_comp_id(&self) -> &str {
        self.get_inner().get_comp_id()
    }

    /// Checks whether this Artist would be parsed from a given mpd::Song; in other words, a membership check
    /// without having to fully parse Artist objects, avoiding most mem allocs.
    pub fn is_in_song(&self, song: &mpd::song::Song, as_albumartist: bool) -> bool {
        let mbids = if as_albumartist {
            &song.albumartist_mbids
        } else {
            &song.artist_mbids
        };
        let names = if as_albumartist {
            &song.albumartists
        } else {
            &song.artists
        };
        if let Some(this_mbid) = self.get_mbid() {
            // MBIDs are unique, so when the song has any, trust them over names.
            let mut song_mbids = split_mbids(mbids).peekable();
            if song_mbids.peek().is_some() {
                return song_mbids.any(|mbid| mbid == this_mbid);
            }
        }
        let this_comp_id = self.get_comp_id();
        split_artist_tag(names, mbids)
            .into_iter()
            .any(|(name, mbid)| match mbid {
                Some(mbid) => mbid == this_comp_id,
                // Credits without an MBID match by name, so an artist that
                // merge_name_only_artists folded in still finds these songs.
                None => name == self.get_name(),
            })
    }
}

impl Default for Artist {
    fn default() -> Self {
        glib::Object::new()
    }
}

impl From<ArtistInfo> for Artist {
    fn from(info: ArtistInfo) -> Self {
        let res = glib::Object::builder::<Self>().build();
        let _ = res
            .imp()
            .info
            .store(Arc::new(info), std::sync::atomic::Ordering::Release);
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }

    fn artist(name: &str, mbid: Option<&str>, uri: &str) -> ArtistInfo {
        ArtistInfo {
            name: name.to_owned(),
            mbid: mbid.map(ToOwned::to_owned),
            example_uris: vec![uri.to_owned()],
            ..Default::default()
        }
    }

    #[test]
    fn test_parse_keeps_tag_order_around_exceptions() {
        assert_eq!(
            parse_mb_artist_tag("Kai Rivers & Simon & Garfunkel"),
            vec!["Kai Rivers", "Simon & Garfunkel"]
        );
    }

    #[test]
    fn test_split_keeps_value_whole_with_one_mbid_per_value() {
        let names = strings(&["Nova, The Band"]);
        let mbids = strings(&["nova"]);
        assert_eq!(
            split_artist_tag(&names, &mbids),
            vec![("Nova, The Band", Some("nova"))]
        );
    }

    #[test]
    fn test_split_pairs_mbids_when_counts_match() {
        let names = strings(&["Kai Rivers & Low Tide"]);
        let mbids = strings(&["kai", "low"]);
        assert_eq!(
            split_artist_tag(&names, &mbids),
            vec![("Kai Rivers", Some("kai")), ("Low Tide", Some("low"))]
        );
    }

    #[test]
    fn test_split_drops_mbids_when_counts_differ() {
        // "Nova, The Band" is one artist, but the comma splits it in two.
        let names = strings(&["Nova, The Band & Kai Rivers"]);
        let mbids = strings(&["nova", "kai"]);
        assert_eq!(
            split_artist_tag(&names, &mbids),
            vec![("Nova", None), ("The Band", None), ("Kai Rivers", None)]
        );
    }

    #[test]
    fn test_split_handles_joined_id3v23_mbids() {
        let names = strings(&["Kai Rivers & Low Tide"]);
        let mbids = strings(&["kai/low"]);
        assert_eq!(
            split_artist_tag(&names, &mbids),
            vec![("Kai Rivers", Some("kai")), ("Low Tide", Some("low"))]
        );
    }

    #[test]
    fn test_is_in_song_trusts_mbids_over_names() {
        let mut collab = SongInfo::default();
        collab.albumartists = strings(&["Nova, The Band & John Smith"]);
        collab.albumartist_mbids = strings(&["nova", "smith-2"]);
        // The name doesn't survive the split, but the MBID is on the song.
        let nova = Artist::from(artist("Nova, The Band", Some("nova"), "a"));
        assert!(nova.is_in_song(&collab, true));
        // A different artist with the same name isn't credited here.
        let other_smith = Artist::from(artist("John Smith", Some("smith-1"), "b"));
        assert!(!other_smith.is_in_song(&collab, true));
        // Without MBIDs on the song, fall back to the name.
        let mut untagged = SongInfo::default();
        untagged.albumartists = strings(&["John Smith"]);
        assert!(other_smith.is_in_song(&untagged, true));
    }

    #[test]
    fn test_merge_folds_name_only_artist_into_mbid_artist() {
        let merged = merge_name_only_artists(
            vec![
                artist("Kai Rivers", None, "b"),
                artist("Kai Rivers", Some("kai"), "a"),
                artist("Low Tide", None, "c"),
            ],
            3,
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].get_mbid(), Some("kai"));
        assert_eq!(merged[0].example_uris, vec!["a", "b"]);
        assert_eq!(merged[1].name, "Low Tide");
    }

    #[test]
    fn test_merge_leaves_ambiguous_names_alone() {
        let merged = merge_name_only_artists(
            vec![
                artist("John Smith", Some("one"), "a"),
                artist("John Smith", Some("two"), "b"),
                artist("John Smith", None, "c"),
            ],
            3,
        );
        assert_eq!(merged.len(), 3);
    }
}
