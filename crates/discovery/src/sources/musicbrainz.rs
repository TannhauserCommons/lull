//! MusicBrainz (https://musicbrainz.org/doc/MusicBrainz_API): finding artists and release
//! groups by name, discographies, tracklists, tags, and recent releases by tag. The limit is
//! one request per second per IP on average; going over gets every request a 503.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use lull_core::http::{self, Http};
use lull_core::ids::{loose_title, normalize, normalize_artist};
use lull_core::{Error, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::cache::{Cache, DAY, HOUR};
use super::{ArtistInfo, Breaker, CALL_TIMEOUT, Release, Song, Switch, top_tags, year};
use crate::search::merge::{AlbumHit, ArtistHit, Found, SongHit, popularity};

const SERVICE: &str = "MusicBrainz";
/// Releases at which a release group (Nirvana's Nevermind has 100) or a recording (Radiohead's
/// "Creep", 130) scores 1 on `popularity`'s scale. MusicBrainz's search can't sort by fame, but
/// how often a work was released is a count, not a guess like a catalog's order.
const FULL_RELEASES: f64 = 100.0;
/// Release groups asked for per submitted query: dozens share a title ("Nevermind": 145), and
/// the search's own order doesn't put the famous one first, so the counts must rank them.
const RELEASE_GROUPS: &str = "100";
const WS: &str = "https://musicbrainz.org/ws/2";
/// Search scores below this are a different artist or release.
const MIN_SCORE: u8 = 90;

pub struct MusicBrainz {
    pub switch: Arc<Switch>,
    http: Http,
    cache: Cache,
    breaker: Breaker,
    discography_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

#[derive(Deserialize)]
struct Tag {
    name: String,
    #[serde(default)]
    count: i64,
}

#[derive(Deserialize)]
struct Credit {
    name: String,
    #[serde(default)]
    joinphrase: String,
    artist: CreditArtist,
}

#[derive(Deserialize)]
struct CreditArtist {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct RawGroup {
    id: String,
    title: String,
    primary_type: Option<String>,
    #[serde(default)]
    secondary_types: Vec<String>,
    first_release_date: Option<String>,
    #[serde(default)]
    artist_credit: Vec<Credit>,
    #[serde(default)]
    tags: Vec<Tag>,
    #[serde(default)]
    genres: Vec<Tag>,
    score: Option<u8>,
}

impl RawGroup {
    fn into_release(self, fallback_artist: Option<&ArtistInfo>) -> Release {
        let (artist, artist_mbid) = match credited(&self.artist_credit) {
            Some(c) => c,
            None => fallback_artist
                .map(|a| (a.name.clone(), a.mbid.clone()))
                .unwrap_or_default(),
        };
        Release {
            mbid: Some(self.id),
            title: self.title,
            artist,
            artist_mbid,
            kind: self.primary_type,
            date: self.first_release_date.filter(|d| !d.is_empty()),
            tags: tags(self.tags, self.genres),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiscographyCheckpoint {
    published: Vec<Release>,
    current: Vec<Release>,
    offset: usize,
    scanning: bool,
    completed_at: i64,
}

impl Default for DiscographyCheckpoint {
    fn default() -> Self {
        Self {
            published: Vec::new(),
            current: Vec::new(),
            offset: 0,
            scanning: true,
            completed_at: 0,
        }
    }
}

#[derive(Deserialize)]
struct GroupPage {
    #[serde(rename = "release-groups")]
    groups: Vec<RawGroup>,
    #[serde(rename = "release-group-count")]
    count: usize,
    #[serde(rename = "release-group-offset")]
    offset: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Appearance {
    pub release: Release,
    pub release_mbid: String,
}

#[derive(Serialize, Deserialize)]
struct AppearanceCheckpoint {
    published: Vec<Appearance>,
    current: Vec<Appearance>,
    offset: usize,
    scanning: bool,
    completed_at: i64,
}

impl Default for AppearanceCheckpoint {
    fn default() -> Self {
        Self {
            published: Vec::new(),
            current: Vec::new(),
            offset: 0,
            scanning: true,
            completed_at: 0,
        }
    }
}

pub struct AppearanceScan {
    pub releases: Vec<Appearance>,
    pub complete: bool,
    pub problem: Option<String>,
}

#[derive(Deserialize)]
struct AppearancePage {
    #[serde(rename = "release-count")]
    count: usize,
    #[serde(rename = "release-offset")]
    offset: usize,
    releases: Vec<CreditRelease>,
}

#[derive(Deserialize)]
struct CreditRelease {
    id: String,
    #[serde(rename = "release-group")]
    group: RawGroup,
    #[serde(default, rename = "artist-credit")]
    credit: Vec<Credit>,
}

impl AppearanceCheckpoint {
    fn report(&self, problem: Option<String>) -> AppearanceScan {
        let mut releases = self.published.clone();
        for appearance in &self.current {
            if !releases.iter().any(|old| old.release_mbid == appearance.release_mbid) {
                releases.push(appearance.clone());
            }
        }
        AppearanceScan {
            releases,
            complete: !self.scanning,
            problem,
        }
    }

    fn accept(&mut self, page: AppearancePage) -> Result<()> {
        if page.offset != self.offset || page.offset > page.count {
            return Err(Error::upstream(SERVICE, "track-credit page has an unexpected offset"));
        }
        let next = self.offset.saturating_add(page.releases.len());
        if next > page.count || (next == self.offset && next < page.count) {
            return Err(Error::upstream(
                SERVICE,
                "track-credit page cannot advance to its count",
            ));
        }
        let mut entries = Vec::new();
        for row in page.releases {
            if row.id.is_empty() || row.group.id.is_empty() {
                return Err(Error::upstream(SERVICE, "track credit has no release identity"));
            }
            let fallback = credited(&row.credit).map(|(name, mbid)| ArtistInfo { name, mbid });
            let release = row.group.into_release(fallback.as_ref());
            if release.artist.is_empty() {
                return Err(Error::upstream(SERVICE, "track credit has no release artist"));
            }
            entries.push(Appearance {
                release,
                release_mbid: row.id,
            });
        }
        self.current.extend(entries);
        self.offset = next;
        if next == page.count {
            self.published = std::mem::take(&mut self.current);
            self.scanning = false;
            self.completed_at = lull_core::now();
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct DiscographyScan {
    pub releases: Vec<Release>,
    pub complete: bool,
    pub problem: Option<String>,
}

impl DiscographyCheckpoint {
    fn accept(&mut self, page: GroupPage, artist: &ArtistInfo) -> Result<()> {
        if page.offset != self.offset {
            return Err(Error::upstream(SERVICE, "discography page has an unexpected offset"));
        }
        let raw_count = page.groups.len();
        let next = self
            .offset
            .checked_add(raw_count)
            .ok_or_else(|| Error::upstream(SERVICE, "discography offset overflow"))?;
        if raw_count == 0 && next < page.count {
            return Err(Error::upstream(SERVICE, "discography page did not advance"));
        }
        self.current.extend(
            page.groups
                .into_iter()
                .filter(|g| !is_talk(g.primary_type.as_deref(), &g.secondary_types))
                .map(|mut g| {
                    g.primary_type = release_kind(g.primary_type.as_deref(), &g.secondary_types);
                    g.into_release(Some(artist))
                }),
        );
        self.offset = next;
        if next >= page.count {
            self.published = std::mem::take(&mut self.current);
            self.scanning = false;
            self.completed_at = lull_core::now();
        }
        Ok(())
    }

    fn report(&self, problem: Option<String>) -> DiscographyScan {
        let mut releases = self.published.clone();
        for release in &self.current {
            if !releases.iter().any(|old| old.mbid == release.mbid) {
                releases.push(release.clone());
            }
        }
        releases.sort_by(|a, b| b.date.cmp(&a.date));
        DiscographyScan {
            releases,
            complete: !self.scanning,
            problem,
        }
    }
}

/// What `artist_links` knows of an artist.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Links {
    pub tags: Vec<String>,
    /// Apple's `artistId` of every page linked, lowest first: MusicBrainz may link duplicates of
    /// one artist there, and the lowest is the oldest page, the established one.
    pub itunes: Vec<u64>,
    /// Deezer's artist id of every page linked, lowest first.
    pub deezer: Vec<u64>,
}

/// The number after `/artist/` in a link to one of `hosts` ("https://music.apple.com/gb/artist/1689784894",
/// "https://www.deezer.com/artist/329421301"; old iTunes links end in "id657515").
fn linked_id(url: &str, hosts: &[&str]) -> Option<u64> {
    if !hosts.iter().any(|h| url.contains(h)) {
        return None;
    }
    let rest = url.split("/artist/").nth(1)?;
    let last = rest
        .split(['?', '#'])
        .next()?
        .trim_end_matches('/')
        .rsplit('/')
        .next()?;
    last.trim_start_matches("id").parse().ok()
}

/// The ids of every artist page among `urls` on one of `hosts`, lowest first, each once.
fn linked_ids(urls: &[String], hosts: &[&str]) -> Vec<u64> {
    let mut ids: Vec<u64> = urls.iter().filter_map(|u| linked_id(u, hosts)).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// "A & B" and the first artist's MBID, from an artist credit.
fn credited(credit: &[Credit]) -> Option<(String, Option<String>)> {
    let first = credit.first()?;
    let name = credit.iter().map(|c| format!("{}{}", c.name, c.joinphrase)).collect();
    Some((name, Some(first.artist.id.clone())))
}

fn tags(tags: Vec<Tag>, genres: Vec<Tag>) -> Vec<String> {
    top_tags(genres.into_iter().chain(tags).map(|t| (t.name, t.count)).collect(), 8)
}

/// A Lucene phrase, quotes and backslashes escaped.
fn phrase(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

impl MusicBrainz {
    pub fn new(http: Http, cache: Cache) -> Self {
        MusicBrainz {
            switch: Switch::new(SERVICE),
            http,
            cache,
            breaker: Breaker::new(SERVICE),
            discography_locks: Mutex::new(HashMap::new()),
        }
    }

    /// The artist's tags and genres, most used first, and its pages elsewhere: the iTunes and
    /// Deezer artists MusicBrainz links it to, which tell apart artists of the same name. One
    /// call.
    pub async fn artist_links(&self, mbid: &str) -> Result<Links> {
        self.switch.check()?;
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            tags: Vec<Tag>,
            #[serde(default)]
            genres: Vec<Tag>,
            #[serde(default)]
            relations: Vec<Relation>,
        }
        #[derive(Deserialize)]
        struct Relation {
            url: Option<Url>,
        }
        #[derive(Deserialize)]
        struct Url {
            resource: String,
        }
        self.cache
            .get(format!("mb:artist-links:{mbid}"), 30 * DAY, || async {
                let raw: Raw = self
                    .get(&format!("artist/{mbid}"), &[("inc", "tags genres url-rels")])
                    .await?;
                let urls: Vec<String> = raw
                    .relations
                    .into_iter()
                    .filter_map(|r| Some(r.url?.resource))
                    .collect();
                Ok(Links {
                    tags: tags(raw.tags, raw.genres),
                    itunes: linked_ids(&urls, &["music.apple.com/", "itunes.apple.com/"]),
                    deezer: linked_ids(&urls, &["deezer.com/"]),
                })
            })
            .await
    }

    /// The artists MusicBrainz links from each of these page URLs (an artist's Apple Music or
    /// Deezer page): exact, unlike a name. One call for all of them; a URL MusicBrainz doesn't
    /// know is absent. Kept a month.
    pub async fn url_artists(&self, resources: Vec<String>) -> Result<HashMap<String, Vec<ArtistInfo>>> {
        self.switch.check()?;
        if resources.is_empty() {
            return Ok(HashMap::new());
        }
        let mut sorted = resources;
        sorted.sort();
        sorted.dedup();
        self.cache
            .get(format!("mb:url-artists:{}", sorted.join(" ")), 30 * DAY, || async {
                let query: Vec<(&str, &str)> = sorted
                    .iter()
                    .map(|r| ("resource", r.as_str()))
                    .chain([("inc", "artist-rels")])
                    .collect();
                match self.get::<serde_json::Value>("url", &query).await {
                    Ok(body) => url_artists(body),
                    // Asked for one URL it doesn't know, MusicBrainz answers 404.
                    Err(Error::NotFound(_)) => Ok(HashMap::new()),
                    Err(e) => Err(e),
                }
            })
            .await
    }

    /// The artist credit of each recording with this ISRC, each artist with its MBID. Kept a
    /// month.
    pub async fn isrc_credits(&self, isrc: &str) -> Result<Vec<Vec<ArtistInfo>>> {
        self.switch.check()?;
        #[derive(Deserialize)]
        struct Found {
            #[serde(default)]
            recordings: Vec<Recording>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "kebab-case")]
        struct Recording {
            #[serde(default)]
            artist_credit: Vec<Credit>,
        }
        self.cache
            .get(format!("mb:isrc-credits:{isrc}"), 30 * DAY, || async {
                match self
                    .get::<Found>(&format!("isrc/{isrc}"), &[("inc", "artist-credits")])
                    .await
                {
                    Ok(found) => Ok(found
                        .recordings
                        .into_iter()
                        .map(|r| {
                            r.artist_credit
                                .into_iter()
                                .map(|c| ArtistInfo {
                                    mbid: Some(c.artist.id),
                                    name: c.name,
                                })
                                .collect()
                        })
                        .collect()),
                    Err(Error::NotFound(_)) => Ok(Vec::new()),
                    Err(e) => Err(e),
                }
            })
            .await
    }

    /// Browse release groups by verified artist id, retaining each advancing page before the
    /// next request. An interrupted refresh keeps the last completed scan alongside new rows.
    pub async fn discography(&self, artist: &ArtistInfo) -> Result<DiscographyScan> {
        self.switch.check()?;
        let Some(mbid) = &artist.mbid else {
            return Ok(DiscographyScan {
                releases: Vec::new(),
                complete: true,
                problem: None,
            });
        };
        let lock = {
            let mut locks = self.discography_locks.lock().unwrap_or_else(PoisonError::into_inner);
            locks.entry(mbid.clone()).or_default().clone()
        };
        let _guard = lock.lock().await;
        let key = format!("mb:discography-v2:{mbid}");
        let mut scan: DiscographyCheckpoint = self.cache.stale(key.clone()).await?.unwrap_or_default();
        if !scan.scanning && lull_core::now() - scan.completed_at >= 7 * DAY {
            scan.scanning = true;
            scan.offset = 0;
            scan.current.clear();
        }
        if scan.scanning {
            let offset = scan.offset.to_string();
            let page: Result<GroupPage> = self
                .get(
                    "release-group",
                    &[
                        ("artist", mbid),
                        ("type", "album|ep|single"),
                        ("inc", "artist-credits"),
                        ("limit", "100"),
                        ("offset", &offset),
                    ],
                )
                .await;
            let outcome = page.and_then(|page| scan.accept(page, artist));
            match outcome {
                Ok(()) => self.cache.put(key.clone(), &scan).await?,
                Err(error) => return Ok(scan.report(Some(error.to_string()))),
            }
        }
        Ok(scan.report(None))
    }

    /// Browse official releases with a track credit for this artist, by the provider's raw offset.
    pub async fn appearances(&self, artist: &ArtistInfo) -> Result<AppearanceScan> {
        self.switch.check()?;
        let Some(mbid) = &artist.mbid else {
            return Ok(AppearanceScan {
                releases: Vec::new(),
                complete: true,
                problem: None,
            });
        };
        let lock = {
            let mut locks = self.discography_locks.lock().unwrap_or_else(PoisonError::into_inner);
            locks.entry(format!("appearances:{mbid}")).or_default().clone()
        };
        let _guard = lock.lock().await;
        let key = format!("mb:appearances-v1:{mbid}");
        let mut scan: AppearanceCheckpoint = self.cache.stale(key.clone()).await?.unwrap_or_default();
        if !scan.scanning && lull_core::now() - scan.completed_at >= 7 * DAY {
            scan.scanning = true;
            scan.offset = 0;
            scan.current.clear();
        }
        if scan.scanning {
            let offset = scan.offset.to_string();
            let page: Result<AppearancePage> = self
                .get(
                    "release",
                    &[
                        ("track_artist", mbid),
                        ("status", "official"),
                        ("inc", "release-groups artist-credits"),
                        ("limit", "100"),
                        ("offset", &offset),
                    ],
                )
                .await;
            let outcome = page.and_then(|page| scan.accept(page));
            match outcome {
                Ok(()) => self.cache.put(key, &scan).await?,
                Err(error) => return Ok(scan.report(Some(error.to_string()))),
            }
        }
        Ok(scan.report(None))
    }

    /// The release group `title` by `artist`, when MusicBrainz is sure enough. Version tags
    /// don't count ("OK Computer (Remastered)" is "OK Computer"). Not finding it is kept a day,
    /// not a month: a new release reaches MusicBrainz after the catalogs.
    pub async fn find_release(&self, artist: &str, title: &str) -> Result<Option<Release>> {
        self.switch.check()?;
        #[derive(Deserialize)]
        struct Found {
            #[serde(rename = "release-groups")]
            groups: Vec<RawGroup>,
        }
        let key = format!("mb:find-release:{}:{}", normalize_artist(artist), normalize(title));
        let ttl = |found: &Option<Release>| if found.is_some() { 30 * DAY } else { DAY };
        self.cache
            .get_with(key, ttl, || async {
                let query = format!("releasegroup:{} AND artist:{}", phrase(title), phrase(artist));
                let found: Found = self.get("release-group", &[("query", &query), ("limit", "5")]).await?;
                let sure: Vec<RawGroup> = found
                    .groups
                    .into_iter()
                    .filter(|g| g.score.unwrap_or(0) >= MIN_SCORE)
                    .collect();
                let exact = sure.iter().position(|g| normalize(&g.title) == normalize(title));
                let at = exact.or_else(|| sure.iter().position(|g| loose_title(&g.title) == loose_title(title)));
                Ok(at.and_then(|i| sure.into_iter().nth(i)).map(|g| g.into_release(None)))
            })
            .await
    }

    /// One release group, with its tags.
    pub async fn release(&self, mbid: &str) -> Result<Release> {
        self.switch.check()?;
        self.cache
            .get(format!("mb:release:{mbid}"), 30 * DAY, || async {
                let raw: RawGroup = self
                    .get(
                        &format!("release-group/{mbid}"),
                        &[("inc", "artist-credits tags genres")],
                    )
                    .await?;
                Ok(raw.into_release(None))
            })
            .await
    }

    /// The tracks of a release group's earliest official release.
    pub async fn tracklist(&self, group: &Release) -> Result<Vec<Song>> {
        self.switch.check()?;
        #[derive(Deserialize)]
        struct Found {
            releases: Vec<RawRelease>,
        }
        #[derive(Deserialize)]
        struct RawRelease {
            date: Option<String>,
            #[serde(default)]
            media: Vec<Medium>,
        }
        #[derive(Deserialize)]
        struct Medium {
            position: Option<u32>,
            #[serde(default)]
            tracks: Vec<RawTrack>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "kebab-case")]
        struct RawTrack {
            position: Option<u32>,
            title: String,
            length: Option<u64>,
            recording: Recording,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "kebab-case")]
        struct Recording {
            id: String,
            #[serde(default)]
            artist_credit: Vec<Credit>,
        }
        let Some(mbid) = &group.mbid else { return Ok(Vec::new()) };
        self.cache
            .get(format!("mb:tracklist:{mbid}"), 30 * DAY, || async {
                let found: Found = self
                    .get(
                        "release",
                        &[
                            ("release-group", mbid),
                            ("status", "official"),
                            ("inc", "recordings artist-credits media"),
                            ("limit", "25"),
                        ],
                    )
                    .await?;
                // Undated releases sort last.
                let first = found
                    .releases
                    .into_iter()
                    .filter(|r| !r.media.is_empty())
                    .min_by_key(|r| {
                        r.date
                            .clone()
                            .filter(|d| !d.is_empty())
                            .unwrap_or_else(|| "9999".into())
                    });
                let Some(release) = first else { return Ok(Vec::new()) };
                let discs = release.media.len();
                Ok(release
                    .media
                    .into_iter()
                    .flat_map(|m| {
                        let disc = m.position.filter(|_| discs > 1);
                        m.tracks.into_iter().map(move |t| (disc, t))
                    })
                    .map(|(disc, t)| {
                        let (artist, artist_mbid) = credited(&t.recording.artist_credit)
                            .unwrap_or_else(|| (group.artist.clone(), group.artist_mbid.clone()));
                        Song {
                            mbid: Some(t.recording.id),
                            title: t.title,
                            artist,
                            artist_mbid,
                            album: group.title.clone(),
                            album_artist: Some(group.artist.clone()),
                            album_mbid: group.mbid.clone(),
                            year: group.date.as_deref().and_then(year),
                            no: t.position,
                            disc,
                            duration_s: t.length.map(|ms| (ms / 1000) as u32),
                            tags: group.tags.clone(),
                            artist_source: None,
                            isrc: None,
                        }
                    })
                    .collect())
            })
            .await
    }

    /// Release groups tagged `tag` first released on or after `since` (YYYY-MM-DD).
    pub async fn tagged_releases(&self, tag: &str, since: &str) -> Result<Vec<Release>> {
        self.switch.check()?;
        #[derive(Deserialize)]
        struct Found {
            #[serde(rename = "release-groups")]
            groups: Vec<RawGroup>,
        }
        self.cache
            .get(format!("mb:tagged:{tag}:{since}"), 12 * HOUR, || async {
                let query = format!("tag:{} AND firstreleasedate:[{since} TO *]", phrase(tag));
                let found: Found = self.get("release-group", &[("query", &query), ("limit", "50")]).await?;
                let mut releases: Vec<Release> = found.groups.into_iter().map(|g| g.into_release(None)).collect();
                releases.sort_by(|a, b| b.date.cmp(&a.date));
                Ok(releases)
            })
            .await
    }

    /// Catalog search (ADR-0008): one recording search per query, for its songs and the release
    /// groups and artists they name. Recordings where artist and title together hold the words
    /// score highest; a title or an artist that is the whole query also counts.
    pub async fn search(&self, q: &str) -> Result<Found> {
        self.switch.check()?;
        // Letters and digits only, so nothing in it is Lucene syntax.
        let words = normalize(q);
        if words.is_empty() {
            return Ok(Found::default());
        }
        self.cache
            .get(format!("mb:search:{words}"), DAY, || async {
                let query = format!(
                    "(recording:({words}) AND artist:({words})) OR recording:\"{words}\" OR artist:\"{words}\""
                );
                recordings(self.get("recording", &[("query", &query), ("limit", "25")]).await?)
            })
            .await
    }

    /// Catalog search for a submitted query: release groups by title, so albums the fast
    /// catalog lacks (Apple has no Nevermind) and EPs only MusicBrainz knows (Bandcamp releases)
    /// are found by name. Paced after the recording search.
    pub async fn search_releases(&self, q: &str) -> Result<Found> {
        self.switch.check()?;
        let words = normalize(q);
        if words.is_empty() {
            return Ok(Found::default());
        }
        self.cache
            .get(format!("mb:search-releases:{words}"), DAY, || async {
                let query = format!("releasegroup:\"{words}\" OR releasegroup:({words})");
                release_groups(
                    self.get("release-group", &[("query", &query), ("limit", RELEASE_GROUPS)])
                        .await?,
                )
            })
            .await
    }

    /// Every artist MusicBrainz calls exactly `name`, by its name or an alias (ADR-0035's name
    /// page). Its search score only ranks them (seven artists named exactly Nirvana scored 60 to
    /// 100), so the name decides who is listed, and nothing else is read from the score. Kept a month.
    pub async fn named_artists(&self, name: &str) -> Result<Vec<Namesake>> {
        self.switch.check()?;
        let key = normalize_artist(name);
        let words = normalize(name);
        if words.is_empty() {
            return Ok(Vec::new());
        }
        self.cache
            .get(format!("mb:named:{key}"), 30 * DAY, || async {
                let query = format!("artist:\"{words}\" OR alias:\"{words}\"");
                let body: serde_json::Value = self.get("artist", &[("query", &query), ("limit", "100")]).await?;
                Ok(namesakes(body, &key))
            })
            .await
    }

    /// `named_artists` only as already kept: None when MusicBrainz hasn't been asked lately.
    pub async fn named_artists_known(&self, name: &str) -> Result<Option<Vec<Namesake>>> {
        self.cache
            .fresh(format!("mb:named:{}", normalize_artist(name)), 30 * DAY)
            .await
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        let call = self.breaker.call()?;
        self.http.pace(http::MUSICBRAINZ, http::MUSICBRAINZ_PACE).await;
        let answer = self
            .http
            .json(SERVICE, |c| {
                c.get(format!("{WS}/{path}"))
                    .query(query)
                    .query(&[("fmt", "json")])
                    .timeout(CALL_TIMEOUT)
            })
            .await;
        call.end(answer).map_err(|e| match e {
            Error::NotFound(_) => Error::NotFound("MusicBrainz doesn't know it".into()),
            e => e,
        })
    }
}

/// A `url` lookup's answer (one URL object for one resource, `urls` for several) as each URL's
/// linked artists.
fn url_artists(body: serde_json::Value) -> Result<HashMap<String, Vec<ArtistInfo>>> {
    #[derive(Deserialize)]
    struct Url {
        resource: String,
        #[serde(default)]
        relations: Vec<Relation>,
    }
    #[derive(Deserialize)]
    struct Relation {
        artist: Option<RelatedArtist>,
    }
    #[derive(Deserialize)]
    struct RelatedArtist {
        id: String,
        name: String,
    }
    let urls: std::result::Result<Vec<Url>, _> = match body.get("urls") {
        Some(list) => serde_json::from_value(list.clone()),
        None => serde_json::from_value(body).map(|u| vec![u]),
    };
    let urls = urls.map_err(|e| Error::upstream(SERVICE, format!("unexpected url answer: {e}")))?;
    Ok(urls
        .into_iter()
        .map(|u| {
            let artists = u
                .relations
                .into_iter()
                .filter_map(|r| r.artist)
                .map(|a| ArtistInfo {
                    mbid: Some(a.id),
                    name: a.name,
                })
                .collect();
            (u.resource, artists)
        })
        .collect())
}

/// Release groups that aren't music to play: broadcasts, interviews, spoken word ("Interview
/// CD", radio sessions). Search leaves them out.
fn is_talk(primary: Option<&str>, secondary: &[String]) -> bool {
    matches!(primary, Some("Broadcast" | "Other"))
        || secondary.iter().any(|t| {
            matches!(
                t.as_str(),
                "Interview" | "Spokenword" | "Audiobook" | "Audio drama" | "Field recording"
            )
        })
}

/// "album", "EP", "single", "compilation" from a release group's types.
fn release_kind(primary: Option<&str>, secondary: &[String]) -> Option<String> {
    if secondary.iter().any(|t| t == "Compilation") {
        return Some("compilation".into());
    }
    primary.map(|t| match t {
        "EP" => "EP".to_owned(),
        other => other.to_lowercase(),
    })
}

/// A release-group search's answer as album rows, with Cover Art Archive covers.
pub fn release_groups(body: serde_json::Value) -> Result<Found> {
    #[derive(Deserialize)]
    struct Found_ {
        #[serde(rename = "release-groups")]
        groups: Vec<Group>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "kebab-case")]
    struct Group {
        id: String,
        title: String,
        primary_type: Option<String>,
        #[serde(default)]
        secondary_types: Vec<String>,
        first_release_date: Option<String>,
        #[serde(default)]
        artist_credit: Vec<Credit>,
        /// How many releases the group has.
        count: Option<u64>,
    }
    let found: Found_ =
        serde_json::from_value(body).map_err(|e| Error::upstream(SERVICE, format!("unexpected search answer: {e}")))?;
    Ok(Found {
        albums: found
            .groups
            .into_iter()
            .filter(|g| !is_talk(g.primary_type.as_deref(), &g.secondary_types))
            .filter_map(|g| {
                let (artist, _) = credited(&g.artist_credit)?;
                Some(AlbumHit {
                    placed: None,
                    kind: release_kind(g.primary_type.as_deref(), &g.secondary_types),
                    date: g.first_release_date.filter(|d| !d.is_empty()),
                    art: Some(crate::art::cover_archive(&g.id)),
                    mbid: Some(g.id),
                    title: g.title,
                    artist,
                    popularity: g.count.map_or(0.0, |n| popularity(n, FULL_RELEASES)),
                    source: None,
                })
            })
            .collect(),
        ..Found::default()
    })
}

/// A recording search's answer as catalog rows. Each song is placed on its first official album
/// (else EP or single, else any release); covers come from the Cover Art Archive. Bootlegs,
/// broadcasts and interviews don't count, and a recording only on those is left out. Each
/// credited artist is an artist row of its own ("A feat. B" is A and B).
pub fn recordings(body: serde_json::Value) -> Result<Found> {
    #[derive(Deserialize)]
    struct Found_ {
        recordings: Vec<Recording>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "kebab-case")]
    struct Recording {
        id: String,
        title: String,
        length: Option<u64>,
        #[serde(default)]
        artist_credit: Vec<Credit>,
        #[serde(default)]
        isrcs: Vec<String>,
        #[serde(default)]
        releases: Vec<RawRelease>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "kebab-case")]
    struct RawRelease {
        title: String,
        status: Option<String>,
        date: Option<String>,
        #[serde(default)]
        artist_credit: Vec<Credit>,
        release_group: Option<Group>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "kebab-case")]
    struct Group {
        id: String,
        primary_type: Option<String>,
        #[serde(default)]
        secondary_types: Vec<String>,
    }
    /// Lower is a better home for a song: an official studio album or soundtrack first (a
    /// soundtrack is where its songs come from), compilations and live releases last.
    fn preference(r: &RawRelease) -> (u8, String) {
        let official = r.status.as_deref() == Some("Official");
        let original = |g: &Group| {
            g.secondary_types.iter().all(|t| {
                t == "Soundtrack" || (t == "Compilation" && g.secondary_types.iter().any(|t| t == "Soundtrack"))
            })
        };
        let class = match &r.release_group {
            Some(g) if original(g) => match g.primary_type.as_deref() {
                Some("Album") => 0,
                Some("EP" | "Single") => 1,
                _ => 2,
            },
            _ => 3,
        };
        let date = r
            .date
            .clone()
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| "9999".into());
        (class + if official { 0 } else { 4 }, date)
    }
    fn kind(g: &Group) -> Option<String> {
        release_kind(g.primary_type.as_deref(), &g.secondary_types)
    }

    let found: Found_ =
        serde_json::from_value(body).map_err(|e| Error::upstream(SERVICE, format!("unexpected search answer: {e}")))?;
    let mut out = Found::default();
    for mut r in found.recordings {
        let Some((artist, _)) = credited(&r.artist_credit) else {
            continue;
        };
        let released = !r.releases.is_empty();
        r.releases.retain(|rel| {
            rel.status.as_deref() != Some("Bootleg")
                && !rel
                    .release_group
                    .as_ref()
                    .is_some_and(|g| is_talk(g.primary_type.as_deref(), &g.secondary_types))
        });
        if released && r.releases.is_empty() {
            continue;
        }
        // How often the recording was released: "Creep" on Pablo Honey and 129 more.
        let known = popularity(r.releases.len() as u64, FULL_RELEASES);
        let home = r.releases.iter().min_by_key(|rel| preference(rel));
        let group = home.and_then(|h| h.release_group.as_ref());
        let art = group.map(|g| crate::art::cover_archive(&g.id));
        let album_artist = home
            .and_then(|h| credited(&h.artist_credit))
            .map(|(name, _)| name)
            .filter(|name| *name != artist);
        if let (Some(home), Some(group)) = (home, group) {
            out.albums.push(AlbumHit {
                placed: None,
                title: home.title.clone(),
                artist: album_artist.clone().unwrap_or_else(|| artist.clone()),
                kind: kind(group),
                date: home.date.clone().filter(|d| !d.is_empty()),
                mbid: Some(group.id.clone()),
                // Known from one of its songs: a share of the song's, as for iTunes's albums.
                popularity: known * 0.5,
                art: art.clone(),
                source: None,
            });
        }
        for c in &r.artist_credit {
            if !out
                .artists
                .iter()
                .any(|a| a.mbid.as_deref() == Some(c.artist.id.as_str()))
            {
                out.artists.push(ArtistHit {
                    placed: None,
                    name: c.name.clone(),
                    mbid: Some(c.artist.id.clone()),
                    popularity: 0.0,
                    image: None,
                    audience: None,
                    sources: Vec::new(),
                });
            }
        }
        out.songs.push(SongHit {
            placed: None,
            saved: None,
            title: r.title,
            album: home.map(|h| h.title.clone()).unwrap_or_default(),
            album_kind: group.and_then(kind),
            year: home.and_then(|h| h.date.as_deref()).and_then(year),
            duration: r.length.map(|ms| (ms / 1000) as u32).filter(|s| *s > 0),
            isrcs: r.isrcs,
            mbid: Some(r.id),
            popularity: known,
            plays: None,
            art,
            album_source: None,
            artist_source: None,
            artist,
            album_artist,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{ArtistInfo, DiscographyCheckpoint, GroupPage, linked_id};

    #[test]
    fn autechre_discography_continues_after_the_first_hundred_groups() {
        // The approved discography plan names Autechre's second MusicBrainz page.
        let artist = ArtistInfo {
            name: "Autechre".into(),
            mbid: Some("410c9baf-5469-44f6-9852-826524b80c61".into()),
        };
        let first: GroupPage = serde_json::from_str(include_str!("fixtures/musicbrainz-autechre-groups-0.json"))
            .unwrap_or_else(|error| panic!("first page: {error}"));
        let second: GroupPage = serde_json::from_str(include_str!("fixtures/musicbrainz-autechre-groups-100.json"))
            .unwrap_or_else(|error| panic!("second page: {error}"));
        let mut checkpoint = DiscographyCheckpoint::default();
        checkpoint
            .accept(first, &artist)
            .unwrap_or_else(|error| panic!("first page: {error}"));
        assert_eq!(checkpoint.offset, 100);
        assert!(!checkpoint.report(None).complete);
        let saved = serde_json::to_string(&checkpoint).unwrap_or_else(|error| panic!("save: {error}"));
        let mut resumed: DiscographyCheckpoint =
            serde_json::from_str(&saved).unwrap_or_else(|error| panic!("resume: {error}"));
        resumed
            .accept(second, &artist)
            .unwrap_or_else(|error| panic!("second page: {error}"));
        let result = resumed.report(None);
        assert!(result.complete);
        assert!(
            result
                .releases
                .iter()
                .any(|release| release.title == "sinistrail sentinel")
        );
    }

    #[test]
    fn track_credit_checkpoint_keeps_distinct_official_editions_and_resumes_short_pages() {
        let first: AppearancePage = serde_json::from_str(include_str!("fixtures/musicbrainz-autechre-credits-0.json"))
            .unwrap_or_else(|error| panic!("first page: {error}"));
        let second: AppearancePage = serde_json::from_str(include_str!("fixtures/musicbrainz-autechre-credits-2.json"))
            .unwrap_or_else(|error| panic!("second page: {error}"));
        let mut checkpoint = AppearanceCheckpoint::default();
        checkpoint
            .accept(first)
            .unwrap_or_else(|error| panic!("first page: {error}"));
        assert_eq!(checkpoint.offset, 2);
        let result = checkpoint.report(None);
        assert!(!result.complete);
        assert_eq!(result.releases.len(), 2);
        assert_eq!(result.releases[0].release.title, "Artificial Intelligence");
        assert_eq!(result.releases[0].release.mbid, result.releases[1].release.mbid);
        assert_ne!(result.releases[0].release_mbid, result.releases[1].release_mbid);
        let saved = serde_json::to_string(&checkpoint).unwrap_or_else(|error| panic!("save: {error}"));
        let mut resumed: AppearanceCheckpoint =
            serde_json::from_str(&saved).unwrap_or_else(|error| panic!("resume: {error}"));
        resumed
            .accept(second)
            .unwrap_or_else(|error| panic!("second page: {error}"));
        assert_eq!(resumed.offset, 4);
        assert_eq!(resumed.report(None).releases.len(), 4);
    }

    #[test]
    fn links_name_the_itunes_and_deezer_artists() {
        // Live, BIJI's MusicBrainz links; two Deezer artists and two iTunes artists share the name.
        let apple = ["music.apple.com/", "itunes.apple.com/"];
        assert_eq!(
            linked_id("https://music.apple.com/gb/artist/1689784894", &apple),
            Some(1_689_784_894)
        );
        assert_eq!(
            linked_id("https://itunes.apple.com/us/artist/radiohead/id657515", &apple),
            Some(657_515)
        );
        assert_eq!(
            linked_id("https://www.deezer.com/artist/329421301", &["deezer.com/"]),
            Some(329_421_301)
        );
        assert_eq!(
            linked_id("https://open.spotify.com/artist/2spZzA9c41ahb6OIXkYJgy", &apple),
            None
        );
    }
}

/// An artist of a shared name, as MusicBrainz describes it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Namesake {
    pub mbid: String,
    pub name: String,
    /// Its short description: MusicBrainz's comment ("60s band from the UK"), else its type,
    /// country and years ("Group · GB · since 1967").
    pub about: Option<String>,
}

/// An artist search's answer, as the artists whose name or alias is `key` (normalised).
pub(crate) fn namesakes(body: serde_json::Value, key: &str) -> Vec<Namesake> {
    #[derive(Deserialize)]
    struct Answer {
        #[serde(default)]
        artists: Vec<Raw>,
    }
    #[derive(Deserialize)]
    struct Raw {
        id: String,
        name: String,
        #[serde(rename = "type")]
        kind: Option<String>,
        country: Option<String>,
        disambiguation: Option<String>,
        #[serde(rename = "life-span")]
        life: Option<Life>,
        #[serde(default)]
        aliases: Vec<Alias>,
    }
    #[derive(Deserialize)]
    struct Life {
        begin: Option<String>,
        end: Option<String>,
    }
    #[derive(Deserialize)]
    struct Alias {
        name: String,
    }
    let Ok(answer) = serde_json::from_value::<Answer>(body) else {
        return Vec::new();
    };
    answer
        .artists
        .into_iter()
        .filter(|a| normalize_artist(&a.name) == key || a.aliases.iter().any(|al| normalize_artist(&al.name) == key))
        .map(|a| {
            let years = a.life.and_then(|l| {
                let year = |d: Option<String>| d.and_then(|d| d.get(..4).map(str::to_owned));
                match (year(l.begin), year(l.end)) {
                    (Some(b), Some(e)) => Some(format!("{b}–{e}")),
                    (Some(b), None) => Some(format!("since {b}")),
                    (None, Some(e)) => Some(format!("until {e}")),
                    (None, None) => None,
                }
            });
            let facts: Vec<String> = [a.kind, a.country, years].into_iter().flatten().collect();
            let about = a
                .disambiguation
                .filter(|d| !d.trim().is_empty())
                .or_else(|| (!facts.is_empty()).then(|| facts.join(" · ")));
            Namesake {
                mbid: a.id,
                name: a.name,
                about,
            }
        })
        .collect()
}
