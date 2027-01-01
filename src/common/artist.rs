use crate::common::tags;
use crate::utils::mpd_args_to_string;
use crate::utils::{ARTIST_DELIM_AUTOMATON, ARTIST_DELIM_EXCEPTION_AUTOMATON};
use aho_corasick::{AhoCorasick, Input, Match};
use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use mpd::Song as SongInfo;
use mpd::search::Operation;
use mpd::{Query, Term};
use rustc_hash::FxHashSet;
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
        for (i, (name, mbid)) in split_artist_tag(names, mbids).into_iter().enumerate() {
            res.push(ArtistInfo {
                name,
                sort_tag: sort_tags.get_mut(i).map(std::mem::take),
                mbid,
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
        for (i, (name, mbid)) in split_artist_tag(names.clone(), mbids.clone())
            .into_iter()
            .enumerate()
        {
            res.push(ArtistInfo {
                name,
                sort_tag: sort_tags.get(i).map(ToOwned::to_owned),
                mbid,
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
    pub fn insert_genres<'a>(&mut self, more_genres: impl IntoIterator<Item = &'a String>) {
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

/// Individual MBIDs from MBID tag values. ID3v2.3 can't store several values in one frame,
/// so taggers such as Picard join them with "/" (or ";"). MBIDs never contain either.
#[inline]
fn split_mbids(mbids: Vec<String>) -> Vec<String> {
    if mbids.iter().all(|mbid| {
        !mbid.is_empty() && mbid.trim().len() == mbid.len() && !mbid.contains(['/', ';'])
    }) {
        return mbids;
    }
    mbids
        .iter()
        .flat_map(|mbid| mbid.split(['/', ';']))
        .map(str::trim)
        .filter(|mbid| !mbid.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Trim a string, reusing its allocation when there is nothing to trim.
fn trim_owned(s: String) -> String {
    if s.trim().len() == s.len() {
        s
    } else {
        s.trim().to_owned()
    }
}

/// Search only the gaps between protected names. Each match is a byte range
/// in the original tag, even when an exception contains multibyte characters.
fn artist_delimiters<'a>(
    input: &'a str,
    delimiters: &'a AhoCorasick,
    exceptions: Option<&'a AhoCorasick>,
) -> impl Iterator<Item = Match> + 'a {
    let protected = exceptions
        .into_iter()
        .flat_map(move |ac| ac.find_iter(input));
    let mut start = 0;
    protected
        .map(|m| m.range())
        .chain(std::iter::once(input.len()..input.len()))
        .flat_map(move |range| {
            let gap = start..range.start;
            start = range.end;
            delimiters.find_iter(Input::new(input).span(gap))
        })
}

/// Split artist tag values into individual names, each paired with its MusicBrainz ID
/// when that pairing is unambiguous.
///
/// MusicBrainz taggers write one MBID per credited artist. With one MBID per tag value,
/// each value is a single artist and is not split further, so "Tyler, The Creator" stays
/// whole. Otherwise the values are split on the configured delimiters, and MBIDs are
/// attached only if the split gives exactly one name per MBID. Pairing them up anyway
/// would give one artist's MBID to another artist's name.
///
/// Splitting relies on two passes of the Aho-Corasick algorithm, the first to pick up
/// "exceptions" and the second to locate delimiters. The exceptions pass is needed because
/// some artist names contain delimiter-like substrings: the ampersand (&) is a popular
/// delimiter, but then Simon & Garfunkel exists; likewise the forward slash (/), but AC/DC.
///
/// Takes ownership so that values which don't get split are moved rather than cloned.
pub fn split_artist_tag(names: Vec<String>, mbids: Vec<String>) -> Vec<(String, Option<String>)> {
    let mbids = split_mbids(mbids);
    if !mbids.is_empty() && names.len() == mbids.len() {
        return names
            .into_iter()
            .map(trim_owned)
            .zip(mbids.into_iter().map(Some))
            .collect();
    }

    let mut split: Vec<String> = Vec::with_capacity(names.len());
    let exc_guard = ARTIST_DELIM_EXCEPTION_AUTOMATON.read().unwrap();
    let delim_guard = ARTIST_DELIM_AUTOMATON.read().unwrap();
    for input in names {
        let Some(delim_ac) = delim_guard.as_ref() else {
            split.push(trim_owned(input));
            continue;
        };
        let mut seg_start = 0;
        for delim in artist_delimiters(&input, delim_ac, exc_guard.as_ref()) {
            let seg = input[seg_start..delim.start()].trim();
            if !seg.is_empty() {
                split.push(seg.to_owned());
            }
            seg_start = delim.end();
        }
        if seg_start == 0 {
            split.push(trim_owned(input));
            continue;
        }
        let tail = input[seg_start..].trim();
        if !tail.is_empty() {
            split.push(tail.to_owned());
        }
    }

    if split.len() == mbids.len() {
        split.into_iter().zip(mbids.into_iter().map(Some)).collect()
    } else {
        split.into_iter().map(|name| (name, None)).collect()
    }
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

    /// Check the song's MBID tags directly for an identified artist. Name-only artists
    /// match by parsed name among credits without a paired MBID.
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
            // An MBID is a fixed-length UUID with no "/" or ";", so a substring hit is an
            // exact match, including inside values that ID3v2.3 taggers joined together.
            return !this_mbid.is_empty() && mbids.iter().any(|mbid| mbid.contains(this_mbid));
        }
        // Artists without an MBID match by name, among the credits not paired with one.
        let this_name = self.get_name();
        names.iter().any(|name| name.contains(this_name))
            && split_artist_tag(names.clone(), mbids.clone())
                .into_iter()
                .any(|(name, mbid)| mbid.is_none() && name == this_name)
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

    fn split(names: &[&str], mbids: &[&str]) -> Vec<(String, Option<String>)> {
        split_artist_tag(strings(names), strings(mbids))
    }

    fn pairs(expected: &[(&str, Option<&str>)]) -> Vec<(String, Option<String>)> {
        expected
            .iter()
            .map(|(name, mbid)| (name.to_string(), mbid.map(ToOwned::to_owned)))
            .collect()
    }

    fn artist(name: &str, mbid: Option<&str>) -> Artist {
        Artist::from(ArtistInfo {
            name: name.to_owned(),
            mbid: mbid.map(ToOwned::to_owned),
            ..Default::default()
        })
    }

    #[test]
    fn delimiters_cannot_match_inside_or_across_an_exception() {
        let exceptions = AhoCorasick::new(["Björk", "AC/DC"]).unwrap();
        let delims = AhoCorasick::new([" "]).unwrap();
        let ranges: Vec<_> = artist_delimiters("Björk Guest", &delims, Some(&exceptions))
            .map(|m| m.range())
            .collect();
        assert_eq!(ranges, vec!["Björk".len().."Björk ".len()]);
        let delims = AhoCorasick::new([" X "]).unwrap();
        assert!(
            artist_delimiters("AC/DCX Guest", &delims, Some(&exceptions))
                .next()
                .is_none()
        );
    }

    #[test]
    fn test_split_keeps_tag_order_around_exceptions() {
        assert_eq!(
            split(&["Kai Rivers & Simon & Garfunkel"], &[]),
            pairs(&[("Kai Rivers", None), ("Simon & Garfunkel", None)])
        );
        assert_eq!(
            split(&["Simon & Garfunkel Live"], &[]),
            pairs(&[("Simon & Garfunkel Live", None)])
        );
        assert_eq!(
            split(&["Simon & Garfunkel Live feat. Kai Rivers"], &["sg", "kai"]),
            pairs(&[
                ("Simon & Garfunkel Live", Some("sg")),
                ("Kai Rivers", Some("kai")),
            ])
        );
    }

    #[test]
    fn test_split_leaves_unsplit_names_alone() {
        assert_eq!(split(&[" Low Tide "], &[]), pairs(&[("Low Tide", None)]));
        assert_eq!(
            split(&["Simon & Garfunkel"], &[]),
            pairs(&[("Simon & Garfunkel", None)])
        );
    }

    #[test]
    fn test_split_keeps_value_whole_with_one_mbid_per_value() {
        assert_eq!(
            split(&["Nova, The Band"], &["nova"]),
            pairs(&[("Nova, The Band", Some("nova"))])
        );
    }

    #[test]
    fn test_split_trims_and_ignores_blank_mbid_values() {
        assert_eq!(
            split(&["Nova, The Band"], &["  nova  ", " ", ""]),
            pairs(&[("Nova, The Band", Some("nova"))])
        );
        assert_eq!(
            split(&["Kai Rivers & Low Tide"], &[" "]),
            pairs(&[("Kai Rivers", None), ("Low Tide", None)])
        );
    }

    #[test]
    fn test_split_pairs_mbids_when_counts_match() {
        assert_eq!(
            split(&["Kai Rivers & Low Tide"], &["kai", "low"]),
            pairs(&[("Kai Rivers", Some("kai")), ("Low Tide", Some("low"))])
        );
    }

    #[test]
    fn test_split_handles_joined_id3v23_mbids() {
        assert_eq!(
            split(&["Kai Rivers & Low Tide"], &["kai/low"]),
            pairs(&[("Kai Rivers", Some("kai")), ("Low Tide", Some("low"))])
        );
    }

    #[test]
    fn test_split_drops_mbids_when_counts_differ() {
        // "Nova, The Band" is one artist, but the comma splits it in two.
        assert_eq!(
            split(&["Nova, The Band & Kai Rivers"], &["nova", "kai"]),
            pairs(&[("Nova", None), ("The Band", None), ("Kai Rivers", None)])
        );
    }

    #[test]
    fn test_is_in_song_matches_mbid_artists_by_mbid_only() {
        let kai = "aaaaaaaa-0000-4000-8000-000000000002";
        let low = "aaaaaaaa-0000-4000-8000-000000000006";
        let mut joined = SongInfo::default();
        joined.albumartists = strings(&["Kai Rivers & Low Tide"]);
        joined.albumartist_mbids = vec![format!("{kai}/{low}")];
        assert!(artist("Low Tide", Some(low)).is_in_song(&joined, true));
        // A same-named artist with another MBID isn't credited here.
        let other = "bbbbbbbb-0000-4000-8000-000000000006";
        assert!(!artist("Low Tide", Some(other)).is_in_song(&joined, true));
        // Nor is an MBID artist matched by name on a song without MBIDs.
        let mut untagged = SongInfo::default();
        untagged.albumartists = strings(&["Low Tide"]);
        assert!(!artist("Low Tide", Some(low)).is_in_song(&untagged, true));
        assert!(artist("Low Tide", None).is_in_song(&untagged, true));
        assert!(!artist("Low Tide", None).is_in_song(&joined, true));
    }

    #[test]
    fn test_is_in_song_ignores_an_empty_mbid() {
        let mut song = SongInfo::default();
        song.artists = strings(&["Kai Rivers"]);
        song.artist_mbids = strings(&["aaaaaaaa-0000-4000-8000-000000000002"]);
        assert!(!artist("Kai Rivers", Some("")).is_in_song(&song, false));
    }
}
