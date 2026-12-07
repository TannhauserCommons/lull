//! `GET /api/artists/{id}`: an artist page as complete as a streaming service's. Who the artist
//! is comes first: the exact ids lull holds for it (`identity`), never its name. Then, side by
//! side, each in a task of its own and each from whichever id serves it:
//! - the catalog: iTunes's artist lookup by its Apple id, Deezer's albums by its Deezer id where
//!   Deezer is open, and MusicBrainz's release groups and tags by its MBID, merged into one
//!   discography (`discography`);
//! - Last.fm's play counts, placed on the catalog's songs (`popular`);
//! - similar artists (ListenBrainz by its MBID, else Deezer's related artists by its id);
//! - photos for the artist and the similar artists (`photo`), once the covers are known.
//!
//! The page answers within `PAGE_DEADLINE`. A section not in by then is named in `pending`, and
//! `artist.updated` is announced once every late section has ended (arrived, or failed within
//! `LATE_LIMIT`), so the UI reads the page again (from the caches the sections filled). A section
//! that failed the last time it ended is named in `errors` when it is late again
//! (`pages::Unfinished`). Photos aren't a section: one vetted later arrives with `art.ready`.

pub mod discography;
pub mod identity;
pub mod photo;
pub mod popular;

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use lull_core::ids::{AlbumId, ArtistId, TrackId, normalize_artist};
use lull_core::{Error, Result};
use serde::Serialize;
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::Service;
use crate::art::{self, Pictured, PicturedArtist};
use crate::pages::{Errors, PAGE_DEADLINE, bounded, checked};
use crate::search::catalog::Choice;
use crate::search::merge::{AlbumHit, SongHit};
use crate::sources::listenbrainz::Mode;
use crate::sources::musicbrainz::Links;
use crate::sources::{ArtistInfo, Song};
use crate::store::{self, entities};
use discography::{Entry, Group};
use popular::Counts;

const SIMILAR: usize = 12;
/// Popular songs sent; the UI shows the first five.
const POPULAR: usize = 10;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistPage {
    artist: PicturedArtist,
    /// The artist's most popular songs, best first.
    top_tracks: Vec<TrackId>,
    /// Last.fm's counts for the popular songs it knows.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    counts: BTreeMap<TrackId, Counts>,
    /// Where the popular songs' order comes from: lastfm, deezer, itunes or listenbrainz.
    #[serde(skip_serializing_if = "Option::is_none")]
    popular_via: Option<&'static str>,
    /// Every release, newest first.
    albums: Vec<AlbumId>,
    discography: Discography,
    coverage: Vec<Coverage>,
    similar: Vec<ArtistId>,
    /// Sections still being fetched; `artist.updated` follows when they are in.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending: Vec<&'static str>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    errors: Errors,
    entities: Pictured,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Coverage {
    source: &'static str,
    profile: Option<String>,
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct Discography {
    albums: Vec<AlbumId>,
    singles: Vec<AlbumId>,
    compilations: Vec<AlbumId>,
    appears_on: Vec<AlbumId>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ArtistUpdated {
    artist_id: ArtistId,
}

/// What the catalogs know of the artist.
#[derive(Default)]
struct Catalog {
    links: Links,
    releases: Vec<Entry>,
    /// Songs credited to the artist, most popular first: Deezer's top, then Apple's order.
    songs: Vec<SongHit>,
    songs_via: Option<&'static str>,
    /// How the store writes the name ("BIJI").
    store_name: Option<String>,
    problems: Vec<String>,
    coverage: Vec<Coverage>,
    mb_scanning: bool,
    mb_problem: bool,
    credits_scanning: bool,
    credits_problem: bool,
}

pub async fn page(State(svc): State<Arc<Service>>, Path(id): Path<String>) -> Result<Response> {
    let mut id = ArtistId(checked(id, ArtistId::PREFIX)?);
    // ADR-0035: an id opens the one artist it is now, or, for a name several artists share, says
    // so, and the UI opens the name's page.
    if crate::namesakes::on(&svc) {
        match crate::namesakes::opens(&svc, id.clone()).await? {
            crate::namesakes::Opens::Artist(artist) => id = artist,
            crate::namesakes::Opens::Named(name) => {
                return Ok(Json(serde_json::json!({ "named": name })).into_response());
            }
        }
    }
    let mut artist = svc
        .store
        .artist_ref(id.clone())
        .await?
        .ok_or_else(|| Error::NotFound(format!("Artist {id} is unknown to lull.")))?;
    artist.id = id.clone();
    let started = Instant::now();
    let until = started + PAGE_DEADLINE;
    let mut errors = Errors::new();
    let mut pending = Vec::new();
    let late = Late::new(&svc, id.clone());
    // This page vets the artist's photo against its covers; the background queue leaves it be.
    svc.photos.hold(&id);

    // Who the artist is: its exact ids. The first time takes a few paced lookups; ids not in by
    // the deadline are kept for the next view.
    let ids = {
        let (s, id) = (svc.clone(), id.clone());
        late.run(&["artist"], async move {
            // ADR-0035: the artist's own anchors, never another's of its name.
            match crate::namesakes::on(&s) {
                true => crate::namesakes::artist_ids(&s, &id).await,
                false => identity::ids(&s, &id).await,
            }
        })
    };
    let ids = match wait(until, ids).await {
        Ok(ids) => ids,
        Err(Missing::Late) => {
            late.late("artist", &mut pending, &mut errors);
            identity::Ids::default()
        }
        Err(Missing::Failed(e)) => {
            errors.insert("artist", e.to_string());
            identity::Ids::default()
        }
    };
    artist.musicbrainz_id = ids.mbid().map(str::to_owned);
    // Last.fm's profile (by MBID when there is one) for its bio and listeners: Last.fm's pages
    // are per name, so its tags may be any namesake's and never count.
    let profile_rx = svc.lastfm().is_some().then(|| {
        let (s, name, mbid) = (svc.clone(), artist.name.clone(), artist.musicbrainz_id.clone());
        late.run(&["bio"], async move {
            match s.lastfm() {
                Some(lastfm) => lastfm.artist(&name, mbid.as_deref()).await,
                None => Err(off("Last.fm")),
            }
        })
    });
    let info = ArtistInfo {
        mbid: artist.musicbrainz_id.clone(),
        name: artist.name.clone(),
    };

    // Every section at once. The catalog and similar artists go on to the photos, which need
    // the covers and the similar artists' names.
    let (catalog_tx, catalog_rx) = oneshot::channel();
    let (similar_tx, similar_rx) = oneshot::channel();
    let (photos_tx, photos_rx) = oneshot::channel::<Result<()>>();
    late.open(2);
    {
        let (svc, late, info, artist, held, ids) = (
            svc.clone(),
            late.clone(),
            info.clone(),
            artist.clone(),
            id.clone(),
            ids.clone(),
        );
        svc.ctx.clone().spawn(async move {
            let (catalog, similar) = tokio::join!(
                async {
                    let c = bounded(catalog(&svc, &info, &ids)).await;
                    let asked = c.as_ref().ok().map(|c| covers(&c.releases));
                    late.deliver(catalog_tx, c, &["albums", "topTracks"]);
                    asked
                },
                async {
                    let s = bounded(similar_artists(&svc, &ids)).await;
                    let names = s.as_ref().ok().cloned().unwrap_or_default();
                    late.deliver(similar_tx, s, &["similar"]);
                    names
                }
            );
            let covers = catalog.unwrap_or_default();
            let mut asks = vec![photo::Ask {
                artist,
                deezer: ids.deezer(),
                covers,
            }];
            asks.extend(similar.into_iter().map(|a| photo::Ask {
                deezer: a.deezer,
                artist: store::artist(a.info),
                covers: Vec::new(),
            }));
            let found = bounded(async {
                photo::find(&svc, asks).await;
                Ok(())
            })
            .await;
            svc.photos.release(&held);
            // In time, the page shows it; later, `art.ready` does.
            let _ = photos_tx.send(found);
        });
    }
    let counted = svc.lastfm().is_some().then(|| {
        let (s, i) = (svc.clone(), info.clone());
        late.run(&["topTracks"], async move {
            match s.lastfm() {
                Some(lastfm) => lastfm.top_tracks(&i.name, i.mbid.as_deref()).await,
                None => Err(off("Last.fm")),
            }
        })
    });
    let profile = match profile_rx {
        Some(rx) => Some(wait(until, rx).await),
        None => None,
    };

    // A profile asked by name can be a namesake's: one naming another MBID isn't this artist's.
    match profile {
        Some(Ok(p)) => {
            let theirs = p.mbid.as_ref().zip(info.mbid.as_ref()).is_some_and(|(t, o)| t != o);
            if theirs {
                tracing::info!(artist = %artist.name, "Last.fm's artist of that name is another; its profile is left out");
            } else {
                artist.listeners = p.listeners;
                artist.bio = p.bio;
            }
        }
        Some(Err(Missing::Late)) => late.late("bio", &mut pending, &mut errors),
        Some(Err(Missing::Failed(e))) => {
            errors.insert("bio", e.to_string());
        }
        None => {}
    }
    let catalog = match wait(until, catalog_rx).await {
        Ok(c) => Some(c),
        Err(Missing::Late) => {
            late.late("albums", &mut pending, &mut errors);
            late.late("topTracks", &mut pending, &mut errors);
            None
        }
        Err(Missing::Failed(e)) => {
            errors.insert("albums", e.to_string());
            None
        }
    };
    let counted = match counted {
        Some(rx) => match wait(until, rx).await {
            Ok(c) => c,
            Err(Missing::Late) => {
                late.late("topTracks", &mut pending, &mut errors);
                Vec::new()
            }
            Err(Missing::Failed(e)) => {
                tracing::info!(error = %e, artist = %artist.name, "popular songs without Last.fm's counts");
                Vec::new()
            }
        },
        None => Vec::new(),
    };
    let similar = match wait(until, similar_rx).await {
        Ok(s) => s,
        Err(Missing::Late) => {
            late.late("similar", &mut pending, &mut errors);
            Vec::new()
        }
        Err(Missing::Failed(e)) => {
            errors.insert("similar", e.to_string());
            Vec::new()
        }
    };
    // A photo still being vetted isn't waited for again: `art.ready` brings it.
    let _ = wait(until, photos_rx).await;
    pending.sort_unstable();
    pending.dedup();

    let catalog = catalog.unwrap_or_default();
    let groups_scanning = catalog.mb_scanning && !catalog.mb_problem;
    let credits_scanning = catalog.credits_scanning && !catalog.credits_problem;
    if groups_scanning || credits_scanning {
        pending.push("albums");
        pending.sort_unstable();
        pending.dedup();
        let (svc, info, id) = (svc.clone(), info.clone(), id.clone());
        svc.ctx.clone().spawn(async move {
            // The pages of both scans are read one request at a time, each kept before the
            // next; the page is told after every one so it shows releases as they arrive.
            let _ = bounded(async {
                let (mut groups, mut credits) = (groups_scanning, credits_scanning);
                while groups || credits {
                    if groups {
                        let scan = svc.mb.discography(&info).await?;
                        groups = !scan.complete && scan.problem.is_none();
                    }
                    if credits {
                        let scan = svc.mb.appearances(&info).await?;
                        credits = !scan.complete && scan.problem.is_none();
                    }
                    svc.ctx
                        .bus
                        .publish("artist.updated", ArtistUpdated { artist_id: id.clone() });
                }
                Ok(())
            })
            .await;
        });
    }
    if let Some(name) = catalog
        .store_name
        .as_ref()
        .filter(|n| normalize_artist(n) == normalize_artist(&artist.name))
    {
        artist.name = name.clone();
    }
    if !catalog.links.tags.is_empty() {
        artist.tags = catalog.links.tags.clone();
    }

    // Popular songs, recorded with their releases so their covers show.
    let rows = popular::rank(&artist.name, &counted, &catalog.songs, POPULAR);
    let popular_via = match (rows.iter().any(|(_, c)| c.is_some()), rows.is_empty()) {
        (_, true) => None,
        (true, _) => Some("lastfm"),
        (false, _) => catalog.songs_via,
    };
    let on_albums: Vec<AlbumHit> = rows.iter().filter_map(|(s, _)| s.album_hit()).collect();
    remember(&svc, on_albums).await?;
    let tracks = svc.store.tracks(rows.iter().map(|(s, _)| s.song()).collect()).await?;
    let counts = tracks
        .iter()
        .zip(&rows)
        .filter_map(|(t, (_, c))| Some((t.id.clone(), (*c)?)))
        .collect();

    // The discography, merged and grouped.
    let grouped = discography::merge(&artist.name, catalog.releases);
    let albums = remember(&svc, grouped.iter().map(|(_, a)| a.clone()).collect()).await?;
    let mut disco = Discography::default();
    // Two releases that one artist and title name share an album id here; the page lists it once.
    let mut placed = std::collections::HashSet::new();
    for ((group, _), album) in grouped.iter().zip(&albums) {
        if !placed.insert(album.id.clone()) {
            continue;
        }
        let list = match group {
            Group::Albums => &mut disco.albums,
            Group::Singles => &mut disco.singles,
            Group::Compilations => &mut disco.compilations,
            Group::AppearsOn => &mut disco.appears_on,
        };
        list.push(album.id.clone());
    }

    let similar: Vec<Similar> = similar.into_iter().take(SIMILAR).collect();
    identity::offer(&svc, similar.iter().filter_map(Similar::offered).collect()).await?;
    let similar = svc
        .store
        .artists(similar.into_iter().map(|a| store::artist(a.info)).collect())
        .await?;
    let mut all_artists = svc.store.artists(vec![artist.clone()]).await?;
    all_artists.extend(similar.iter().cloned());
    let top_tracks = tracks.iter().map(|t| t.id.clone()).collect();
    let mut listed = std::collections::HashSet::new();
    let album_ids = albums
        .iter()
        .map(|a| a.id.clone())
        .filter(|id| listed.insert(id.clone()))
        .collect();
    let similar = similar.iter().map(|a| a.id.clone()).collect();
    let entities = art::pictured(&svc, entities(tracks, albums, all_artists)).await?;
    tracing::info!(artist = %artist.name, ms = started.elapsed().as_millis() as u64, ?pending, "artist page answered");
    Ok(Json(ArtistPage {
        top_tracks,
        counts,
        popular_via,
        albums: album_ids,
        discography: disco,
        coverage: catalog.coverage,
        similar,
        pending,
        artist: entities.artists.get(&artist.id).cloned().unwrap_or(PicturedArtist {
            artist,
            image: None,
            about: None,
        }),
        errors,
        entities,
    })
    .into_response())
}

/// Everything the catalogs know of the artist, each by the artist's own id there, side by side.
/// One failing leaves the others; all failing is an error.
async fn catalog(svc: &Service, info: &ArtistInfo, ids: &identity::Ids) -> Result<Catalog> {
    let open = svc.catalog.choice() == Choice::Deezer;
    let (links, from_itunes, from_deezer, from_musicbrainz, from_credits) = tokio::join!(
        async {
            match &info.mbid {
                Some(mbid) => svc.mb.artist_links(mbid).await,
                None => Ok(Links::default()),
            }
        },
        async {
            let mut results = Vec::new();
            for row in ids.all(identity::Source::Itunes) {
                match row.id.parse::<u64>() {
                    Ok(id) => results.push((row.id.clone(), svc.itunes.artist_page_catalog(id).await)),
                    Err(error) => results.push((
                        row.id.clone(),
                        Err(Error::internal(format!("invalid Apple artist id: {error}"))),
                    )),
                }
            }
            results
        },
        async {
            let mut results = Vec::new();
            if open {
                for row in ids.all(identity::Source::Deezer) {
                    match row.id.parse::<u64>() {
                        Ok(id) => {
                            let (releases, top) =
                                tokio::join!(svc.deezer.artist_releases(id), svc.deezer.artist_top(id));
                            results.push((row.id.clone(), releases, top));
                        }
                        Err(error) => {
                            results.push((
                                row.id.clone(),
                                Err(Error::internal(format!("invalid Deezer artist id: {error}"))),
                                Ok(Vec::new()),
                            ));
                        }
                    }
                }
            }
            results
        },
        svc.mb.discography(info),
        svc.mb.appearances(info)
    );
    let links = links.unwrap_or_else(|e| {
        tracing::info!(error = %e, "artist links from MusicBrainz missing");
        Links::default()
    });
    let mut out = Catalog {
        links,
        ..Catalog::default()
    };
    let mut failed = Vec::new();
    if from_deezer.is_empty() {
        out.coverage.push(Coverage {
            source: "deezer",
            profile: None,
            state: if open { "unidentified" } else { "unavailable" }.into(),
            detail: None,
        });
    }
    for (profile, releases, top) in from_deezer {
        match releases {
            Ok(found) => {
                out.releases.extend(found.entries);
                let (state, detail) = match (found.complete, found.problem) {
                    (true, _) => ("exhausted", None),
                    (false, Some(problem)) => ("resumable", Some(problem)),
                    (false, None) => ("capped", Some("Only the first pages have been checked".into())),
                };
                out.coverage.push(Coverage {
                    source: "deezer",
                    profile: Some(profile),
                    state: state.into(),
                    detail,
                });
            }
            Err(error) => {
                out.coverage.push(Coverage {
                    source: "deezer",
                    profile: Some(profile),
                    state: "unavailable".into(),
                    detail: Some(error.to_string()),
                });
                failed.push(error);
            }
        }
        match top {
            Ok(top) => {
                out.songs_via = out.songs_via.or((!top.is_empty()).then_some("deezer"));
                out.songs.extend(top);
            }
            Err(error) => failed.push(error),
        }
    }
    if from_itunes.is_empty() {
        out.coverage.push(Coverage {
            source: "apple",
            profile: None,
            state: "unidentified".into(),
            detail: None,
        });
    }
    for (profile, result) in from_itunes {
        match result {
            Ok(c) => {
                out.coverage.push(Coverage {
                    source: "apple-albums",
                    profile: Some(profile.clone()),
                    state: c.album_state.clone(),
                    detail: None,
                });
                out.coverage.push(Coverage {
                    source: "apple-songs",
                    profile: Some(profile),
                    state: c.song_state.clone(),
                    detail: None,
                });
                // How the store writes the name ("BIJI"): its songs credited to the artist alone.
                let id = ArtistId::of(&info.name);
                out.store_name = out.store_name.or_else(|| {
                    c.songs
                        .iter()
                        .find(|s| ArtistId::of(&s.artist) == id)
                        .map(|s| s.artist.clone())
                });
                out.releases.extend(c.releases);
                out.problems.extend(c.problems);
                out.songs_via = out.songs_via.or((!c.songs.is_empty()).then_some("itunes"));
                out.songs.extend(
                    c.songs
                        .into_iter()
                        .filter(|s| {
                            matches!(s.artist_source, Some(crate::sources::ArtistSource::Itunes(source)) if ids.holds(identity::Source::Itunes, &source.to_string()))
                                || discography::credits(&s.artist, &info.name)
                        }),
                );
            }
            Err(e) => {
                out.coverage.push(Coverage {
                    source: "apple",
                    profile: Some(profile),
                    state: "unavailable".into(),
                    detail: Some(e.to_string()),
                });
                failed.push(e);
            }
        }
    }
    match from_musicbrainz {
        Ok(scan) => {
            out.releases.extend(
                scan.releases
                    .into_iter()
                    .map(|r| discography::musicbrainz(r, info.mbid.as_deref())),
            );
            out.mb_scanning = !scan.complete;
            let state = if info.mbid.is_none() {
                "unidentified"
            } else if scan.problem.is_some() {
                "resumable"
            } else if scan.complete {
                "exhausted"
            } else {
                "running"
            };
            out.coverage.push(Coverage {
                source: "musicbrainz-groups",
                profile: info.mbid.clone(),
                state: state.into(),
                detail: scan.problem.clone(),
            });
            if let Some(problem) = scan.problem {
                out.mb_problem = true;
                out.problems.push(problem);
            }
        }
        Err(e) => {
            out.coverage.push(Coverage {
                source: "musicbrainz-groups",
                profile: info.mbid.clone(),
                state: if svc.mb.switch.is_on() {
                    "unavailable"
                } else {
                    "disabled"
                }
                .into(),
                detail: Some(e.to_string()),
            });
            failed.push(e);
        }
    }
    match from_credits {
        Ok(scan) => {
            out.releases.extend(
                scan.releases
                    .into_iter()
                    .map(|a| discography::musicbrainz(a.release, info.mbid.as_deref())),
            );
            out.credits_scanning = !scan.complete;
            let state = if info.mbid.is_none() {
                "unidentified"
            } else if scan.problem.is_some() {
                "resumable"
            } else if scan.complete {
                "exhausted"
            } else {
                "running"
            };
            out.coverage.push(Coverage {
                source: "musicbrainz-credits",
                profile: info.mbid.clone(),
                state: state.into(),
                detail: scan.problem.clone(),
            });
            if let Some(problem) = scan.problem {
                out.credits_problem = true;
                out.problems.push(problem);
            }
        }
        Err(e) => {
            out.coverage.push(Coverage {
                source: "musicbrainz-credits",
                profile: info.mbid.clone(),
                state: if svc.mb.switch.is_on() {
                    "unavailable"
                } else {
                    "disabled"
                }
                .into(),
                detail: Some(e.to_string()),
            });
            failed.push(e);
        }
    }
    if out.songs.is_empty()
        && let Some(mbid) = &info.mbid
    {
        match listenbrainz_top(svc, mbid).await {
            Ok(songs) if !songs.is_empty() => {
                out.songs = songs.into_iter().map(song_hit).collect();
                out.songs_via = Some("listenbrainz");
            }
            Ok(_) => {}
            Err(e) => tracing::info!(error = %e, "no popular songs from ListenBrainz"),
        }
    }
    if out.releases.is_empty()
        && let Some(e) = failed.pop()
    {
        return Err(e);
    }
    out.problems.extend(failed.into_iter().map(|e| e.to_string()));
    for problem in &out.problems {
        tracing::info!(error = %problem, artist = %info.name, "a discography source failed; the page shows the others");
    }
    Ok(out)
}

/// The covers of the artist's own releases, newest first: what a Deezer "photo" is checked
/// against.
fn covers(releases: &[Entry]) -> Vec<String> {
    let mut own: Vec<&Entry> = releases.iter().filter(|e| e.own != Some(false)).collect();
    own.sort_by(|a, b| b.album.date.cmp(&a.album.date));
    let mut out: Vec<String> = Vec::new();
    for art in own.into_iter().filter_map(|e| e.album.art.clone()) {
        if !out.contains(&art) {
            out.push(art);
        }
    }
    out
}

/// Releases as albums, remembered with their covers and the catalog album behind each, so their
/// pages and pictures resolve.
pub(crate) async fn remember(svc: &Service, hits: Vec<AlbumHit>) -> Result<Vec<lull_core::model::Album>> {
    let albums = svc.store.albums(hits.iter().map(AlbumHit::release).collect()).await?;
    svc.store
        .remember_sources(
            albums
                .iter()
                .zip(&hits)
                .filter_map(|(a, h)| Some((a.id.clone(), h.source?)))
                .collect(),
        )
        .await?;
    svc.store
        .remember_pictures(
            albums.iter().cloned().zip(hits.into_iter().map(|h| h.art)).collect(),
            Vec::new(),
        )
        .await?;
    Ok(albums)
}

/// The artist's most played recordings on ListenBrainz (artist radio with no similar artists),
/// for an artist no catalog lists songs of.
async fn listenbrainz_top(svc: &Service, mbid: &str) -> Result<Vec<Song>> {
    let mut picks = svc.lb.artist_radio(mbid, Mode::Easy, 0, 30, (0, 100)).await?;
    picks.retain(|p| p.artist_mbid == mbid);
    picks.sort_by_key(|p| std::cmp::Reverse(p.listens));
    let mbids: Vec<String> = picks.into_iter().map(|p| p.recording_mbid).collect();
    let mut songs = svc.lb.songs(&mbids).await?;
    // The same song on several releases is one row.
    let mut seen = std::collections::HashSet::new();
    songs.retain(|s| seen.insert(lull_core::ids::normalize(&s.title)));
    songs.truncate(POPULAR);
    Ok(songs)
}

fn song_hit(s: Song) -> SongHit {
    SongHit {
        title: s.title,
        artist: s.artist,
        album: s.album,
        album_artist: s.album_artist,
        year: s.year,
        duration: s.duration_s,
        mbid: s.mbid,
        ..SongHit::default()
    }
}

/// A similar artist, with the id the recommender named it by.
#[derive(Clone)]
struct Similar {
    info: ArtistInfo,
    deezer: Option<u64>,
    by: &'static str,
}

impl Similar {
    /// Its id, for `identity::offer`: a recommender's own id for the artist it names.
    fn offered(&self) -> Option<(String, identity::IdRow)> {
        let row = match (&self.info.mbid, self.deezer) {
            (Some(mbid), _) => identity::IdRow::recommended(identity::Source::Musicbrainz, mbid, self.by),
            (None, Some(id)) => identity::IdRow::recommended(identity::Source::Deezer, id, self.by),
            (None, None) => return None,
        };
        Some((self.info.name.clone(), row))
    }
}

/// ListenBrainz's similar artists by the artist's MBID, else Deezer's related artists by its
/// Deezer id (answered where the catalog is closed too). With neither id, none: a name's
/// similar artists may be any namesake's.
async fn similar_artists(svc: &Service, ids: &identity::Ids) -> Result<Vec<Similar>> {
    let mut similar: Vec<Similar> = Vec::new();
    if let Some(mbid) = ids.mbid() {
        similar = svc
            .lb
            .similar_artists(mbid)
            .await?
            .into_iter()
            .map(|info| Similar {
                info,
                deezer: None,
                by: "ListenBrainz similar artists",
            })
            .collect();
    }
    if similar.is_empty()
        && let Some(id) = ids.deezer()
    {
        similar = svc
            .deezer
            .related(id)
            .await?
            .into_iter()
            .map(|a| Similar {
                info: ArtistInfo {
                    mbid: None,
                    name: a.name,
                },
                deezer: Some(a.id),
                by: "Deezer related artists",
            })
            .collect();
    }
    Ok(similar)
}

fn off(service: &'static str) -> Error {
    Error::unavailable(service, "it is switched off in Settings > Discovery")
}

/// The sections of one page build still running, and whether the page stopped waiting for any:
/// then `artist.updated` goes out once the last has ended.
#[derive(Clone)]
struct Late(Arc<LateInner>);

struct LateInner {
    svc: Arc<Service>,
    id: ArtistId,
    open: AtomicUsize,
    /// A section ended after the page answered with news for it: `artist.updated` is due.
    missed: AtomicBool,
    /// The sections the page named in `errors` as failed before: failing again is no news.
    failed: Mutex<HashSet<&'static str>>,
}

impl Late {
    fn new(svc: &Arc<Service>, id: ArtistId) -> Self {
        Late(Arc::new(LateInner {
            svc: svc.clone(),
            id,
            open: AtomicUsize::new(0),
            missed: AtomicBool::new(false),
            failed: Mutex::new(HashSet::new()),
        }))
    }

    /// A section the page answers without: still coming, or failed the last time it ended.
    fn late(&self, section: &'static str, pending: &mut Vec<&'static str>, errors: &mut Errors) {
        self.0.svc.unfinished.late(&self.0.id.0, section, pending, errors);
        if errors.contains_key(section) {
            self.0
                .failed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(section);
        }
    }

    /// `n` more sections will be delivered.
    fn open(&self, n: usize) {
        self.0.open.fetch_add(n, Ordering::SeqCst);
    }

    /// Runs the page's `sections` in a task of their own, for `LATE_LIMIT` at most; the answer
    /// is cached even when the page stops waiting.
    fn run<T: Send + 'static>(
        &self,
        sections: &'static [&'static str],
        section: impl std::future::Future<Output = Result<T>> + Send + 'static,
    ) -> oneshot::Receiver<Result<T>> {
        let (tx, rx) = oneshot::channel();
        self.open(1);
        let late = self.clone();
        self.0
            .svc
            .ctx
            .spawn(async move { late.deliver(tx, bounded(section).await, sections) });
        rx
    }

    /// Hands the page its `sections`, or records that they ended after it answered; the last
    /// of those announces `artist.updated`.
    fn deliver<T>(&self, tx: oneshot::Sender<Result<T>>, answer: Result<T>, sections: &[&'static str]) {
        self.0.svc.unfinished.ended(&self.0.id.0, sections, &answer);
        // The page names it failed already: failing again tells it nothing new.
        let failed = self.0.failed.lock().unwrap_or_else(PoisonError::into_inner);
        let news = answer.is_ok() || !sections.iter().all(|s| failed.contains(s));
        drop(failed);
        if tx.send(answer).is_err() && news {
            self.0.missed.store(true, Ordering::SeqCst);
        }
        if self.0.open.fetch_sub(1, Ordering::SeqCst) == 1 && self.0.missed.load(Ordering::SeqCst) {
            tracing::info!(artist = %self.0.id, "late artist sections are in");
            self.0.svc.ctx.bus.publish(
                "artist.updated",
                ArtistUpdated {
                    artist_id: self.0.id.clone(),
                },
            );
        }
    }
}

/// Why a section isn't on the page.
enum Missing {
    /// Still being fetched: `artist.updated` follows.
    Late,
    Failed(Error),
}

/// A section's answer by `until`.
async fn wait<T>(until: Instant, rx: oneshot::Receiver<Result<T>>) -> std::result::Result<T, Missing> {
    match tokio::time::timeout_at(until, rx).await {
        Ok(Ok(answer)) => answer.map_err(Missing::Failed),
        Ok(Err(_)) => Err(Missing::Failed(Error::unavailable("discovery", "is restarting"))),
        Err(_) => Err(Missing::Late),
    }
}

#[cfg(test)]
mod tests {
    use super::discography::{self, Group};
    use super::popular;
    use crate::sources::itunes::artist_catalog;

    #[test]
    fn bijis_page_holds_everything_search_finds() {
        // Live, 2026-11-02: the page showed two singles; search found these.
        let albums = serde_json::from_str(include_str!("fixtures/itunes-artist-albums-biji.json"));
        let songs = serde_json::from_str(include_str!("fixtures/itunes-artist-songs-biji.json"));
        let (Ok(albums), Ok(songs)) = (albums, songs) else {
            unreachable!("the fixtures are JSON");
        };
        let catalog = artist_catalog(albums, songs, 1_689_784_894);
        let Ok(catalog) = catalog else {
            unreachable!("Apple's answer parses")
        };
        let grouped = discography::merge("BIJI", catalog.releases);
        let titles: Vec<&str> = grouped.iter().map(|(_, a)| a.title.as_str()).collect();
        for searched in [
            "BIJI, Pt. 1",
            "BIJI, Pt. 2",
            "Boya (from Cyberpunk: Edgerunners 2)",
            "Zo",
            "ESMERE",
            "Left Right",
            "AHA",
            "Be Shan",
            "LEGENDS",
        ] {
            assert!(titles.contains(&searched), "{searched} is on the page");
        }
        let appears: Vec<&str> = grouped
            .iter()
            .filter(|(g, _)| *g == Group::AppearsOn)
            .map(|(_, a)| a.title.as_str())
            .collect();
        assert!(appears.contains(&"Cyberpunk: Edgerunners 2 (Original Series Soundtrack)"));
        assert!(appears.contains(&"In Transit"), "Conducta's EP BIJI is on");
        assert!(!titles.iter().any(|t| t.contains("DJ Mix")), "DJ sets aren't releases");
        let first = grouped.first().map(|(g, a)| (*g, a.title.as_str()));
        assert_eq!(
            first,
            Some((Group::Singles, "Boya (from Cyberpunk: Edgerunners 2)")),
            "newest first"
        );

        let rows = popular::rank("BIJI", &[], &catalog.songs, 10);
        let popular: Vec<&str> = rows.iter().map(|(s, _)| s.title.as_str()).collect();
        for song in ["Zigidi", "Zo", "ESMERE"] {
            assert!(popular.contains(&song), "{song} is popular");
        }
        assert_eq!(
            rows.first().map(|(s, _)| s.album.as_str()),
            Some("Boya (from Cyberpunk: Edgerunners 2)"),
            "Boya leads, on BIJI's own single"
        );
    }
}
