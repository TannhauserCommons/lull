//! One row per song in search: the recordings the listener's answers hold, grouped (switch
//! `song-groups`, ADR-0096; docs/context/discovery.md#song-groups).
//!
//! A group is a search-only view over existing track ids. Nothing in the library, likes, history,
//! playlists, queue or cache ever holds a group id: every action still names a concrete track.
//!
//! - **Same group:** the same artist (a placed namesake by its id, any other by its loose credit and
//!   confirmed whole-credit aliases) and the same title once its version tags are dropped. Similar
//!   spelling never groups.
//! - **Versions:** a recording is one version. The same version tags and lengths within
//!   [`SAME_LENGTH_S`] are one recording on several releases: they share a version and keep their
//!   own track ids in `releases`. A missing length is no evidence, so it stands apart; an edit, a
//!   remix or another length is a version of its own.
//! - **Apart:** a live take is its own group, never the studio song or another live take, and a
//!   cover by another artist is another artist's group.
//! - **Order:** the order the rows came in. A late row joins its group or ends the list; no group
//!   or version moves.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use lull_core::ids::{ArtistId, TrackId, artist_aliases, loose_artist, loose_title};
use lull_core::model::Track;
use lull_core::{Error, Result, catalog, flags};
use serde::{Deserialize, Serialize};

use super::merge::SAME_LENGTH_S;
use super::query::without_versions;
use crate::Service;

/// Ids one request may name: Songs and Only on Soulseek together stay well within it.
const MAX_IDS: usize = 400;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SongGroup {
    /// `sg-…`, the same for the same artist and song whatever order rows arrive in.
    pub id: String,
    /// The track the row shows and plain actions use: the row search listed first (search already puts the best match first), so late rows never change it.
    pub track: TrackId,
    pub versions: Vec<Version>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Version {
    /// The track this version plays and acts on.
    pub track: TrackId,
    /// The same recording on other releases: their own track ids, kept as they are.
    pub releases: Vec<TrackId>,
    /// What the title says makes it another take ("edit", "remix"); empty for the song itself.
    pub tags: Vec<String>,
    pub live: bool,
    pub duration: Option<u32>,
}

/// The tracks in groups, in the order of their first row.
pub fn group(tracks: &[Track]) -> Vec<SongGroup> {
    let mut groups: Vec<SongGroup> = Vec::new();
    let mut at: HashMap<Key, usize> = HashMap::new();
    for t in tracks {
        let (base, tags) = without_versions(&t.title);
        let live = tags.iter().any(|w| w == "live");
        let key = key(t, &base, live);
        let i = *at.entry(key.clone()).or_insert_with(|| {
            groups.push(SongGroup {
                id: format!("sg-{}", &TrackId::of(&key.0, &key.1, &key.2).0[2..]),
                track: t.id.clone(),
                versions: Vec::new(),
            });
            groups.len() - 1
        });
        let g = &mut groups[i];
        if g.versions.iter().any(|v| v.track == t.id || v.releases.contains(&t.id)) {
            continue;
        }
        match g.versions.iter_mut().find(|v| same_recording(v, &tags, live, t)) {
            Some(v) => v.releases.push(t.id.clone()),
            None => g.versions.push(Version {
                track: t.id.clone(),
                releases: Vec::new(),
                tags,
                live,
                duration: t.duration,
            }),
        }
    }
    groups
}

/// What makes a group: the artist, the song, and for a live take its own id (a concert's recording is never the song). Kept in
/// parts so the group id never reads one split of the words as another ("A B" / "C" and "A" / "B C").
type Key = (String, String, String);

fn key(t: &Track, base: &str, live: bool) -> Key {
    let artist = if t.artist_id == ArtistId::of(&t.artist) {
        artist_aliases(&t.artist)
            .first()
            .map_or_else(|| loose_artist(&t.artist), |a| loose_artist(a))
    } else {
        t.artist_id.0.clone()
    };
    let title = loose_title(base);
    (artist, title, if live { t.id.0.clone() } else { String::new() })
}

fn same_recording(v: &Version, tags: &[String], live: bool, t: &Track) -> bool {
    !live
        && !v.live
        && v.tags == tags
        && matches!((v.duration, t.duration), (Some(a), Some(b)) if a.abs_diff(b) <= SAME_LENGTH_S)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Body {
    track_ids: Vec<TrackId>,
}

/// `POST /api/search/groups { trackIds }`: the groups of the songs a search page shows, in their
/// order. Ids the catalog doesn't hold are left out: their rows stay as they are. 404 while the
/// switch is off.
pub async fn post(
    State(svc): State<Arc<Service>>,
    body: std::result::Result<Json<Body>, JsonRejection>,
) -> Result<Json<serde_json::Value>> {
    if !svc.ctx.config.flags.on(&flags::SONG_GROUPS) {
        return Err(Error::NotFound("Song groups are not on.".into()));
    }
    let Json(body) = body.map_err(|e| Error::BadRequest(e.body_text()))?;
    if body.track_ids.len() > MAX_IDS {
        return Err(Error::BadRequest(format!("Ask for at most {MAX_IDS} songs at once.")));
    }
    let tracks = svc
        .ctx
        .db
        .call(move |c| {
            let mut found = Vec::with_capacity(body.track_ids.len());
            for id in &body.track_ids {
                found.extend(catalog::track(c, id)?);
            }
            Ok(found)
        })
        .await?;
    Ok(Json(serde_json::json!({ "groups": group(&tracks) })))
}

#[cfg(test)]
mod tests {
    use lull_core::ids::AlbumId;

    use super::*;

    fn track(artist: &str, title: &str, album: &str, duration: Option<u32>) -> Track {
        Track {
            id: TrackId::of(artist, album, title),
            title: title.into(),
            artist_id: ArtistId::of(artist),
            artist: artist.into(),
            album_id: AlbumId::of(artist, album),
            album: album.into(),
            year: None,
            no: None,
            disc: None,
            duration,
            tags: Vec::new(),
            saved: false,
            file: None,
        }
    }

    fn ids(g: &SongGroup) -> Vec<&TrackId> {
        g.versions.iter().map(|v| &v.track).collect()
    }

    /// The listener's report: ten rows of one Hall & Oates song, credited both ways, across
    /// compilations whose lengths differ by seconds, plus a piano remix and a live take.
    fn hall_and_oates() -> Vec<Track> {
        vec![
            track(
                "Daryl Hall & John Oates",
                "I Can't Go for That (No Can Do)",
                "Private Eyes",
                Some(307),
            ),
            track(
                "Hall & Oates",
                "I Can't Go for That (No Can Do)",
                "Rock 'N Soul, Part 1",
                Some(306),
            ),
            track(
                "Daryl Hall & John Oates",
                "I Can't Go for That (No Can Do)",
                "The Essential",
                Some(226),
            ),
            track(
                "Daryl Hall & John Oates",
                "I Can't Go for That (No Can Do) - Piano Remix",
                "Remixes",
                Some(250),
            ),
            track(
                "Daryl Hall & John Oates",
                "I Can't Go for That (No Can Do) - Live",
                "Live in Dublin",
                Some(871),
            ),
            track(
                "Daryl Hall & John Oates",
                "I Can't Go for That (No Can Do) (Live at the Troubadour)",
                "Troubadour",
                Some(520),
            ),
            track("Olivia Ong", "I Can't Go for That (No Can Do)", "Ohhh", Some(264)),
        ]
    }

    #[test]
    fn a_song_credited_two_ways_across_releases_is_one_group_with_distinct_lengths_as_versions() {
        let rows = hall_and_oates();
        let groups = group(&rows);
        let song = &groups[0];
        assert_eq!(song.track, rows[0].id);
        // 307 s and 306 s are one recording on two releases; 226 s is another length; the remix its own.
        assert_eq!(ids(song), vec![&rows[0].id, &rows[2].id, &rows[3].id]);
        assert_eq!(song.versions[0].releases, vec![rows[1].id.clone()]);
        assert_eq!(song.versions[2].tags, vec!["remix".to_string()]);
    }

    #[test]
    fn live_takes_and_covers_are_groups_of_their_own() {
        let rows = hall_and_oates();
        let groups = group(&rows);
        // Song, two live takes (never one with another), the cover.
        assert_eq!(groups.len(), 4);
        assert!(groups[1].versions[0].live && groups[1].versions.len() == 1);
        assert!(groups[2].versions[0].live && groups[2].versions.len() == 1);
        assert_eq!(groups[3].track, rows[6].id);
        let all: std::collections::HashSet<_> = groups.iter().map(|g| &g.id).collect();
        assert_eq!(all.len(), 4);
    }

    #[test]
    fn a_title_with_the_word_live_is_not_a_live_take() {
        let forever = track("Oasis", "Live Forever", "Definitely Maybe", Some(276));
        let again = track("Oasis", "Live Forever", "The Masterplan", Some(275));
        let groups = group(&[forever.clone(), again.clone()]);
        assert_eq!(groups.len(), 1);
        assert!(!groups[0].versions[0].live);
        assert_eq!(groups[0].versions[0].releases, vec![again.id]);
    }

    #[test]
    fn creep_on_several_releases_is_one_recording_and_the_drum_edit_is_a_version() {
        let creep: Vec<Track> = [("Pablo Honey", 238), ("Creep EP", 239), ("Radiohead", 237)]
            .iter()
            .map(|(a, d)| track("Radiohead", "Creep", a, Some(*d)))
            .collect();
        let groups = group(&creep);
        assert_eq!((groups.len(), groups[0].versions.len()), (1, 1));
        assert_eq!(groups[0].versions[0].releases.len(), 2);

        let shelter = track("The xx", "Shelter", "Coexist", Some(268));
        let drum = track("The xx", "Shelter (Them Jeans drum edit)", "Shelter", Some(268));
        let groups = group(&[shelter.clone(), drum.clone()]);
        assert_eq!(groups.len(), 1);
        assert_eq!(ids(&groups[0]), vec![&shelter.id, &drum.id]);
        assert_eq!(groups[0].track, shelter.id);
    }

    #[test]
    fn a_missing_length_is_no_evidence_and_similar_spelling_does_not_group() {
        let known = track("Radiohead", "Creep", "Pablo Honey", Some(238));
        let unknown = track("Radiohead", "Creep", "Creep (YouTube)", None);
        let misspelt = track("Radiohead", "Creeps", "Pablo Honey", Some(238));
        let groups = group(&[known.clone(), unknown.clone(), misspelt]);
        assert_eq!(groups.len(), 2);
        assert_eq!(ids(&groups[0]), vec![&known.id, &unknown.id]);
    }

    #[test]
    fn namesakes_placed_on_different_artists_stay_apart() {
        let mut a = track("Nirvana", "Heart-Shaped Box", "In Utero", Some(281));
        let mut b = track("Nirvana", "Heart-Shaped Box", "Other", Some(281));
        a.artist_id = ArtistId::own("Nirvana", "mb:a");
        b.artist_id = ArtistId::own("Nirvana", "mb:b");
        assert_eq!(group(&[a, b]).len(), 2);
    }

    #[test]
    fn a_late_row_joins_its_group_without_moving_any_and_ids_are_stable() {
        let rows = hall_and_oates();
        let early = group(&rows[..2]);
        let mut arrived = rows[..2].to_vec();
        arrived.push(track("Pet Shop Boys", "Go West", "Very", Some(300)));
        arrived.push(rows[2].clone());
        let late = group(&arrived);
        assert_eq!(late[0].id, early[0].id);
        assert_eq!(late[0].versions[0], early[0].versions[0]);
        assert_eq!(late[0].versions.len(), 2);
        assert_eq!(late[1].track, arrived[2].id);
    }

    /// "Neon Garden" by "Plains" and "Neon" by "Garden Plains" are two songs, so two ids.
    #[test]
    fn the_same_words_split_differently_are_different_groups() {
        let a = group(&[track("Neon Garden", "Plains", "X", Some(200))]);
        let b = group(&[track("Neon", "Garden Plains", "X", Some(200))]);
        assert_ne!(a[0].id, b[0].id);
    }

    /// The search lists the best match first: a query naming the edit lists the edit first, and a plain row arriving
    /// after it never takes its place as the shown track.
    #[test]
    fn the_shown_track_is_the_first_row_so_a_searched_edit_stays_and_a_late_plain_row_changes_nothing() {
        let edit = track("Sade", "Smooth Operator (Single Version)", "Diamond Life", Some(258));
        let plain = track("Sade", "Smooth Operator", "Diamond Life", Some(300));
        let first = group(std::slice::from_ref(&edit));
        let later = group(&[edit.clone(), plain.clone()]);
        assert_eq!(first[0].track, edit.id);
        assert_eq!(later[0].track, edit.id);
        assert_eq!(later[0].versions.len(), 2);
        assert_eq!(group(&[plain.clone(), edit])[0].track, plain.id);
    }
}
