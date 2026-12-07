//! What discovery keeps and reads: the taste signals (core tables plus its own), the albums and
//! artists it has shown (ids are hashes, so `/api/albums/{id}` needs to know what an id was),
//! and turning source records into the UI's entities, recorded in the catalog with saved state
//! from the `Library` seam.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use lull_core::catalog;
use lull_core::db::Db;
use lull_core::ids::{AlbumId, ArtistId, TrackId, is_pseudo_artist};
use lull_core::model::{Album, Artist, Entities, Saved, Track};
use lull_core::seams::Library;
use lull_core::{Error, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::artist::identity::{Evidence, IdRow, Ids, Source};
use crate::sources::{AlbumSource, ArtistInfo, ArtistSource, Release, Song, year};
use crate::taste::{Feedback, Mark, Named, Play, Signals};

/// Plays older than this no longer count (at a 45-day half-life they weigh under 0.4%).
const SIGNAL_WINDOW_S: i64 = 365 * 86_400;

#[derive(Clone)]
pub struct Store {
    pub db: Db,
    library: Arc<dyn Library>,
    /// ADR-0035's switch: albums of one artist sharing a title stay apart by their release group.
    namesakes: bool,
}

impl Store {
    pub fn new(db: Db, library: Arc<dyn Library>, namesakes: bool) -> Self {
        Store { db, library, namesakes }
    }

    /// Asks library to fetch these saved albums' covers ahead: they have no catalog picture, so
    /// the UI asks library's `/api/art` for them.
    pub fn warm_covers(&self, albums: &[AlbumId]) {
        self.library.warm_covers(albums);
    }

    /// Source songs as catalog tracks with saved state. A track the catalog already knows keeps
    /// its record (another crate may have added file facts); only `saved` is refreshed.
    pub async fn tracks(&self, songs: Vec<Song>) -> Result<Vec<Track>> {
        let fresh: Vec<Track> = songs.into_iter().map(track).collect();
        let mut tracks = self.db.call(move |c| record(c, fresh)).await?;
        let saved = self.saved(tracks.iter().map(|t| t.id.clone()).collect()).await;
        for t in &mut tracks {
            t.saved = saved.contains(&t.id);
        }
        Ok(tracks)
    }

    /// Releases as albums, remembered so their ids resolve later. A release already known keeps
    /// what is known (its tracks), and saved state comes from its catalog tracks. Their artists
    /// are remembered by name: the MBID a release names is its artist's, not necessarily the
    /// listener's artist of that name (`artist::identity`).
    pub async fn albums(&self, releases: Vec<Release>) -> Result<Vec<Album>> {
        self.remember_albums(releases.into_iter().map(album).collect()).await
    }

    /// `albums`, for albums already in the UI's shape.
    pub async fn remember_albums(&self, albums: Vec<Album>) -> Result<Vec<Album>> {
        let namesakes = self.namesakes;
        let (mut albums, members) = self
            .db
            .call(move |c| {
                let albums = split_editions(albums);
                let albums = match namesakes {
                    true => apart(c, albums)?,
                    false => albums,
                };
                let artists: Vec<Artist> = albums
                    .iter()
                    .map(|a| {
                        artist(ArtistInfo {
                            mbid: None,
                            name: a.artist.clone(),
                        })
                    })
                    .collect();
                put_artists(c, artists)?;
                let albums = merge_put(c, "discovery_albums", albums, |a| &a.id.0, merge_album)?;
                let ids: Vec<AlbumId> = albums.iter().map(|a| a.id.clone()).collect();
                Ok((albums, catalog_members(c, &ids)?))
            })
            .await?;
        let saved = self.saved(members.values().flatten().cloned().collect()).await;
        for a in &mut albums {
            a.saved = album_saved(a, members.get(&a.id).map(Vec::as_slice).unwrap_or_default(), &saved);
        }
        Ok(albums)
    }

    /// An album with its whole tracklist, as a catalog or MusicBrainz gave it: remembered with
    /// it and its saved state, so its page answers from it next time (`known_tracklist`).
    pub async fn full_album(&self, album: Album, tracks: &[Track]) -> Result<Album> {
        let album = with_tracks(album, tracks);
        let stored = album.clone();
        self.db
            .call(move |c| {
                let id = stored.id.0.clone();
                let whole = !stored.track_ids.is_empty();
                merge_put(c, "discovery_albums", vec![stored], |a| &a.id.0, |_, new| new)?;
                if whole {
                    c.execute(
                        "INSERT OR IGNORE INTO discovery_tracklists (album_id) VALUES (?1)",
                        [id],
                    )?;
                }
                Ok(())
            })
            .await?;
        Ok(album)
    }

    /// The album with its whole tracklist, when a catalog or MusicBrainz gave it (`full_album`)
    /// and lull still holds every song of it, with their saved state now.
    pub async fn known_tracklist(&self, id: AlbumId) -> Result<Option<(Album, Vec<Track>)>> {
        let known = self
            .db
            .call(move |c| {
                let whole = c
                    .prepare_cached("SELECT 1 FROM discovery_tracklists WHERE album_id = ?1")?
                    .exists([&id.0])?;
                let Some(album) =
                    get::<Album>(c, "discovery_albums", &id.0)?.filter(|a| whole && !a.track_ids.is_empty())
                else {
                    return Ok(None);
                };
                let mut tracks = Vec::with_capacity(album.track_ids.len());
                for t in &album.track_ids {
                    match catalog::track(c, t)? {
                        Some(track) => tracks.push(track),
                        None => return Ok(None),
                    }
                }
                Ok(Some((album, tracks)))
            })
            .await?;
        let Some((album, mut tracks)) = known else {
            return Ok(None);
        };
        let saved = self.saved(album.track_ids.clone()).await;
        for t in &mut tracks {
            t.saved = saved.contains(&t.id);
        }
        Ok(Some((with_tracks(album, &tracks), tracks)))
    }

    /// What MusicBrainz knows of a remembered album (its MBID, tags, type, date) fills its gaps.
    pub async fn enrich_album(&self, id: AlbumId, group: Release) -> Result<()> {
        self.db
            .call(move |c| {
                let Some(mut known) = get::<Album>(c, "discovery_albums", &id.0)? else {
                    return Ok(());
                };
                let found = album(group);
                known.musicbrainz_id = known.musicbrainz_id.or(found.musicbrainz_id);
                if known.tags.is_empty() {
                    known.tags = found.tags;
                }
                known.kind = known.kind.or(found.kind);
                known.released = known.released.or(found.released);
                known.year = known.year.or(found.year);
                merge_put(c, "discovery_albums", vec![known], |a| &a.id.0, |_, new| new)?;
                Ok(())
            })
            .await
    }

    /// Remembers which catalog album each album id came from (the latest finder wins).
    pub async fn remember_sources(&self, sources: Vec<(AlbumId, AlbumSource)>) -> Result<()> {
        if sources.is_empty() {
            return Ok(());
        }
        self.db
            .call(move |c| {
                let mut put = c.prepare_cached(
                    "INSERT INTO discovery_album_sources (album_id, json, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(album_id) DO UPDATE SET json = excluded.json, updated_at = excluded.updated_at",
                )?;
                for (id, source) in &sources {
                    let json = serde_json::to_string(source)
                        .map_err(|e| Error::internal(format!("album source json: {e}")))?;
                    put.execute(params![id.as_str(), json, lull_core::now()])?;
                }
                Ok(())
            })
            .await
    }

    /// The catalog album behind an album id, when a catalog found it.
    pub async fn album_source(&self, id: AlbumId) -> Result<Option<AlbumSource>> {
        let json: Option<String> = self
            .db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT json FROM discovery_album_sources WHERE album_id = ?1",
                    [id.as_str()],
                    |r| r.get(0),
                )
                .optional()?)
            })
            .await?;
        Ok(json.and_then(|j| serde_json::from_str(&j).ok()))
    }

    /// Artists, remembered so their ids resolve later; what is known already fills gaps.
    pub async fn artists(&self, artists: Vec<Artist>) -> Result<Vec<Artist>> {
        self.db.call(move |c| put_artists(c, artists)).await
    }

    /// The exact ids lull holds for the artist (`artist::identity`).
    pub async fn artist_ids(&self, id: ArtistId) -> Result<Ids> {
        self.db.call(move |c| artist_ids(c, &id)).await
    }

    /// When the listener's evidence for the artist was last weighed (`artist::identity`).
    pub async fn ids_checked(&self, id: ArtistId) -> Result<Option<i64>> {
        self.db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT checked_at FROM discovery_artist_checked WHERE artist_id = ?1",
                    [&id.0],
                    |r| r.get(0),
                )
                .optional()?)
            })
            .await
    }

    /// Replaces the artist's ids with what the listener's evidence decided (`checked` when it
    /// was weighed). An artist whose MBID changes or goes loses the tags stored for it and its
    /// photo's verdict: they were that MBID's (or a name's), so its photo is vetted again.
    pub async fn set_artist_ids(&self, id: ArtistId, ids: Ids, checked: i64) -> Result<()> {
        self.db.call(move |c| replace_ids(c, &id, &ids, checked)).await
    }

    /// Adds ids the artist doesn't hold yet (`Ids::holds`); returns the ids it then has. A new
    /// MBID drops what was kept for the old one (none), as `set_artist_ids` does.
    pub async fn add_artist_ids(&self, id: ArtistId, rows: Vec<IdRow>) -> Result<Ids> {
        self.db
            .call(move |c| {
                let tx = c.transaction()?;
                let before = artist_ids(&tx, &id)?;
                for row in &rows {
                    if !before.holds(row.source, &row.id) {
                        put_artist_id(&tx, &id, row)?;
                    }
                }
                let after = artist_ids(&tx, &id)?;
                if before.mbid() != after.mbid() {
                    forget_named(&tx, &id)?;
                }
                tx.commit()?;
                Ok(after)
            })
            .await
    }

    /// The artist's own tags (MusicBrainz's, by its MBID), replacing what was kept.
    pub async fn set_artist_tags(&self, id: ArtistId, tags: Vec<String>) -> Result<()> {
        let json = serde_json::to_string(&tags).map_err(|e| Error::internal(format!("tags json: {e}")))?;
        self.db
            .call(move |c| {
                c.execute(
                    "UPDATE discovery_artists SET json = json_set(json, '$.tags', json(?2)) WHERE id = ?1",
                    params![id.0, json],
                )?;
                Ok(())
            })
            .await
    }

    /// A song's own tags, where the catalog has none (`catalog::remember_found` fills gaps).
    pub async fn set_track_tags(&self, id: TrackId, tags: Vec<String>) -> Result<()> {
        self.db
            .call(move |c| {
                if let Some(mut track) = catalog::track(c, &id)? {
                    track.tags = tags;
                    record(c, vec![track])?;
                }
                Ok(())
            })
            .await
    }

    /// Search rows' own catalog ids for the artists they show (`search::describe`). One seeds
    /// only an artist lull holds no id for and has not weighed the listener's evidence of (that
    /// evidence decides, and replaces a seed when first weighed): the artist's first source in
    /// the rows, unless the rows give two ids of it, which cancel.
    pub async fn artist_sources(&self, rows: Vec<(ArtistId, ArtistSource)>) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.db.call(move |c| seed_from_search(c, rows)).await
    }

    /// The artists among `ids` that hold any id already.
    pub async fn identified(&self, ids: Vec<ArtistId>) -> Result<HashSet<ArtistId>> {
        self.db
            .call(move |c| {
                let mut found = HashSet::new();
                let mut stmt = c.prepare_cached("SELECT 1 FROM discovery_artist_ids WHERE artist_id = ?1 LIMIT 1")?;
                for id in ids {
                    if stmt.exists([&id.0])? {
                        found.insert(id);
                    }
                }
                Ok(found)
            })
            .await
    }

    /// The MBID the saved files' tags give the artist (the library's own record of it).
    pub async fn library_mbid(&self, id: &ArtistId) -> Result<Option<String>> {
        Ok(self
            .library_artists()
            .await?
            .into_iter()
            .find(|a| a.id == *id)
            .and_then(|a| a.musicbrainz_id))
    }

    /// The saved library's albums.
    pub async fn library_album_list(&self) -> Result<Vec<lull_core::model::Album>> {
        self.library.albums(None).await
    }

    /// The saved library's artists and how many of their albums it holds (taste's `library`).
    /// A compilation's owner ("Various Artists") is no artist: each artist on its saved songs is
    /// credited with the album instead.
    pub async fn library_albums(&self) -> Result<Vec<(String, u64)>> {
        let mut counts: BTreeMap<String, u64> = BTreeMap::new();
        for album in self.library.albums(None).await? {
            if !is_pseudo_artist(&album.artist) {
                *counts.entry(album.artist).or_default() += 1;
                continue;
            }
            let Some((_, tracks)) = self.library.album(&album.id).await? else {
                continue;
            };
            let on_it: BTreeSet<String> = tracks
                .into_iter()
                .map(|t| t.artist)
                .filter(|a| !is_pseudo_artist(a))
                .collect();
            for artist in on_it {
                *counts.entry(artist).or_default() += 1;
            }
        }
        Ok(counts.into_iter().collect())
    }

    /// Every saved song with its album's artist (personal search's index; the `Library` seam
    /// lists no songs, only albums and their songs).
    pub async fn library_songs(&self) -> Result<Vec<(Track, String)>> {
        let mut songs = Vec::new();
        for album in self.library.albums(None).await? {
            if let Some((album, tracks)) = self.library.album(&album.id).await? {
                songs.extend(tracks.into_iter().map(|t| (t, album.artist.clone())));
            }
        }
        Ok(songs)
    }

    /// The catalog's record of each of these songs it holds.
    pub async fn catalog_songs(&self, ids: Vec<TrackId>) -> Result<Vec<Track>> {
        self.db
            .call(move |c| {
                let mut found = Vec::with_capacity(ids.len());
                for id in &ids {
                    found.extend(catalog::track(c, id)?);
                }
                Ok(found)
            })
            .await
    }

    /// The catalog ids lull holds for each artist the listener's own evidence stands behind
    /// (`trusted`).
    pub async fn listener_artist_ids(
        &self,
    ) -> Result<HashMap<ArtistId, Vec<crate::search::personal::score::CatalogId>>> {
        self.db.call(|c| trusted_artist_ids(c)).await
    }

    /// The library's artists, each with the MBID its saved files' tags give, if any.
    pub async fn library_artists(&self) -> Result<Vec<Artist>> {
        self.library.artists().await
    }

    /// A value discovery keeps in `discovery_state`.
    pub async fn state(&self, key: &'static str) -> Result<Option<String>> {
        self.db
            .call(move |c| {
                Ok(
                    c.query_row("SELECT value FROM discovery_state WHERE key = ?1", [key], |r| r.get(0))
                        .optional()?,
                )
            })
            .await
    }

    pub async fn set_state(&self, key: &'static str, value: &'static str) -> Result<()> {
        self.db
            .call(move |c| {
                c.execute(
                    "INSERT INTO discovery_state (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    [key, value],
                )?;
                Ok(())
            })
            .await
    }

    /// Every remembered artist: (id, name).
    pub async fn remembered_artists(&self) -> Result<Vec<(ArtistId, String)>> {
        self.db
            .call(|c| {
                rows(c, "SELECT json FROM discovery_artists", [], |r| r.get::<_, String>(0)).map(|all| {
                    all.iter()
                        .filter_map(|j| serde_json::from_str::<Artist>(j).ok())
                        .map(|a| (a.id, a.name))
                        .collect()
                })
            })
            .await
    }

    /// The songs the listener played or liked, with their artist credit.
    pub async fn listener_songs(&self) -> Result<Vec<(TrackId, String)>> {
        self.db
            .call(|c| {
                rows(
                    c,
                    "SELECT track_id, artist FROM plays UNION SELECT track_id, artist FROM likes",
                    [],
                    |r| Ok((TrackId(r.get(0)?), r.get(1)?)),
                )
            })
            .await
    }

    /// The ISRC a source named for the track (`catalog::hint_isrc`), if any.
    pub async fn isrc(&self, id: TrackId) -> Result<Option<String>> {
        self.db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT isrc FROM catalog_resolutions WHERE track_id = ?1 AND isrc IS NOT NULL",
                    [id.0],
                    |r| r.get(0),
                )
                .optional()?)
            })
            .await
    }

    /// What an album id stands for: a remembered album, else one of the catalog's tracks.
    pub async fn album_ref(&self, id: AlbumId) -> Result<Option<Album>> {
        self.db
            .call(move |c| {
                if let Some(album) = get::<Album>(c, "discovery_albums", &id.0)? {
                    return Ok(Some(album));
                }
                let track = catalog::track_on_album(c, &id)?;
                Ok(track.map(|t| {
                    album(Release {
                        mbid: None,
                        title: t.album,
                        artist: t.artist,
                        artist_mbid: None,
                        kind: None,
                        date: t.year.map(|y| y.to_string()),
                        tags: t.tags,
                    })
                }))
            })
            .await
    }

    /// What an artist id stands for: a remembered artist, else a catalog track's artist.
    pub async fn artist_ref(&self, id: ArtistId) -> Result<Option<Artist>> {
        self.db
            .call(move |c| {
                let found = match get::<Artist>(c, "discovery_artists", &id.0)? {
                    Some(artist) => Some(artist),
                    None => catalog_by_artist(c, &id)?.map(|t| {
                        artist(ArtistInfo {
                            mbid: None,
                            name: t.artist,
                        })
                    }),
                };
                found.map(|a| identified(c, a)).transpose()
            })
            .await
    }

    /// The catalog's tracks of an album, in album order, with saved state.
    pub async fn catalog_album_tracks(&self, id: AlbumId) -> Result<Vec<Track>> {
        let mut tracks = self
            .db
            .call(move |c| {
                let ids = catalog_members(c, std::slice::from_ref(&id))?
                    .remove(&id)
                    .unwrap_or_default();
                let mut tracks = Vec::with_capacity(ids.len());
                for t in &ids {
                    tracks.extend(catalog::track(c, t)?);
                }
                Ok(tracks)
            })
            .await?;
        tracks.sort_by_key(|t| (t.disc.unwrap_or(1), t.no.unwrap_or(u32::MAX)));
        let saved = self.saved(tracks.iter().map(|t| t.id.clone()).collect()).await;
        for t in &mut tracks {
            t.saved = saved.contains(&t.id);
        }
        Ok(tracks)
    }

    /// Saved songs matching free text (the `Library` seam).
    pub async fn search_saved(&self, q: &str, limit: usize) -> Result<Vec<Track>> {
        self.library.search(q, limit).await
    }

    /// What is the listener's own, for ranking search results: liked tracks, followed artists.
    pub async fn own(&self) -> Result<(HashSet<TrackId>, HashSet<ArtistId>)> {
        self.db
            .call(|c| {
                let liked = rows(c, "SELECT track_id FROM likes", [], |r| Ok(TrackId(r.get(0)?)))?;
                let followed = followed_artists(c)?.into_iter().map(|(id, _)| id).collect();
                Ok((liked.into_iter().collect(), followed))
            })
            .await
    }

    /// Records where search found pictures for albums and artists (`catalog`), with the albums
    /// and artists themselves, so the art route and other crates can resolve their ids.
    pub async fn remember_pictures(
        &self,
        albums: Vec<(Album, Option<String>)>,
        artists: Vec<(Artist, Option<String>)>,
    ) -> Result<()> {
        self.db
            .call(move |c| {
                for (album, art) in &albums {
                    catalog::remember_album(c, album, art.as_deref())?;
                }
                for (artist, image) in &artists {
                    catalog::remember_artist(c, artist, image.as_deref())?;
                }
                Ok(())
            })
            .await
    }

    pub async fn track(&self, id: TrackId) -> Result<Option<Track>> {
        self.db.call(move |c| catalog::track(c, &id)).await
    }

    /// The albums these songs stand on (`songs`: what their sources said, by track id), so each
    /// has a record the art route can name a cover for.
    pub async fn albums_of(&self, tracks: Vec<Track>, songs: HashMap<TrackId, Song>) -> Result<Vec<Album>> {
        self.db.call(move |c| albums_of(c, &tracks, &songs)).await
    }

    /// The saved tracks among `ids`. Jellyfin being down only hides the badges, so the
    /// failure is logged, not raised.
    async fn saved(&self, ids: Vec<TrackId>) -> HashSet<TrackId> {
        if ids.is_empty() {
            return HashSet::new();
        }
        match self.library.saved(&ids).await {
            Ok(tracks) => tracks.into_iter().map(|t| t.id).collect(),
            Err(e) => {
                tracing::info!(error = %e, "saved state unavailable");
                HashSet::new()
            }
        }
    }
}

/// Entities for a response, from what a builder collected.
pub fn entities(tracks: Vec<Track>, albums: Vec<Album>, artists: Vec<Artist>) -> Entities {
    Entities {
        tracks: tracks.into_iter().map(|t| (t.id.clone(), t)).collect(),
        albums: albums.into_iter().map(|a| (a.id.clone(), a)).collect(),
        artists: artists.into_iter().map(|a| (a.id.clone(), a)).collect(),
    }
}

pub fn track(s: Song) -> Track {
    let album_artist = s.album_artist.as_deref().unwrap_or(&s.artist);
    Track {
        id: TrackId::of(&s.artist, &s.album, &s.title),
        artist_id: ArtistId::of(&s.artist),
        album_id: AlbumId::of(album_artist, &s.album),
        title: s.title,
        artist: s.artist,
        album: s.album,
        year: s.year,
        no: s.no,
        disc: s.disc,
        duration: s.duration_s,
        tags: s.tags,
        saved: false,
        file: None,
    }
}

/// The album each track stands on, as the catalog has it: a resolved song's is the catalog's
/// own, with its cover. A song still on its source's album (the hash of the name the source
/// gave) gets a record carrying the release group's MBID, which the Cover Art Archive can
/// answer for when no service finds a cover by name (`art::Covers`). Saved songs are left to
/// the library, and songs without an album have none.
pub fn albums_of(c: &Connection, tracks: &[Track], songs: &HashMap<TrackId, Song>) -> Result<Vec<Album>> {
    let mut out: BTreeMap<AlbumId, Album> = BTreeMap::new();
    for t in tracks {
        if t.saved || t.album.trim().is_empty() || out.contains_key(&t.album_id) {
            continue;
        }
        let named = songs.get(&t.id).map(song_album).filter(|a| a.id == t.album_id);
        let album = match (catalog::album(c, &t.album_id)?, named) {
            (Some(mut known), Some(named)) => {
                if known.musicbrainz_id.is_none() && named.musicbrainz_id.is_some() {
                    known.musicbrainz_id = named.musicbrainz_id;
                    catalog::remember_album(c, &known, None)?;
                }
                known
            }
            (Some(known), None) => known,
            (None, Some(named)) => {
                catalog::remember_album(c, &named, None)?;
                named
            }
            (None, None) => continue,
        };
        out.insert(album.id.clone(), album);
    }
    Ok(out.into_values().collect())
}

/// The album a source's song names, with the release group it gave.
fn song_album(s: &Song) -> Album {
    let artist = s.album_artist.as_deref().unwrap_or(&s.artist);
    Album {
        id: AlbumId::of(artist, &s.album),
        artist_id: ArtistId::of(artist),
        title: s.album.clone(),
        artist: artist.to_owned(),
        year: s.year,
        kind: None,
        released: None,
        label: None,
        tags: Vec::new(),
        saved: Saved::None,
        track_ids: Vec::new(),
        duration: None,
        musicbrainz_id: s.album_mbid.clone(),
    }
}

/// Albums of one artist and title that name different release groups (an album "X" and its title
/// single "X") are different albums, whatever the namesakes switch says: the first of them in the
/// batch keeps the title's id, each other group gets its own, so none overwrites another's kind,
/// group and date in the store.
fn split_editions(albums: Vec<Album>) -> Vec<Album> {
    let mut holders: HashMap<AlbumId, String> = HashMap::new();
    albums
        .into_iter()
        .map(|mut a| {
            if let Some(group) = a.musicbrainz_id.clone() {
                match holders.get(&a.id) {
                    Some(holder) if *holder != group => {
                        a.id = AlbumId::own(&a.artist, &a.title, &format!("rg:{group}"));
                    }
                    Some(_) => {}
                    None => {
                        holders.insert(a.id.clone(), group);
                    }
                }
            }
            a
        })
        .collect()
}

/// ADR-0035: an album whose title another album of its artist already has, with another release
/// group, is another album: it gets its own id (Weezer's several "Weezer"s), never the other's
/// tracks or cover. One with no release group, or the same, is the album already known.
fn apart(c: &Connection, albums: Vec<Album>) -> Result<Vec<Album>> {
    albums
        .into_iter()
        .map(|mut a| {
            let Some(group) = a.musicbrainz_id.clone() else {
                return Ok(a);
            };
            let known = get::<Album>(c, "discovery_albums", &a.id.0)?;
            if known.is_some_and(|k| k.musicbrainz_id.as_ref().is_some_and(|g| *g != group)) {
                a.id = AlbumId::own(&a.artist, &a.title, &format!("rg:{group}"));
            }
            Ok(a)
        })
        .collect()
}

pub fn album(r: Release) -> Album {
    Album {
        id: AlbumId::of(&r.artist, &r.title),
        artist_id: ArtistId::of(&r.artist),
        year: r.date.as_deref().and_then(year),
        title: r.title,
        artist: r.artist,
        kind: r.kind,
        released: r.date,
        label: None,
        tags: r.tags,
        saved: Saved::None,
        track_ids: Vec::new(),
        duration: None,
        musicbrainz_id: r.mbid,
    }
}

pub fn artist(a: ArtistInfo) -> Artist {
    Artist {
        id: ArtistId::of(&a.name),
        name: a.name,
        tags: Vec::new(),
        listeners: None,
        bio: None,
        // Who the artist is comes from its identity, never with a name (`artist::identity`).
        musicbrainz_id: None,
    }
}

/// The album with its tracks: their ids, total length and saved state.
pub fn with_tracks(mut album: Album, tracks: &[Track]) -> Album {
    album.track_ids = tracks.iter().map(|t| t.id.clone()).collect();
    let total: u32 = tracks.iter().filter_map(|t| t.duration).sum();
    album.duration = (total > 0).then_some(total);
    let saved: HashSet<TrackId> = tracks.iter().filter(|t| t.saved).map(|t| t.id.clone()).collect();
    album.saved = album_saved(&album, &album.track_ids, &saved);
    album
}

/// All of the album's tracks saved, some, or none (as far as lull knows its tracks).
fn album_saved(album: &Album, members: &[TrackId], saved: &HashSet<TrackId>) -> Saved {
    let ids = if album.track_ids.is_empty() {
        members
    } else {
        &album.track_ids
    };
    let n = ids.iter().filter(|id| saved.contains(id)).count();
    match n {
        0 => Saved::None,
        n if n == ids.len() => Saved::All,
        _ => Saved::Partial,
    }
}

fn merge_album(old: Album, mut new: Album) -> Album {
    if new.track_ids.is_empty() {
        new.track_ids = old.track_ids;
        new.duration = new.duration.or(old.duration);
    }
    if new.tags.is_empty() {
        new.tags = old.tags;
    }
    new.musicbrainz_id = new.musicbrainz_id.or(old.musicbrainz_id);
    new.kind = new.kind.or(old.kind);
    new.released = new.released.or(old.released);
    new.year = new.year.or(old.year);
    new
}

fn merge_artist(old: Artist, mut new: Artist) -> Artist {
    if new.tags.is_empty() {
        new.tags = old.tags;
    }
    new.listeners = new.listeners.or(old.listeners);
    new.bio = new.bio.or(old.bio);
    new
}

/// Stores artists, merged with what is stored, and returns them as the store has them. Who an
/// artist is comes only from its ids (`artist::identity`): an MBID a source gives with a name
/// isn't kept, and an artist without an MBID keeps no artist tags (a name's tags may be any
/// namesake's; MusicBrainz's by MBID are the artist's).
fn put_artists(c: &Connection, mut artists: Vec<Artist>) -> Result<Vec<Artist>> {
    let mut confirmed = HashSet::new();
    for a in &mut artists {
        a.musicbrainz_id = None;
        if artist_ids(c, &a.id)?.mbid().is_some() {
            confirmed.insert(a.id.clone());
        } else {
            a.tags.clear();
        }
    }
    let merge = |old, new| {
        let mut merged = merge_artist(old, new);
        if !confirmed.contains(&merged.id) {
            merged.tags.clear();
        }
        merged
    };
    let stored = merge_put(c, "discovery_artists", artists, |a| &a.id.0, merge)?;
    stored.into_iter().map(|a| identified(c, a)).collect()
}

/// The artist with the MBID its identity holds (none when it holds none).
fn identified(c: &Connection, mut a: Artist) -> Result<Artist> {
    a.musicbrainz_id = artist_ids(c, &a.id)?.mbid().map(str::to_owned);
    Ok(a)
}

fn artist_ids(c: &Connection, id: &ArtistId) -> Result<Ids> {
    let rows = rows(
        c,
        "SELECT source, id, evidence FROM discovery_artist_ids WHERE artist_id = ?1 ORDER BY rowid",
        [&id.0],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
    )?;
    let mut ids = Ids::default();
    for (source, value, evidence) in rows {
        // A row an older build wrote that no longer parses is left out.
        if let (Ok(source), Ok(evidence)) = (
            serde_json::from_value::<Source>(serde_json::Value::String(source)),
            serde_json::from_str::<Evidence>(&evidence),
        ) {
            ids.add(IdRow {
                source,
                id: value,
                evidence,
            });
        }
    }
    Ok(ids)
}

/// Each artist's ids from `discovery_artist_ids` that stand on the listener's own evidence. An
/// artist counts only when a song of theirs or the saved library gave an id (`Evidence::Song`,
/// `Library`); then its links and ISRC credits count too. An id a search row or a recommender
/// seeded never counts: `seed_from_search` files a row's id under the artist the row's name
/// hashes to, so a namesake's id could sit on the listener's artist, and lifting it would lift
/// the namesake (docs/context/taste.md#search-affinity).
fn trusted_artist_ids(c: &Connection) -> Result<HashMap<ArtistId, Vec<crate::search::personal::score::CatalogId>>> {
    let all = rows(
        c,
        "SELECT artist_id, source, id, evidence FROM discovery_artist_ids",
        [],
        |r| {
            Ok((
                ArtistId(r.get(0)?),
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        },
    )?;
    let mut by_artist: HashMap<ArtistId, Vec<(Source, String, Evidence)>> = HashMap::new();
    for (artist, source, id, evidence) in all {
        // A row an older build wrote that no longer parses is left out.
        if let (Ok(source), Ok(evidence)) = (
            serde_json::from_value::<Source>(serde_json::Value::String(source)),
            serde_json::from_str::<Evidence>(&evidence),
        ) {
            by_artist.entry(artist).or_default().push((source, id, evidence));
        }
    }
    Ok(by_artist
        .into_iter()
        .filter(|(_, rows)| {
            rows.iter()
                .any(|(_, _, e)| matches!(e, Evidence::Song { .. } | Evidence::Library))
        })
        .map(|(artist, rows)| {
            let ids = rows
                .into_iter()
                .filter(|(_, _, e)| e.trusted())
                .map(|(source, id, _)| (source, id))
                .collect();
            (artist, ids)
        })
        .collect())
}

fn replace_ids(c: &mut Connection, id: &ArtistId, ids: &Ids, checked: i64) -> Result<()> {
    let tx = c.transaction()?;
    let before = artist_ids(&tx, id)?;
    tx.execute("DELETE FROM discovery_artist_ids WHERE artist_id = ?1", [&id.0])?;
    for row in ids.rows() {
        put_artist_id(&tx, id, row)?;
    }
    tx.execute(
        "INSERT INTO discovery_artist_checked (artist_id, checked_at) VALUES (?1, ?2)
         ON CONFLICT(artist_id) DO UPDATE SET checked_at = excluded.checked_at",
        params![id.0, checked],
    )?;
    if before.mbid() != ids.mbid() {
        forget_named(&tx, id)?;
    }
    tx.commit()?;
    Ok(())
}

/// The seeds search rows give (`Store::artist_sources`).
fn seed_from_search(c: &mut Connection, rows: Vec<(ArtistId, ArtistSource)>) -> Result<()> {
    let mut seeds: Vec<(ArtistId, Source, BTreeSet<String>)> = Vec::new();
    for (artist, source) in rows {
        let (from, id) = match source {
            ArtistSource::Itunes(id) => (Source::Itunes, id.to_string()),
            ArtistSource::Deezer(id) => (Source::Deezer, id.to_string()),
        };
        match seeds.iter_mut().find(|(a, _, _)| *a == artist) {
            Some((_, first, ids)) if *first == from => {
                ids.insert(id);
            }
            Some(_) => {}
            None => seeds.push((artist, from, BTreeSet::from([id]))),
        }
    }
    let tx = c.transaction()?;
    for (artist, source, ids) in seeds {
        let mut ids = ids.into_iter();
        let (Some(id), None) = (ids.next(), ids.next()) else {
            continue;
        };
        let held = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM discovery_artist_ids WHERE artist_id = ?1)
                 OR EXISTS(SELECT 1 FROM discovery_artist_checked WHERE artist_id = ?1)",
            [&artist.0],
            |r| r.get::<_, bool>(0),
        )?;
        if !held {
            put_artist_id(
                &tx,
                &artist,
                &IdRow {
                    source,
                    id,
                    evidence: Evidence::Searched,
                },
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn put_artist_id(c: &Connection, id: &ArtistId, row: &IdRow) -> Result<()> {
    let evidence = serde_json::to_string(&row.evidence).map_err(|e| Error::internal(format!("evidence json: {e}")))?;
    c.execute(
        "INSERT INTO discovery_artist_ids (artist_id, source, id, evidence) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(artist_id, source, id) DO UPDATE SET evidence = excluded.evidence",
        params![id.0, row.source.as_str(), row.id, evidence],
    )?;
    Ok(())
}

/// Drops what was kept for an artist's old MBID: its tags and its photo's verdict.
fn forget_named(c: &Connection, id: &ArtistId) -> Result<()> {
    c.execute(
        "UPDATE discovery_artists SET json = json_set(json, '$.tags', json('[]')) WHERE id = ?1",
        [&id.0],
    )?;
    c.execute("DELETE FROM discovery_artist_photos WHERE artist_id = ?1", [&id.0])?;
    Ok(())
}

/// Stores rows by id, merging each with what is stored; returns the merged rows.
fn merge_put<T: Serialize + DeserializeOwned>(
    c: &Connection,
    table: &str,
    rows: Vec<T>,
    id: impl Fn(&T) -> &str,
    merge: impl Fn(T, T) -> T,
) -> Result<Vec<T>> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let row = match get::<T>(c, table, id(&row))? {
            Some(old) => merge(old, row),
            None => row,
        };
        let json = serde_json::to_string(&row).map_err(|e| Error::internal(format!("{table} json: {e}")))?;
        c.prepare_cached(&format!(
            "INSERT INTO {table} (id, json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET json = excluded.json, updated_at = excluded.updated_at"
        ))?
        .execute(params![id(&row), json, lull_core::now()])?;
        out.push(row);
    }
    Ok(out)
}

fn get<T: DeserializeOwned>(c: &Connection, table: &str, id: &str) -> Result<Option<T>> {
    let json: Option<String> = c
        .prepare_cached(&format!("SELECT json FROM {table} WHERE id = ?1"))?
        .query_row([id], |r| r.get(0))
        .optional()?;
    // A row an older build wrote that no longer parses is treated as unknown.
    Ok(json.and_then(|j| serde_json::from_str(&j).ok()))
}

/// Records tracks in the catalog and returns each as the catalog then has it: a known track
/// keeps every fact it has; this source only fills its gaps (`catalog::remember_found`).
fn record(c: &Connection, tracks: Vec<Track>) -> Result<Vec<Track>> {
    catalog::remember_found(c, tracks)
}

/// Any one catalog track by the artist (a scan, but only for ids discovery never showed).
fn catalog_by_artist(c: &Connection, id: &ArtistId) -> Result<Option<Track>> {
    let json: Option<String> = c
        .query_row(
            "SELECT json FROM catalog_tracks WHERE json_extract(json, '$.artistId') = ?1 LIMIT 1",
            [id.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    Ok(json.and_then(|j| serde_json::from_str(&j).ok()))
}

/// The catalog's tracks of each album.
fn catalog_members(c: &Connection, albums: &[AlbumId]) -> Result<HashMap<AlbumId, Vec<TrackId>>> {
    let mut stmt = c.prepare_cached("SELECT id FROM catalog_tracks WHERE album_id = ?1")?;
    let mut members = HashMap::new();
    for album in albums {
        let ids = stmt
            .query_map([album.as_str()], |r| Ok(TrackId(r.get(0)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !ids.is_empty() {
            members.insert(album.clone(), ids);
        }
    }
    Ok(members)
}

// ---------- taste signals ----------

pub fn reset_at(c: &Connection) -> Result<i64> {
    Ok(c.query_row(
        "SELECT value FROM discovery_state WHERE key = 'taste_reset_at'",
        [],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .and_then(|v| v.parse().ok())
    .unwrap_or(0))
}

/// Everything the taste model learns from, as of `now`.
pub fn signals(c: &Connection, now: i64) -> Result<Signals> {
    let reset = reset_at(c)?;
    let since = reset.max(now - SIGNAL_WINDOW_S);
    let mut s = Signals {
        plays: rows(
            c,
            "SELECT track_id, artist, started_at, played_s, duration_s, completed, skipped FROM plays
             WHERE started_at >= ?1",
            [since],
            |r| {
                Ok(Play {
                    track: TrackId(r.get(0)?),
                    artist: r.get(1)?,
                    at: r.get(2)?,
                    played_s: r.get(3)?,
                    duration_s: r.get(4)?,
                    completed: r.get(5)?,
                    skipped: r.get(6)?,
                })
            },
        )?,
        likes: rows(
            c,
            "SELECT track_id, artist, liked_at FROM likes WHERE liked_at >= ?1",
            [reset],
            mark,
        )?,
        saves: rows(
            c,
            "SELECT track_id, artist, at FROM discovery_saves WHERE at >= ?1",
            [reset],
            mark,
        )?,
        feedback: rows(
            c,
            "SELECT track_id, artist, at, positive FROM discovery_feedback WHERE at >= ?1",
            [reset],
            |r| {
                Ok(Feedback {
                    track: r.get::<_, Option<String>>(0)?.map(TrackId),
                    artist: r.get(1)?,
                    at: r.get(2)?,
                    positive: r.get(3)?,
                })
            },
        )?,
        // In the order `namesakes::placed` reads their ids.
        followed_artists: rows(
            c,
            "SELECT name FROM follows WHERE kind = 'artist' ORDER BY rowid",
            [],
            |r| r.get(0),
        )?,
        followed_tags: followed_tags(c)?,
        history: rows(c, "SELECT artist, plays FROM discovery_history", [], |r| {
            Ok((r.get(0)?, r.get::<_, i64>(1)?.max(0) as u64))
        })?,
        hidden: hidden(c)?,
        songs: rows(
            c,
            "SELECT artist, title, album FROM plays WHERE started_at >= ?1
             UNION SELECT artist, title, album FROM likes",
            [since],
            |r| {
                Ok(Named {
                    artist: r.get(0)?,
                    title: r.get(1)?,
                    album: r.get(2)?,
                })
            },
        )?,
        ..Default::default()
    };
    let tracks: HashSet<TrackId> = s
        .plays
        .iter()
        .map(|p| p.track.clone())
        .chain(s.likes.iter().chain(&s.saves).map(|m| m.track.clone()))
        .chain(s.feedback.iter().filter_map(|f| f.track.clone()))
        .collect();
    for id in tracks {
        if let Some(t) = catalog::track(c, &id)?
            && !t.tags.is_empty()
        {
            s.track_tags.insert(id, t.tags);
        }
    }
    let mut stmt = c.prepare_cached("SELECT json FROM discovery_artists")?;
    for json in stmt.query_map([], |r| r.get::<_, String>(0))? {
        if let Ok(a) = serde_json::from_str::<Artist>(&json?)
            && !a.tags.is_empty()
        {
            s.artist_tags.insert(a.id, a.tags);
        }
    }
    Ok(s)
}

pub fn followed_tags(c: &Connection) -> Result<Vec<String>> {
    rows(
        c,
        "SELECT id FROM follows WHERE kind = 'tag' ORDER BY followed_at",
        [],
        |r| r.get(0),
    )
}

pub fn followed_artists(c: &Connection) -> Result<Vec<(ArtistId, String)>> {
    rows(
        c,
        "SELECT id, name FROM follows WHERE kind = 'artist' ORDER BY followed_at",
        [],
        |r| Ok((ArtistId(r.get(0)?), r.get(1)?)),
    )
}

pub fn hidden(c: &Connection) -> Result<HashSet<ArtistId>> {
    Ok(rows(c, "SELECT artist_id FROM discovery_hidden", [], |r| {
        Ok(ArtistId(r.get(0)?))
    })?
    .into_iter()
    .collect())
}

/// How long a pick's seed is remembered, and its picks' outcomes count: judged over weeks.
const SEED_DAYS: i64 = 180;
/// How sure a seed's score is: it counts n/(n + `SEED_PRIOR`) of itself after n picks with an
/// outcome, so one lucky or unlucky pick barely moves it.
const SEED_PRIOR: f64 = 3.0;

/// Remembers what suggested each pick shown (`kind` artist or tag, `seed` its id or name); a
/// pick shown again keeps its first seed. Seeds older than `SEED_DAYS` are forgotten.
pub fn remember_pick_seeds(c: &Connection, seeds: &[(TrackId, &str, String)], now: i64) -> Result<()> {
    c.execute(
        "DELETE FROM discovery_pick_seeds WHERE shown_at < ?1",
        [now - SEED_DAYS * 86_400],
    )?;
    let mut stmt = c.prepare_cached(
        "INSERT INTO discovery_pick_seeds (track_id, kind, seed, shown_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(track_id) DO NOTHING",
    )?;
    for (track, kind, seed) in seeds {
        stmt.execute(params![track.as_str(), kind, seed, now])?;
    }
    Ok(())
}

/// How each seed's picks fared since they were shown, one score per (kind, seed). Coming back
/// counts most: per pick, heard +0.5, heard again on a later day +2, liked or saved +2, skipped
/// −0.5, each fading as taste's signals do; then a seed's sum is shrunk by its number of picks
/// with an outcome (`SEED_PRIOR`). Only what came after the last taste reset counts.
pub fn seed_outcomes(c: &Connection, now: i64) -> Result<HashMap<(String, String), f64>> {
    let since = reset_at(c)?.max(now - SEED_DAYS * 86_400);
    let plays = rows(
        c,
        "SELECT s.kind, s.seed, s.track_id, p.started_at, p.completed, p.skipped, p.played_s, p.duration_s
         FROM discovery_pick_seeds s JOIN plays p ON p.track_id = s.track_id AND p.started_at >= s.shown_at
         WHERE p.started_at >= ?1 ORDER BY p.started_at",
        [since],
        |r| {
            let (completed, skipped, played, duration): (bool, bool, u32, u32) =
                (r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?);
            let heard = completed || (duration > 0 && played.saturating_mul(2) >= duration);
            Ok((
                (r.get(0)?, r.get(1)?),
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                heard,
                skipped,
            ))
        },
    )?;
    let kept = rows(
        c,
        "SELECT s.kind, s.seed, s.track_id, l.liked_at FROM discovery_pick_seeds s
         JOIN likes l ON l.track_id = s.track_id AND l.liked_at >= s.shown_at WHERE l.liked_at >= ?1
         UNION ALL
         SELECT s.kind, s.seed, s.track_id, v.at FROM discovery_pick_seeds s
         JOIN discovery_saves v ON v.track_id = s.track_id AND v.at >= s.shown_at WHERE v.at >= ?1",
        [since],
        |r| Ok(((r.get(0)?, r.get(1)?), r.get::<_, String>(2)?, r.get::<_, i64>(3)?)),
    )?;
    // Per pick: its seed, its score, and the days it was heard on.
    type Fare = ((String, String), f64, HashSet<i64>);
    let mut picks: HashMap<String, Fare> = HashMap::new();
    for (seed, track, at, heard, skipped) in plays {
        let entry = picks.entry(track).or_insert_with(|| (seed, 0.0, HashSet::new()));
        let day = at.div_euclid(86_400);
        let fade = crate::taste::fade(now - at);
        if heard {
            let first = entry.2.is_empty();
            if entry.2.insert(day) {
                entry.1 += if first { 0.5 } else { 2.0 } * fade;
            }
        } else if skipped {
            entry.1 -= 0.5 * fade;
        }
    }
    for (seed, track, at) in kept {
        picks.entry(track).or_insert_with(|| (seed, 0.0, HashSet::new())).1 += 2.0 * crate::taste::fade(now - at);
    }
    let mut seeds: HashMap<(String, String), (f64, usize)> = HashMap::new();
    for (seed, score, _) in picks.into_values() {
        let s = seeds.entry(seed).or_default();
        s.0 += score;
        s.1 += 1;
    }
    Ok(seeds
        .into_iter()
        .map(|(seed, (score, n))| (seed, score * n as f64 / (n as f64 + SEED_PRIOR)))
        .collect())
}

/// The plays of the last `days` that were heard (to the end or past half, as the taste model
/// counts them), as (track, artist, plays, last played), most played first. A play that ended
/// at once (a stream that never started, a queue skipped through) isn't listening.
pub fn recent_plays(c: &Connection, now: i64, days: i64) -> Result<Vec<(TrackId, String, u32, i64)>> {
    rows(
        c,
        "SELECT track_id, artist, COUNT(*), MAX(started_at) FROM plays
         WHERE started_at >= ?1 AND (completed = 1 OR (duration_s > 0 AND played_s * 2 >= duration_s))
         GROUP BY track_id ORDER BY COUNT(*) DESC, MAX(started_at) DESC",
        [now - days * 86_400],
        |r| Ok((TrackId(r.get(0)?), r.get(1)?, r.get(2)?, r.get(3)?)),
    )
}

/// Saves an artist list from Last.fm history, replacing the previous one.
pub fn put_history(c: &mut Connection, artists: &BTreeMap<String, u64>) -> Result<()> {
    let tx = c.transaction()?;
    tx.execute("DELETE FROM discovery_history", [])?;
    for (artist, plays) in artists {
        tx.execute(
            "INSERT INTO discovery_history (artist, plays) VALUES (?1, ?2)",
            params![artist, *plays as i64],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn mark(r: &rusqlite::Row) -> rusqlite::Result<Mark> {
    Ok(Mark {
        track: TrackId(r.get(0)?),
        artist: r.get(1)?,
        at: r.get(2)?,
    })
}

fn rows<T>(
    c: &Connection,
    sql: &str,
    args: impl rusqlite::Params,
    f: impl FnMut(&rusqlite::Row) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let mut stmt = c.prepare_cached(sql)?;
    let out = stmt.query_map(args, f)?.collect::<rusqlite::Result<Vec<T>>>()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use lull_core::Result;
    use lull_core::ids::{AlbumId, ArtistId, TrackId};
    use lull_core::model::{Album, Artist, Saved, Track};
    use lull_core::seams::Library;
    use rusqlite::Connection;

    use super::{
        Store, artist, artist_ids, put_artists, recent_plays, remember_pick_seeds, replace_ids, seed_from_search,
        seed_outcomes, trusted_artist_ids,
    };
    use crate::artist::identity::{Evidence, IdRow, Ids, Source};
    use crate::sources::{ArtistInfo, ArtistSource};

    fn discovery_db() -> Result<Connection> {
        let c = Connection::open_in_memory()?;
        for step in crate::MIGRATIONS.steps {
            c.execute_batch(step)?;
        }
        Ok(c)
    }

    /// A library of one compilation filed under "Various Artists" and one album by a band.
    struct Shelves;

    fn saved_song(artist: &str, album: &str, title: &str) -> Track {
        Track {
            id: TrackId::of(artist, album, title),
            title: title.into(),
            artist_id: ArtistId::of(artist),
            artist: artist.into(),
            album_id: AlbumId::of("Various Artists", album),
            album: album.into(),
            year: None,
            no: None,
            disc: None,
            duration: None,
            tags: Vec::new(),
            saved: true,
            file: None,
        }
    }

    fn saved_album(owner: &str, title: &str) -> Album {
        Album {
            id: AlbumId::of(owner, title),
            title: title.into(),
            artist_id: ArtistId::of(owner),
            artist: owner.into(),
            year: None,
            kind: None,
            released: None,
            label: None,
            tags: Vec::new(),
            saved: Saved::All,
            track_ids: Vec::new(),
            duration: None,
            musicbrainz_id: None,
        }
    }

    #[async_trait::async_trait]
    impl Library for Shelves {
        async fn search(&self, _: &str, _: usize) -> Result<Vec<Track>> {
            Ok(Vec::new())
        }
        async fn saved(&self, _: &[TrackId]) -> Result<Vec<Track>> {
            Ok(Vec::new())
        }
        async fn albums(&self, _: Option<&ArtistId>) -> Result<Vec<Album>> {
            Ok(vec![
                saved_album("Various Artists", "Bravo Hits 135"),
                saved_album("Glow Tape", "Second Light"),
            ])
        }
        async fn album(&self, id: &AlbumId) -> Result<Option<(Album, Vec<Track>)>> {
            let comp = saved_album("Various Artists", "Bravo Hits 135");
            Ok((*id == comp.id).then(|| {
                let tracks = vec![
                    saved_song("Night Arcade", "Bravo Hits 135", "One"),
                    saved_song("Tidal Bloom", "Bravo Hits 135", "Two"),
                    saved_song("Night Arcade", "Bravo Hits 135", "Three"),
                    saved_song("Various Artists", "Bravo Hits 135", "Four"),
                ];
                (comp, tracks)
            }))
        }
    }

    #[tokio::test]
    async fn a_compilation_in_the_library_credits_its_track_artists_never_various_artists() -> Result<()> {
        let store = Store::new(lull_core::db::Db::memory()?, std::sync::Arc::new(Shelves), false);
        assert_eq!(
            store.library_albums().await?,
            [
                ("Glow Tape".to_owned(), 1),
                ("Night Arcade".to_owned(), 1),
                ("Tidal Bloom".to_owned(), 1),
            ],
            "one album each; the compilation's owner holds none"
        );
        Ok(())
    }

    fn tagged(name: &str, mbid: &str, tags: &[&str]) -> Artist {
        let mut a = artist(ArtistInfo {
            mbid: None,
            name: name.into(),
        });
        a.musicbrainz_id = Some(mbid.into());
        a.tags = tags.iter().map(|t| (*t).to_owned()).collect();
        a
    }

    #[test]
    fn an_artist_is_who_its_ids_say_never_what_comes_with_its_name() -> Result<()> {
        // Live, Last.fm's MBID for "DOUDOU" (Doudou Masta's) came with the name, and its tags
        // (hip hop, reggae) led the listener's taste.
        let mut c = discovery_db()?;
        let stored = put_artists(&c, vec![tagged("DOUDOU", "562b88d2-masta", &["hip hop", "reggae"])])?;
        assert_eq!(stored[0].musicbrainz_id, None, "an MBID given with a name isn't kept");
        assert!(stored[0].tags.is_empty(), "without an MBID of its own, no artist tags");

        let id = ArtistId::of("DOUDOU");
        let mut ids = Ids::default();
        ids.set(IdRow {
            source: Source::Musicbrainz,
            id: "f0fa7600-group".into(),
            evidence: Evidence::Link { source: Source::Itunes },
        });
        replace_ids(&mut c, &id, &ids, 100)?;
        let stored = put_artists(&c, vec![tagged("DOUDOU", "562b88d2-masta", &["mandopop"])])?;
        assert_eq!(stored[0].musicbrainz_id.as_deref(), Some("f0fa7600-group"));
        assert_eq!(stored[0].tags, ["mandopop"], "its MBID is its own: its tags count");

        replace_ids(&mut c, &id, &Ids::default(), 200)?;
        assert!(artist_ids(&c, &id)?.is_empty());
        let stored = put_artists(&c, vec![tagged("DOUDOU", "x", &[])])?;
        assert!(stored[0].tags.is_empty(), "the MBID gone, its tags go with it");
        Ok(())
    }

    #[test]
    fn a_search_rows_id_seeds_only_an_artist_lull_knows_nothing_of() -> Result<()> {
        // An artist opened from search had no id, so no discography: the rows carry their own.
        let mut c = discovery_db()?;
        let (fresh, clash, weighed, held) = (
            ArtistId::of("Velvet Orchard"),
            ArtistId::of("Glow Tape"),
            ArtistId::of("Pale Harbor"),
            ArtistId::of("Quiet Ferns"),
        );
        replace_ids(&mut c, &weighed, &Ids::default(), 100)?;
        let mut ids = Ids::default();
        ids.set(IdRow {
            source: Source::Itunes,
            id: "11".into(),
            evidence: Evidence::Song {
                track: TrackId("t-1".into()),
            },
        });
        replace_ids(&mut c, &held, &ids, 100)?;

        seed_from_search(
            &mut c,
            vec![
                (fresh.clone(), ArtistSource::Deezer(7)),
                (fresh.clone(), ArtistSource::Itunes(8)),
                (clash.clone(), ArtistSource::Itunes(1)),
                (clash.clone(), ArtistSource::Itunes(2)),
                (weighed.clone(), ArtistSource::Deezer(3)),
                (held.clone(), ArtistSource::Deezer(4)),
            ],
        )?;
        let got = artist_ids(&c, &fresh)?;
        assert_eq!(got.deezer(), Some(7));
        assert_eq!(got.itunes(), None, "another source joins only through a link");
        assert_eq!(got.rows()[0].evidence, Evidence::Searched);
        assert!(artist_ids(&c, &clash)?.is_empty(), "two ids of one source cancel");
        assert!(
            artist_ids(&c, &weighed)?.is_empty(),
            "the listener's evidence decided: none"
        );
        assert_eq!(artist_ids(&c, &held)?, ids, "what lull holds stays");
        Ok(())
    }

    #[test]
    fn search_never_lends_an_artist_an_id_that_search_lifts_by() -> Result<()> {
        // A namesake's search row seeds its id on the liked artist of that name (`seed_from_search`):
        // personal search must not lift by it. Only ids the listener's own evidence stands behind count.
        let mut c = discovery_db()?;
        let (heard, seeded, linked) = (ArtistId::of("Ra"), ArtistId::of("Muse"), ArtistId::of("Glow Tape"));
        let song = |source, id: &str| IdRow {
            source,
            id: id.into(),
            evidence: Evidence::Song {
                track: TrackId("t-1".into()),
            },
        };
        let mut ids = Ids::default();
        ids.set(song(Source::Deezer, "64816272"));
        ids.set(IdRow::recommended(Source::Itunes, 99, "listenbrainz"));
        replace_ids(&mut c, &heard, &ids, 100)?;
        seed_from_search(&mut c, vec![(seeded.clone(), ArtistSource::Deezer(5_548_712))])?;
        let mut ids = Ids::default();
        ids.set(IdRow {
            source: Source::Musicbrainz,
            id: "mb-1".into(),
            evidence: Evidence::Library,
        });
        ids.set(IdRow {
            source: Source::Itunes,
            id: "5".into(),
            evidence: Evidence::Link {
                source: Source::Musicbrainz,
            },
        });
        replace_ids(&mut c, &linked, &ids, 100)?;

        let twin = ArtistId("ar-twin".into());
        let mut ids = Ids::default();
        ids.set(song(Source::Deezer, "4001"));
        ids.add(IdRow {
            source: Source::Deezer,
            id: "8000002".into(),
            evidence: Evidence::Link {
                source: Source::Musicbrainz,
            },
        });
        replace_ids(&mut c, &twin, &ids, 100)?;
        assert_eq!(artist_ids(&c, &twin)?, ids, "both pages are kept, the songs' first");

        let trusted = trusted_artist_ids(&c)?;
        assert_eq!(
            trusted[&twin],
            [
                (Source::Deezer, "4001".to_owned()),
                (Source::Deezer, "8000002".to_owned())
            ],
            "a row from either page is the artist's"
        );
        assert_eq!(
            trusted[&heard],
            [(Source::Deezer, "64816272".to_owned())],
            "a recommender's id is left out"
        );
        assert!(!trusted.contains_key(&seeded), "a search row's id is nobody's evidence");
        assert!(trusted.contains_key(&linked));
        Ok(())
    }

    #[test]
    fn a_seed_counts_returns_most_and_one_pick_barely_moves_it() -> Result<()> {
        let c = discovery_db()?;
        c.execute_batch(
            "CREATE TABLE plays (track_id TEXT, artist TEXT, started_at INTEGER, played_s INTEGER,
                                 duration_s INTEGER, completed INTEGER, skipped INTEGER);
             CREATE TABLE likes (track_id TEXT, artist TEXT, title TEXT, album TEXT, liked_at INTEGER);",
        )?;
        let now = 1_800_000_000;
        let day = 86_400;
        let t = |s: &str| TrackId(s.to_owned());
        remember_pick_seeds(
            &c,
            &[
                (t("t-back"), "artist", "ar-back".into()),
                (t("t-once"), "artist", "ar-once".into()),
                (t("t-skip"), "tag", "chillwave".into()),
                (t("t-early"), "tag", "slowcore".into()),
            ],
            now - 3 * day,
        )?;
        c.execute_batch(&format!(
            "INSERT INTO plays VALUES
               ('t-back', 'A', {d0}, 200, 200, 1, 0), ('t-back', 'A', {d0} + 600, 200, 200, 1, 0),
               ('t-back', 'A', {d1}, 200, 200, 1, 0),
               ('t-once', 'B', {d0}, 200, 200, 1, 0),
               ('t-skip', 'C', {d0}, 10, 200, 0, 1),
               ('t-early', 'D', {before}, 200, 200, 1, 0);",
            d0 = now - 2 * day,
            d1 = now - day,
            before = now - 5 * day,
        ))?;
        let scores = seed_outcomes(&c, now)?;
        let score = |k: &str, s: &str| scores.get(&(k.to_owned(), s.to_owned())).copied().unwrap_or(0.0);
        // One pick each: a score counts a quarter of itself (n / (n + 3)).
        assert!(
            (score("artist", "ar-back") - 2.5 / 4.0).abs() < 0.02,
            "heard, and back on a later day"
        );
        assert!(
            (score("artist", "ar-once") - 0.5 / 4.0).abs() < 0.01,
            "heard once; the same day again adds nothing"
        );
        assert!((score("tag", "chillwave") + 0.5 / 4.0).abs() < 0.01, "skipped");
        assert_eq!(
            score("tag", "slowcore"),
            0.0,
            "a play before the pick was shown isn't the pick's"
        );
        Ok(())
    }

    #[test]
    fn played_lately_counts_only_plays_that_were_heard() -> Result<()> {
        // Live, 83 plays of one song that ended at 0 s (test traffic) made a "played 80 times
        // lately" radio starter.
        let c = Connection::open_in_memory()?;
        c.execute_batch(
            "CREATE TABLE plays (track_id TEXT, artist TEXT, started_at INTEGER, played_s INTEGER,
                                 duration_s INTEGER, completed INTEGER, skipped INTEGER);
             INSERT INTO plays VALUES
               ('t-loop', 'Velvet Orchard', 100, 0, 285, 0, 0), ('t-loop', 'Velvet Orchard', 120, 0, 285, 0, 0),
               ('t-loop', 'Velvet Orchard', 140, 0, 285, 0, 0), ('t-loop', 'Velvet Orchard', 160, 285, 285, 1, 0),
               ('t-half', 'Glow Tape', 200, 150, 280, 0, 0), ('t-half', 'Glow Tape', 300, 160, 280, 0, 0),
               ('t-skip', 'Pale Harbor', 400, 20, 200, 0, 1);",
        )?;
        let plays: Vec<(String, u32)> = recent_plays(&c, 1_000, 1)?
            .into_iter()
            .map(|(id, _, n, _)| (id.0, n))
            .collect();
        assert_eq!(plays, [("t-half".to_owned(), 2), ("t-loop".to_owned(), 1)]);
        Ok(())
    }

    /// ADR-0035: Weezer's several albums called "Weezer" are separate albums by their release
    /// groups; the same release group, or none, is the album already known.
    #[test]
    fn same_titled_albums_of_one_artist_stay_apart_by_release_group() -> Result<()> {
        use lull_core::ids::AlbumId;
        let c = discovery_db()?;
        let weezer = |group: Option<&str>| {
            super::album(crate::sources::Release {
                mbid: group.map(str::to_owned),
                title: "Weezer".into(),
                artist: "Weezer".into(),
                artist_mbid: None,
                kind: Some("album".into()),
                date: None,
                tags: Vec::new(),
            })
        };
        let blue = super::apart(&c, vec![weezer(Some("blue-group"))])?;
        super::merge_put(&c, "discovery_albums", blue.clone(), |a| &a.id.0, super::merge_album)?;
        assert_eq!(
            blue[0].id,
            AlbumId::of("Weezer", "Weezer"),
            "the first keeps the title's id"
        );
        let green = super::apart(&c, vec![weezer(Some("green-group"))])?;
        assert_eq!(green[0].id, AlbumId::own("Weezer", "Weezer", "rg:green-group"));
        assert_eq!(super::apart(&c, vec![weezer(Some("blue-group"))])?[0].id, blue[0].id);
        assert_eq!(
            super::apart(&c, vec![weezer(None)])?[0].id,
            blue[0].id,
            "no release group: the one known"
        );
        Ok(())
    }

    /// The approved discography plan: distinct editions stay separate. An album and its title
    /// single are two release groups of one title, and one batch must not make them one row.
    #[test]
    fn an_album_and_its_title_single_in_one_batch_get_two_ids() {
        use lull_core::ids::AlbumId;
        let release = |group: &str, kind: &str, date: &str| {
            super::album(crate::sources::Release {
                mbid: Some(group.into()),
                title: "Confield".into(),
                artist: "Autechre".into(),
                artist_mbid: None,
                kind: Some(kind.into()),
                date: Some(date.into()),
                tags: Vec::new(),
            })
        };
        let split = super::split_editions(vec![
            release("single-group", "single", "2001-04-02"),
            release("album-group", "album", "2001-04-23"),
            release("single-group", "single", "2001-04-02"),
        ]);
        assert_eq!(split[0].id, AlbumId::of("Autechre", "Confield"));
        assert_eq!(split[1].id, AlbumId::own("Autechre", "Confield", "rg:album-group"));
        assert_eq!(split[2].id, split[0].id, "one group seen twice is one album");
    }

    fn song(title: &str, no: u32) -> crate::sources::Song {
        crate::sources::Song {
            mbid: None,
            title: title.into(),
            artist: "Glow Tape".into(),
            artist_mbid: None,
            album: "Second Light".into(),
            album_artist: None,
            album_mbid: None,
            year: Some(2024),
            no: Some(no),
            disc: None,
            duration_s: Some(200),
            tags: Vec::new(),
            artist_source: None,
            isrc: None,
        }
    }

    /// Before an artist could hold several pages of one catalog, it held one id each: they carry
    /// over, and a second page MusicBrainz links is added beside the first.
    #[tokio::test]
    async fn the_ids_held_before_several_pages_carry_over_and_a_second_page_is_added() -> Result<()> {
        let db = lull_core::db::Db::memory()?;
        db.migrate(&lull_core::catalog::MIGRATIONS)?;
        let steps = crate::MIGRATIONS.steps;
        db.migrate(&lull_core::db::Migrations {
            owner: crate::MIGRATIONS.owner,
            steps: &steps[..steps.len() - 1],
        })?;
        let artist = ArtistId("ar-1".into());
        let first = IdRow {
            source: Source::Deezer,
            id: "4001".into(),
            evidence: Evidence::Library,
        };
        let held = first.clone();
        db.call(move |c| {
            c.execute(
                "INSERT INTO discovery_artist_ids (artist_id, source, id, evidence) VALUES ('ar-1', ?1, ?2, ?3)",
                rusqlite::params![
                    held.source.as_str(),
                    held.id,
                    serde_json::to_string(&held.evidence).unwrap_or_default()
                ],
            )?;
            Ok(())
        })
        .await?;
        db.migrate(&crate::MIGRATIONS)?;
        let store = Store::new(db, std::sync::Arc::new(Shelves), false);
        let second = IdRow {
            source: Source::Deezer,
            id: "8000002".into(),
            evidence: Evidence::Link {
                source: Source::Musicbrainz,
            },
        };
        let ids = store
            .add_artist_ids(artist, vec![first.clone(), second.clone()])
            .await?;
        assert_eq!(ids.all(Source::Deezer).collect::<Vec<_>>(), [&first, &second]);
        Ok(())
    }

    /// Live, an album opened before asked its catalog again on every read, and when that answer
    /// took over the page's deadline the listener waited for a tracklist lull already had.
    #[tokio::test]
    async fn an_album_whose_whole_tracklist_was_given_answers_from_it_and_only_then() -> Result<()> {
        let db = lull_core::db::Db::memory()?;
        db.migrate(&lull_core::catalog::MIGRATIONS)?;
        db.migrate(&crate::MIGRATIONS)?;
        let store = Store::new(db, std::sync::Arc::new(Shelves), false);
        let release = || crate::sources::Release {
            mbid: None,
            title: "Second Light".into(),
            artist: "Glow Tape".into(),
            artist_mbid: None,
            kind: Some("album".into()),
            date: Some("2024".into()),
            tags: Vec::new(),
        };
        let id = super::album(release()).id;
        store.albums(vec![release()]).await?;
        assert!(
            store.known_tracklist(id.clone()).await?.is_none(),
            "shown in a discography: no tracklist yet"
        );

        // Before, a page whose tracklist failed kept the one song lull held of it as its tracks.
        let held = store.tracks(vec![song("Two", 2)]).await?;
        let stale = super::with_tracks(super::album(release()), &held);
        store
            .db
            .call(move |c| super::merge_put(c, "discovery_albums", vec![stale], |a| &a.id.0, super::merge_album))
            .await?;
        assert!(
            store.known_tracklist(id.clone()).await?.is_none(),
            "the songs lull happened to hold aren't the album's tracklist"
        );

        let whole = store
            .tracks(vec![song("One", 1), song("Two", 2), song("Three", 3)])
            .await?;
        store.full_album(super::album(release()), &whole).await?;
        store.albums(vec![release()]).await?;
        let Some((album, tracks)) = store.known_tracklist(id).await? else {
            unreachable!("a tracklist a catalog gave is known, shown in a discography again or not")
        };
        let titles: Vec<&str> = tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["One", "Two", "Three"]);
        assert_eq!(album.track_ids, whole.iter().map(|t| t.id.clone()).collect::<Vec<_>>());
        assert_eq!(album.duration, Some(600));
        Ok(())
    }
}
