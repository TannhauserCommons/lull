//! Is this Soulseek file the song that was asked for? Artist and title are compared loosely,
//! with the normalization catalog merging uses (`ids::loose_*`: feat., version, remaster, edit
//! and live tags dropped), a file named as another version refused (`lull_core::versions`), a little spelling slack, and the length when both sides report one
//! (ADR-0008, docs/context/soulseek.md#matching).

use lull_core::catalog::LENGTH_SLACK_S;
use lull_core::ids::{loose_artist, loose_title, normalize};
use lull_core::model::Track;
use lull_core::versions;

/// One spelling slip allowed per this many letters ("Hoppipola", "Hoppípolla").
const LETTERS_PER_SLIP: usize = 8;
/// Words that make another recording when only one side has them; a slip allowance must never
/// let "Song (Remix)" pass for "Song".
const OTHER_RECORDING: &[&str] = &[
    "remix",
    "mix",
    "rmx",
    "acoustic",
    "instrumental",
    "demo",
    "karaoke",
    "cover",
    "rework",
    "dub",
    "reprise",
    "unplugged",
    "interlude",
];

/// What is asked for: a catalog track, a queue item.
pub struct Wanted {
    artist: String,
    aliases: Vec<String>,
    title: String,
    raw_title: String,
    album: String,
    /// The song's own artist, title and album words, so a live album's songs and "Live Forever"
    /// may have live files (`versions`).
    words: Vec<String>,
    duration: Option<u32>,
}

impl Wanted {
    pub fn of(track: &Track) -> Self {
        Wanted {
            artist: loose_artist(&track.artist),
            aliases: lull_core::ids::artist_aliases(&track.artist)
                .iter()
                .map(|a| loose_artist(a))
                .collect(),
            title: loose_title(&track.title),
            raw_title: track.title.clone(),
            album: track.album.clone(),
            words: versions::song_words(&[&track.artist, &track.title, &track.album]),
            duration: track.duration.filter(|d| *d > 0),
        }
    }

    /// An album asked for by its artist and title (`album_available`): names only.
    pub fn album(artist: &str, title: &str) -> Self {
        Wanted {
            artist: loose_artist(artist),
            aliases: lull_core::ids::artist_aliases(artist)
                .iter()
                .map(|a| loose_artist(a))
                .collect(),
            title: loose_title(title),
            raw_title: title.to_owned(),
            album: String::new(),
            words: Vec::new(),
            duration: None,
        }
    }

    /// The words to search for an album: its artist and title as written.
    pub fn album_query(artist: &str, title: &str) -> String {
        format!(
            "{} {}",
            lull_core::ids::normalize_artist(artist),
            lull_core::ids::normalize(title)
        )
    }

    /// Whether a peer folder holding `album` by `artist` (parsed from `path`) is this album:
    /// the same rules as a song's title and artist.
    pub fn matches_album(&self, album: &str, artist: &str, path: &str) -> bool {
        self.title_matches(&loose_title(album)) && self.artist_matches(artist, path)
    }

    /// The first search's words: the artist and the title as written.
    pub fn query(track: &Track) -> String {
        format!(
            "{} {}",
            lull_core::ids::normalize_artist(&track.artist),
            lull_core::ids::normalize(&track.title)
        )
    }

    /// The alternate whole-credit spelling, when a confirmed alias exists.
    pub fn alias_query(track: &Track) -> Option<String> {
        let credit = loose_artist(&track.artist);
        lull_core::ids::artist_aliases(&track.artist)
            .iter()
            .find(|name| loose_artist(name) != credit)
            .map(|name| {
                format!(
                    "{} {}",
                    lull_core::ids::normalize_artist(name),
                    lull_core::ids::normalize(&track.title)
                )
            })
    }

    /// The searches to try, in order, while each finds nothing: the credit's alias, then the
    /// looser words (a Hall & Oates song gets both).
    pub fn follow_ups(track: &Track, wanted: &Wanted, first: &str) -> Vec<String> {
        Self::alias_query(track)
            .into_iter()
            .chain(wanted.looser_query(first))
            .collect()
    }

    /// The looser second search, for when the first finds nothing: the title without its tags
    /// and the artist's longest word (peers spell names differently: "Beyonce", "Sigur Ros").
    pub fn looser_query(&self, first: &str) -> Option<String> {
        let word = self
            .artist
            .split(' ')
            .max_by_key(|w| w.chars().count())
            .unwrap_or_default();
        let looser = format!("{} {}", word, self.title).trim().to_owned();
        (looser != first && looser.chars().count() >= 3).then_some(looser)
    }

    /// Whether a file found as `found` (parsed from `path`, `length` long) is this song.
    pub fn matches(&self, found: &Track, length: Option<u32>, path: &str) -> bool {
        self.matches_named(&found.artist, &found.title, length, path)
    }

    /// `matches`, for a file its path names as `artist` and `title`.
    pub fn matches_named(&self, artist: &str, title: &str, length: Option<u32>, path: &str) -> bool {
        self.matches_exact(artist, title, path)
            && self.length_matches(length)
            && !self.unconfirmed_edit(title, length, path)
    }

    /// A file a search listed for this very recording (held under its id): the id already vouches
    /// for its names, and it may report no length. A length that is there must agree, and it must
    /// read as no other version of the song: a file shares the id through a folder tag the path
    /// reader drops, or through a search's matches, so a live or remixed file can hold it.
    pub fn matches_listed(&self, title: &str, length: Option<u32>, path: &str) -> bool {
        !self.length_disagrees(length)
            && !self.another_version(title, path)
            && !self.unconfirmed_edit(title, length, path)
    }

    /// A file that names itself an edit ("Song (Radio Edit).mp3") and reports no length: nothing
    /// tells it from the plain song but its name, and the name says it is not. The catalog track
    /// that names the edit (its words have "edit") is the one that plays it, and a length that
    /// agrees is the proof the name alone lacks.
    fn unconfirmed_edit(&self, title: &str, length: Option<u32>, path: &str) -> bool {
        if length.is_some_and(|value| value > 0) || self.words.iter().any(|word| word == "edit") {
            return false;
        }
        let file_name = path.rsplit(['\\', '/']).next().unwrap_or(path);
        let says_edit = |text: &str| normalize(text).split(' ').any(|word| word == "edit");
        says_edit(title) || says_edit(without_extension(file_name))
    }

    /// Whether a reported length is known on both sides and apart: another edit.
    pub fn length_disagrees(&self, length: Option<u32>) -> bool {
        matches!(
            (self.duration, length.filter(|value| *value > 0)),
            (Some(wanted), Some(found)) if wanted.abs_diff(found) > LENGTH_SLACK_S
        )
    }

    fn matches_exact(&self, artist: &str, title: &str, path: &str) -> bool {
        self.title_matches(&loose_title(title))
            && self.artist_matches(artist, path)
            && !self.another_version(title, path)
    }

    fn another_version(&self, title: &str, path: &str) -> bool {
        versions::is_another_version(title, false, &self.words)
            || versions::live_mismatch_in(&[title, without_extension(path)], false, &self.raw_title, &self.album)
    }

    fn title_matches(&self, title: &str) -> bool {
        title == self.title
            || (numbers(title) == numbers(&self.title)
                && same_recording_words(title, &self.title)
                && close(title, &self.title))
    }

    /// The credited artist, any one of several credited ("A, B & C"), or, when the path parser
    /// got the artist wrong (a compilation, an odd share), the artist's name in the path itself.
    pub fn artist_matches(&self, artist: &str, path: &str) -> bool {
        if self.artist.is_empty() {
            return true;
        }
        let whole = loose_artist(artist);
        if whole == self.artist || self.aliases.contains(&whole) || close(&whole, &self.artist) {
            return true;
        }
        if credits(artist).any(|a| a == self.artist) {
            return true;
        }
        self.artist.chars().count() >= 4 && contains_words(&loose_artist(path), &self.artist)
    }

    /// A length known on both sides must agree; a missing one says nothing here, so names
    /// decide. Sources ranks such a copy after every copy whose length agrees.
    fn length_matches(&self, found: Option<u32>) -> bool {
        !self.length_disagrees(found)
    }
}

/// A file's path without its audio extension: "Song Live at Wembley.flac" names the venue
/// Wembley, not "wembley flac", and "Live in the Moment.flac" is still the song's own title.
fn without_extension(path: &str) -> &str {
    match path.rsplit_once('.') {
        Some((stem, ext)) if (1..=5).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric()) => stem,
        _ => path,
    }
}

/// Each artist of a credit such as "Daft Punk, Pharrell Williams & Nile Rodgers".
fn credits(artist: &str) -> impl Iterator<Item = String> + '_ {
    artist
        .split([',', '&', '/', ';', '+'])
        .flat_map(|part| part.split(" x ").flat_map(|p| p.split(" with ")))
        .map(loose_artist)
        .filter(|a| !a.is_empty())
}

/// The numbers in a name: "Part 1" and "Part 2" are different songs however alike they look.
fn numbers(s: &str) -> Vec<&str> {
    s.split(' ').filter(|w| w.bytes().all(|b| b.is_ascii_digit())).collect()
}

fn contains_words(haystack: &str, needle: &str) -> bool {
    format!(" {haystack} ").contains(&format!(" {needle} "))
}

fn same_recording_words(a: &str, b: &str) -> bool {
    let has = |s: &str, w: &str| s.split(' ').any(|x| x == w);
    OTHER_RECORDING.iter().all(|w| has(a, w) == has(b, w))
}

/// Alike but for spacing ("dont" and "don t") and a slip per `LETTERS_PER_SLIP` letters.
fn close(a: &str, b: &str) -> bool {
    let (a, b) = (a.replace(' ', ""), b.replace(' ', ""));
    let letters = a.chars().count().max(b.chars().count());
    letters > 0 && levenshtein(&a, &b) <= letters / LETTERS_PER_SLIP
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(ca != *cb)).min(above + 1).min(row[j] + 1);
            diagonal = above;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use lull_core::ids::{AlbumId, ArtistId, TrackId};

    fn track(artist: &str, title: &str, duration: Option<u32>) -> Track {
        Track {
            id: TrackId::of(artist, "", title),
            title: title.into(),
            artist_id: ArtistId::of(artist),
            album_id: AlbumId::of(artist, ""),
            artist: artist.into(),
            album: String::new(),
            year: None,
            no: None,
            disc: None,
            duration,
            tags: Vec::new(),
            saved: false,
            file: None,
        }
    }

    fn wanted() -> Wanted {
        Wanted::of(&track("Beyoncé", "Don't Stop the Paper Moon", Some(214)))
    }

    #[test]
    fn the_same_song_matches_through_tags_spelling_and_credits() {
        let w = wanted();
        for (artist, title, path) in [
            ("Beyonce", "Dont Stop the Paper Moon", "x"),
            ("Beyoncé", "Don't Stop the Paper Moon (2011 Remaster)", "x"),
            ("Beyoncé feat. Jay-Z", "Don't Stop the Paper Moon - Radio Edit", "x"),
            ("Beyoncé, Jay-Z", "Don't Stop the Paper Moon", "x"),
            (
                "Various Artists",
                "Don't Stop the Paper Moon",
                "Hits 2003\\Beyonce - Don't Stop.mp3",
            ),
        ] {
            assert!(
                w.matches(&track(artist, title, None), Some(212), path),
                "{artist} / {title}"
            );
        }
        assert!(
            w.matches(&track("Beyonce", "Don't Stop the Paper Moon", None), None, "x"),
            "a file with a missing length still matches by name when a search compares it"
        );
    }

    #[test]
    fn confirmed_duo_alias_matches_and_supplies_one_bounded_query() {
        let track = track("Daryl Hall & John Oates", "I Can't Go for That (No Can Do)", Some(309));
        let wanted = Wanted::of(&track);
        assert!(wanted.matches_named("Hall & Oates", "I Can't Go for That (No Can Do)", Some(309), ""));
        assert!(!wanted.matches_named("Daryl Hall", "I Can't Go for That (No Can Do)", Some(309), ""));
        assert_eq!(
            Wanted::alias_query(&track).as_deref(),
            Some("hall oates i can t go for that no can do")
        );
    }

    /// An empty first search tries the credit's alias and then the looser words, never the alias twice.
    #[test]
    fn an_empty_search_tries_the_alias_then_the_looser_words() {
        let track = track("Daryl Hall & John Oates", "I Can't Go for That (No Can Do)", Some(309));
        let wanted = Wanted::of(&track);
        let first = Wanted::query(&track);
        let follow = Wanted::follow_ups(&track, &wanted, &first);
        assert_eq!(follow.len(), 2);
        assert_eq!(Some(&follow[0]), Wanted::alias_query(&track).as_ref());
        assert_eq!(Some(&follow[1]), wanted.looser_query(&first).as_ref());
    }

    #[test]
    fn a_missing_length_matches_by_name_and_only_a_length_that_disagrees_is_another_edit() {
        let w = Wanted::of(&track(
            "Daryl Hall & John Oates",
            "I Can't Go for That (No Can Do)",
            Some(309),
        ));
        let named = |w: &Wanted, length| w.matches_named("Hall & Oates", "I Can't Go for That (No Can Do)", length, "");
        assert!(named(&w, None), "a missing length is for ranking, not for matching");
        assert!(named(&w, Some(0)));
        assert!(named(&w, Some(309)));
        assert!(!named(&w, Some(228)), "another edit");
        let unknown = Wanted::of(&track(
            "Daryl Hall & John Oates",
            "I Can't Go for That (No Can Do)",
            None,
        ));
        assert!(named(&unknown, Some(309)));
        assert!(named(&unknown, None));
    }

    /// A row's listed file may report no length, but one that is reported must still agree.
    #[test]
    fn a_listed_file_may_lack_a_length_but_not_disagree() {
        let w = Wanted::of(&track(
            "Daryl Hall & John Oates",
            "I Can't Go for That (No Can Do)",
            Some(309),
        ));
        let named = |length| w.matches_listed("I Can't Go for That (No Can Do)", length, "");
        assert!(named(None));
        assert!(named(Some(0)));
        assert!(named(Some(307)));
        assert!(!named(Some(228)), "another edit");
    }

    #[test]
    fn other_songs_and_other_artists_do_not_match() {
        let w = wanted();
        for (artist, title) in [
            ("Beyoncé", "Don't Stop the Paper Moon (Remix)"),
            ("Beyoncé", "Paper Moon"),
            ("Solange", "Don't Stop the Paper Moon"),
            ("Various Artists", "Don't Stop the Paper Moon"),
        ] {
            assert!(
                !w.matches(&track(artist, title, None), Some(214), "x"),
                "{artist} / {title}"
            );
        }
        let part = Wanted::of(&track("Ana Lua", "Symphony of Glass Part 1", None));
        assert!(
            !part.matches(&track("Ana Lua", "Symphony of Glass Part 2", None), None, "x"),
            "numbers must agree"
        );
        let short = Wanted::of(&track("Ana Lua", "Intro", None));
        assert!(!short.matches(&track("Ana Lua", "Outro", None), None, "x"));
    }

    #[test]
    fn a_file_of_another_length_is_another_recording() {
        let w = wanted();
        let found = track("Beyonce", "Don't Stop the Paper Moon", None);
        assert!(w.matches(&found, Some(219), "x"));
        assert!(!w.matches(&found, Some(245), "x"), "an edit or extended take");
        let live = track("Beyonce", "Don't Stop the Paper Moon (Live)", None);
        assert!(!w.matches(&live, Some(301), "x"), "a live take runs longer");
    }

    fn with_album(mut t: Track, album: &str) -> Track {
        t.album = album.into();
        t
    }

    #[test]
    fn a_live_file_of_the_studio_length_is_refused() {
        // The tag is dropped before titles are compared, so only the version rule stops it.
        let w = Wanted::of(&with_album(track("Radiohead", "Creep", Some(238)), "Pablo Honey"));
        assert!(w.matches(&track("Radiohead", "Creep", None), Some(238), "x"));
        for title in ["Creep (Live)", "Creep [Live at the BBC]", "Creep - Live"] {
            assert!(!w.matches(&track("Radiohead", title, None), Some(239), "x"), "{title}");
        }
    }

    #[test]
    fn songs_with_live_in_their_own_words_keep_their_files() {
        for (artist, title, album) in [
            ("Wings", "Live and Let Die", "Band on the Run"),
            ("Oasis", "Live Forever", "Definitely Maybe"),
        ] {
            let w = Wanted::of(&with_album(track(artist, title, Some(190)), album));
            assert!(w.matches(&track(artist, title, None), Some(190), "x"), "{title}");
        }
    }

    /// The audio extension is not part of what a path says: a literal "Live" title stays a title
    /// and a venue is the place named, never "<place> flac".
    #[test]
    fn a_files_extension_is_not_read_as_a_live_marker_or_a_venue() {
        let moment = Wanted::of(&track("Ride", "Live in the Moment", Some(200)));
        assert!(moment.matches_named(
            "Ride",
            "Live in the Moment",
            Some(200),
            "Ride - Live in the Moment.flac"
        ));
        let wembley = Wanted::of(&with_album(
            track("Queen", "Tie Your Mother Down", Some(230)),
            "Live at Wembley",
        ));
        assert!(wembley.matches_named(
            "Queen",
            "Tie Your Mother Down",
            Some(230),
            "Queen/Live at Wembley/Tie Your Mother Down.flac"
        ));
        assert!(
            !wembley.matches_named(
                "Queen",
                "Tie Your Mother Down",
                Some(230),
                "Queen/Live at Hammersmith/Tie Your Mother Down.flac"
            ),
            "another venue is another performance"
        );
    }

    #[test]
    fn a_live_albums_songs_and_live_rows_find_their_live_files() {
        let album = Wanted::of(&with_album(
            track("Radiohead", "Creep", Some(240)),
            "I Might Be Wrong: Live Recordings",
        ));
        assert!(album.matches(&track("Radiohead", "Creep (Live)", None), Some(240), "x"));
        let row = Wanted::of(&track("Radiohead", "Creep (Live)", Some(240)));
        assert!(row.matches(&track("Radiohead", "Creep (Live)", None), Some(240), "x"));
        assert!(
            !row.matches(&track("Radiohead", "Creep (Live)", None), Some(260), "x"),
            "the length still decides between live takes"
        );
    }

    #[test]
    fn an_album_matches_its_folders_and_not_other_editions_or_artists() {
        let w = Wanted::album("Sigur Rós", "Ágætis byrjun");
        assert!(w.matches_album("Agaetis Byrjun", "Sigur Ros", "x"));
        assert!(w.matches_album("Ágætis byrjun (Remastered)", "Sigur Rós", "x"));
        assert!(
            !w.matches_album("Ágætis byrjun (Remixes)", "Sigur Rós", "x"),
            "another record"
        );
        assert!(!w.matches_album("Ágætis byrjun", "Amiina", "x"));
        let vol = Wanted::album("Ana Lua", "Night Tapes Vol. 2");
        assert!(
            !vol.matches_album("Night Tapes Vol. 1", "Ana Lua", "x"),
            "numbers must agree"
        );
    }

    #[test]
    fn the_second_query_is_looser_than_the_first() {
        let t = track("Sigur Rós", "Hoppípolla (Remastered)", None);
        let first = Wanted::query(&t);
        assert_eq!(Wanted::of(&t).looser_query(&first).as_deref(), Some("sigur hoppipolla"));
    }
}
