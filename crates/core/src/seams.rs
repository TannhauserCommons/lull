//! The only calls that cross between domain crates. Each is implemented by one crate and
//! handed to the others by `server` at start-up, so crates never depend on each other.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use axum::http::HeaderValue;
use axum::response::Response;

use crate::error::{Error, Result};
use crate::ids::{AlbumId, ArtistId, TrackId};
use crate::model::{self, Album, Artist, PlayReport, Playlist, PlaylistEdit, SourceRef, Track};
use crate::quality::SaveCandidate;
use crate::youtube::{Found, FoundPlaylist, FoundSong, Listing, Reference, Want};

/// The saved library. Implemented by `library`, from a music folder or Jellyfin (ADR-0003).
#[async_trait]
pub trait Library: Send + Sync {
    /// Saved tracks matching free text: the instant half of search.
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<Track>>;
    /// The saved tracks among `ids` (duplicate notes, "saved" badges on non-library results).
    async fn saved(&self, ids: &[TrackId]) -> Result<Vec<Track>>;

    // Browsing and streaming, for the Subsonic API (ADR-0003). Defaults until `library` has them.

    /// Every artist with saved music, by name.
    async fn artists(&self) -> Result<Vec<Artist>> {
        Err(Error::unavailable("library", "browsing is not built yet"))
    }
    /// Saved albums, all or one artist's, by artist then year.
    async fn albums(&self, _artist: Option<&ArtistId>) -> Result<Vec<Album>> {
        Err(Error::unavailable("library", "browsing is not built yet"))
    }
    /// One saved album and its tracks in order.
    async fn album(&self, _id: &AlbumId) -> Result<Option<(Album, Vec<Track>)>> {
        Err(Error::unavailable("library", "browsing is not built yet"))
    }
    /// A saved track's audio, honouring `range` (the request's Range header): 200 or 206.
    async fn stream(&self, _id: &TrackId, _range: Option<HeaderValue>) -> Result<Response> {
        Err(Error::unavailable(
            "library",
            "streaming through the seam is not built yet",
        ))
    }
    /// An album's cover, scaled to fit `size` pixels when given.
    async fn cover(&self, _id: &AlbumId, _size: Option<u32>) -> Result<Response> {
        Err(Error::unavailable(
            "library",
            "covers through the seam are not built yet",
        ))
    }
    /// Albums an answer just handed out whose cover the UI will ask library for (`/api/art`: no
    /// catalog picture): fetched in the background before it asks (docs/context/library.md).
    fn warm_covers(&self, _albums: &[AlbumId]) {}
}

/// The listener's collection: likes, playlists and plays. Implemented by `collection`, for
/// crates that act on it outside the web UI's own endpoints (Subsonic, ADR-0002).
#[async_trait]
pub trait Collection: Send + Sync {
    /// Liked tracks, newest first.
    async fn liked(&self) -> Result<Vec<TrackId>>;
    /// Likes or unlikes, in one change; the same `like` events go out as from the web UI.
    /// Several tracks are one action liking many: none is saved by itself, whatever
    /// `library.autoSaveLikes` says (ADR-0099).
    async fn set_liked(&self, tracks: &[TrackId], liked: bool) -> Result<()>;
    async fn playlists(&self) -> Result<Vec<Playlist>>;
    async fn playlist(&self, id: &str) -> Result<Option<Playlist>>;
    async fn create_playlist(&self, name: &str, tracks: &[TrackId]) -> Result<Playlist>;
    async fn edit_playlist(&self, id: &str, edit: PlaylistEdit) -> Result<Playlist>;
    async fn delete_playlist(&self, id: &str) -> Result<()>;
    /// Records a play as if the web player had reported it (history, taste, scrobbling).
    async fn record_play(&self, play: PlayReport) -> Result<()>;
    /// The playlist's own cover (uploaded, or brought by a link import) as an image response,
    /// at most `size` pixels square. `None` when it has none: callers show its songs' covers.
    async fn playlist_cover(&self, _id: &str, _size: Option<u32>) -> Result<Option<Response>> {
        Ok(None)
    }
}

/// Last.fm's side of History's "Send to Last.fm". Implemented by `lastfm`, for `collection`, which
/// owns the plays and decides which may be offered.
#[async_trait]
pub trait Scrobbles: Send + Sync {
    /// Why Last.fm would turn this play down (its own rule, or too old), in a sentence for the
    /// listener; `None` when it would take it. Says nothing about the account.
    fn refusal(&self, play: &model::LatePlay, now: i64) -> Option<String>;
    /// Queues the plays, all or none: every one must pass `refusal`, none may have been queued
    /// before, and Last.fm must be connected with scrobbling on (409 otherwise). They then go out
    /// like any scrobble and publish the usual `scrobble` events.
    async fn submit(&self, plays: Vec<model::LatePlay>) -> Result<()>;
}

/// Lyrics. Implemented by `lyrics`, for Subsonic's `getLyricsBySongId`.
#[async_trait]
pub trait Lyrics: Send + Sync {
    /// The track's lyrics, `kind: none` when there are none: `NotFound` for a track lull doesn't
    /// know, `Unavailable` while the lyrics source is failing and nothing is cached.
    async fn lyrics(&self, track: &TrackId) -> Result<model::Lyrics>;
}

/// Soulseek transfers. Implemented by `soulseek`.
#[async_trait]
pub trait Transfers: Send + Sync {
    /// Transfers `source` to the end, reusing what the stream cache already holds, and returns
    /// the finished file. Progress goes out as `transfer` events; a stall falls back to the
    /// next-best peer for the same song.
    async fn complete(&self, track: &TrackId, source: &SourceRef) -> Result<PathBuf>;

    /// The source to `complete` when the listener picked none: the one the song streamed
    /// from, else the best-ranked known one. `None` when no peer is known to share it.
    async fn source_for(&self, _track: &TrackId) -> Result<Option<SourceRef>> {
        Ok(None)
    }

    /// The copy to save by the listener's saving profile (ADR-0008): the best by its `pick`
    /// among copies that pass its minimum, else the best of the rest, marked `meets: false`.
    /// Searches Soulseek when no copy is known, and always when `fresh` (auto-upgrade).
    /// `None` when no peer shares the song.
    async fn save_candidate(&self, _track: &TrackId, _fresh: bool) -> Result<Option<SaveCandidate>> {
        Ok(None)
    }

    /// Whether Soulseek peers share an album, by its artist and title, for shelves that should
    /// only show what can play (new releases). A remembered answer comes back at once; otherwise
    /// this searches. `None` when Soulseek can't answer now (offline, or not checked yet).
    async fn album_available(&self, _artist: &str, _album: &str) -> Result<Option<bool>> {
        Ok(None)
    }

    /// `album_available`'s remembered answer only: never searches, so a caller can fill a
    /// shelf at once before spending searches on the rest. `None` when nothing is remembered.
    async fn album_known(&self, _artist: &str, _album: &str) -> Result<Option<bool>> {
        Ok(None)
    }

    /// Whether Soulseek peers share a song, for a shelf's availability mark: a song with known
    /// sources answers at once, a remembered answer too; otherwise this searches, in the search
    /// budget's lowest lane. `None` when Soulseek can't answer now.
    async fn song_available(&self, _track: &Track) -> Result<Option<bool>> {
        Ok(None)
    }
}

/// YouTube through yt-dlp. Implemented by `youtube`, handed to `soulseek`, whose fetches write
/// the audio into the stream cache like a peer's file (docs/context/youtube.md).
#[async_trait]
pub trait Youtube: Send + Sync {
    /// The YouTube copy that best matches the track by the listener's match rules, searching
    /// YouTube unless a recent answer is remembered. `None` when no upload matches;
    /// `Unavailable` while YouTube is backed off (a sign-in check, too many requests).
    async fn find(&self, track: &Track, want: Want) -> Result<Option<Found>>;

    /// `find` behind the listener's own lookups: for a song that isn't playing yet (a preload,
    /// warming a queued song's match). It never takes a yt-dlp turn the playing song's lookup is
    /// waiting for, and a `find` of the same song meanwhile raises it.
    async fn find_later(&self, track: &Track, want: Want) -> Result<Option<Found>> {
        self.find(track, want).await
    }

    /// Whether an upload is the song by the listener's match rules, for a shelf's availability
    /// mark: a remembered answer at once, else one flat video search judged by playback's rule
    /// (no extraction), behind anything the listener waits on. `None` when YouTube is off or
    /// backed off.
    async fn available(&self, _track: &Track) -> Result<Option<bool>> {
        Ok(None)
    }

    /// Whether YouTube has a release (a full-album upload, or the single's own song), by its
    /// artist and title, for new releases' availability. Paced and remembered like `available`.
    /// `None` when YouTube is off or backed off.
    async fn album_available(&self, _artist: &str, _album: &str) -> Result<Option<bool>> {
        Ok(None)
    }

    /// Writes the copy's audio to `dest` front to back, the native stream with no transcoding,
    /// and returns once all of it is there. Dropping the future stops the download.
    async fn download(&self, source: &SourceRef, dest: &Path) -> Result<()>;

    /// Up to `count` songs of a YouTube, YouTube Music or SoundCloud playlist, from position
    /// `from` (0 = the first), as the uploads name them. For link imports, whatever YouTube's
    /// play mode; `Unavailable` while YouTube is backed off.
    async fn playlist(&self, _url: &str, _from: usize, _count: usize) -> Result<Listing> {
        Err(Error::unavailable("youtube", "this hub can't list playlists"))
    }

    /// Up to `limit` playlists a YouTube search for `query` finds, in YouTube's order, for
    /// search's Playlists section (YouTube Music's own search lists the same community
    /// playlists, without their names). Whatever YouTube's play mode; `Unavailable` while backed off.
    async fn search_playlists(&self, _query: &str, _limit: usize) -> Result<Vec<FoundPlaylist>> {
        Ok(Vec::new())
    }

    /// The songs a YouTube video search for `query` finds, in YouTube's order: each upload read
    /// as a song and kept only when playback would take it for that song (the same reading and
    /// judging, so a song search offers plays). For search's last gap-filler; `Unavailable` while
    /// backed off.
    async fn search_songs(&self, _query: &str) -> Result<Vec<FoundSong>> {
        Ok(Vec::new())
    }

    /// Whether a copy `find` gave is the song by its sound (ADR-0016), judged on its file at
    /// `path` once downloaded: `Some(false)` when it isn't (the copy is dropped for the song, and
    /// the next `find` gives the next one), `None` when no check could say (no reference, a file
    /// it can't read). A fan upload was checked before `find` gave it; an official one is checked
    /// on the file that plays, so it costs YouTube nothing more.
    async fn checked(&self, _track: &Track, _source: &SourceRef, _path: &Path) -> Option<bool> {
        None
    }

    /// The listener's answer to "Right song?" for a copy no reference could check (ADR-0016):
    /// yes makes the copy the song's reference, its audio the `heard` file (the path and what
    /// the file was when the play finished: only a file still exactly that is fingerprinted); no
    /// refuses it for the song, and the next `find` gives the next copy.
    async fn confirm(
        &self,
        _track: &Track,
        _source: &SourceRef,
        _heard: Option<(&Path, FileStamp)>,
        _yes: bool,
    ) -> Result<()> {
        Err(Error::unavailable("youtube", "this hub can't check copies"))
    }

    /// Whether the audio file at `path` (a Soulseek copy, downloaded) is the song by its sound,
    /// against the same references: `None` when there is no reference or the file can't be read.
    async fn check_file(&self, _track: &Track, _path: &Path) -> Option<bool> {
        None
    }
}

/// What a file was when a play of it finished: its length and when it was last written. A file
/// replaced afterwards (even by one of the same length) no longer matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub bytes: u64,
    pub modified: Option<std::time::SystemTime>,
}

impl FileStamp {
    pub fn of(meta: &std::fs::Metadata) -> Self {
        FileStamp {
            bytes: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

/// The song's finished copies lull holds, for checking other copies by their sound (ADR-0016):
/// a peer's file the song rule took is a reference for YouTube uploads. Implemented by
/// `soulseek`, handed to `youtube` once soulseek has started.
#[async_trait]
pub trait Copies: Send + Sync {
    /// Soulseek copies of the track whose whole file is in the stream cache, with where.
    async fn finished(&self, track: &Track) -> Vec<(SourceRef, PathBuf)>;
}

/// The catalog's previews of a track, for checking copies by their sound (ADR-0016).
/// Implemented by `discovery`, handed to `youtube` once discovery has started.
#[async_trait]
pub trait Previews: Send + Sync {
    /// The catalog rows that are this very track (artist, album and title make its id) with a
    /// preview: Apple's, then Deezer's where Deezer answers. Empty when none has one (a store
    /// that answers nothing, a song only fans uploaded). Background work: it waits for the
    /// catalog calls the listener's own searches leave.
    async fn previews(&self, track: &Track) -> Result<Vec<Reference>>;
}

/// lull's catalog (iTunes or Deezer search, ADR-0008) for songs another service names.
/// Implemented by `discovery`, handed to `collection` for playlist link imports.
#[async_trait]
pub trait Catalog: Send + Sync {
    /// The song as lull knows it: the library's copy, else the catalog's same song (the same
    /// ISRC, else the same loose artist and title with lengths within 3 s; a name in another
    /// script than the store's leaves the length to decide, for the store's top hit), recorded so
    /// its id resolves. `None` when nothing matches. Waits its turn within the catalog's rate
    /// limits, leaving room for the listener's own searches.
    async fn find_song(&self, song: &model::SongQuery) -> Result<Option<Track>>;

    /// Whether `track` is the song by today's rule, without a lookup: for matches an older
    /// `FIND_SONG_RULE` made, which collection re-checks.
    fn same_take(&self, song: &model::SongQuery, track: &Track) -> bool;
}

/// The version of `Catalog::find_song`'s rule: bump it with any change to the rule. Collection
/// keeps "nothing matched" under it, so a rule that matches more isn't answered with yesterday's
/// misses; and a match an older rule made that today's rule doesn't take (`Catalog::same_take`)
/// is looked up again, the listener's own picks aside.
/// 3: an edit or a live take is not the original when a length is missing (`merge::same_take`).
pub const FIND_SONG_RULE: i64 = 3;
