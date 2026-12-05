//! `GET /api/search?q=`: the catalog search (ADR-0008, docs/context/discovery.md#search).
//!
//! - **Sources** run side by side: the fast catalog (`catalog`: Deezer, or iTunes plus Deezer's
//!   artists where Deezer is closed) and the saved library, then MusicBrainz (one recording
//!   search). Their rows are merged and ranked by `merge`. Last.fm's search is not one: it
//!   answered covers without a release and scrobbles' credit strings, nothing the others missed.
//! - **Fast first:** the answer goes out once every fast source is in, or at 1.5 s (iTunes and
//!   Deezer take 0.6-1 s from the homelab), so its top result and order come from all of them;
//!   but never before the catalog's songs, which the order can't do without. What arrives later
//!   is announced as `search.more`, with only rows not shown yet.
//! - **One run per query for 10 minutes:** the same words again answer at once, joining a run
//!   that is still going, with the run's list as shown so far (`Board`): everyone searching the
//!   same words sees the same rows in the same order. A run with a failed source isn't reused.
//! - **A submitted query** (`submitted=1`: Enter, or the rest that starts Soulseek) also asks
//!   MusicBrainz for release groups by title, so Bandcamp-only EPs and albums are found.
//! - **`search.catalog`** names the best tracks once every source is in, for Soulseek.

pub mod catalog;
#[cfg(test)]
mod eval;
mod matching;
pub mod merge;
pub mod personal;
#[cfg(test)]
mod personal_set;
mod playlists;
mod previews;
pub mod query;
#[cfg(test)]
mod query_set;
pub mod resolve;
#[cfg(test)]
mod tests;
pub mod youtube_music;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use axum::Json;
use axum::extract::{Query as Params, State};
use lull_core::ids::{AlbumId, ArtistId, TrackId};
use lull_core::model::{Artist, Track};
use lull_core::{Error, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;

use crate::Service;
use crate::art::{self, Pictured};
use crate::sources::ArtistSource;
use crate::store::{self, entities};
use catalog::Choice;
use merge::{ArtistHit, Found, Kind, Lead, Merged, Score, SongHit, Source, Touched};
use personal::score::Affinity;
use personal::snapshot::Snapshot;
use query::{Fit, Query};

/// The longest the first answer waits for the fast sources.
const FIRST_ANSWER: Duration = Duration::from_millis(1500);
const FAST: [Source; 5] = [
    Source::Deezer,
    Source::Itunes,
    Source::Library,
    Source::DeezerPlaylists,
    Source::YoutubeMusic,
];
const KEEP: Duration = Duration::from_secs(600);
/// The longest any one source is waited for.
const SOURCE_LIMIT: Duration = Duration::from_secs(8);
const TRACKS: usize = 50;
const ALBUMS: usize = 20;
const ARTISTS: usize = 20;
const SAVED: usize = 25;
/// Shorter words ask only Deezer and the library: MusicBrainz's one call a second is shared
/// with every lull crate.
const SLOW_SOURCES_FROM: usize = 3;
/// How many of a query's best tracks `search.catalog` names.
const CATALOG_TRACKS: usize = 50;

#[derive(Default)]
pub struct Searches {
    runs: StdMutex<HashMap<String, Arc<Run>>>,
}

struct Run {
    query: String,
    /// The source that answers songs (Deezer, or iTunes where Deezer is closed).
    songs: Source,
    started: Instant,
    state: Mutex<RunState>,
    arrived: Notify,
    failed: AtomicBool,
    /// The release-group search has been started (`submitted`).
    albums_asked: AtomicBool,
    /// YouTube's uploads have been asked for (`arrive`: nothing else holds the words).
    uploads_asked: AtomicBool,
}

#[derive(Default)]
struct RunState {
    merged: Merged,
    pending: BTreeSet<Source>,
    errors: BTreeMap<Source, String>,
    /// What answers and `search.more` have shown; `None` until the first answer.
    board: Option<Board>,
    /// Slow sources' answers that came before the first answer (kept from an earlier search):
    /// they go after its rows (`first_board`).
    held: Vec<Found>,
    /// YouTube Music's answer, waiting for the catalog's songs: it only adds what they lack.
    gap: Option<Found>,
}

impl RunState {
    /// Merges `source`'s answer (`songs`: the source of the catalog's songs) and returns what it
    /// changed. A slow source's waits for the first answer (`held`). YouTube Music's waits while
    /// the catalog's songs are pending (`gap`) and adds only what they lack once they are in or
    /// failed, whatever answers in between: taken on any other arrival, it was lost, and with it
    /// every song only YouTube Music has and every play count.
    fn take(&mut self, songs: Source, source: Source, found: std::result::Result<Found, String>) -> Touched {
        self.pending.remove(&source);
        let touched = match found {
            Ok(mut found) => {
                if let Some(problem) = found.problem.take() {
                    self.errors.insert(source, problem);
                }
                if source == Source::YoutubeMusic && self.pending.contains(&songs) {
                    self.gap = Some(found);
                    Touched::default()
                } else if self.board.is_none() && !FAST.contains(&source) {
                    self.held.push(found);
                    Touched::default()
                } else {
                    self.merged.absorb(found)
                }
            }
            Err(e) => {
                self.errors.insert(source, e);
                Touched::default()
            }
        };
        match self.gap.take_if(|_| source == songs) {
            Some(gap) => touched.and(merge::fill_gaps(&mut self.merged, gap)),
            None => touched,
        }
    }
}

/// A playlist row of an answer (`playlists.rs`): not an entity, as it isn't in lull's catalog.
#[derive(Debug, Clone, Serialize)]
pub struct PlaylistRow {
    /// Its link key (`youtube:playlist:<id>`), what the preview and bookmarks take.
    id: String,
    site: String,
    title: String,
    owner: String,
    /// Same-origin, through `/api/catalog/art` (`art::playlist_picture`).
    cover: Option<String>,
    tracks: Option<u32>,
    fans: Option<u64>,
}

#[derive(Deserialize)]
pub struct SearchParams {
    q: String,
    /// `1` when the listener submitted the words (not just typed them).
    submitted: Option<String>,
}

#[derive(Serialize)]
pub struct Answer {
    query: String,
    top: Option<Top>,
    artists: Vec<ArtistId>,
    albums: Vec<AlbumId>,
    tracks: Vec<TrackId>,
    playlists: Vec<PlaylistRow>,
    pending: Vec<Source>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    errors: BTreeMap<Source, String>,
    entities: Pictured,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Top {
    kind: &'static str,
    id: String,
}

impl Top {
    fn of(kind: &'static str, id: String) -> Self {
        Top { kind, id }
    }
}

#[derive(Serialize)]
struct More<'a> {
    query: &'a str,
    artists: Vec<ArtistId>,
    albums: Vec<AlbumId>,
    tracks: Vec<TrackId>,
    playlists: Vec<PlaylistRow>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    errors: &'a BTreeMap<Source, String>,
    entities: Pictured,
    done: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Catalog<'a> {
    query: &'a str,
    track_ids: Vec<TrackId>,
}

pub async fn search(State(svc): State<Arc<Service>>, Params(p): Params<SearchParams>) -> Result<Json<Answer>> {
    let query = key(&p.q);
    if query.is_empty() {
        return Err(Error::BadRequest("Type something to search for.".into()));
    }
    let run = svc.searches.run(&svc, query);
    if p.submitted.as_deref().is_some_and(|s| s == "1" || s == "true") {
        run.ask_albums(&svc).await;
    }
    run.first_answer().await;
    let mut st = run.state.lock().await;
    let view = view(&svc, &run.query, &mut st, None).await?;
    st.merged.freeze();
    if st.pending.is_empty() {
        publish_catalog(&svc, &run.query, &st.merged);
    }
    tracing::info!(
        query = %run.query,
        ms = run.started.elapsed().as_millis() as u64,
        pending = ?st.pending,
        "search answered"
    );
    Ok(Json(Answer {
        query: run.query.clone(),
        top: view.top,
        artists: view.artists,
        albums: view.albums,
        tracks: view.tracks,
        playlists: view.playlists,
        pending: st.pending.iter().copied().collect(),
        errors: st.errors.clone(),
        entities: view.entities,
    }))
}

/// The words as runs are kept by: lowercase, single spaces.
fn key(q: &str) -> String {
    q.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

impl Searches {
    /// The run for `query`: a recent one, or a new one with its sources started.
    fn run(&self, svc: &Arc<Service>, query: String) -> Arc<Run> {
        let mut runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        runs.retain(|_, r| r.started.elapsed() < KEEP && !r.failed.load(Ordering::Relaxed));
        if let Some(run) = runs.get(&query) {
            return run.clone();
        }
        let sources = sources(svc, &query);
        let run = Arc::new(Run {
            query: query.clone(),
            songs: match svc.catalog.choice() {
                Choice::Deezer => Source::Deezer,
                Choice::Itunes => Source::Itunes,
            },
            started: Instant::now(),
            state: Mutex::new(RunState {
                pending: sources.iter().copied().collect(),
                merged: Merged::new(crate::namesakes::on(svc)),
                ..RunState::default()
            }),
            arrived: Notify::new(),
            failed: AtomicBool::new(false),
            albums_asked: AtomicBool::new(false),
            uploads_asked: AtomicBool::new(false),
        });
        runs.insert(query, run.clone());
        drop(runs);
        for source in sources {
            start(svc, &run, source);
        }
        run
    }
}

/// Runs one source for the run. One that hasn't answered within `SOURCE_LIMIT` counts as failed,
/// so every run ends with `done: true`.
fn start(svc: &Arc<Service>, run: &Arc<Run>, source: Source) {
    let (svc, run) = (svc.clone(), run.clone());
    svc.ctx.clone().spawn(async move {
        let found = tokio::time::timeout(SOURCE_LIMIT, fetch(&svc, source, &run.query))
            .await
            .unwrap_or_else(|_| {
                Err(Error::unavailable(
                    source.service(),
                    format!("didn't answer within {} s", SOURCE_LIMIT.as_secs()),
                ))
            });
        arrive(&svc, &run, source, found).await;
    });
}

/// The sources in use: the fast catalog and the library; for 3+ characters also MusicBrainz
/// unless switched off, and Deezer's and YouTube's playlists.
fn sources(svc: &Service, query: &str) -> Vec<Source> {
    let mut sources = vec![Source::Deezer, Source::Library];
    if svc.catalog.choice() == Choice::Itunes {
        sources.push(Source::Itunes);
    }
    let slow = query.chars().count() >= SLOW_SOURCES_FROM;
    if slow && svc.mb.switch.is_on() {
        sources.push(Source::MusicBrainz);
    }
    if slow {
        sources.extend([Source::DeezerPlaylists, Source::YoutubePlaylists, Source::YoutubeMusic]);
    }
    sources
}

impl Run {
    /// Adds MusicBrainz's release groups by title to the run, once.
    async fn ask_albums(self: &Arc<Self>, svc: &Arc<Service>) {
        let worth_it = self.query.chars().count() >= SLOW_SOURCES_FROM && svc.mb.switch.is_on();
        if !worth_it || self.albums_asked.swap(true, Ordering::Relaxed) {
            return;
        }
        self.state.lock().await.pending.insert(Source::MusicBrainzAlbums);
        start(svc, self, Source::MusicBrainzAlbums);
    }

    /// Returns once every fast source is in, or at 1.5 s, and once the catalog's songs are in
    /// whenever they come (a source answers or fails within `SOURCE_LIMIT`). Not sooner: an
    /// answer with only Deezer's artists in fixes the order and the top result before the songs
    /// and albums arrive ("blinding lights" led with a small artist of that name; "abbey road",
    /// with iTunes late, with an artist called Abbey Road).
    async fn first_answer(&self) {
        let until = self.started + FIRST_ANSWER;
        loop {
            // Made before the check, so an arrival in between still wakes it.
            let arrived = self.arrived.notified();
            let (fast, songs) = {
                let st = self.state.lock().await;
                (
                    st.pending.iter().any(|s| FAST.contains(s)),
                    st.pending.contains(&self.songs),
                )
            };
            if songs {
                arrived.await;
            } else if !fast || tokio::time::timeout_at(until, arrived).await.is_err() {
                return;
            }
        }
    }
}

async fn fetch(svc: &Service, source: Source, q: &str) -> Result<Found> {
    match source {
        Source::Deezer => {
            let found = match svc.catalog.choice() {
                Choice::Deezer => svc.deezer.search(q).await,
                Choice::Itunes => svc.deezer.artists(q).await,
            };
            catalog::report(
                svc,
                match &found {
                    Ok(f) => f.problem.as_ref().map(|p| format!("Deezer {p}")),
                    Err(e) => Some(format!("Search goes on without Deezer: {e}")),
                },
            );
            found
        }
        Source::Itunes => {
            let found = svc.itunes.search(q).await;
            if let Err(e) = &found {
                catalog::report(svc, Some(format!("Search goes on without iTunes: {e}")));
            }
            found
        }
        Source::Library => match svc.personal.snapshot() {
            // The listener's index answers from memory, with no call to the library or the database.
            Some(snapshot) => Ok(snapshot.found(&Query::new(q))),
            None => Ok(Found {
                songs: svc.store.search_saved(q, SAVED).await?.into_iter().map(saved).collect(),
                ..Found::default()
            }),
        },
        Source::MusicBrainz => Ok(recordings_kept(q, svc.mb.search(q).await?)),
        Source::MusicBrainzAlbums => Ok(release_groups_kept(q, svc.mb.search_releases(q).await?)),
        Source::DeezerPlaylists => Ok(Found {
            playlists: svc.deezer.playlists(q).await?,
            ..Found::default()
        }),
        // A gap-filler fails soft: it answers nothing, and says so, but the run stands.
        Source::YoutubeUploads => youtube_uploads(svc, q).await,
        Source::YoutubeMusic => Ok(svc.youtube_music.search(q).await.unwrap_or_else(|e| Found {
            problem: Some(e.to_string()),
            ..Found::default()
        })),
        Source::YoutubePlaylists => Ok(Found {
            playlists: youtube_playlists(svc, q).await?,
            ..Found::default()
        }),
    }
}

/// MusicBrainz's recording search is broad: rows whose words don't match are someone else's. An
/// album holding most of them stays (a soundtrack named without the "season" typed).
fn recordings_kept(q: &str, mut found: Found) -> Found {
    let query = Query::new(q);
    found.songs.retain(|s| query.song(s) >= Fit::Words);
    found.albums.retain(|a| query.album(a) >= Fit::Most);
    found.artists.retain(|a| query.artist(a) >= Fit::Words);
    found
}

/// MusicBrainz's release groups that hold most of the words.
fn release_groups_kept(q: &str, mut found: Found) -> Found {
    let query = Query::new(q);
    found.albums.retain(|a| query.album(a) >= Fit::Most);
    found
}

/// YouTube's playlists for `q`, kept a day: a yt-dlp run takes seconds, so a query asked again
/// gets them in its first answer.
async fn youtube_playlists(svc: &Service, q: &str) -> Result<Vec<merge::PlaylistHit>> {
    svc.cache
        .get(format!("yt:playlists:{q}"), crate::sources::cache::DAY, || async {
            let found = svc.youtube.search_playlists(q, playlists::LISTED).await?;
            Ok(found
                .into_iter()
                .enumerate()
                .map(|(i, p)| merge::PlaylistHit {
                    site: "youtube".into(),
                    id: p.id,
                    title: p.title,
                    owner: p.owner,
                    cover: p.thumbnails.into_iter().next(),
                    tracks: None,
                    fans: None,
                    rank: i as u32,
                })
                .collect())
        })
        .await
}

/// The songs YouTube's uploads hold for `q` (`Youtube::search_songs`: read and judged as playback
/// reads and judges them), as a gap-filler's rows holding the words: they add only what the rest
/// lack, after the rows of the same fit. Kept a day; a yt-dlp search takes seconds.
async fn youtube_uploads(svc: &Service, q: &str) -> Result<Found> {
    let songs: Vec<lull_core::youtube::FoundSong> = svc
        .cache
        .get(format!("yt:songs:{q}"), crate::sources::cache::DAY, || async {
            svc.youtube.search_songs(q).await
        })
        .await?;
    Ok(uploads_found(q, songs))
}

/// YouTube's songs as a gap-filler's rows: those holding every word typed.
fn uploads_found(q: &str, songs: Vec<lull_core::youtube::FoundSong>) -> Found {
    let query = Query::new(q);
    let songs: Vec<SongHit> = songs
        .into_iter()
        .map(|s| SongHit {
            title: s.title,
            artist: s.artist,
            duration: s.duration,
            youtube_video: Some(s.video),
            ..SongHit::default()
        })
        .filter(|s| query.song(s) >= Fit::Words)
        .collect();
    Found {
        fillers: Some(Box::new(Found {
            songs,
            ..Found::default()
        })),
        ..Found::default()
    }
}

fn saved(t: Track) -> SongHit {
    SongHit {
        title: t.title.clone(),
        artist: t.artist.clone(),
        album: t.album.clone(),
        year: t.year,
        duration: t.duration,
        saved: Some(t),
        ..SongHit::default()
    }
}

/// Merges a source's answer; after the first answer, announces what it added.
async fn arrive(svc: &Arc<Service>, run: &Arc<Run>, source: Source, found: Result<Found>) {
    let mut st = run.state.lock().await;
    if let Err(e) = &found {
        tracing::info!(query = %run.query, ?source, error = %e, "a search source failed");
        run.failed.store(true, Ordering::Relaxed);
    }
    let touched = st.take(run.songs, source, found.map_err(|e| e.to_string()));
    // The catalog and YouTube Music have answered and nothing holds the words typed: YouTube's
    // own uploads are the last gap-filler ("clairo mount airy georgia": only fans uploaded it).
    let asked = |s: &Source| !st.pending.contains(s);
    if asked(&run.songs)
        && asked(&Source::YoutubeMusic)
        && run.query.chars().count() >= SLOW_SOURCES_FROM
        && !st.merged.answers(&Query::new(&run.query))
        && !run.uploads_asked.swap(true, Ordering::Relaxed)
    {
        st.pending.insert(Source::YoutubeUploads);
        start(svc, run, Source::YoutubeUploads);
    }
    if st.board.is_some() {
        match view(svc, &run.query, &mut st, Some(&touched)).await {
            Ok(v) => svc.ctx.bus.publish(
                "search.more",
                More {
                    query: &run.query,
                    artists: v.artists,
                    albums: v.albums,
                    tracks: v.tracks,
                    playlists: v.playlists,
                    errors: &st.errors,
                    entities: v.entities,
                    done: st.pending.is_empty(),
                },
            ),
            Err(e) => tracing::warn!(query = %run.query, error = %e, "search additions not announced"),
        }
        st.merged.freeze();
        if st.pending.is_empty() {
            publish_catalog(svc, &run.query, &st.merged);
        }
    }
    drop(st);
    run.arrived.notify_waiters();
}

/// `search.catalog`: the query's best tracks, for Soulseek's pre-warming.
fn publish_catalog(svc: &Service, query: &str, merged: &Merged) {
    let personal = svc.personal.snapshot();
    let fits = song_scores(&Query::new(query), merged, personal.as_deref());
    let track_ids = order(&fits, personal.as_deref(), |i| merged.songs[i].saved.is_some())
        .into_iter()
        .take(CATALOG_TRACKS)
        .map(|i| merged.songs[i].id())
        .collect();
    svc.ctx.bus.publish("search.catalog", Catalog { query, track_ids });
}

/// What one answer or announcement holds.
struct View {
    top: Option<Top>,
    artists: Vec<ArtistId>,
    albums: Vec<AlbumId>,
    tracks: Vec<TrackId>,
    playlists: Vec<PlaylistRow>,
    entities: Pictured,
}

/// The rows of an answer or an announcement (`touched`), with their entities. The run's first
/// answer fixes its top result and order (`Board`); an announcement lists only rows not on the
/// board, which go after it, and its entities also carry shown rows that gained facts. Every
/// later answer is the board as it stands.
async fn view(svc: &Service, query: &str, st: &mut RunState, touched: Option<&Touched>) -> Result<View> {
    let RunState {
        merged: m, board, held, ..
    } = st;
    let rows = match (board.as_ref(), touched) {
        (Some(shown), None) => shown.clone(),
        _ => {
            // With the switch on, the snapshot holds the listener's own: no database call per search.
            let personal = svc.personal.snapshot();
            let (liked, mut followed) = match personal {
                Some(_) => Default::default(),
                None => svc.store.own().await?,
            };
            if m.namesakes {
                crate::namesakes::place_rows(svc, m).await?;
                if personal.is_none() {
                    followed = crate::namesakes::followed(svc, followed).await?;
                }
            }
            let q = Query::new(query);
            let own = Own {
                liked: &liked,
                followed: &followed,
                personal: personal.as_deref(),
            };
            match board {
                Some(shown) => shown.add(rank_own(&q, m, &own)),
                None => board.insert(first_board(&q, m, std::mem::take(held), &own)).clone(),
            }
        }
    };
    let (mut d_songs, mut d_albums, mut d_artists) = (rows.songs.clone(), rows.albums.clone(), rows.artists.clone());
    d_albums.extend(rows.top_album.filter(|i| !rows.albums.contains(i)));
    if let (Some(t), Some(shown)) = (touched, board.as_ref()) {
        let improved = |touched: &[usize], listed: &[usize], on_board: &[usize]| -> Vec<usize> {
            touched
                .iter()
                .copied()
                .filter(|i| on_board.contains(i) && !listed.contains(i))
                .collect()
        };
        d_songs.extend(improved(&t.songs, &rows.songs, &shown.songs));
        d_albums.extend(improved(&t.albums, &rows.albums, &shown.albums));
        d_artists.extend(improved(&t.artists, &rows.artists, &shown.artists));
    }

    let entities = describe(svc, m, &d_songs, &d_albums, &d_artists).await?;
    let mut playlists = Vec::with_capacity(rows.playlists.len());
    for &i in &rows.playlists {
        let p = &m.playlists[i];
        let cover = match &p.cover {
            Some(source) => Some(art::playlist_picture(svc, &p.link(), source).await?),
            None => None,
        };
        playlists.push(PlaylistRow {
            id: p.link(),
            site: p.site.clone(),
            title: p.title.clone(),
            owner: p.owner.clone(),
            cover,
            tracks: p.tracks,
            fans: p.fans,
        });
    }
    Ok(View {
        top: rows.top,
        playlists,
        tracks: rows.songs.iter().map(|&i| m.songs[i].id()).collect(),
        albums: rows.albums.iter().map(|&i| m.albums[i].id()).collect(),
        artists: rows.artists.iter().map(|&i| m.artists[i].id()).collect(),
        entities,
    })
}

/// A run's first answer: the fast sources' rows ranked, then what slow sources had sent by then
/// after them, as if it had come as `search.more`. A slow source's answer is kept (MusicBrainz
/// for a day), so the same words searched again have it at once; ranked in with the rest, it
/// gave a repeat search another top result and order than the first ("nevermind": Nirvana's
/// album first only on the second search).
fn first_board(q: &Query, m: &mut Merged, held: Vec<Found>, own: &Own) -> Board {
    let mut board = Board::first(rank_own(q, m, own));
    if !held.is_empty() {
        m.freeze();
        for found in held {
            m.absorb(found);
        }
        board.add(rank_own(q, m, own));
    }
    board
}

/// Every row so far, best first (positions in `Merged`), and the top result.
#[derive(Debug, Default)]
struct Ranked {
    top: Option<Top>,
    /// The album the top result is.
    top_album: Option<usize>,
    songs: Vec<usize>,
    albums: Vec<usize>,
    artists: Vec<usize>,
    playlists: Vec<usize>,
}

/// The listener's own, which lifts their rows: their snapshot lifts each row by how much it is
/// theirs (`merge::rank_blended`), or, until it is built, liked songs and followed artists break
/// ties (`merge::rank`).
struct Own<'a> {
    liked: &'a HashSet<TrackId>,
    followed: &'a HashSet<ArtistId>,
    personal: Option<&'a Snapshot>,
}

/// Ranks the merged rows for the query; `liked` and `followed` are the listener's own, which
/// break ties (`merge`). Artists borrowing another's name are left out.
#[cfg(test)]
fn rank_rows(q: &Query, m: &Merged, liked: &HashSet<TrackId>, followed: &HashSet<ArtistId>) -> Ranked {
    rank_own(
        q,
        m,
        &Own {
            liked,
            followed,
            personal: None,
        },
    )
}

/// `rank_rows` with the listener's snapshot, as the hub ranks once it is built: what the eval reads.
#[cfg(test)]
fn rank_personal(q: &Query, m: &Merged, snapshot: &Snapshot) -> Ranked {
    let none = HashSet::new();
    let none_followed = HashSet::new();
    rank_own(
        q,
        m,
        &Own {
            liked: &none,
            followed: &none_followed,
            personal: Some(snapshot),
        },
    )
}

fn rank_own(q: &Query, m: &Merged, own: &Own) -> Ranked {
    let scored = sections(q, m, own.personal);
    let Sections {
        songs: song_scores,
        albums: album_scores,
        artists: artist_scores,
        borrowed,
    } = &scored;
    let fits = &song_scores.lifted;
    let songs = order(fits, own.personal, |i| {
        let s = &m.songs[i];
        s.saved.is_some() || own.liked.contains(&s.id()) || own.followed.contains(&s.artist_id())
    });
    let albums = order(&album_scores.lifted, own.personal, |i| {
        own.followed.contains(&m.albums[i].artist_id())
    });
    let mut artists = order(&artist_scores.lifted, own.personal, |i| {
        own.followed.contains(&m.artists[i].id())
    });
    artists.retain(|&i| !borrowed[i]);

    // A query that names a film, show or game: its soundtrack, album or playlist, leads.
    let ranked_albums: Vec<(usize, &merge::AlbumHit)> = albums.iter().map(|&i| (i, &m.albums[i])).collect();
    // A film named after a song (Bohemian Rhapsody), whose soundtrack is that song's artist's, is
    // the song.
    let named_after_song = |album: &merge::AlbumHit| {
        songs.first().is_some_and(|&i| {
            fits[i].fit == Fit::Exact
                && !fits[i].version
                && lull_core::ids::loose_artist(&m.songs[i].artist) == lull_core::ids::loose_artist(&album.artist)
        })
    };
    // Words naming a song's artist and title name the song, whatever playlists say ("lose
    // yourself eminem", though 8 Mile's playlists say soundtrack).
    let names_song = songs
        .first()
        .is_some_and(|&i| fits[i].fit == Fit::Exact && !fits[i].version && q.names_artist_and_title(&m.songs[i]));
    let work = playlists::work_top(q, &ranked_albums, &m.playlists)
        .filter(|w| !names_song && !matches!(w, playlists::WorkTop::Album(i) if named_after_song(&m.albums[*i])));
    let (top, top_album) = match work {
        Some(playlists::WorkTop::Album(i)) => (Some(Top::of("album", m.albums[i].id().0)), Some(i)),
        Some(playlists::WorkTop::Playlist(i)) => (Some(Top::of("playlist", m.playlists[i].link())), None),
        None => {
            // The listener's lift orders rows inside a section; which kind of row leads is the
            // catalogs' call (with the short-search rule's mark), or their own songs and albums
            // would always beat the artist's name.
            // A gap-filler's song its plays rank among the catalog's (`merge::counted_fillers`)
            // orders the songs but doesn't choose the kind: its count isn't on the scale the
            // catalogs' artists and albums are ("bill conti" is the artist, not his Rocky theme).
            let counted = |i: usize| m.filler_song(i) && !song_scores.marked[i].filler;
            let personal = own.personal.is_some();
            let kind = merge::top(
                kind_leader(personal, &artist_scores.marked, &artists, &artist_scores.lifted, |i| {
                    !borrowed[i]
                }),
                kind_leader(personal, &album_scores.marked, &albums, &album_scores.lifted, |_| true),
                kind_leader(personal, &song_scores.marked, &songs, fits, |i| !counted(i)),
            );
            let top = kind.map(|kind| match kind {
                Kind::Artist => Top::of("artist", m.artists[artists[0]].id().0),
                Kind::Album => Top::of("album", m.albums[albums[0]].id().0),
                Kind::Track => Top::of("track", m.songs[songs[0]].id().0),
            });
            (top, None)
        }
    };
    Ranked {
        top,
        top_album,
        songs,
        albums,
        artists,
        playlists: playlists::rank(q, &m.playlists),
    }
}

/// The songs' scores as the ranking sees them: as `rank_own` has them, with the listener's lift
/// and the short-search rule's mark when there is a snapshot.
fn song_scores(q: &Query, m: &Merged, personal: Option<&Snapshot>) -> Vec<Score> {
    sections(q, m, personal).songs.lifted
}

/// The scores of each section's rows, and of the artists the board leaves out.
struct Sections {
    songs: Scored,
    albums: Scored,
    artists: Scored,
    /// Artists whose name holds another's and have a sliver of its audience (`merge::borrowed`).
    borrowed: Vec<bool>,
}

/// One section's scores: `marked`, as the catalogs give them plus the short-search rule's mark,
/// which is what the top result's kind is chosen from, and `lifted`, with the listener's lift
/// too, which orders the section.
struct Scored {
    marked: Vec<Score>,
    lifted: Vec<Score>,
}

/// Every section's scores. With a snapshot, rows are marked by the short-search rule (`own_first`
/// is decided from the catalogs' scores alone) and lifted by how much each is the listener's.
fn sections(q: &Query, m: &Merged, personal: Option<&Snapshot>) -> Sections {
    let songs = catalog_song_scores(q, m);
    let albums: Vec<Score> = m
        .albums
        .iter()
        .enumerate()
        .map(|(i, a)| Score {
            filler: m.filler_album(i),
            ..Score::album(q, a)
        })
        .collect();
    let mut artists: Vec<Score> = m.artists.iter().map(|a| Score::artist(q, a)).collect();
    merge::overshadow(&m.artists, &mut artists);
    let borrowed = merge::borrowed(&m.artists);
    let lead = personal.and_then(|_| own_first_lead(q, m, &artists, &albums, &songs, &borrowed));
    let bar = |kind: Kind| lead.and_then(|l| l.bar(kind));
    Sections {
        songs: Scored::new(
            &songs,
            &m.songs,
            personal.map(|p| |s: &SongHit| p.song(s)),
            bar(Kind::Track),
        ),
        albums: Scored::new(
            &albums,
            &m.albums,
            personal.map(|p| |a: &merge::AlbumHit| p.album(a)),
            bar(Kind::Album),
        ),
        artists: Scored::new(
            &artists,
            &m.artists,
            personal.map(|p| |a: &ArtistHit| p.artist(a)),
            bar(Kind::Artist),
        ),
        borrowed,
    }
}

/// Which of the listener's own lead this search (`merge::Lead`), when it is short
/// (`Query::is_short`): theirs that the letters start, or, when the catalogs clearly name one row
/// (`merge::names_row`) and the letters are its name, not a start of it (`Query::names_song`), an
/// artist or a song everyone means, theirs that are that name too. An album is never named: no
/// catalog counts an album's audience.
fn own_first_lead(
    q: &Query,
    m: &Merged,
    artists: &[Score],
    albums: &[Score],
    songs: &[Score],
    borrowed: &[bool],
) -> Option<Lead> {
    if !q.is_short() {
        return None;
    }
    let artist = catalog_leader(artists, |i| !borrowed[i]);
    let album = catalog_leader(albums, |_| true);
    let song = catalog_leader(songs, |_| true);
    let top = merge::top(
        artist.map(|i| artists[i]),
        album.map(|i| albums[i]),
        song.map(|i| songs[i]),
    );
    let named = top.filter(|&kind| match kind {
        Kind::Artist => artist
            .is_some_and(|n| q.names_artist(&m.artists[n]) && merge::names_row(artists, n, |i| m.artists[i].audience)),
        Kind::Track => {
            song.is_some_and(|n| q.names_song(&m.songs[n]) && merge::names_row(songs, n, |i| m.songs[i].plays))
        }
        Kind::Album => false,
    });
    Some(named.map_or(Lead::Started, Lead::Named))
}

impl Scored {
    /// The rows' scores from the catalogs (`catalog`), with the snapshot's answer for each row
    /// (`affinity`) when there is one: marked by the short-search rule with the search's `bar`,
    /// then lifted.
    fn new<T>(catalog: &[Score], rows: &[T], affinity: Option<impl Fn(&T) -> Affinity>, bar: Option<Fit>) -> Scored {
        let Some(affinity) = affinity else {
            return Scored {
                marked: catalog.to_vec(),
                lifted: catalog.to_vec(),
            };
        };
        let (marked, lifted) = catalog
            .iter()
            .zip(rows)
            .map(|(s, row)| {
                let a = affinity(row);
                let marked = s.leading(a, bar);
                (marked, marked.with_affinity(a))
            })
            .unzip();
        Scored { marked, lifted }
    }
}

/// The songs' scores as the catalogs give them, before anything of the listener's.
fn catalog_song_scores(q: &Query, m: &Merged) -> Vec<Score> {
    let mut scores: Vec<Score> = m
        .songs
        .iter()
        .enumerate()
        .map(|(i, s)| Score {
            filler: m.filler_song(i),
            ..Score::song(q, s)
        })
        .collect();
    merge::known(m, &mut scores);
    merge::counted_fillers(m, &mut scores);
    scores
}

/// The score of a section's best row (of those `allowed`) for choosing the top result's kind: the
/// first as ranked, or, with a snapshot, the first by the catalogs' scores alone (`catalog`, with the short-search
/// rule's mark).
fn kind_leader(
    personal: bool,
    catalog: &[Score],
    ranked: &[usize],
    lifted: &[Score],
    allowed: impl Fn(usize) -> bool,
) -> Option<Score> {
    if personal {
        catalog_leader(catalog, allowed).map(|i| catalog[i])
    } else {
        ranked.iter().find(|&&i| allowed(i)).map(|&i| lifted[i])
    }
}

/// The position of the first row allowed by the catalogs' scores alone.
fn catalog_leader(catalog: &[Score], allowed: impl Fn(usize) -> bool) -> Option<usize> {
    merge::rank_blended(catalog).into_iter().find(|&i| allowed(i))
}

/// Positions of the rows best first: by the snapshot's blend, or, without one, the old order in
/// which `own` (the listener's own) breaks ties.
fn order(scores: &[Score], personal: Option<&Snapshot>, own: impl Fn(usize) -> bool) -> Vec<usize> {
    match personal {
        Some(_) => merge::rank_blended(scores),
        None => merge::rank(scores, own),
    }
}

/// The rows a run has shown (positions in `Merged`) in the order shown: the first answer's best,
/// then each announcement's after them. A later answer is the board as it stands, so two people
/// searching the same words see one list, and a source arriving late moves nothing.
#[derive(Debug, Clone, Default, PartialEq)]
struct Board {
    top: Option<Top>,
    top_album: Option<usize>,
    songs: Vec<usize>,
    albums: Vec<usize>,
    artists: Vec<usize>,
    playlists: Vec<usize>,
}

impl Board {
    /// The first answer: the best rows of each kind, and the top result.
    fn first(r: Ranked) -> Board {
        Board {
            top: r.top,
            top_album: r.top_album,
            songs: r.songs.into_iter().take(TRACKS).collect(),
            albums: r.albums.into_iter().take(ALBUMS).collect(),
            artists: r.artists.into_iter().take(ARTISTS).collect(),
            playlists: r.playlists.into_iter().take(playlists::LISTED).collect(),
        }
    }

    /// An announcement: the best rows not on the board yet, put after it. Its top result stays.
    fn add(&mut self, r: Ranked) -> Board {
        fn new(order: Vec<usize>, shown: &mut Vec<usize>, limit: usize) -> Vec<usize> {
            let added: Vec<usize> = order.into_iter().filter(|i| !shown.contains(i)).take(limit).collect();
            shown.extend(&added);
            added
        }
        Board {
            top: None,
            top_album: None,
            songs: new(r.songs, &mut self.songs, TRACKS),
            albums: new(r.albums, &mut self.albums, ALBUMS),
            artists: new(r.artists, &mut self.artists, ARTISTS),
            playlists: new(r.playlists, &mut self.playlists, playlists::LISTED),
        }
    }
}

/// Entities for rows: tracks recorded in the catalog with saved state, albums (the rows' and
/// the tracks') and artists remembered with their pictures, so their ids resolve later.
/// Each row's own catalog id for the artist it shows, keyed by the artist lull stored for the row
/// (`Store::artist_sources`): artist rows first, then songs'. A row whose catalog gives none adds
/// nothing; no name is compared.
fn artist_ids(
    artist_rows: &[Artist],
    artist_hits: &[ArtistHit],
    song_rows: &[Track],
    song_hits: &[&SongHit],
) -> Vec<(ArtistId, ArtistSource)> {
    artist_rows
        .iter()
        .zip(artist_hits)
        .flat_map(|(row, hit)| hit.sources.iter().map(|&s| (row.id.clone(), s)))
        .chain(
            song_rows
                .iter()
                .zip(song_hits)
                .filter_map(|(t, hit)| Some((t.artist_id.clone(), hit.artist_source?))),
        )
        .collect()
}

async fn describe(svc: &Service, m: &Merged, songs: &[usize], albums: &[usize], artists: &[usize]) -> Result<Pictured> {
    let mut tracks: Vec<Track> = songs.iter().filter_map(|&i| m.songs[i].saved.clone()).collect();
    let found: Vec<usize> = songs.iter().copied().filter(|&i| m.songs[i].saved.is_none()).collect();
    let ids: Vec<_> = found.iter().map(|&i| m.songs[i].id()).collect();
    let existed = svc
        .ctx
        .db
        .call(move |conn| {
            ids.into_iter()
                .map(|id| Ok((id.clone(), lull_core::catalog::track(conn, &id)?.is_some())))
                .collect::<Result<std::collections::HashMap<_, _>>>()
        })
        .await?;
    let found_tracks = svc
        .store
        .tracks(found.iter().map(|&i| m.songs[i].song()).collect())
        .await?;

    let exact_items: Vec<_> = found_tracks
        .iter()
        .zip(&found)
        .filter_map(|(track, &i)| {
            let hit = &m.songs[i];
            (track.artist == hit.artist
                && track.title == hit.title
                && track.album == hit.album
                && track.duration == hit.duration)
                .then(|| {
                    hit.youtube_video
                        .as_ref()
                        .filter(|video| {
                            video.len() == 11
                                && video
                                    .bytes()
                                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
                        })
                        .map(|video| {
                            (
                                track.clone(),
                                video.clone(),
                                existed.get(&track.id).copied().unwrap_or(true),
                            )
                        })
                })
                .flatten()
        })
        .collect();
    svc.ctx
        .db
        .call(move |conn| {
            for (track, video, existed) in exact_items {
                if !existed || lull_core::catalog::provider_items(conn, &track, "youtube")?.contains(&video) {
                    lull_core::catalog::remember_provider_item(conn, &track, "youtube", &video)?;
                }
            }
            Ok(())
        })
        .await?;

    let album_hits: Vec<_> = albums
        .iter()
        .map(|&i| m.albums[i].clone())
        .chain(songs.iter().filter_map(|&i| m.songs[i].album_hit()))
        .collect();
    let mut album_rows = svc
        .store
        .albums(album_hits.iter().map(merge::AlbumHit::release).collect())
        .await?;
    svc.store
        .remember_sources(
            album_rows
                .iter()
                .zip(&album_hits)
                .filter_map(|(row, hit)| Some((row.id.clone(), hit.source?)))
                .collect(),
        )
        .await?;
    let artist_hits: Vec<_> = artists.iter().map(|&i| m.artists[i].clone()).collect();
    // A placed row is stored under its own id (ADR-0035), so its page opens that artist.
    let artist_rows = svc
        .store
        .artists(
            artist_hits
                .iter()
                .map(|a| lull_core::model::Artist {
                    id: a.id(),
                    ..store::artist(a.info())
                })
                .collect(),
        )
        .await?;
    let song_hits: Vec<&SongHit> = found.iter().map(|&i| &m.songs[i]).collect();
    // What is shown carries the artist each song and album is placed on; what is stored keeps the
    // name's id (ADR-0035's overlay).
    let mut found_tracks = found_tracks;
    if m.namesakes {
        for (t, hit) in found_tracks.iter_mut().zip(&song_hits) {
            t.artist_id = hit.artist_id();
        }
        for t in tracks.iter_mut() {
            if let Some(hit) = songs
                .iter()
                .map(|&i| &m.songs[i])
                .find(|h| h.saved.as_ref().is_some_and(|s| s.id == t.id))
            {
                t.artist_id = hit.artist_id();
            }
        }
        for (row, hit) in album_rows.iter_mut().zip(&album_hits) {
            row.artist_id = hit.artist_id();
        }
    }
    let artist_ids = artist_ids(&artist_rows, &artist_hits, &found_tracks, &song_hits);
    svc.store.artist_sources(artist_ids).await?;
    tracks.extend(found_tracks);
    svc.store
        .remember_pictures(
            album_rows
                .iter()
                .cloned()
                .zip(album_hits.into_iter().map(|a| a.art))
                .collect(),
            artist_rows
                .iter()
                .cloned()
                .zip(artist_hits.into_iter().map(|a| a.image))
                .collect(),
        )
        .await?;
    let mut pictured = art::pictured(svc, entities(tracks, album_rows, artist_rows)).await?;
    if m.namesakes {
        crate::namesakes::describe_namesakes(svc, &mut pictured).await?;
    }
    Ok(pictured)
}
