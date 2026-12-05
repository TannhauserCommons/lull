//! Is a candidate copy another recording of the song asked for? One rule for every source (YouTube
//! uploads, Soulseek files): a title naming a live take, cover, remix and the like makes another
//! recording, unless the song's own artist, title or album has the word ("Live and Let Die", a
//! live album's songs). Length and sound are checked besides, never instead: a live take can run
//! as long as the studio one, and a sound check let live takes sung over the record through
//! (ADR-0016).

use crate::ids::normalize;

/// Words that make another recording when the candidate has them and the song doesn't. Each entry
/// is a run of words in the candidate's normalized title.
pub const OTHER_VERSION: &[&[&str]] = &[
    &["live"],
    &["cover"],
    &["covers"],
    &["covered"],
    &["nightcore"],
    &["sped", "up"],
    &["speed", "up"],
    &["spedup"],
    &["slowed"],
    &["reverb"],
    &["8d"],
    &["karaoke"],
    &["instrumental"],
    &["remix"],
    &["acoustic"],
    &["unplugged"],
    &["demo"],
    &["reaction"],
    &["tutorial"],
    &["lesson"],
    &["piano"],
    &["guitar"],
    &["drum"],
    &["bass", "boosted"],
    &["mashup"],
    &["parody"],
    &["loop"],
    &["hour"],
    &["hours"],
    &["concert"],
    // A fan's hour-long loop of the song, a vocals-only track: they sound like the song.
    &["extended"],
    &["acapella"],
    &["a", "cappella"],
];

/// The words of a song's artist, title and album, as written (version tags kept): what exempts a
/// candidate's word, so "Live Forever" or a live album's songs may be "live".
pub fn song_words(parts: &[&str]) -> Vec<String> {
    normalize(&parts.join(" ")).split(' ').map(str::to_owned).collect()
}

/// Whether a candidate titled `title` is another recording than the song whose words are
/// `song_words`. `flagged_live` is the source's own say that it is a live recording (a recorded
/// stream).
pub fn is_another_version(title: &str, flagged_live: bool, song_words: &[String]) -> bool {
    let candidate: Vec<String> = normalize(title).split(' ').map(str::to_owned).collect();
    let song_has = |run: &[&str]| run.iter().all(|w| song_words.iter().any(|x| x == w));
    let candidate_has = |run: &[&str]| {
        candidate
            .windows(run.len())
            .any(|win| win.iter().zip(run).all(|(a, b)| a == b))
    };
    (flagged_live && !song_has(&["live"])) || OTHER_VERSION.iter().any(|run| candidate_has(run) && !song_has(run))
}

/// Whether `candidate` is a live performance where the song isn't, or the reverse. Only a
/// performance marker counts (`performance_markers`): a bare "live" is a word of its own, so the
/// band Live and "I Want to Live" are not performances. A studio song refuses a live candidate
/// (unless its album has the word live: "Live After Death" holds live songs by name), a live
/// song refuses a studio one, and a live song's candidate that names a place names the same one.
pub fn live_mismatch(candidate: &str, flagged_live: bool, title: &str, album: &str) -> bool {
    live_mismatch_in(&[candidate], flagged_live, title, album)
}

/// `live_mismatch` for a candidate that has several fields (a file's title and its path, a
/// chapter and its upload's title): each is read on its own, so a trailing "- Live" or a venue
/// never runs into the next field's words, and the candidate's annotations are all of them.
pub fn live_mismatch_in(fields: &[&str], flagged_live: bool, title: &str, album: &str) -> bool {
    let own = format!(" {} ", normalize(&crate::ids::loose_title(title)));
    // A marker that is the song's own words ("Live in the Moment") is the title, not a performance,
    // whether the candidate repeats it bare or behind an artist.
    let retained = |text: &str| -> Vec<String> {
        performance_markers(text)
            .into_iter()
            .filter(|m| !own.contains(&format!(" {m} ")))
            .collect()
    };
    let (in_title, in_album) = (retained(title), retained(album));
    let wanted_live = !in_title.is_empty() || !in_album.is_empty();
    let candidate: Vec<String> = fields.iter().flat_map(|field| retained(field)).collect();
    let candidate_live = flagged_live || !candidate.is_empty();
    // An album titled with the bare word live ("Live Killers") holds live files without a marker.
    let album_says_live = normalize(album).split_whitespace().any(|w| w == "live");
    if candidate_live != wanted_live && !(candidate_live && album_says_live) {
        return true;
    }
    // The place comes from the performance annotation kept, field by field: never from words of a
    // title that merely read like one.
    let venue = in_title.iter().chain(&in_album).find_map(|m| venue_after_live(m));
    if let Some(venue) = venue {
        // The candidate's own annotation names the place: the venue's words elsewhere in its title
        // ("Wembley Song (Live at Hammersmith)") are another thing.
        // Every place it names must be the wanted one: a second, conflicting annotation (the
        // parent's and the chapter's) is no match. One that names no place ("(Live)") may be it.
        return candidate
            .iter()
            .filter_map(|m| venue_after_live(m))
            .any(|place| !same_place(&place, &venue));
    }
    false
}

/// The place of a performance marker: what follows "live at", "live in" or "live from".
fn venue_after_live(marker: &str) -> Option<String> {
    let words: Vec<_> = marker.split_whitespace().collect();
    let at = words
        .windows(2)
        .position(|pair| pair[0] == "live" && matches!(pair[1], "at" | "in" | "from"))?;
    let venue = words[at + 2..].join(" ");
    (!venue.is_empty()).then_some(venue)
}

/// Whether two places are one: the words of one (years aside) are all in the other, so
/// "Wembley Stadium" and "Wembley '86", or "Dublin 2014" and "Dublin", are the same.
fn same_place(a: &str, b: &str) -> bool {
    let words = |place: &str| -> Vec<String> {
        place
            .split_whitespace()
            .filter(|w| !w.chars().all(|c| c.is_ascii_digit()))
            .map(str::to_owned)
            .collect()
    };
    let (a, b) = (words(a), words(b));
    a.iter().all(|w| b.contains(w)) || b.iter().all(|w| a.contains(w))
}

/// Words after "live" that say a performance, not a title that merely has the word.
const PERFORMANCE_WORDS: &[&str] = &[
    "at",
    "in",
    "from",
    "on",
    "session",
    "sessions",
    "recording",
    "recordings",
    "version",
    "performance",
    "concert",
];

/// Whether "Live" ends the part after a separator ("Song - Live.flac"), extension aside.
fn set_off_live(part: &str) -> bool {
    let part = part.trim();
    let stem = part
        .rsplit_once('.')
        .filter(|(_, ext)| ext.len() <= 4 && ext.chars().all(|c| c.is_ascii_alphanumeric()))
        .map_or(part, |(stem, _)| stem);
    [" - ", " \u{2013} ", " \u{2014} ", ": ", ", "].iter().any(|sep| {
        stem.rsplit_once(sep)
            .is_some_and(|(_, last)| last.trim().eq_ignore_ascii_case("live"))
    })
}

/// What in `text` marks a live performance, each normalized: a bracketed tag with "live" or
/// "concert", "live at/in/from ..." and its kin, "in concert", and "Live" set off after a
/// dash, colon or comma ("Song - Live"). A path or title is read part by part (folders, then the
/// file), so a band folder named "Live" is no marker.
fn performance_markers(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for part in text.split(['\\', '/']) {
        let mut outside = String::new();
        let mut depth = 0usize;
        let mut tag = String::new();
        for c in part.chars() {
            match c {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => {
                    depth = depth.saturating_sub(1);
                    let words = normalize(&tag);
                    if words.split_whitespace().any(|w| w == "live" || w == "concert") {
                        found.push(words);
                    }
                    tag.clear();
                }
                _ if depth > 0 => tag.push(c),
                _ => outside.push(c),
            }
        }
        let normalized = normalize(&outside);
        let words: Vec<&str> = normalized.split_whitespace().collect();
        let phrase = words.windows(2).position(|pair| {
            (pair[0] == "live" && PERFORMANCE_WORDS.contains(&pair[1])) || (pair[0] == "in" && pair[1] == "concert")
        });
        if let Some(at) = phrase {
            found.push(words[at..].join(" "));
        }
        let set_off = set_off_live(&outside);
        if set_off {
            found.push("live".to_owned());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(title: &str, flagged_live: bool, song: &[&str]) -> bool {
        is_another_version(title, flagged_live, &song_words(song))
    }

    #[test]
    fn a_live_take_is_another_version_unless_the_song_says_live() {
        assert!(refused("Creep (Live)", false, &["Radiohead", "Creep", "Pablo Honey"]));
        assert!(
            refused("Creep", true, &["Radiohead", "Creep", "Pablo Honey"]),
            "a recorded stream"
        );
        assert!(!refused("Creep", false, &["Radiohead", "Creep", "Pablo Honey"]));
    }

    #[test]
    fn the_songs_own_words_are_the_exception() {
        assert!(!refused(
            "Live and Let Die",
            false,
            &["Wings", "Live and Let Die", "Band on the Run"]
        ));
        assert!(!refused(
            "Live Forever",
            false,
            &["Oasis", "Live Forever", "Definitely Maybe"]
        ));
        assert!(
            !refused(
                "Creep (Live)",
                false,
                &["Radiohead", "Creep", "I Might Be Wrong: Live Recordings"]
            ),
            "a live album's song"
        );
        assert!(!refused(
            "Creep",
            true,
            &["Radiohead", "Creep", "I Might Be Wrong: Live Recordings"]
        ));
        assert!(
            refused(
                "Live and Let Die (Karaoke)",
                false,
                &["Wings", "Live and Let Die", "Band on the Run"]
            ),
            "the exception is for the song's own words only"
        );
    }

    #[test]
    fn literal_live_in_the_title_does_not_excuse_a_live_performance() {
        assert!(!live_mismatch(
            "Oasis - Live Forever",
            false,
            "Live Forever",
            "Definitely Maybe"
        ));
        assert!(live_mismatch(
            "Oasis - Live Forever (Live at Wembley)",
            false,
            "Live Forever",
            "Definitely Maybe"
        ));
        assert!(live_mismatch(
            "Oasis - Live Forever",
            true,
            "Live Forever",
            "Definitely Maybe"
        ));
        assert!(live_mismatch("Radiohead - Creep (Live)", false, "Creep", "Pablo Honey"));
        assert!(!live_mismatch(
            "Radiohead - Creep (Live)",
            false,
            "Creep",
            "I Might Be Wrong: Live Recordings"
        ));
        assert!(live_mismatch(
            "Daryl Hall & John Oates - I Can't Go for That (Live at the Troubadour)",
            false,
            "I Can't Go for That (No Can Do)",
            "Live in Dublin"
        ));
        assert!(!live_mismatch(
            "Daryl Hall & John Oates - I Can't Go for That (No Can Do) (Live in Dublin)",
            false,
            "I Can't Go for That (No Can Do)",
            "Live in Dublin"
        ));
    }

    /// A bare "live" is a word: the band Live's studio songs and "I Want to Live" are not
    /// performances, while "Song - Live" and "(Live at X)" are.
    #[test]
    fn a_bare_live_is_a_word_and_a_set_off_or_bracketed_live_is_a_performance() {
        let path = "Live\\Throwing Copper\\05 - Lightning Crashes.flac";
        assert!(!live_mismatch(path, false, "Lightning Crashes", "Throwing Copper"));
        assert!(!live_mismatch("I Want to Live.flac", false, "I Want to Live", "Single"));
        assert!(!live_mismatch(
            "Grateful Dead - I Want to Live",
            false,
            "I Want to Live",
            "Single"
        ));
        assert!(live_mismatch(
            "Artist\\Album\\01 - Song - Live.flac",
            false,
            "Song",
            "Album"
        ));
        assert!(live_mismatch("Artist - Song [Live]", false, "Song", "Album"));
        assert!(live_mismatch("Artist - Song (In Concert)", false, "Song", "Album"));
    }

    /// A title that reads like a performance marker ("Live in the Moment") is the song's own words
    /// bare or behind its artist; only a marker the title doesn't hold makes a performance, and a
    /// venue is the place alone, not the words after it.
    #[test]
    fn a_title_that_reads_like_a_performance_is_the_song_and_a_venue_is_the_place() {
        for candidate in ["Live in the Moment", "Artist - Live in the Moment"] {
            assert!(
                !live_mismatch(candidate, false, "Live in the Moment", "Album"),
                "{candidate}"
            );
        }
        assert!(live_mismatch(
            "Artist - Live in the Moment (Live at Wembley)",
            false,
            "Live in the Moment",
            "Album"
        ));
        assert!(!live_mismatch(
            "Artist - Song (Live at Wembley) 1986 remaster",
            false,
            "Song (Live at Wembley)",
            "Album"
        ));
    }

    /// A live album's song whose own title reads like a performance: the venue is the album's
    /// annotation, never the words of the title.
    #[test]
    fn a_venue_comes_from_the_annotation_and_not_from_a_title_that_reads_like_one() {
        let (title, album) = ("Live in the Moment", "Live in Dublin");
        assert!(!live_mismatch(
            "Artist - Live in the Moment (Live in Dublin)",
            false,
            title,
            album
        ));
        assert!(live_mismatch(
            "Artist - Live in the Moment (Live at Wembley)",
            false,
            title,
            album
        ));
        assert!(live_mismatch("Artist - Live in the Moment", false, title, album));
    }

    /// The venue is the candidate's own annotation, not any word of its title.
    #[test]
    fn a_venue_named_outside_the_candidates_annotation_is_no_match() {
        let (title, album) = ("Song", "Live at Wembley");
        assert!(!live_mismatch("Artist - Song (Live at Wembley)", false, title, album));
        assert!(live_mismatch("Wembley Song (Live at Hammersmith)", false, title, album));
        assert!(
            !live_mismatch("Wembley Song - Live", false, title, album),
            "a bare Live names no other place"
        );
    }

    /// Captain: gates must not cost real sources. A live album's song keeps its "(Live)" files
    /// when the place is the same one spelled another way, and loses only another place's.
    #[test]
    fn a_live_albums_song_keeps_files_that_name_its_place_another_way() {
        let song = "Song";
        assert!(!live_mismatch("A - Song (Live)", false, song, "Live at Wembley"));
        assert!(!live_mismatch(
            "A - Song (Live at Wembley '86)",
            false,
            song,
            "Live at Wembley Stadium"
        ));
        assert!(!live_mismatch(
            "A - Song (Live in Dublin 2014)",
            false,
            song,
            "Live in Dublin"
        ));
        assert!(live_mismatch("A - Song (Live in Cork)", false, song, "Live in Dublin"));
        assert!(
            live_mismatch("A - Song", false, song, "Live in Dublin"),
            "a studio file is not the live song"
        );
    }

    /// An album titled with the bare word live holds its songs live without any marker: their
    /// "(Live)" files are the songs (Live After Death, Live Killers), a studio album's are not.
    #[test]
    fn an_album_titled_with_the_word_live_keeps_its_live_files() {
        for album in ["Live After Death", "Live Killers", "Greatest Hits Live"] {
            assert!(
                !live_mismatch("Iron Maiden - Wasted Years (Live)", false, "Wasted Years", album),
                "{album}"
            );
            assert!(
                !live_mismatch("Iron Maiden - Wasted Years", true, "Wasted Years", album),
                "{album} stream"
            );
        }
        assert!(live_mismatch(
            "Iron Maiden - Wasted Years (Live)",
            false,
            "Wasted Years",
            "Somewhere in Time"
        ));
    }

    /// A file's title and path, or a chapter and its upload, are read field by field: a parent
    /// ending "- Live" keeps its marker, and a venue stops at the end of its own field.
    #[test]
    fn each_field_of_a_candidate_is_read_on_its_own() {
        assert!(live_mismatch_in(
            &["Artist - Album - Live", "Song"],
            false,
            "Song",
            "Album"
        ));
        assert!(!live_mismatch_in(
            &["Artist - Album - Live", "Song"],
            false,
            "Song",
            "Album - Live"
        ));
        assert!(!live_mismatch_in(
            &["Artist - Live at Wembley", "Song"],
            false,
            "Song",
            "Live at Wembley"
        ));
        assert!(
            live_mismatch_in(
                &["Artist - Live at Wembley", "Song (Live at Hammersmith)"],
                false,
                "Song",
                "Live at Wembley"
            ),
            "conflicting annotations in two fields"
        );
        assert!(live_mismatch_in(
            &["Artist - Live at Wembley", "Song"],
            false,
            "Song",
            "Live at Hammersmith"
        ));
    }

    /// A file's title and path, or a chapter and its upload, are read field by field: a parent
    /// ending "- Live" keeps its marker, and a venue stops at the end of its own field.
    #[test]
    fn each_field_of_a_candidate_is_read_on_its_own() {
        assert!(live_mismatch_in(
            &["Artist - Album - Live", "Song"],
            false,
            "Song",
            "Album"
        ));
        assert!(!live_mismatch_in(
            &["Artist - Album - Live", "Song"],
            false,
            "Song",
            "Album - Live"
        ));
        assert!(!live_mismatch_in(
            &["Artist - Live at Wembley", "Song"],
            false,
            "Song",
            "Live at Wembley"
        ));
        assert!(
            live_mismatch_in(
                &["Artist - Live at Wembley", "Song (Live at Hammersmith)"],
                false,
                "Song",
                "Live at Wembley"
            ),
            "conflicting annotations in two fields"
        );
        assert!(live_mismatch_in(
            &["Artist - Live at Wembley", "Song"],
            false,
            "Song",
            "Live at Hammersmith"
        ));
    }

    #[test]
    fn a_run_of_words_needs_all_its_words_in_order() {
        assert!(refused("Song (Sped Up)", false, &["A", "Song", ""]));
        assert!(
            !refused("Sped Song", false, &["A", "Song", ""]),
            "'sped' alone is no sped-up run"
        );
        assert!(
            !refused("Delivery", false, &["A", "Song", ""]),
            "live inside a word is no live"
        );
    }
}
