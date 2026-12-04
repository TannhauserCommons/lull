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
