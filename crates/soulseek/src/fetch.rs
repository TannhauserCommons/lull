//! Getting a song onto disk: one slskd transfer at a time, from copies in the order the
//! listener's streaming or saving profile sets (ADR-0008), falling back to the next one when a
//! peer doesn't answer, queues us too long or stalls. When no copy passes the profile's minimum,
//! its `below` rule decides. A fetch is shared by everyone who wants the song (the player
//! streaming it, a save completing it), so the bytes come over the network once
//! (docs/context/streaming.md).
//!
//! YouTube is the second source (docs/context/youtube.md): with `fallback` it plays when no
//! Soulseek copy does in time; with `startFast` YouTube and Soulseek race, and whichever sends the
//! song's first bytes first plays, the other carrying on beside it (ADR-0012). Its audio lands in
//! the same cache, so everything downstream (ranges, preloading, pins, eviction) is unchanged.
//!
//! What a song starts on and what it switches to are the streaming policy's (`policy`): this
//! module gathers copies, from Soulseek and YouTube alike, and asks it.
//!
//! Better copies: while the policy knows a copy worth switching to from the one the player
//! streams (`policy::better`), an upgrade fetch gets it beside it; the player switches to it
//! seamlessly once enough has arrived (docs/context/streaming.md#better-copies).
//!
//! Source presets (ADR-0017): each device streams by its own preset's profile, and a fetch keeps
//! the profile it was started for. Fetches are kept per song and profile (`Key`): devices with
//! the same profile share one, as before; a device with another joins a running one only on a
//! copy that suits its own (`policy::suits`), and otherwise fetches its own, never a copy another
//! fetch of the song is transferring.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use lull_core::events::Bus;
use lull_core::ids::TrackId;
use lull_core::model::{SourceRef, Track};
use lull_core::quality::StreamProfile;
use lull_core::seams::Youtube;
use lull_core::youtube::{self, Mode, Want as YoutubeWant};
use lull_core::{Error, Result};
use serde::Serialize;
use serde_json::json;
use tokio::sync::{Notify, watch};

mod lanes;
mod legs;
mod plan;
mod race;
// Acceptance tests for ADR-0018 (the better-copy race): the verifier's, never the builder's to edit.
#[cfg(test)]
mod race_tests;
#[cfg(test)]
mod start_tests;

use crate::cache::{Cache, Entry, FileHold, Pin};
use crate::files;
use crate::layout::Layout;
use lull_core::quality::{SaveBelow, StreamBelow};
use lull_core::seams::FileStamp;

use self::lanes::{Lanes, Priority};
use crate::peers::Peers;
use crate::policy::{self, Bar};
use crate::ranges::Ranges;
use crate::rules::{Current, Purpose, Rules};
use crate::search::Searches;
use crate::slskd::Slskd;
use crate::sources::{self, Ranked, Source, Sources};

/// Received bytes after which a stream counts as playing rather than buffering.
const BUFFERED: u64 = 256 * 1024;
const POLL: Duration = Duration::from_secs(1);
/// A source's live rate is judged once it has sent this long: slskd's average (Soulseek.NET's,
/// updated once a second with α 0.2) still holds 11 % of its first second's rate after ten.
const SLOW_AFTER: Duration = Duration::from_secs(10);
/// A source sending under this many times what the song needs gives way: the song plays at 1x,
/// and the margin covers the average's wobble and what the player reads ahead.
const SLOWER_THAN: f64 = 1.25;
/// ...to a copy expected at least this many times as fast: worth a new request's start-up and the
/// listener's rebuffer, and well clear of how far an expectation can be off.
const FASTER_BY: f64 = 2.0;
/// A transfer's rate is remembered once at least this much came (or it sent for `SLOW_AFTER`):
/// before, the connection's start-up is most of it.
const MEASURE_MIN: u64 = 1_000_000;
/// A peer that hasn't accepted the request by now is skipped.
const START_TIMEOUT: Duration = Duration::from_secs(20);
/// A listener's own pick (and a save's named copy) keeps today's patience: a peer may keep it
/// queued this long. Anything lull chose itself gives way sooner (`Rules::first_byte_timeout`,
/// ADR-0018).
const PATIENT_QUEUE: Duration = Duration::from_secs(30);
/// No new bytes for this long shows as stalled; Settings › Sources' stall timeout falls back.
const STALL_NOTICE: Duration = Duration::from_secs(5);
/// Peers a song's start (or a preload) tries, one at a time.
const MAX_ATTEMPTS: usize = 5;
/// `keepLooking`: searches for a copy that passes the streaming minimum, this far apart.
const KEEP_LOOKING_SEARCHES: u32 = 3;
const KEEP_LOOKING_GAP: Duration = Duration::from_secs(20);
/// `ask`: the copies offered, and how long the listener has to choose one.
const CHOICES: usize = 8;
const CHOOSE_WAIT: Duration = Duration::from_secs(10 * 60);
/// A finished song nobody has read for this long is no longer "playing" (so it may be evicted).
const IDLE: Duration = Duration::from_secs(30 * 60);
/// A preload no device lists any more is cancelled after this long, so a player that opens the
/// song just before (or just after) sending its new list still finds it running.
const UNLIST_GRACE: Duration = Duration::from_secs(10);
const HISTORY: usize = 50;
/// A YouTube download is looked at this often: it arrives in a second or two.
const YOUTUBE_POLL: Duration = Duration::from_millis(250);
/// Why a YouTube attempt ends when its copy's sound isn't the song (ADR-0016): the next copy
/// plays, and the player reopens the song on it.
const NOT_THE_SONG: &str = "the YouTube copy isn't the song by its sound";
/// YouTube copies tried in turn when one turns out not to be the song.
const YOUTUBE_COPIES: usize = 2;
/// yt-dlp may extract the upload again before its first byte; silence counts after this.
const YOUTUBE_START: Duration = Duration::from_secs(30);
/// A better copy arriving at least this many times faster than it plays can be switched to
/// before all of it is here: from where the song is, it stays ahead.
const OUTRUN: f64 = 1.5;
/// The copy the player switched away from stops once its response ends, or after this.
const RETIRE_WAIT: Duration = Duration::from_secs(60);

/// What opens a play: the listener's pick, the search file selected for its queue entry, and the
/// entry's own identity.
#[derive(Default, Clone)]
pub struct Opening {
    pub pick: Option<SourceRef>,
    pub evidence: Option<SourceRef>,
    pub play: Option<String>,
    /// The job the pick was offered by (a better copy's, or the Ask that listed it): a pick
    /// naming a job other than the one now offering the copy is not that offer's answer.
    pub job: Option<String>,
}

/// Whether the better copy `u` is the one a request names by `job` (no job: any, for callers
/// that never saw an offer).
fn offered_as(u: &Fetch, job: Option<&str>) -> bool {
    job.is_none_or(|job| u.job_id == job)
}

/// How long a named copy waits for another transfer's claim on its file, and how often it asks.
const CLAIM_WAIT: Duration = Duration::from_secs(30);

/// How long a request may wait for its first byte before the next peer is asked (ADR-0018).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Patience {
    /// A copy lull chose (a song's start, a preload): no byte within `Rules::first_byte_timeout`
    /// gives way.
    Brisk,
    /// The listener's own pick, or a copy a save named: 20 s to accept, `PATIENT_QUEUE` queued.
    Patient,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Finding,
    /// `ask`: no copy passes the streaming minimum; waiting for the listener to pick one.
    Choosing,
    Queued,
    Buffering,
    Streaming,
    Stalled,
    Fallback,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize)]
pub struct FailedPeer {
    pub peer: String,
    /// Percent of the file received when the peer gave up.
    pub at: u8,
}

/// Where a fetch stands. Readers serve bytes from `path` while `attempt` stays the same.
#[derive(Debug, Clone)]
pub struct Progress {
    /// Bumped on every fallback: a reader of an older attempt has the wrong file.
    pub attempt: u32,
    pub status: Status,
    pub source: Option<Source>,
    /// The bytes of the copy that have arrived (ADR-0014): legs that start where the listener
    /// seeks leave gaps, so a file's length says nothing about it.
    pub ranges: Ranges,
    /// Bytes per second.
    pub speed: u64,
    pub queue_pos: Option<u32>,
    /// The file to read: the growing incomplete file, then the finished one.
    pub path: Option<PathBuf>,
    pub error: Option<String>,
    pub failed_peers: Vec<FailedPeer>,
    /// The peers a song's start has asked that haven't sent yet, the first asked first
    /// (ADR-0019): `source` is the first of them.
    pub asking: Vec<String>,
    pub peers_found: usize,
    /// The source doesn't pass the streaming minimum (`playBest`, or the listener's pick).
    pub below: bool,
    /// What `ask` offers while `Choosing`.
    pub choices: Vec<Ranked>,
    /// A seek past what has arrived starts a leg there when the leg running would take longer
    /// than this many seconds to get there; `None` while it can't (ADR-0014). The player reads
    /// it to choose between going there now and keeping the seek.
    pub ahead: Option<u32>,
    /// A YouTube copy no reference could check by its sound: the player asks the listener
    /// ("Right song?", ADR-0016).
    pub unverified: bool,
    /// A device whose browser or app couldn't play this copy ("this copy can't be played in
    /// <device> (<format>)"): the job's record of it, for Activity and the device that said so.
    /// Other devices' playback is untouched.
    pub unplayable: Option<String>,
    /// What became of a better copy, or of start fast's race, for Activity: "switched to MP3 320
    /// from <peer>", or why the player couldn't switch to it.
    pub note: Option<String>,
}

impl Progress {
    fn new(status: Status) -> Self {
        Progress {
            attempt: 0,
            status,
            source: None,
            ranges: Ranges::default(),
            speed: 0,
            queue_pos: None,
            path: None,
            error: None,
            failed_peers: Vec::new(),
            asking: Vec::new(),
            peers_found: 0,
            below: false,
            choices: Vec::new(),
            unverified: false,
            unplayable: None,
            ahead: None,
            note: None,
        }
    }

    pub fn size(&self) -> u64 {
        self.source.as_ref().map_or(0, |s| s.size)
    }

    /// Bytes arrived in all.
    pub fn received(&self) -> u64 {
        self.ranges.total()
    }

    pub fn ended(&self) -> bool {
        matches!(self.status, Status::Done | Status::Failed | Status::Cancelled)
    }

    fn pct(&self) -> u8 {
        match self.size() {
            0 => 0,
            size => (self.received().min(size) * 100 / size) as u8,
        }
    }
}

pub struct Fetch {
    pub job_id: String,
    pub track: Track,
    /// Whose profile orders the copies: the player's or a save's.
    pub purpose: Purpose,
    /// The streaming profile it fetches by: the preset's of the device it was started for
    /// (ADR-0017), kept for its whole run.
    pub profile: StreamProfile,
    pub started: i64,
    /// When it began: a search for the song that ended since then is its own (`searched_since`).
    opened: Instant,
    progress: watch::Sender<Progress>,
    stop: watch::Sender<bool>,
    want: Mutex<Want>,
    readers: AtomicUsize,
    last_read: Mutex<Instant>,
    /// It has turned to YouTube (finding or fetching a YouTube copy).
    on_youtube: AtomicBool,
    /// The listener picked this copy: it is never switched away from by itself.
    picked: AtomicBool,
    /// The copy the listener picked to start this fetch: asking for the song with that pick
    /// again (the player reopening it after a fallback) is this fetch, whichever peer sends now.
    picked_copy: std::sync::OnceLock<SourceRef>,
    /// The offering job (an Ask) this fetch answers: set once when the pick opens it, so the
    /// player's later byte requests, which still name that job in their address, stay valid.
    answers: std::sync::OnceLock<String>,
    /// Files search results selected for this song's play: each takes part in the ordinary source
    /// order (`ordered_of`) as evidence for its recording, never ahead of it.
    evidence: Mutex<Vec<SourceRef>>,
    /// The player's own identity for the play (its queue entry): two entries choosing the same
    /// file, a replay and a preload are told apart by it, a range request shares it.
    play: std::sync::OnceLock<String>,
    /// The entries sharing this transfer beyond its owner, and which have stopped: one lock, so
    /// that the last entry's stop and another entry's join cannot both succeed.
    crowd: Mutex<Crowd>,
    /// Entries whose listener said No to this transfer's copy while others kept playing it: their
    /// open responses end, the others' go on.
    refused_by: Mutex<Vec<String>>,
    /// An upgrade's bar: it fetches only a copy better than the one the player has.
    bar: Option<Bar>,
    /// What it was started for beside the player's fetch, if it was: fixed when it starts, so
    /// its route never depends on what happens to it later (a hand-over before it even began).
    beside: Option<Beside>,
    /// Soulseek's side of start fast's race, still racing: only a copy that passes the streaming
    /// minimum, and no `below` rule, until it becomes the player's fetch (`hand_over`).
    racing: AtomicBool,
    /// A better copy that passed the race's speed gate: offered as `ready` from its first event
    /// (ADR-0018). One that didn't (a kept queue that sent slowly) isn't offered at all.
    won: AtomicBool,
    /// This fetch is the live one and its better copy's race has run, or the player switched: no
    /// other race for this play, even if a higher band turns up (ADR-0018).
    raced: AtomicBool,
    /// A kept queue that started sending: it runs on for the next play when the song ends.
    keeps_running: AtomicBool,
    /// The player's fetch this one took over (start fast's race won by Soulseek, the better copy
    /// switched to): its `stream` events name that job, so the player keeps following the song.
    replaces: std::sync::OnceLock<String>,
    /// The fetch that took over from this one before it sent a byte (start fast's race): a
    /// response still waiting on this one serves that one.
    successor: std::sync::OnceLock<Arc<Fetch>>,
    /// Why YouTube couldn't start the song, when this fetch took over for that reason: its own
    /// failure then says why for both.
    youtube_failed: std::sync::OnceLock<String>,
    /// Woken when the last response reading it ends.
    unread: Notify,
    /// Bytes readers wait for that haven't arrived, each with its ask's id and since when, newest
    /// last: where a leg may start (ADR-0014, What starts a leg).
    asked: Mutex<Vec<(u64, u64, Instant)>>,
    asks: AtomicU64,
    _pin: Pin,
    /// The file this fetch transfers or reads, held in the cache while the fetch lives (until
    /// its last response is done), so no refusal or eviction of another song removes it.
    file: Mutex<Option<FileHold>>,
    /// To hold the file again for each reader: a hold belongs to a consumer (the transfer while it
    /// runs, each response while it is sent), never to a fetch that is only remembered.
    cache: Cache,
    /// What that file was when the fetch finished (`Done`): the audio a listener's answer about
    /// the sound is about, however the path is written again afterwards.
    stamp: Mutex<Option<FileStamp>>,
}

#[derive(Default)]
struct Want {
    streaming: bool,
    saving: u32,
    /// A device lists the song to preload (`PUT /api/stream/prefetch`).
    prefetch: bool,
}

impl Want {
    /// Only preloading: no `stream` events, never `choose`, evictable once finished.
    fn prefetch_only(&self) -> bool {
        self.prefetch && !self.streaming && self.saving == 0
    }

    fn unwanted(&self) -> bool {
        !self.prefetch && !self.streaming && self.saving == 0
    }
}

/// The entries of one transfer: its owner (the fetch's `play`), the entries that joined it and
/// those that stopped while others still played.
#[derive(Default)]
struct Crowd {
    joined: Vec<String>,
    left: Vec<String>,
    closed: bool,
}

/// What an entry's stop did to the transfer it played through.
enum Release {
    Absent,
    Left,
    Last,
}

impl Crowd {
    fn counts(&self, owner: Option<&str>, play: &str) -> bool {
        (owner == Some(play) || self.joined.iter().any(|p| p == play)) && !self.left.iter().any(|p| p == play)
    }

    fn entries(&self, owner: Option<&str>) -> Vec<String> {
        owner
            .into_iter()
            .map(str::to_owned)
            .chain(self.joined.iter().cloned())
            .filter(|p| self.counts(owner, p))
            .collect()
    }
}

impl Fetch {
    /// Whether the queue entry `play` plays through this fetch.
    fn has_play(&self, play: &str) -> bool {
        self.crowd
            .lock()
            .is_ok_and(|c| c.counts(self.play.get().map(String::as_str), play))
    }

    /// The entry's open responses end: it said No to the copy this transfer carries.
    fn refuse_for(&self, play: &str) {
        if let Ok(mut all) = self.refused_by.lock() {
            all.push(play.to_owned());
        }
    }

    /// Whether `play` said No to this transfer's copy, so its responses must not go on.
    pub(crate) fn refused_for(&self, play: &str) -> bool {
        self.refused_by.lock().is_ok_and(|all| all.iter().any(|p| p == play))
    }

    /// Whether the last entry stopped: the fetch is ending and takes no more entries.
    fn closed(&self) -> bool {
        self.crowd.lock().is_ok_and(|c| c.closed)
    }

    /// The entry joins the transfer; `false` once its last entry stopped, which leaves the caller
    /// to open a fresh fetch rather than read one being cancelled.
    fn join_play(&self, play: &str) -> bool {
        let Ok(mut crowd) = self.crowd.lock() else {
            return false;
        };
        if crowd.closed {
            return false;
        }
        crowd.left.retain(|p| p != play);
        if !crowd.counts(self.play.get().map(String::as_str), play) {
            crowd.joined.push(play.to_owned());
        }
        true
    }

    /// The entry stops. It is `Last` only when no other entry plays through the fetch, and the
    /// fetch then takes no more entries: deciding and closing are one step.
    fn release_play(&self, play: &str) -> Release {
        let Ok(mut crowd) = self.crowd.lock() else {
            return Release::Absent;
        };
        let owner = self.play.get().map(String::as_str);
        if !crowd.counts(owner, play) {
            return Release::Absent;
        }
        if crowd.entries(owner).iter().any(|other| other != play) {
            crowd.left.push(play.to_owned());
            return Release::Left;
        }
        crowd.left.push(play.to_owned());
        crowd.closed = true;
        Release::Last
    }

    /// Entries of `from` play through this fetch now: it took `from`'s place (a hand-over, an
    /// adoption), and an entry that joined `from` still owns its stop and its bytes. With `only`,
    /// that entry alone moves while others still play `from` (a choice is one entry's); `from`
    /// then keeps the rest. Answers whether `from` still has entries.
    ///
    /// Both memberships change under both locks, so an entry is always in exactly one of the two
    /// and the last entry's close is decided with the move: a stop never finds an entry neither
    /// fetch counts, and `from` takes no entry once it has none.
    fn take_entries(&self, from: &Fetch, only: Option<&str>) -> bool {
        // Locked in address order, so two moves in opposite directions cannot wait on each other.
        let (first, second) = if std::ptr::from_ref(from) < std::ptr::from_ref(self) {
            (&from.crowd, &self.crowd)
        } else {
            (&self.crowd, &from.crowd)
        };
        let (Ok(a), Ok(b)) = (first.lock(), second.lock()) else {
            return false;
        };
        let (mut from_crowd, mut to_crowd) = if std::ptr::from_ref(from) < std::ptr::from_ref(self) {
            (a, b)
        } else {
            (b, a)
        };
        let owner = from.play.get().map(String::as_str);
        let entries = from_crowd.entries(owner);
        let moving: Vec<String> = match only.filter(|p| entries.iter().any(|e| e != p)) {
            Some(p) => vec![p.to_owned()],
            None => entries.clone(),
        };
        for entry in &moving {
            if self.play.get().is_none() {
                let _ = self.play.set(entry.clone());
            } else if !to_crowd.counts(self.play.get().map(String::as_str), entry) {
                to_crowd.left.retain(|p| p != entry);
                to_crowd.joined.push(entry.clone());
            }
            if from_crowd.counts(owner, entry) {
                from_crowd.left.push(entry.clone());
            }
        }
        let remaining = entries.iter().any(|e| !moving.contains(e));
        if !remaining && !moving.is_empty() {
            from_crowd.closed = true;
        }
        remaining
    }

    /// Every entry playing through this fetch.
    fn plays(&self) -> Vec<String> {
        self.crowd
            .lock()
            .map(|c| c.entries(self.play.get().map(String::as_str)))
            .unwrap_or_default()
    }

    /// A search result's file selected for this play joins the ordinary choice of copies.
    fn add_evidence(&self, file: &SourceRef) {
        if let Ok(mut all) = self.evidence.lock()
            && !all
                .iter()
                .any(|known| known.user == file.user && known.path == file.path)
        {
            all.push(file.clone());
        }
    }

    fn evidence(&self) -> Vec<SourceRef> {
        self.evidence.lock().map(|all| all.clone()).unwrap_or_default()
    }

    fn evidence_names(&self, file: &SourceRef) -> bool {
        self.evidence()
            .iter()
            .any(|known| known.user == file.user && known.path == file.path)
    }

    pub fn progress(&self) -> watch::Receiver<Progress> {
        self.progress.subscribe()
    }

    pub fn now(&self) -> Progress {
        self.progress.borrow().clone()
    }

    /// Whether this fetch itself holds `path`.
    fn holds(&self, path: &std::path::Path) -> bool {
        self.file
            .lock()
            .is_ok_and(|file| file.as_ref().is_some_and(|hold| hold.path() == path))
    }

    /// Lets go of the file hold: this fetch's copy was refused, so its file is no longer kept for it.
    fn release_file(&self) {
        if let Ok(mut file) = self.file.lock() {
            *file = None;
        }
    }

    /// Marks a response body in flight; the fetch counts as playing while any is.
    pub fn reading(self: &Arc<Self>) -> Reader {
        self.readers.fetch_add(1, Ordering::Relaxed);
        let hold = self.now().path.map(|path| self.cache.hold_file(&path));
        Reader(self.clone(), hold)
    }

    /// Lets go of the file once nothing consumes it: the transfer ended and no response is being
    /// sent. A finished fetch that stays in the history keeps no file from being retired.
    fn settle_file(&self) {
        if self.now().ended() && self.readers.load(Ordering::Relaxed) == 0 {
            self.release_file();
        }
    }

    /// A reader waits for `byte`, which hasn't arrived, for as long as it holds the `Waiting`: a
    /// request the browser drops (a probe it gave up on) asks for nothing any more.
    pub fn ask_for(self: &Arc<Self>, byte: u64) -> Waiting {
        let id = self.asks.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut asked) = self.asked.lock() {
            asked.push((id, byte, Instant::now()));
        }
        Waiting {
            fetch: self.clone(),
            id,
        }
    }

    /// The newest byte a reader still waits for, and since when.
    fn asked(&self) -> Option<(u64, Instant)> {
        self.asked
            .lock()
            .ok()
            .and_then(|a| a.last().map(|&(_, byte, since)| (byte, since)))
    }

    /// A response is being sent or a request still waits for its first byte: either is a player
    /// of this fetch, so the fetch is not let go for another entry's opening.
    fn waited_on(&self) -> bool {
        self.readers.load(Ordering::Relaxed) > 0 || self.asked().is_some()
    }

    fn idle(&self) -> bool {
        self.readers.load(Ordering::Relaxed) == 0 && self.last_read.lock().is_ok_and(|t| t.elapsed() > IDLE)
    }

    /// The fetch that took over from this one before it sent a byte, when one did.
    pub fn successor(&self) -> Option<Arc<Fetch>> {
        self.successor.get().cloned()
    }
}

/// A reader's wait for a byte that hasn't arrived; dropped when the reader stops waiting.
pub struct Waiting {
    fetch: Arc<Fetch>,
    id: u64,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Ok(mut asked) = self.fetch.asked.lock() {
            asked.retain(|&(id, _, _)| id != self.id);
        }
    }
}

pub struct Reader(Arc<Fetch>, Option<FileHold>);

impl Drop for Reader {
    fn drop(&mut self) {
        let was = self.0.readers.fetch_sub(1, Ordering::Relaxed);
        if let Ok(mut t) = self.0.last_read.lock() {
            *t = Instant::now();
        }
        if was == 1 {
            self.0.unread.notify_waiters();
        }
        self.1 = None;
        self.0.settle_file();
    }
}

enum Stop {
    Cancelled,
    Failed(String),
    /// Another fetch became the player's before this one sent a byte (start fast's race).
    HandedOver,
}

enum Skip {
    /// The peer stalled or failed mid-way: remembered against it.
    Stalled(String),
    /// The peer is offline or refused: try the next one, no grudge.
    Unavailable(String),
    /// The peer sends slower than the song plays, and another is expected to be much faster: its
    /// measured rate demotes it, no stall is recorded (ADR-0015).
    Slow(String),
    /// The copy's file is being played by another entry: nothing is wrong with the peer, so it is
    /// not recorded against it, and the next copy of the ordinary order is tried.
    Busy(String),
}

/// Where a fetch is kept: its song, and the streaming profile it fetches by (ADR-0017).
pub type Key = (TrackId, StreamProfile);

fn key(f: &Fetch) -> Key {
    (f.track.id.clone(), f.profile.clone())
}

#[derive(Clone)]
pub struct Fetcher {
    pub slskd: Slskd,
    pub layout: Arc<RwLock<Layout>>,
    pub cache: Cache,
    pub peers: Peers,
    pub sources: Sources,
    pub searches: Searches,
    pub bus: Bus,
    pub rules: Current,
    pub youtube: Arc<dyn Youtube>,
    /// What the player reads (or preloads, or a save completes): one fetch per song and
    /// profile. A device of another profile joining a running fetch maps its own key to it.
    live: Arc<Mutex<HashMap<Key, Arc<Fetch>>>>,
    /// Better copies fetched beside the one the player has (start fast's Soulseek copy, the
    /// streaming profile's best beside a lesser copy), and saves started while YouTube plays the
    /// song: out of the player's way, so its song never jumps until the player switches. Kept
    /// under the key of the live fetch they are beside.
    upgrades: Arc<Mutex<HashMap<Key, Arc<Fetch>>>>,
    /// Fetches another entry's opening of the same song displaced from `live` while their own
    /// entry still reads them: each keeps its ranges, events and controls by its play id.
    side: Arc<Mutex<Vec<Arc<Fetch>>>>,
    /// Ended fetches, newest last, for the Activity panel.
    ended: Arc<Mutex<VecDeque<serde_json::Value>>>,
    /// The latest fetches that ended, for a player asking what became of its job.
    ended_fetches: Arc<Mutex<VecDeque<Arc<Fetch>>>>,
    /// slskd resumes a download where lull sized its file: until one is seen not to (an slskd
    /// set to overwrite partial files), legs may start anywhere (ADR-0014).
    resumes: Arc<AtomicBool>,
    next: Arc<AtomicU64>,
    /// Openings of the player's stream take turns (`stream`).
    opening: Arc<tokio::sync::Mutex<()>>,
    /// The hub's lane budget and the politeness count (ADR-0018).
    lanes: Lanes,
}

/// Which map a new fetch goes in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Live,
    Upgrade,
}

/// What a fetch beside the player's is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Beside {
    /// A better copy for the player to switch to: it stops when the player moves on.
    Better,
    /// Start fast's Soulseek copy beside a cached YouTube copy: for later plays and saves too.
    StartFast,
    /// Soulseek's side of start fast's race.
    Racer,
}

impl Fetcher {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        slskd: Slskd,
        layout: Arc<RwLock<Layout>>,
        cache: Cache,
        peers: Peers,
        sources: Sources,
        searches: Searches,
        bus: Bus,
        rules: Current,
        youtube: Arc<dyn Youtube>,
    ) -> Self {
        Fetcher {
            slskd,
            layout,
            cache,
            peers,
            sources,
            searches,
            bus,
            rules,
            youtube,
            live: Arc::default(),
            upgrades: Arc::default(),
            side: Arc::default(),
            ended: Arc::default(),
            ended_fetches: Arc::default(),
            resumes: Arc::new(AtomicBool::new(true)),
            next: Arc::default(),
            opening: Arc::default(),
            lanes: Lanes::default(),
        }
    }

    fn live(&self, key: &Key) -> Option<Arc<Fetch>> {
        running(&self.live, key)
    }

    fn upgrade(&self, key: &Key) -> Option<Arc<Fetch>> {
        running(&self.upgrades, key)
    }

    /// The running fetch the queue entry `play` plays through: the song's live one, or one that
    /// another entry's opening displaced while this entry still read it.
    fn by_play(&self, key: &Key, play: &str) -> Option<Arc<Fetch>> {
        self.live(key).filter(|f| f.has_play(play)).or_else(|| {
            let side = self.side.lock().ok()?;
            side.iter()
                .find(|f| self::key(f) == *key && f.has_play(play) && (!f.now().ended() || f.waited_on()))
                .cloned()
        })
    }

    /// The fetch a control for the entry `play` acts on: that entry's own (`Err` when the song
    /// has fetches but none of them is this entry's), or the song's live one for a caller with no
    /// entry. Controls act on the fetch returned here and no other looked up later.
    fn checked(&self, key: &Key, play: Option<&str>) -> Result<Option<Arc<Fetch>>> {
        match play.filter(|p| !p.is_empty()) {
            None => Ok(self.live(key)),
            Some(play) => match self.by_play(key, play) {
                Some(f) => Ok(Some(f)),
                None if self.live(key).is_none() => Ok(None),
                None => Err(Error::Conflict("another play of this song owns its stream now".into())),
            },
        }
    }

    /// The listener's entry stops: its own fetch lets go, another entry's never does.
    pub fn stop_play(&self, track: &TrackId, profile: &StreamProfile, play: Option<&str>) {
        let key: Key = (track.clone(), profile.clone());
        let Some(play) = play.filter(|p| !p.is_empty()) else {
            return self.stop_streaming(track, profile);
        };
        // An entry's transfer can change hands between the lookup and the release (an adoption or
        // a hand-over moves its membership): the release then finds it absent and looks again,
        // so the stop reaches the fetch that carries the entry now. `by_play` and `release_play`
        // ask the same membership, so a release finds the entry absent only because a move happened
        // in between: every turn follows one, and a stop is never dropped.
        loop {
            let Some(f) = self.by_play(&key, play) else {
                return;
            };
            match f.release_play(play) {
                Release::Last => return self.stop_fetch(&key, &f),
                Release::Left => return,
                Release::Absent => {}
            }
        }
    }

    /// The upgrade running beside `f`: one of another recording sharing the id is let go, never
    /// raced, offered or handed over for `f`'s song.
    fn upgrade_for(&self, f: &Fetch) -> Option<Arc<Fetch>> {
        let u = self.upgrade(&key(f))?;
        if beside_of(&u, f) {
            return Some(u);
        }
        self.forget(&u);
        None
    }

    /// The rules `f` fetches by: the hub's, with its own streaming profile.
    fn rules_of(&self, f: &Fetch) -> Rules {
        self.rules.get().with_stream(&f.profile)
    }

    /// Where the better copy for what plays under `key` is kept: the key of the fetch playing
    /// there, which is another profile's when this device joined it.
    fn lane(&self, key: &Key) -> Key {
        self.live(key).map_or_else(|| key.clone(), |f| self::key(&f))
    }

    /// The live fetch of `lane`'s song and profile, whichever devices play it: under its own key,
    /// or only under the key of a device of another preset that joined it.
    fn playing_in(&self, lane: &Key) -> Option<Arc<Fetch>> {
        let live = self.live.lock().ok()?;
        live.values()
            .find(|f| self::key(f) == *lane && !matches!(f.now().status, Status::Failed | Status::Cancelled))
            .cloned()
    }

    /// The profiles of every device playing `f` (each key the live map keeps it under), its own
    /// when none does.
    fn profiles_playing(&self, f: &Fetch) -> Vec<StreamProfile> {
        let mut profiles: Vec<StreamProfile> = self
            .live
            .lock()
            .map(|l| {
                l.iter()
                    .filter(|(_, other)| std::ptr::eq(Arc::as_ptr(other), f))
                    .map(|((_, p), _)| p.clone())
                    .collect()
            })
            .unwrap_or_default();
        if profiles.is_empty() {
            profiles.push(f.profile.clone());
        }
        profiles
    }

    /// Whether the live map keeps `f` under any key but `but`.
    fn kept_elsewhere(&self, f: &Arc<Fetch>, but: &Key) -> bool {
        self.live
            .lock()
            .is_ok_and(|l| l.iter().any(|(k, other)| k != but && Arc::ptr_eq(other, f)))
    }

    /// The running fetches of the song `track` in `map`, whatever their profile, each once. A
    /// fetch of the same id under other facts (another length, edition) is another recording's,
    /// never one to join or to read copies from; `of_id` is for what only names the id.
    fn of_song(map: &Mutex<HashMap<Key, Arc<Fetch>>>, track: &Track) -> Vec<Arc<Fetch>> {
        Self::of_id(map, &track.id)
            .into_iter()
            .filter(|f| same_recording(f, track))
            .collect()
    }

    fn of_id(map: &Mutex<HashMap<Key, Arc<Fetch>>>, track: &TrackId) -> Vec<Arc<Fetch>> {
        let Ok(m) = map.lock() else { return Vec::new() };
        let mut found: Vec<Arc<Fetch>> = Vec::new();
        for ((t, _), f) in m.iter() {
            if t == track
                && !matches!(f.now().status, Status::Failed | Status::Cancelled)
                && !found.iter().any(|g| Arc::ptr_eq(g, f))
            {
                found.push(f.clone());
            }
        }
        found
    }

    /// A running fetch of `track` by another profile than `key`'s that a device of `key`'s
    /// plays rather than fetching its own: on the copy it picked, else on a copy that suits its
    /// profile (`policy::suits`) or that its own fetch would take first anyway.
    fn joinable_elsewhere(
        &self,
        track: &Track,
        key: &Key,
        pick: Option<&SourceRef>,
        (evidence, play): (Option<&SourceRef>, Option<&str>),
    ) -> Option<Arc<Fetch>> {
        let profile = &key.1;
        let first = || {
            let rules = self.rules.get().with_stream(profile);
            let (copies, _) = usable(self.sources.ordered(track, &rules, Purpose::Stream));
            first_choice(&copies, profile, track.duration).map(|r| r.source.source_ref())
        };
        Self::of_song(&self.live, track).into_iter().find(|f| {
            // One transfer is one recording's and one queue entry's: another recording of the id,
            // or a play that carries other evidence, is never joined.
            if !same_recording(f, track)
                || !same_entry(f, evidence, play)
                || f.closed()
                || play.is_some_and(|p| f.refused_for(p))
            {
                return false;
            }
            let p = f.now();
            let Some(s) = p.source.as_ref().filter(|_| f.profile != *profile && !p.ended()) else {
                return false;
            };
            match pick {
                Some(pick) => s.is(pick),
                None => policy::suits(profile, s, track.duration) || first().is_some_and(|c| s.is(&c)),
            }
        })
    }

    /// The copies other fetches of `f`'s song are transferring now, whatever their profile or
    /// queue entry: `f` takes none of them, so a source has one writer and one copy never
    /// downloads twice at once.
    fn held_elsewhere(&self, f: &Fetch) -> Vec<SourceRef> {
        [&self.live, &self.upgrades]
            .into_iter()
            .flat_map(|map| Self::of_song(map, &f.track))
            .filter(|other| !std::ptr::eq(Arc::as_ptr(other), f) && !other.now().ended())
            .filter_map(|other| other.now().source.map(|s| s.source_ref()))
            .collect()
    }

    /// Every fetch in both maps.
    fn all(&self) -> Vec<Arc<Fetch>> {
        let mut all: Vec<Arc<Fetch>> = [&self.live, &self.upgrades]
            .iter()
            .filter_map(|m| m.lock().ok().map(|m| m.values().cloned().collect::<Vec<_>>()))
            .flatten()
            .collect();
        // Fetches beside the player's (a displaced entry's, a save's) are as running as any.
        all.extend(self.side.lock().map(|s| s.clone()).unwrap_or_default());
        all
    }

    fn forget(&self, f: &Arc<Fetch>) {
        for map in [&self.live, &self.upgrades] {
            if let Ok(mut m) = map.lock() {
                m.retain(|_, other| !Arc::ptr_eq(other, f));
            }
        }
        if let Ok(mut side) = self.side.lock() {
            side.retain(|other| !Arc::ptr_eq(other, f));
        }
    }

    /// The fetch the player reads: the running one, the cached file, or a new transfer.
    /// `pick` (the source picker's choice, mid-song or answering `ask`) replaces a running fetch
    /// from another peer.
    ///
    /// One opening at a time: two at once (a browser's audio element asking for another range,
    /// another device) each found no fetch running and started their own. Start fast's race then
    /// handed the song to Soulseek's copy as the first one's, and the player, following the
    /// second, dropped every event of the copy playing: it showed what had arrived frozen and
    /// kept seeks that never landed (2026-11-08).
    ///
    /// `profile` is the asking device's preset's (ADR-0017): what everything fetched for this
    /// opening streams by.
    #[cfg(test)]
    pub async fn stream(&self, track: Track, pick: Option<SourceRef>, profile: &StreamProfile) -> Result<Arc<Fetch>> {
        self.stream_entry(
            track,
            Opening {
                pick,
                ..Opening::default()
            },
            profile,
        )
        .await
    }

    #[cfg(test)]
    pub async fn stream_result(&self, track: Track, pick: SourceRef, profile: &StreamProfile) -> Result<Arc<Fetch>> {
        let entry = crate::fetch::Opening {
            evidence: Some(pick),
            ..Opening::default()
        };
        self.stream_entry(track, entry, profile).await
    }

    /// `stream` for a queue entry the player names (`play`): its range requests carry the same
    /// `play`, so they join its play and no other entry's.
    pub async fn stream_entry(&self, track: Track, entry: Opening, profile: &StreamProfile) -> Result<Arc<Fetch>> {
        let _turn = self.opening.lock().await;
        self.open(track, entry, profile).await
    }

    async fn open(&self, track: Track, entry: Opening, profile: &StreamProfile) -> Result<Arc<Fetch>> {
        let Opening {
            pick,
            evidence,
            play,
            job,
        } = entry;
        let rules = self.rules.get().with_stream(profile);
        let mode = rules.youtube.mode;
        let key: Key = (track.id.clone(), profile.clone());
        // An Ask is answered once: the fetch its answer opened keeps the asking job for the
        // player's later byte requests, which name the same copy, and a second answer to that job
        // naming another copy is refused, never acted on.
        if let (Some(job), Some(pick), Some(play)) = (&job, &pick, &play)
            && let Some(answered) = self.by_play(&key, play).filter(|f| f.answers.get() == Some(job))
            && answered
                .picked_copy
                .get()
                .is_some_and(|first| first.user != pick.user || first.path != pick.path)
        {
            return Err(Error::Conflict("that question was already answered".into()));
        }
        // The listener picked the better copy already on its way: that fetch plays, when it is
        // this recording's (another recording of the id may have left an upgrade behind).
        if let Some(copy) = &pick
            && self.upgrade_of(&key, copy).is_some_and(|u| same_recording(&u, &track))
        {
            let f = self.adopt(&track.id, profile, copy, true, play.as_deref(), job.as_deref())?;
            self.cache.touch(&track.id).await?;
            return Ok(f);
        }
        // An upgrade another recording of this id left behind must not race or be offered here.
        if let Some(stale) = self.upgrade(&self.lane(&key)).filter(|u| !same_recording(u, &track)) {
            self.forget(&stale);
        }
        // An entry another entry's opening displaced from `live` while it still read its fetch
        // goes on with that fetch: its range requests keep their own bytes and events.
        if let Some(own) = play
            .as_deref()
            .and_then(|p| self.by_play(&key, p))
            .filter(|own| self.live(&key).is_none_or(|live| !Arc::ptr_eq(&live, own)))
            && pick.is_none()
            && same_recording(&own, &track)
            && same_entry(&own, evidence.as_ref(), play.as_deref())
        {
            want(&own, |w| w.streaming = true);
            self.cache.touch(&track.id).await?;
            self.bus.publish("stream", self.player_event(&own, &own.now()));
            return Ok(own);
        }
        let live = match self.live(&key) {
            // A play's selected file belongs to its queue entry, whose stream address carries it on
            // every range request. A request that carries another file or none is another entry's
            // (a replay, the same song through an album): it never borrows the play's bytes. An
            // entry still reading the fetch keeps it, beside the new one (`side`); only an
            // unread one is let go.
            Some(f) if !same_recording(&f, &track) || !same_entry(&f, evidence.as_ref(), play.as_deref()) => {
                if f.waited_on() && f.play.get().is_some() {
                    self.displace(&key, &f);
                } else {
                    self.let_go(&key, &f);
                }
                None
            }
            Some(f) if pick.is_none() && self.superseded(&f).await? => {
                self.forget(&f);
                None
            }
            other => other,
        };
        // An entry that said No to this fetch's copy never rejoins it: its reopen takes the next
        // copy. When other entries share the transfer it is passed over, never cancelled for them.
        let passed_over = |f: &Arc<Fetch>| {
            play.as_deref()
                .is_some_and(|p| f.refused_for(p) && f.plays().iter().any(|other| other != p))
        };
        // It moves to the side list, running on for the entries still reading it, which find it by
        // their play ids; left in `live` it would be overwritten by the refusing entry's own fetch
        // and lost to every Stop and to their seeks.
        let live = live.filter(|f| {
            let over = passed_over(f);
            if over {
                self.displace(&key, f);
            }
            !over
        });
        if let Some(f) = live {
            let current = f.now().source.map(|s| s.source_ref());
            // A copy in a format streaming switched off (a save's, or one cached before the
            // switch) isn't joined: only the listener's own pick of it plays (`policy::allowed`).
            // One another preset's fetch moved to (a fallback) is joined only while it suits
            // this device's.
            let joined = f.profile != *profile;
            let left_out = pick.is_none()
                && !f.picked.load(Ordering::Relaxed)
                && f.now().source.is_some_and(|s| match joined {
                    true => !policy::suits(profile, &s, track.duration),
                    false => !policy::allowed(profile, &s),
                });
            // The pick this fetch started with is this fetch, though it fell back to another peer
            // since: the player reopens the song after every fallback with its pick still in the
            // address, and replacing the fetch then started the stalled peer again, in a loop.
            let started_with = pick.is_some() && pick.as_ref() == f.picked_copy.get();
            let refused = play.as_deref().is_some_and(|p| f.refused_for(p));
            if left_out || refused {
                self.let_go(&key, &f);
            } else if pick.is_none() || pick == current || started_with {
                // Start fast: a preload still waiting for a peer becomes the upgrade, and
                // YouTube starts the song below.
                // A fetch that steps aside becomes the song's upgrade and belongs to no queue
                // position: the entry joins it only when it stays, so every position has one owner.
                if !(pick.is_none() && mode == Mode::StartFast && self.make_way(&f)) {
                    // An entry that stopped as this one arrived closed the fetch: it is no one's now.
                    if play.as_deref().is_none_or(|p| f.join_play(p)) {
                        want(&f, |w| w.streaming = true);
                        self.cache.touch(&track.id).await?;
                        // Every opening tells the player where the song stands now: a preload or save
                        // it joins, and equally a song it streamed before (a replay, a reload). A
                        // finished transfer sends nothing more, so without this the player only
                        // knows what it buffered itself and refuses to seek past it.
                        self.bus.publish("stream", self.player_event(&f, &f.now()));
                        self.better_later(&f);
                        return Ok(f);
                    }
                    self.forget(&f);
                }
            } else {
                self.let_go(&key, &f);
            }
        }
        // Another preset's fetch of the song, on the copy this device picked or one that suits
        // its preset: it plays here too, so the copy crosses the network once.
        if let Some(f) = self
            .joinable_elsewhere(&track, &key, pick.as_ref(), (evidence.as_ref(), play.as_deref()))
            .filter(|f| play.as_deref().is_none_or(|p| f.join_play(p)))
        {
            if let Ok(mut live) = self.live.lock() {
                live.insert(key, f.clone());
            }
            want(&f, |w| w.streaming = true);
            self.cache.touch(&track.id).await?;
            self.bus.publish("stream", self.player_event(&f, &f.now()));
            return Ok(f);
        }
        let cached = match &pick {
            Some(copy) => match self.cache.finished(&track.id, copy).await? {
                Some(entry) if self.cache.certified(&track, copy).await? => Some(entry),
                _ => None,
            },
            None => self.best_cached(&track, Purpose::Stream, &rules).await?,
        }
        .filter(|e| mode != Mode::Off || !youtube::is_youtube(&e.source));
        let f = match cached {
            // The bytes are here, so the profile's `below` rule doesn't hold them back; the
            // player still learns which copy it is, and whether it's below the minimum.
            Some(entry) => {
                let on_youtube = youtube::is_youtube(&entry.source);
                let playing = entry.source.clone();
                let f = self.cached(track.clone(), entry, profile).await?;
                f.picked.store(pick.is_some(), Ordering::Relaxed);
                if let Some(file) = &evidence {
                    f.add_evidence(file);
                }
                if let Some(play) = &play {
                    let _ = f.play.set(play.clone());
                }
                if let Some(pick) = &pick {
                    let _ = f.picked_copy.set(pick.clone());
                }
                if let Some(job) = &job {
                    let _ = f.answers.set(job.clone());
                }
                want(&f, |w| w.streaming = true);
                self.bus.publish("stream", self.player_event(&f, &f.now()));
                if on_youtube && mode == Mode::StartFast {
                    self.upgrade_later(
                        track,
                        playing,
                        Instant::now(),
                        profile,
                        (&f.evidence(), f.play.get().map(String::as_str)),
                    )
                    .await?;
                }
                self.better_later(&f);
                return Ok(f);
            }
            None => self.start(
                track,
                Opening {
                    pick,
                    evidence,
                    play,
                    job,
                },
                Purpose::Stream,
                Want::default(),
                Slot::Live,
                profile,
            ),
        };
        want(&f, |w| w.streaming = true);
        Ok(f)
    }

    /// Another entry opens the song while `f`'s entry still reads it: `f` leaves `live` for the
    /// side list, running on for its own entry, which finds it again by its play id.
    fn displace(&self, key: &Key, f: &Arc<Fetch>) {
        if let Ok(mut live) = self.live.lock() {
            live.retain(|k, other| k != key || !Arc::ptr_eq(other, f));
        }
        if let Ok(mut side) = self.side.lock() {
            side.retain(|other| !other.now().ended() || other.waited_on());
            side.push(f.clone());
        }
    }

    /// The device playing under `key` lets go of `f` (it switched copy, or `f`'s copy doesn't
    /// suit it): another preset's device still playing `f` keeps it; otherwise it is replaced.
    fn let_go(&self, key: &Key, f: &Arc<Fetch>) {
        if self.kept_elsewhere(f, key) {
            if let Ok(mut live) = self.live.lock() {
                live.remove(key);
            }
            return;
        }
        self.replace(f);
    }

    /// A copy that has played through while a better one arrived beside it (`best_cached`, the
    /// policy's order): asking for the song now is a later play, which takes the better one,
    /// whatever either's source. Within the song's length (and a minute) it is the same play
    /// seeking, which never jumps to another file.
    async fn superseded(&self, f: &Arc<Fetch>) -> Result<bool> {
        let length = i64::from(f.track.duration.unwrap_or(600));
        let played_out = f.now().status == Status::Done
            && f.readers.load(Ordering::Relaxed) == 0
            && lull_core::now() - f.started > length + 60
            && want(f, |w| w.saving == 0);
        if !played_out {
            return Ok(false);
        }
        let cached = self.best_cached(&f.track, Purpose::Stream, &self.rules_of(f)).await?;
        Ok(cached.is_some_and(|e| !holds(f, &e.source)))
    }

    /// Start fast: a preload still waiting for a Soulseek peer steps out of the player's way
    /// and carries on as the song's upgrade. False when it has bytes coming, is on YouTube
    /// already, or someone else needs it.
    fn make_way(&self, f: &Arc<Fetch>) -> bool {
        let waiting = matches!(f.now().status, Status::Finding | Status::Queued | Status::Fallback);
        let aside = waiting
            && f.purpose == Purpose::Stream
            && !f.on_youtube.load(Ordering::Relaxed)
            && want(f, |w| w.prefetch_only());
        if !aside || self.upgrade_for(f).is_some() {
            return false;
        }
        if let (Ok(mut live), Ok(mut upgrades)) = (self.live.lock(), self.upgrades.lock()) {
            live.retain(|_, other| !Arc::ptr_eq(other, f));
            upgrades.insert(key(f), f.clone());
            return true;
        }
        false
    }

    /// Start fast, with a cached YouTube copy playing: fetches Soulseek's copy in the background,
    /// for this play and later ones, unless one is running or a Soulseek copy is already cached.
    /// With "Switch to a better copy" on it is the better copy by the streaming profile (within
    /// its cap), so the player can move to it mid-song; off, the saving profile's, for later
    /// plays and saves. Either way it runs on when the player moves on.
    async fn upgrade_later(
        &self,
        track: Track,
        playing: SourceRef,
        since: Instant,
        profile: &StreamProfile,
        (evidence, play): (&[SourceRef], Option<&str>),
    ) -> Result<()> {
        if self.upgrade(&(track.id.clone(), profile.clone())).is_some() {
            return Ok(());
        }
        let rules = self.rules.get().with_stream(profile);
        let cached = self.best_cached(&track, Purpose::Save, &rules).await?;
        if cached.is_some_and(|e| !youtube::is_youtube(&e.source)) {
            return Ok(());
        }
        let bar = self.bar(&track, &playing, Vec::new());
        let (purpose, bar) = match bar {
            Some(bar) if rules.switch_to_better => (Purpose::Stream, Some(bar)),
            _ => (Purpose::Save, None),
        };
        if let Some(f) = self.start_upgrade(track, purpose, bar, since, Beside::StartFast, (profile, evidence, play)) {
            tracing::info!(track = %f.track.id, job = f.job_id, "fetching Soulseek's copy while YouTube plays");
        }
        Ok(())
    }

    /// The player streams `f`: when the policy knows a copy worth switching to from the one
    /// playing (`policy::better`, whatever either's source), it is fetched beside it, out of its way, so the player can switch to it seamlessly (and later
    /// plays and saves have it). Not when the listener picked the copy playing. When none is
    /// known, the copy playing fails the streaming minimum and the song hasn't been searched
    /// during this play, the upgrade searches again.
    fn better_later(&self, f: &Fetch) {
        let rules = self.rules_of(f);
        let p = f.now();
        let Some(playing) = p.source.as_ref() else {
            return;
        };
        if !rules.switch_to_better
            || f.purpose != Purpose::Stream
            || f.picked.load(Ordering::Relaxed)
            || f.raced.load(Ordering::Relaxed)
            || !want(f, |w| w.streaming)
        {
            return;
        }
        let duration = f.track.duration;
        let avoid = p.failed_peers.iter().map(|failed| failed.peer.clone()).collect();
        let Some(bar) = self.bar(&f.track, &playing.source_ref(), avoid) else {
            return;
        };
        if let Some(u) = self.upgrade_for(f) {
            let up = u.now();
            let better = up
                .source
                .as_ref()
                .is_none_or(|s| policy::switch_to(&rules.stream, s, &bar.playing, duration));
            if !up.ended() || better {
                return;
            }
            // Start fast's copy, finished and no better than the one playing: it is in the cache
            // for later plays, and out of the way of a better one.
            self.forget(&u);
        }
        let known = self.sources.ordered(&f.track, &rules, Purpose::Stream);
        let worth = !policy::better(&rules.stream, self.sources.preferred(), known, &bar, duration).is_empty();
        if worth || (p.below && !self.sources.searched_since(&f.track, f.opened)) {
            // One race per play (ADR-0018): it runs once, and the song stays on its copy after.
            f.raced.store(true, Ordering::Relaxed);
            if let Some(u) = self.start_upgrade(
                f.track.clone(),
                Purpose::Stream,
                Some(bar),
                f.opened,
                Beside::Better,
                (&f.profile, &f.evidence(), f.play.get().map(String::as_str)),
            ) {
                tracing::debug!(track = %u.track.id, job = u.job_id, "fetching a better copy beside the one playing");
            }
        }
    }

    /// What a better copy has to beat: the copy `playing`, as known (a peer's from its search,
    /// YouTube's from its own facts), and the peers that failed this play.
    fn bar(&self, track: &Track, playing: &SourceRef, avoid: Vec<String>) -> Option<Bar> {
        let playing = self
            .sources
            .get(track, playing)
            .or_else(|| bare_source(playing, track.duration))?;
        Some(Bar { playing, avoid })
    }

    /// Whether a preload should fetch the song although a copy is cached: the policy knows a copy
    /// worth switching to from it (`policy::better`; with switching to better copies on).
    pub fn better_than_cached(&self, track: &Track, cached: &SourceRef, profile: &StreamProfile) -> bool {
        let rules = self.rules.get().with_stream(profile);
        let Some(bar) = self.bar(track, cached, Vec::new()) else {
            return false;
        };
        let known = self.sources.ordered(track, &rules, Purpose::Stream);
        rules.switch_to_better
            && !policy::better(&rules.stream, self.sources.preferred(), known, &bar, track.duration).is_empty()
    }

    /// The better copy on its way for what plays under `key`, when it is `copy`.
    fn upgrade_of(&self, key: &Key, copy: &SourceRef) -> Option<Arc<Fetch>> {
        let lane = self.lane(key);
        let playing = self.live(key)?;
        // An upgrade left under the same id by another recording is no better copy of this play.
        self.upgrade(&lane).filter(|u| holds(u, copy) && beside_of(u, &playing))
    }

    /// The fetch holding `copy` of the song, playing for the device of `profile` or on its way
    /// beside it: what `GET /api/stream/{id}/copy` serves, changing nothing.
    pub fn copy(
        &self,
        track: &TrackId,
        profile: &StreamProfile,
        copy: &SourceRef,
        play: Option<&str>,
        job: Option<&str>,
    ) -> Result<Arc<Fetch>> {
        let key: Key = (track.clone(), profile.clone());
        let base = self.checked(&key, play)?;
        base.clone()
            .filter(|f| holds(f, copy) && offered_as(f, job))
            .or_else(|| {
                self.upgrade_of(&key, copy)
                    .filter(|u| base.as_ref().is_none_or(|b| beside_of(u, b)))
                    .filter(|u| offered_as(u, job))
            })
            .ok_or_else(|| Error::NotFound("that copy isn't playing or on its way; search again".into()))
    }

    /// The player switched to the better copy on its way (seamlessly, or the listener picked
    /// it): that fetch becomes the song's live one, for every device playing the one it
    /// replaces, and the copy it replaces stops once the response still playing it has ended.
    pub fn adopt(
        &self,
        track: &TrackId,
        profile: &StreamProfile,
        copy: &SourceRef,
        picked: bool,
        play: Option<&str>,
        job: Option<&str>,
    ) -> Result<Arc<Fetch>> {
        let key: Key = (track.clone(), profile.clone());
        let base = self.checked(&key, play)?;
        let lane = self.lane(&key);
        let u = self
            .upgrade_of(&key, copy)
            .filter(|u| base.as_ref().is_none_or(|b| beside_of(u, b)))
            .filter(|u| offered_as(u, job))
            .ok_or_else(|| Error::Conflict("that copy is no longer on its way".into()))?;
        let old = {
            let (Ok(mut live), Ok(mut upgrades)) = (self.live.lock(), self.upgrades.lock()) else {
                return Err(Error::internal("the fetch maps are poisoned"));
            };
            // The fetch the play was checked against is still the song's live one: a different
            // entry's fetch that took its place in between is never swapped for this entry's.
            if let Some(base) = &base
                && live.get(&key).is_some_and(|now| !Arc::ptr_eq(now, base))
            {
                return Err(Error::Conflict("another play of this song owns its stream now".into()));
            }
            // The upgrade the play was offered is still the one on the lane: a successor's
            // that took its place is never adopted for this play.
            if !upgrades.get(&lane).is_some_and(|installed| Arc::ptr_eq(installed, &u)) {
                return Err(Error::Conflict("that copy is no longer on its way".into()));
            }
            upgrades.retain(|_, other| !Arc::ptr_eq(other, &u));
            let old = live.insert(key, u.clone());
            // A choice is one entry's: entries still playing the old copy keep it (it moves to the
            // side list for them), and only the choosing entry follows to the better one. The
            // entries move before the lock is let go, so a Stop never finds neither fetch its own.
            let others = old
                .as_ref()
                .filter(|o| !Arc::ptr_eq(o, &u))
                .is_some_and(|o| u.take_entries(o, play.filter(|p| !p.is_empty())));
            if let Some(old) = old.as_ref().filter(|_| !others) {
                for other in live.values_mut().filter(|other| Arc::ptr_eq(other, old)) {
                    *other = u.clone();
                }
            }
            (old, others)
        };
        let (old, others) = old;
        u.picked.store(picked, Ordering::Relaxed);
        u.racing.store(false, Ordering::Relaxed);
        // One switch per play: no other race runs for this song now (ADR-0018).
        u.raced.store(true, Ordering::Relaxed);
        want(&u, |w| w.streaming = true);
        let old = old.filter(|o| !Arc::ptr_eq(o, &u));
        // The player follows this job from now on: its events name the one it replaces, which
        // the player was following, so none of them is taken for another fetch's.
        if let Some(old) = &old {
            let _ = u.replaces.set(old.job_id.clone());
        }
        if !picked && let Some(s) = u.now().source {
            let note = format!("switched to {} from {}", s.facts.format, s.user);
            self.update(&u, |p| p.note = Some(note));
        }
        if let Some(old) = old {
            if others {
                if let Ok(mut side) = self.side.lock() {
                    side.push(old);
                }
            } else {
                self.retire(old);
            }
        }
        tracing::info!(track = %track, job = u.job_id, picked, "the player switched to the better copy");
        self.bus.publish("stream", self.player_event(&u, &u.now()));
        Ok(u)
    }

    /// The player couldn't switch to the better copy on its way (`why`): the copy's job says so,
    /// for Activity, and it plays from the next play. Nothing else changes.
    pub fn not_switched(
        &self,
        track: &TrackId,
        profile: &StreamProfile,
        copy: &SourceRef,
        why: NotSwitched,
        play: Option<&str>,
        job: Option<&str>,
    ) -> Result<()> {
        let key: Key = (track.clone(), profile.clone());
        let base = self.checked(&key, play)?;
        let u = self
            .upgrade_of(&key, copy)
            .filter(|u| base.as_ref().is_none_or(|b| beside_of(u, b)))
            .filter(|u| offered_as(u, job))
            .ok_or_else(|| Error::Conflict("that copy is no longer on its way".into()))?;
        let note = format!("not switched to mid-song: {}; it plays from the next play", why.words());
        tracing::info!(track = %track, job = u.job_id, note, "the player didn't switch to the better copy");
        self.update(&u, |p| p.note = Some(note));
        Ok(())
    }

    /// The `stream` event for the song's live fetch: what the player follows.
    pub fn event(&self, f: &Fetch) -> serde_json::Value {
        self.player_event(f, &f.now())
    }

    /// The copy the player switched away from: a save completing it carries on out of the
    /// player's way; otherwise it stops once nothing reads it (the player lets go of the
    /// response that played it right after the switch).
    fn retire(&self, old: Arc<Fetch>) {
        let saving = want(&old, |w| {
            w.streaming = false;
            w.saving
        });
        if saving > 0 {
            if let Ok(mut upgrades) = self.upgrades.lock() {
                upgrades.entry(key(&old)).or_insert(old);
            }
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let unread = async {
                loop {
                    // Created before looking: a response ending in between still wakes it.
                    let woken = old.unread.notified();
                    if old.readers.load(Ordering::Relaxed) == 0 {
                        return;
                    }
                    woken.await;
                }
            };
            let _ = tokio::time::timeout(RETIRE_WAIT, unread).await;
            if want(&old, |w| w.unwanted()) {
                this.cancel_fetch(&old);
            }
        });
    }

    /// The song's live fetch, while the player streams it and `f` is the better copy on its
    /// way beside it.
    fn played_beside(&self, f: &Fetch) -> Option<Arc<Fetch>> {
        let beside = self
            .upgrades
            .lock()
            .ok()?
            .get(&key(f))
            .is_some_and(|u| std::ptr::eq(Arc::as_ptr(u), f));
        let live = self.playing_in(&key(f))?;
        (beside && want(&live, |w| w.streaming)).then_some(live)
    }

    /// The `stream` event for the song the player streams, with the better copy on its way
    /// when the player may switch to it.
    fn player_event(&self, f: &Fetch, p: &Progress) -> serde_json::Value {
        let mut event = stream_event(f, p);
        if let Some(offer) = self.offer(f, p) {
            event["upgrade"] = offer;
        }
        event
    }

    /// The better copy the player may switch to mid-song: switching is on, the listener didn't
    /// pick the copy playing, and the copy on its way is worth switching to (`policy::switch_to`)
    /// by the profile of every device playing it: one event goes to them all.
    fn offer(&self, f: &Fetch, p: &Progress) -> Option<serde_json::Value> {
        if !self.rules.get().switch_to_better || f.picked.load(Ordering::Relaxed) {
            return None;
        }
        let playing = p.source.as_ref()?.source_ref();
        let u = self.upgrade(&key(f)).filter(|u| beside_of(u, f))?;
        let up = u.now();
        // A better copy raced for is offered once a lane has won, never while lanes race.
        if u.bar.is_some() && !u.won.load(Ordering::Relaxed) {
            return None;
        }
        let duration = f.track.duration;
        let bar = self.bar(&f.track, &playing, Vec::new())?;
        let profiles = self.profiles_playing(f);
        let s = up.source.as_ref().filter(|s| {
            !s.is(&playing)
                && profiles
                    .iter()
                    .all(|profile| policy::switch_to(profile, s, &bar.playing, duration))
        })?;
        Some(json!({
            "peer": s.user,
            "path": s.path,
            "format": s.facts.format,
            "status": stream_status(up.status),
            "received": up.received(),
            "size": up.size(),
            "ready": u.won.load(Ordering::Relaxed) || upgrade_ready(&up, duration),
            "jobId": u.job_id,
        }))
    }

    /// The song's best finished copy in the cache by `purpose`'s profile in `rules` (none of
    /// YouTube's while YouTube is off, nor for streaming one in a format it switched off): what a
    /// later play (`policy::cached_key`, any source alike) or a save (passing the saving minimum,
    /// then its order) takes. A copy fetched for another preset is one more cached copy.
    pub async fn best_cached(&self, track: &Track, purpose: Purpose, rules: &Rules) -> Result<Option<Entry>> {
        let duration = track.duration;
        let mut entries = self.cache.complete(&track.id).await?;
        let mut validated = Vec::with_capacity(entries.len());
        for entry in entries {
            // The listing vouches for the bytes only when it describes this very file: the same
            // peer and path with another size is another file that reused the name.
            if let Some(listed) = self
                .sources
                .get(track, &entry.source)
                .filter(|s| s.size == entry.source.size)
            {
                self.cache.certify_listed(track, &listed).await?;
            }
            if self.cache.certified(track, &entry.source).await? {
                validated.push(entry);
            }
        }
        entries = validated;
        entries.retain(|e| rules.youtube.mode != Mode::Off || !youtube::is_youtube(&e.source));
        // A copy no listing describes now (a restart) keeps the length tier its accepting listing
        // gave it: with only its name to go by it would read as one with no length.
        let mut agreed = std::collections::HashSet::new();
        for e in &entries {
            if self.cache.length_agreed(track, &e.source).await? {
                agreed.insert(e.source.clone());
            }
        }
        let known = |e: &Entry| {
            self.sources.get(track, &e.source).or_else(|| {
                bare_source(&e.source, duration).map(|mut s| {
                    if agreed.contains(&e.source) {
                        s.length = duration;
                    }
                    s
                })
            })
        };
        if purpose == Purpose::Stream {
            entries.retain(|e| known(e).is_none_or(|s| policy::allowed(&rules.stream, &s)));
        }
        let best = match purpose {
            Purpose::Stream => best_first(entries, |e| {
                known(e).map(|s| policy::cached_key(&rules.stream, self.sources.preferred(), &s, duration))
            }),
            Purpose::Save => {
                let ordered = self.sources.ordered(track, rules, purpose);
                best_first(entries, |e| {
                    let meets = known(e).is_some_and(|s| s.meets(rules.minimum(purpose), duration));
                    let at = ordered.iter().position(|r| r.source.is(&e.source));
                    // The length tier comes before listing place, as rank-last has it for automatic
                    // picks: a listed copy by its listing's length, an unlisted one by the tier its
                    // accepting listing gave it (`known` carries that).
                    let lengthless = known(e).is_none_or(|s| policy::lengthless(&s, duration));
                    (!meets, lengthless, at.unwrap_or(usize::MAX))
                })
            }
        };
        Ok(best.into_iter().next())
    }

    /// The upgrade is no longer wanted (YouTube didn't start the song after all, and the
    /// player's fetch looks for a Soulseek copy itself), unless a save is completing it.
    fn drop_upgrade(&self, played: &Fetch) {
        // Only the upgrade beside this play's own fetch: the lane's slot may already hold the
        // next entry's upgrade, which this play never owned.
        if let Some(f) = self.upgrade(&key(played))
            && beside_of(&f, played)
            && want(&f, |w| w.saving == 0)
        {
            self.cancel_fetch(&f);
        }
    }

    /// Warms a song's YouTube copy (the match and its extraction) within `max_kbps`, so start
    /// fast starts it at once.
    pub fn warm(&self, track: Track, max_kbps: u32) {
        let youtube = self.youtube.clone();
        tokio::spawn(async move {
            if let Err(e) = youtube.find_later(&track, YoutubeWant::Stream { max_kbps }).await {
                tracing::debug!(error = %e, track = %track.id, "warming a YouTube copy");
            }
        });
    }

    /// Preloads a song a device of `profile` listed: a fetch that publishes no `stream` events
    /// and leaves once finished, so its file is evictable like any other. A live fetch is just
    /// marked; a running upgrade, or another preset's fetch on a copy that suits this one, is the
    /// preload.
    pub fn prefetch(&self, track: Track, profile: &StreamProfile) -> Arc<Fetch> {
        let key: Key = (track.id.clone(), profile.clone());
        if let Some(f) = self.live(&key) {
            if same_recording(&f, &track) {
                want(&f, |w| w.prefetch = true);
                return f;
            }
            self.let_go(&key, &f);
        }
        if let Some(f) = self
            .upgrade(&key)
            .filter(|u| same_recording(u, &track))
            .or_else(|| self.joinable_elsewhere(&track, &key, None, (None, None)))
        {
            return f;
        }
        let listed = Want {
            prefetch: true,
            ..Want::default()
        };
        self.start(track, Opening::default(), Purpose::Stream, listed, Slot::Live, profile)
    }

    /// Whether the song has a fetch for a device of `profile` (live, an upgrade, or another
    /// preset's on a copy that suits it); a live one is marked as listed for preloading.
    pub fn list_live(&self, track: &Track, profile: &StreamProfile) -> bool {
        let key: Key = (track.id.clone(), profile.clone());
        self.live(&key)
            .filter(|f| same_recording(f, track))
            .inspect(|f| want(f, |w| w.prefetch = true))
            .is_some()
            || self.upgrade(&key).is_some_and(|u| same_recording(&u, track))
            || self.joinable_elsewhere(track, &key, None, (None, None)).is_some()
    }

    /// Preloads no device lists any more (none of their keys in `keep`) are cancelled after a
    /// grace period, unless by then the player streams them, a save needs them or a device lists
    /// them again.
    pub fn unlist(&self, keep: &std::collections::HashSet<Key>) {
        let dropped: Vec<Arc<Fetch>> = match self.live.lock() {
            Ok(live) => {
                let listed = |f: &Arc<Fetch>| live.iter().any(|(k, other)| Arc::ptr_eq(other, f) && keep.contains(k));
                let mut dropped: Vec<Arc<Fetch>> = Vec::new();
                for f in live.values() {
                    if !listed(f)
                        && !dropped.iter().any(|d| Arc::ptr_eq(d, f))
                        && want(f, |w| std::mem::take(&mut w.prefetch))
                    {
                        dropped.push(f.clone());
                    }
                }
                dropped
            }
            Err(_) => return,
        };
        if dropped.is_empty() {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(UNLIST_GRACE).await;
            for f in dropped.iter().filter(|f| want(f, |w| w.unwanted())) {
                this.cancel_fetch(f);
            }
        });
    }

    /// Whether the player's song is still being found or waiting for its first bytes:
    /// preloads hold back until it plays.
    pub fn player_waiting(&self) -> bool {
        self.live.lock().is_ok_and(|l| {
            l.values().any(|f| {
                want(f, |w| w.streaming)
                    && matches!(f.now().status, Status::Finding | Status::Queued | Status::Fallback)
            })
        })
    }

    /// Transfers the song from `source` to the end and returns the finished file, joining a
    /// running fetch or reusing the cached file from that same source. The file comes with a hold
    /// the save keeps until the library has consumed it: eviction and other writers leave it be.
    pub async fn complete(&self, track: Track, source: SourceRef) -> Result<(PathBuf, FileHold)> {
        // Not one waiting for the listener's choice: the save already named its copy. A fetch playing a copy only a search result vouched for is joined only for that very
        // file, and only when matching vouches for it too: a save never keeps bytes on a result's
        // say alone, and never rides a fetch that may still pick some other copy of it.
        let vouched = self.sources.get(&track, &source).is_some();
        // Only a transfer of exactly this copy (peer, path and size) is joined: one still finding
        // may end on another copy, and a size-blind match could be another upload's bytes.
        let joinable = |f: &Arc<Fetch>| {
            let p = f.now();
            let result_only = f.evidence_names(&source) && !vouched;
            p.status != Status::Choosing
                && p.source
                    .as_ref()
                    .is_some_and(|s| s.source_ref() == source && !result_only)
        };
        let running = Self::of_song(&self.live, &track)
            .into_iter()
            .chain(Self::of_song(&self.upgrades, &track))
            .find(joinable);
        let joined = match running {
            Some(f) => Some(f),
            None => match self.cache.finished(&track.id, &source).await? {
                Some(e) if self.cache.certified(&track, &source).await? => {
                    if let Some(hold) = self.hold_recorded(&track, &source, &e.path).await? {
                        return Ok((e.path, hold));
                    }
                    None
                }
                _ => None,
            },
        };
        // A joined transfer that fails for its own reasons says nothing about the named copy: the
        // save then tries that copy alone.
        if let Some(f) = joined
            && let Ok((path, got)) = self.wait_saving(&f).await
            && got.as_ref() == Some(&source)
            && let Some(hold) = self.hold_recorded(&track, &source, &path).await?
        {
            return Ok((path, hold));
        }
        let own = self.start_save(track.clone(), source.clone());
        let (path, got) = self.wait_saving(&own).await?;
        if got.as_ref() != Some(&source) {
            return Err(Error::Conflict("the saved file is not the copy named".into()));
        }
        self.hold_recorded(&track, &source, &path)
            .await?
            .map(|hold| (path, hold))
            .ok_or_else(|| Error::Conflict("the saved file was replaced before the save took it".into()))
    }

    /// A hold on `path`, only when the cache still records exactly that file as `source`'s
    /// finished copy: the hold is taken first, so nothing removes or rewrites the file after the
    /// check, and a file already gone or replaced is no copy to save.
    async fn hold_recorded(
        &self,
        track: &Track,
        source: &SourceRef,
        path: &std::path::Path,
    ) -> Result<Option<FileHold>> {
        let hold = self.cache.hold_file(path);
        let recorded = self
            .cache
            .finished(&track.id, source)
            .await?
            .is_some_and(|e| e.path == path && path.exists());
        Ok(recorded.then_some(hold))
    }

    /// A save's own fetch: out of the player's way, beside the song's live fetch, when the
    /// player is streaming something else. Its profile only places it.
    fn start_save(&self, track: Track, source: SourceRef) -> Arc<Fetch> {
        let (slot, profile) = match Self::of_song(&self.live, &track).first() {
            Some(f) => (Slot::Upgrade, f.profile.clone()),
            None => (Slot::Live, self.rules.get().stream),
        };
        self.start(
            track,
            Opening {
                pick: Some(source),
                ..Opening::default()
            },
            Purpose::Save,
            Want::default(),
            slot,
            &profile,
        )
    }

    /// Holds the fetch for a save until it ends: its file and the copy it came from.
    async fn wait_saving(&self, f: &Arc<Fetch>) -> Result<(PathBuf, Option<SourceRef>)> {
        want(f, |w| w.saving += 1);
        let mut rx = f.progress();
        let ended = rx.wait_for(Progress::ended).await.map(|p| p.clone());
        want(f, |w| w.saving -= 1);
        let p = ended.map_err(|_| Error::internal("transfer ended without a result"))?;
        match (p.status, p.path) {
            (Status::Done, Some(path)) => Ok((path, p.source.map(|s| s.source_ref()))),
            (Status::Cancelled, _) => Err(Error::Conflict("the transfer was cancelled".into())),
            _ => Err(Error::upstream(
                "soulseek",
                p.error.unwrap_or_else(|| "the transfer failed".into()),
            )),
        }
    }

    /// The player switched to another copy: the old fetch stops, unless a save is completing
    /// it; then it runs on for the save, out of the player's way.
    fn replace(&self, f: &Arc<Fetch>) {
        let saving = want(f, |w| {
            w.streaming = false;
            w.saving
        });
        if saving == 0 {
            self.cancel_fetch(f);
        } else if let Ok(mut live) = self.live.lock() {
            live.retain(|_, other| !Arc::ptr_eq(other, f));
        }
    }

    /// The player of `profile` moved on (skip, next): cancel unless a save still needs the song,
    /// a device lists it to preload or another preset's device still plays it. Start fast's
    /// Soulseek copy runs on (it is for later plays and saves); a better copy fetched only for
    /// switching mid-song stops unless a save needs it.
    pub fn stop_streaming(&self, track: &TrackId, profile: &StreamProfile) {
        let key: Key = (track.clone(), profile.clone());
        match self.live(&key) {
            Some(f) => self.stop_fetch(&key, &f),
            None => self.stop_better(&key),
        }
    }

    /// Stops `f`, the fetch a caller resolved and checked, and no other found again by key: a
    /// hand-over between the check and the stop must not turn it into the successor's stop. Only
    /// the live fetch owns the lane's better copy.
    fn stop_fetch(&self, key: &Key, f: &Arc<Fetch>) {
        let is_live = self.live(key).is_some_and(|live| Arc::ptr_eq(&live, f));
        if is_live && self.kept_elsewhere(f, key) {
            if let Ok(mut live) = self.live.lock()
                && live.get(key).is_some_and(|live| Arc::ptr_eq(live, f))
            {
                live.remove(key);
            }
            return;
        }
        if is_live {
            self.stop_better(&self::key(f));
        } else if let Ok(mut side) = self.side.lock() {
            side.retain(|other| !Arc::ptr_eq(other, f));
        }
        let unwanted = want(f, |w| {
            w.streaming = false;
            w.unwanted()
        });
        if unwanted {
            self.cancel_fetch(f);
        }
    }

    /// The better copy fetched only for switching the song playing under `lane` stops, unless a
    /// save needs it.
    fn stop_better(&self, lane: &Key) {
        // A kept queue that started sending runs on for the next play; a mere queue place is left.
        if let Some(u) = self.upgrade(lane)
            && u.beside == Some(Beside::Better)
            && want(&u, |w| w.unwanted())
            && !u.keeps_running.load(Ordering::Relaxed)
        {
            self.cancel_fetch(&u);
        }
    }

    pub fn cancel(&self, job_id: &str) -> Result<()> {
        let f = self
            .by_job(job_id)
            .ok_or_else(|| Error::NotFound(format!("no running transfer {job_id}")))?;
        self.cancel_fetch(&f);
        Ok(())
    }

    /// Runs a failed or cancelled transfer again, from the start of the source list, by the
    /// asking device's `profile`.
    pub fn retry(&self, job_id: &str, profile: &StreamProfile) -> Result<String> {
        let ended = self
            .ended
            .lock()
            .ok()
            .and_then(|e| e.iter().find(|r| r["jobId"] == job_id).cloned());
        let row = ended.ok_or_else(|| Error::NotFound(format!("no ended transfer {job_id}")))?;
        let track: Track =
            serde_json::from_value(row["track"].clone()).map_err(|e| Error::internal(format!("transfer row: {e}")))?;
        Ok(self
            .start(
                track,
                Opening::default(),
                Purpose::Stream,
                Want::default(),
                Slot::Live,
                profile,
            )
            .job_id
            .clone())
    }

    /// Activity rows: running transfers (upgrades too) first, then recently ended ones.
    pub fn rows(&self) -> Vec<serde_json::Value> {
        let mut rows: Vec<_> = self.all().iter().map(|f| job_row(f, &f.now())).collect();
        if let Ok(ended) = self.ended.lock() {
            rows.extend(ended.iter().rev().map(|r| {
                let mut r = r.clone();
                if let Some(o) = r.as_object_mut() {
                    o.remove("track");
                }
                r
            }));
        }
        rows
    }

    /// Whether bytes are moving for any song right now.
    pub fn transferring(&self) -> bool {
        self.all()
            .iter()
            .any(|f| matches!(f.now().status, Status::Buffering | Status::Streaming | Status::Stalled))
    }

    /// The copies of the song playing or on their way, the better one first: a save that can
    /// take one of them needs no second transfer.
    pub fn copies_here(&self, track: &Track) -> Vec<SourceRef> {
        Self::of_song(&self.upgrades, track)
            .into_iter()
            .chain(Self::of_song(&self.live, track))
            .filter_map(|f| f.now().source.map(|s| s.source_ref()))
            .collect()
    }

    /// Lets go of finished songs nobody is reading, so the cache may evict them.
    pub fn sweep(&self) {
        for map in [&self.live, &self.upgrades] {
            let Ok(mut m) = map.lock() else { continue };
            m.retain(|_, f| {
                let p = f.now();
                let saving = f.want.lock().map(|w| w.saving).unwrap_or(0);
                !(p.ended() && saving == 0 && f.idle())
            });
        }
    }

    fn by_job(&self, job_id: &str) -> Option<Arc<Fetch>> {
        self.all().into_iter().find(|f| f.job_id == job_id)
    }

    fn cancel_fetch(&self, f: &Arc<Fetch>) {
        if f.now().ended() {
            self.forget(f);
        } else {
            f.stop.send_replace(true);
        }
    }

    fn new_fetch(
        &self,
        track: Track,
        purpose: Purpose,
        progress: Progress,
        wanted: Want,
        slot: Slot,
        profile: &StreamProfile,
    ) -> Arc<Fetch> {
        let f = self.fetch(track, purpose, progress, wanted, None, Instant::now(), None, profile);
        let map = match slot {
            Slot::Live => &self.live,
            Slot::Upgrade => &self.upgrades,
        };
        // A save never takes a slot a running fetch holds: the player's live fetch, or the offer it
        // was lined up to switch to, goes on, and the save runs beside it. The check and the
        // insert are one step, so a fetch installed in between is not displaced either.
        let beside = match map.lock() {
            Ok(mut m) => {
                let occupied = purpose == Purpose::Save
                    && m.get(&key(&f))
                        .is_some_and(|held| !matches!(held.now().status, Status::Failed | Status::Cancelled));
                if !occupied {
                    m.insert(key(&f), f.clone());
                }
                occupied
            }
            Err(_) => false,
        };
        if beside && let Ok(mut side) = self.side.lock() {
            side.retain(|other| !other.now().ended() || other.waited_on());
            side.push(f.clone());
        }
        f
    }

    /// A fetch in no map yet.
    #[allow(clippy::too_many_arguments)]
    fn fetch(
        &self,
        track: Track,
        purpose: Purpose,
        progress: Progress,
        wanted: Want,
        bar: Option<Bar>,
        opened: Instant,
        beside: Option<Beside>,
        profile: &StreamProfile,
    ) -> Arc<Fetch> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let held = progress.path.as_deref().map(|p| self.cache.hold_file(p));
        let finished = (progress.status == Status::Done)
            .then(|| progress.path.as_deref().and_then(stamp_of))
            .flatten();
        Arc::new(Fetch {
            job_id: format!("job-{:x}{n}", lull_core::now()),
            purpose,
            profile: profile.clone(),
            started: lull_core::now(),
            opened,
            progress: watch::channel(progress).0,
            stop: watch::channel(false).0,
            want: Mutex::new(wanted),
            readers: AtomicUsize::new(0),
            last_read: Mutex::new(Instant::now()),
            on_youtube: AtomicBool::new(false),
            picked: AtomicBool::new(false),
            picked_copy: std::sync::OnceLock::new(),
            answers: std::sync::OnceLock::new(),
            evidence: Mutex::new(Vec::new()),
            play: std::sync::OnceLock::new(),
            crowd: Mutex::default(),
            refused_by: Mutex::default(),
            bar,
            beside,
            racing: AtomicBool::new(beside == Some(Beside::Racer)),
            won: AtomicBool::new(false),
            raced: AtomicBool::new(false),
            keeps_running: AtomicBool::new(false),
            replaces: std::sync::OnceLock::new(),
            successor: std::sync::OnceLock::new(),
            youtube_failed: std::sync::OnceLock::new(),
            unread: Notify::new(),
            asked: Mutex::default(),
            asks: AtomicU64::new(0),
            _pin: self.cache.pin(&track.id),
            file: Mutex::new(held),
            cache: self.cache.clone(),
            stamp: Mutex::new(finished),
            track,
        })
    }

    async fn cached(&self, track: Track, e: Entry, profile: &StreamProfile) -> Result<Arc<Fetch>> {
        self.cache.touch(&track.id).await?;
        let source = self
            .sources
            .get(&track, &e.source)
            .or_else(|| bare_source(&e.source, track.duration));
        let on_youtube = youtube::is_youtube(&e.source);
        // Every source's copy is judged by the streaming profile, YouTube's too.
        let below = source
            .as_ref()
            .is_some_and(|s| !policy::passes(profile, s, track.duration));
        let f = self.new_fetch(
            track,
            Purpose::Stream,
            Progress {
                attempt: 1,
                ranges: Ranges::front(e.source.size),
                source,
                path: Some(e.path),
                below,
                ..Progress::new(Status::Done)
            },
            Want::default(),
            Slot::Live,
            profile,
        );
        f.on_youtube.store(on_youtube, Ordering::Relaxed);
        Ok(f)
    }

    /// `entry.pick`: the copy the listener chose, and whether it is a search result's file
    /// (advisory: the fetch drops it for the ordinary rules when matching doesn't vouch for it).
    /// `entry.evidence` and `entry.play` are the queue entry's selected file and play identity.
    fn start(
        &self,
        track: Track,
        entry: Opening,
        purpose: Purpose,
        wanted: Want,
        slot: Slot,
        profile: &StreamProfile,
    ) -> Arc<Fetch> {
        let Opening {
            pick,
            evidence,
            play,
            job,
        } = entry;
        let f = self.new_fetch(track, purpose, Progress::new(Status::Finding), wanted, slot, profile);
        if let Some(job) = job {
            let _ = f.answers.set(job);
        }
        if let Some(play) = play {
            let _ = f.play.set(play);
        }
        if let Some(file) = &evidence {
            f.add_evidence(file);
        }
        f.picked
            .store(pick.is_some() && purpose == Purpose::Stream, Ordering::Relaxed);
        if let Some(p) = &pick {
            let _ = f.picked_copy.set(p.clone());
        }
        self.spawn(f.clone(), pick);
        f
    }

    /// A copy fetched beside the song's live fetch, unless one is on its way already.
    /// `opened`: since when a search for the song counts as its own.
    fn start_upgrade(
        &self,
        track: Track,
        purpose: Purpose,
        bar: Option<Bar>,
        opened: Instant,
        beside: Beside,
        (profile, evidence, play): (&StreamProfile, &[SourceRef], Option<&str>),
    ) -> Option<Arc<Fetch>> {
        let f = self.fetch(
            track,
            purpose,
            Progress::new(Status::Finding),
            Want::default(),
            bar,
            opened,
            Some(beside),
            profile,
        );
        // The queue entry's selected files go with the play it races or upgrades; a save never
        // keeps bytes on a result's say alone.
        if purpose == Purpose::Stream {
            evidence.iter().for_each(|file| f.add_evidence(file));
            if let Some(play) = play {
                let _ = f.play.set(play.to_owned());
            }
        }
        {
            let mut upgrades = self.upgrades.lock().ok()?;
            let running = upgrades
                .get(&key(&f))
                .is_some_and(|u| !matches!(u.now().status, Status::Failed | Status::Cancelled));
            if running {
                return None;
            }
            upgrades.insert(key(&f), f.clone());
        }
        self.spawn(f.clone(), None);
        Some(f)
    }

    fn spawn(&self, f: Arc<Fetch>, pick: Option<SourceRef>) {
        let this = self.clone();
        tokio::spawn(async move { this.run(f, pick).await });
    }

    async fn run(self, f: Arc<Fetch>, pick: Option<SourceRef>) {
        let outcome = self.attempts(&f, pick).await;
        let arrived = outcome.as_ref().ok().cloned();
        let youtube_failed = f.youtube_failed.get().cloned();
        self.update(&f, |p| match outcome {
            Ok(path) => {
                p.status = Status::Done;
                p.ranges = Ranges::front(p.size());
                p.path = Some(path);
            }
            Err(Stop::Cancelled) => p.status = Status::Cancelled,
            Err(Stop::HandedOver) => p.status = Status::Cancelled,
            Err(Stop::Failed(e)) => {
                p.status = Status::Failed;
                p.error = Some(match youtube_failed {
                    Some(yt) => both(&e, &yt),
                    None => e,
                });
            }
        });
        let p = f.now();
        if let Ok(mut ended) = self.ended.lock() {
            let mut row = job_row(&f, &p);
            row["track"] = json!(f.track);
            ended.push_back(row);
            while ended.len() > HISTORY {
                ended.pop_front();
            }
        }
        if let Ok(mut ended) = self.ended_fetches.lock() {
            ended.push_back(f.clone());
            while ended.len() > HISTORY {
                ended.pop_front();
            }
        }
        // A stopped fetch leaves even when it finished at the last moment: nobody is playing it.
        // So does a finished one nobody plays or saves (a preload, an upgrade): its file stays in
        // the cache, unpinned, and playing it later starts from there at once.
        // A better copy beside the song the player streams stays, so the player can switch to it.
        let stopped = *f.stop.borrow();
        let beside = self.played_beside(&f);
        let idle = want(&f, |w| !w.streaming && w.saving == 0) && beside.is_none();
        if p.status != Status::Done || stopped || idle {
            self.forget(&f);
        }
        // Start fast's copy finished beside the song: when it is no better than the one playing,
        // a better one may still be found.
        if p.status == Status::Done
            && let Some(live) = beside
        {
            self.better_later(&live);
        }
        // Checked once the maps say where the copy stands: a better copy beside the song that
        // isn't the song gives its place to the next.
        if let Some(path) = arrived {
            self.check_soulseek_copy(&f, &path);
        }
    }

    /// Gets the song onto disk by the listener's mode: Soulseek alone, Soulseek then YouTube
    /// (`fallback`), or YouTube and Soulseek at once (`startFast`, `race`). Only the player's own
    /// fetches (and preloads) turn to YouTube; a save names its copy.
    async fn attempts(&self, f: &Fetch, pick: Option<SourceRef>) -> Result<PathBuf, Stop> {
        let mut stop = f.stop.subscribe();
        let prefetch_only = want(f, |w| w.prefetch_only());
        match route(
            f.purpose,
            pick.as_ref(),
            &self.rules.get().youtube,
            prefetch_only,
            f.beside.is_some(),
        ) {
            // A copy the listener picked plays as it is.
            Route::Youtube(copy) => self.youtube_attempt(f, &copy, false, &mut stop).await,
            Route::Soulseek => self.soulseek(f, pick, stop).await,
            Route::SoulseekThenYoutube(wait) => self.soulseek_then_youtube(f, wait, true, &mut stop).await,
            Route::Race => self.race(f, &mut stop).await,
        }
    }

    /// Start fast is a race (ADR-0012): YouTube's copy and the streaming profile's Soulseek copy
    /// are fetched at once, and whichever sends the song's first bytes first plays. YouTube is not
    /// first by rule: a Soulseek copy known from an earlier search often starts before YouTube's
    /// lookup has ended (it took 15 s once, 2026-11-07).
    /// - **YouTube first:** Soulseek's copy carries on beside it, the better copy the player may
    ///   switch to (when it is better) and what later plays and saves take.
    /// - **Soulseek first,** or YouTube has no copy: its fetch becomes the player's (`hand_over`)
    ///   and YouTube's stops.
    async fn race(&self, f: &Fetch, stop: &mut watch::Receiver<bool>) -> Result<PathBuf, Stop> {
        self.search_beside(f);
        // A preload that made way is Soulseek's side already.
        let mut soulseek = self.upgrade_for(f).or_else(|| self.racer(f));
        // Soulseek's copy sent first but is above the streaming cap: it starts the song only when
        // YouTube has no copy that may (`policy::start`, within the cap first).
        let mut held = false;
        // YouTube's lookup, while Soulseek's side may send first.
        let looked = {
            let lookup = self.youtube_copy(f, stop);
            tokio::pin!(lookup);
            loop {
                tokio::select! {
                    r = &mut lookup => break Some(r),
                    won = soulseek_sends(soulseek.clone()), if soulseek.is_some() && !held => {
                        if won && self.above_cap(f, soulseek.as_ref()) {
                            held = true;
                            continue;
                        }
                        if won {
                            break None;
                        }
                        soulseek = None;
                    }
                }
            }
        };
        let (outcome, youtube_sent) = match looked {
            None => (Err(()), false),
            Some(Err(e)) => (Ok(Err(e)), false),
            // A copy that may not start the song (`policy::may_start`: below the minimum, under
            // `keepLooking` or `ask`) doesn't race: Soulseek's side may still send a passing copy,
            // and when none comes the policy decides, with this copy one more found.
            Some(Ok(copy)) if !self.may_start(f, &copy) => {
                tracing::info!(track = %f.track.id, copy = copy.path, "YouTube's copy is below the streaming minimum: it doesn't race");
                let won = match soulseek.clone() {
                    Some(u) => tokio::select! {
                        won = soulseek_sends(Some(u)) => won,
                        () = stopped(stop) => return Err(Stop::Cancelled),
                    },
                    None => false,
                };
                if !won {
                    f.on_youtube.store(false, Ordering::Relaxed);
                    return self.race_below(f, copy, stop).await;
                }
                (Err(()), false)
            }
            Some(Ok(copy)) => {
                let theirs = copy.clone();
                let youtube = self.youtube_plays(f, copy, stop);
                tokio::pin!(youtube);
                let mut progress = f.progress();
                let mut youtube_sent = false;
                let outcome = loop {
                    tokio::select! {
                        r = &mut youtube => break Ok(r),
                        _ = progress.wait_for(sent), if !youtube_sent => {
                            // Soulseek's side ready at the same moment: the policy picks.
                            if self.soulseek_starts(f, &theirs, soulseek.as_ref()) {
                                break Err(());
                            }
                            youtube_sent = true;
                        }
                        won = soulseek_sends(soulseek.clone()), if !youtube_sent && soulseek.is_some() && !held => {
                            if won && self.above_cap(f, soulseek.as_ref()) {
                                held = true;
                                continue;
                            }
                            if won {
                                break Err(());
                            }
                            // It ended without sending (no copy passes, every peer failed):
                            // YouTube's copy plays alone.
                            soulseek = None;
                        }
                    }
                };
                (outcome, youtube_sent)
            }
        };
        // Soulseek's side, unless it failed or was stopped (finished is fine: it sent everything).
        let u = soulseek.filter(|u| !matches!(u.now().status, Status::Failed | Status::Cancelled));
        match (outcome, u) {
            (Err(()), Some(u)) => {
                self.hand_over(f, &u, "Soulseek's copy started the song first");
                Err(Stop::HandedOver)
            }
            (Ok(Err(Stop::Failed(yt))), Some(u)) if !youtube_sent => {
                tracing::info!(track = %f.track.id, why = yt, "YouTube didn't start the song; Soulseek's copy plays");
                let _ = u.youtube_failed.set(yt.clone());
                self.hand_over(f, &u, &format!("YouTube: {yt}"));
                Err(Stop::HandedOver)
            }
            (Ok(Err(Stop::Failed(yt))), _) => {
                tracing::info!(track = %f.track.id, why = yt, "YouTube didn't play the song; looking on Soulseek");
                f.on_youtube.store(false, Ordering::Relaxed);
                self.drop_upgrade(f);
                match self.soulseek_then_youtube(f, None, false, stop).await {
                    Err(Stop::Failed(why)) => Err(Stop::Failed(both(&why, &yt))),
                    other => other,
                }
            }
            (Ok(done), _) => done,
            // Soulseek sent first, then failed or was stopped before the hand-over: the player's
            // fetch looks on Soulseek itself, as when YouTube fails.
            (Err(()), None) => {
                f.on_youtube.store(false, Ordering::Relaxed);
                self.soulseek_then_youtube(f, None, false, stop).await
            }
        }
    }

    /// Soulseek's side of start fast's race: the streaming profile's copy, fetched beside the
    /// player's fetch from the start, in the profile's order, of copies that may start the song
    /// (`policy::may_start`: passing the minimum, or any under `playBest`).
    fn racer(&self, f: &Fetch) -> Option<Arc<Fetch>> {
        let u = self.start_upgrade(
            f.track.clone(),
            Purpose::Stream,
            None,
            f.opened,
            Beside::Racer,
            (&f.profile, &f.evidence(), f.play.get().map(String::as_str)),
        )?;
        tracing::info!(track = %f.track.id, job = u.job_id, "racing Soulseek's copy against YouTube's");
        Some(u)
    }

    /// Whether Soulseek's side of the race (`u`) is on a copy above the streaming cap.
    fn above_cap(&self, f: &Fetch, u: Option<&Arc<Fetch>>) -> bool {
        u.and_then(|u| u.now().source)
            .is_some_and(|s| !policy::within_cap(&f.profile, &s, f.track.duration))
    }

    /// The copy `copy` as known: a peer's from its search, YouTube's from its own facts.
    fn known(&self, f: &Fetch, copy: &SourceRef) -> Option<Source> {
        self.sources
            .get(&f.track, copy)
            .or_else(|| bare_source(copy, f.track.duration))
    }

    /// Whether `copy` may start the song (`policy::may_start`).
    fn may_start(&self, f: &Fetch, copy: &SourceRef) -> bool {
        self.known(f, copy)
            .is_some_and(|s| policy::may_start(&f.profile, &s, f.track.duration))
    }

    /// YouTube's copy (`youtube`) has its first bytes here: whether the policy starts the song on
    /// Soulseek's side instead, its bytes here at the same moment (`policy::start`).
    fn soulseek_starts(&self, f: &Fetch, youtube: &SourceRef, soulseek: Option<&Arc<Fetch>>) -> bool {
        let rules = self.rules_of(f);
        let duration = f.track.duration;
        let theirs = soulseek
            .map(|u| u.now())
            .filter(sent)
            .and_then(|p| p.source.filter(|s| !youtube::is_youtube(&s.source_ref())));
        let (Some(theirs), Some(ours)) = (theirs, self.known(f, youtube)) else {
            return false;
        };
        let ready: Vec<Ranked> = sources::order(
            vec![
                self.sources.rank_for(theirs.clone(), rules.stream.max_kbps, duration),
                self.sources.rank_for(ours, rules.stream.max_kbps, duration),
            ],
            duration,
            &rules,
            Purpose::Stream,
        );
        let seen: Vec<policy::Seen> = ready
            .iter()
            .map(|r| policy::Seen {
                copy: &r.source,
                ready: true,
            })
            .collect();
        matches!(policy::start(&rules.stream, &seen, false, duration), policy::Start::Play(c) if c.is(&theirs.source_ref()))
    }

    /// Start fast once neither side has a copy that may start the song, YouTube's (`youtube`)
    /// held: the policy decides with the copies found (`policy::start`). `keepLooking` searches
    /// on, so YouTube's copy below the minimum never plays; `ask` offers it with Soulseek's.
    async fn race_below(
        &self,
        f: &Fetch,
        youtube: SourceRef,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<PathBuf, Stop> {
        let rules = self.rules_of(f);
        let duration = f.track.duration;
        let (copies, _) = self.untried(f, &[], &rules);
        let ours = self.known(f, &youtube);
        let seen: Vec<policy::Seen> = copies
            .iter()
            .map(|r| &r.source)
            .chain(ours.as_ref())
            .map(|copy| policy::Seen { copy, ready: false })
            .collect();
        match policy::start(&rules.stream, &seen, false, duration) {
            policy::Start::Search | policy::Start::Fail => self.soulseek_then_youtube(f, None, false, stop).await,
            policy::Start::Ask => self.ask_among(f, Some(&youtube), stop).await,
            policy::Start::Play(_) | policy::Start::Wait => self.youtube_plays(f, youtube, stop).await,
        }
    }

    /// `ask` among the copies found, YouTube's (`youtube`) with Soulseek's, in the profile's order;
    /// the listener's choice plays.
    async fn ask_among(
        &self,
        f: &Fetch,
        youtube: Option<&SourceRef>,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<PathBuf, Stop> {
        let rules = self.rules_of(f);
        let (mut choices, _) = self.untried(f, &[], &rules);
        choices.extend(
            youtube
                .and_then(|y| self.known(f, y))
                .map(|s| self.sources.rank_for(s, rules.stream.max_kbps, f.track.duration)),
        );
        let choices = sources::order(choices, f.track.duration, &rules, Purpose::Stream);
        let chosen = self.ask(f, choices, stop).await?;
        self.soulseek(f, Some(chosen.source_ref()), stop.clone()).await
    }

    /// Soulseek's side of the race becomes the player's fetch, before `f` sent a byte: it takes
    /// `f`'s place, a response waiting on `f` serves it instead, and its events name `f`'s job,
    /// so the player follows it. `f` ends (`why`, for Activity).
    fn hand_over(&self, f: &Fetch, u: &Arc<Fetch>, why: &str) {
        // The entries move before `u` is published, so a Stop never finds neither fetch its own.
        u.take_entries(f, None);
        if let (Ok(mut live), Ok(mut upgrades)) = (self.live.lock(), self.upgrades.lock()) {
            upgrades.retain(|_, other| !Arc::ptr_eq(other, u));
            for l in live.values_mut().filter(|l| std::ptr::eq(Arc::as_ptr(l), f)) {
                *l = u.clone();
            }
        }
        u.racing.store(false, Ordering::Relaxed);
        let _ = u.replaces.set(f.job_id.clone());
        let (streaming, prefetch) = want(f, |w| {
            let had = (w.streaming, w.prefetch);
            w.streaming = false;
            w.prefetch = false;
            had
        });
        want(u, |w| {
            w.streaming |= streaming;
            w.prefetch |= prefetch;
        });
        let _ = f.successor.set(u.clone());
        self.update(f, |p| p.note = Some(why.to_owned()));
        tracing::info!(track = %f.track.id, from = f.job_id, to = u.job_id, why, "the player's fetch is Soulseek's copy");
        if streaming {
            self.bus.publish("stream", self.player_event(u, &u.now()));
            // The policy may know a better copy than the one that won (YouTube's among them).
            self.better_later(u);
        }
    }

    /// The song's Soulseek search, in the player's lane, while YouTube's lookup runs: the one
    /// search the fallback or the upgrade would make after it (they take its copies, or join it
    /// while it runs). Not when copies are known or the song was searched since `f` began.
    fn search_beside(&self, f: &Fetch) {
        if self.sources.known(&f.track) || self.sources.searched_since(&f.track, f.opened) {
            return;
        }
        let (searches, track) = (self.searches.clone(), f.track.clone());
        tokio::spawn(async move {
            if let Err(e) = searches.resolve(&track).await {
                tracing::debug!(error = %e, track = %track.id, "searching Soulseek beside YouTube");
            }
        });
    }

    /// The YouTube copy, and when its sound turns out not to be the song, the next one `find`
    /// gives (the first is dropped for the song by then): a new attempt, which the player
    /// reopens the song on.
    async fn youtube_plays(
        &self,
        f: &Fetch,
        first: SourceRef,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<PathBuf, Stop> {
        let mut copy = first;
        for left in (0..YOUTUBE_COPIES).rev() {
            match self.youtube_attempt(f, &copy, true, stop).await {
                Err(Stop::Failed(why)) if why == NOT_THE_SONG && left > 0 => {
                    tracing::info!(track = %f.track.id, copy = copy.path, "moving the song to the next YouTube copy");
                    copy = self.youtube_copy(f, stop).await?;
                }
                done => return done,
            }
        }
        Err(Stop::Failed(NOT_THE_SONG.into()))
    }

    /// Soulseek, and YouTube when no peer delivers the song: none shares it, none passes the
    /// rules, every peer failed, or (`wait`) none started sending in time.
    async fn soulseek_then_youtube(
        &self,
        f: &Fetch,
        wait: Option<Duration>,
        youtube_after: bool,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<PathBuf, Stop> {
        let (give_way, soulseek_stop) = watch::channel(false);
        // Where Soulseek stood when it was given up on: the reason says what ran out.
        let mut gave_way: Option<Progress> = None;
        let outcome = {
            let soulseek = self.soulseek(f, None, soulseek_stop);
            tokio::pin!(soulseek);
            let slow = too_slow(f.progress(), wait);
            tokio::pin!(slow);
            let mut stopping = false;
            loop {
                tokio::select! {
                    r = &mut soulseek => break r,
                    () = stopped(stop), if !stopping => {
                        stopping = true;
                        give_way.send_replace(true);
                    }
                    () = &mut slow, if gave_way.is_none() && !stopping => {
                        gave_way = Some(f.now());
                        give_way.send_replace(true);
                    }
                }
            }
        };
        if *stop.borrow() {
            return Err(Stop::Cancelled);
        }
        let why = match (outcome, &gave_way) {
            (Ok(path), _) => return Ok(path),
            (Err(Stop::Cancelled), None) => return Err(Stop::Cancelled),
            (Err(Stop::Cancelled), Some(at)) => too_slow_why(at, wait.unwrap_or_default()),
            (Err(Stop::Failed(why)), _) => why,
            (Err(Stop::HandedOver), _) => return Err(Stop::HandedOver),
        };
        if !youtube_after {
            return Err(Stop::Failed(why));
        }
        tracing::info!(track = %f.track.id, why, "playing from YouTube instead");
        let copy = match self.youtube_copy(f, stop).await {
            Ok(copy) => copy,
            Err(Stop::Failed(yt)) => return Err(Stop::Failed(both(&why, &yt))),
            Err(other) => return Err(other),
        };
        // YouTube's copy is judged as any (`policy`): one below the minimum plays only under
        // `playBest`. Otherwise Soulseek, only slow, goes on; with nothing there, `keepLooking`
        // fails as Soulseek's search did, and `ask` offers YouTube's copy with Soulseek's.
        if !self.may_start(f, &copy) {
            f.on_youtube.store(false, Ordering::Relaxed);
            let rules = self.rules_of(f);
            if gave_way.is_some() {
                tracing::info!(track = %f.track.id, "YouTube's copy is below the streaming minimum: Soulseek goes on");
                return self.soulseek(f, None, stop.clone()).await;
            }
            return match rules.stream.below {
                StreamBelow::Ask => self.ask_among(f, Some(&copy), stop).await,
                _ => Err(Stop::Failed(both(
                    &why,
                    &format!(
                        "YouTube's copy is below your streaming minimum ({})",
                        rules.stream.minimum
                    ),
                ))),
            };
        }
        match self.youtube_plays(f, copy, stop).await {
            Err(Stop::Failed(yt)) => Err(Stop::Failed(both(&why, &yt))),
            other => other,
        }
    }

    /// The song's YouTube copy, by the listener's format and the streaming cap ("finding").
    async fn youtube_copy(&self, f: &Fetch, stop: &mut watch::Receiver<bool>) -> Result<SourceRef, Stop> {
        f.on_youtube.store(true, Ordering::Relaxed);
        self.update(f, |p| p.status = Status::Finding);
        let wanted = YoutubeWant::Stream {
            max_kbps: f.profile.max_kbps,
        };
        // A preload's lookup waits behind the player's (and a `find` of the same song raises it).
        let later = want(f, |w| w.prefetch_only());
        let lookup = async {
            match later {
                true => self.youtube.find_later(&f.track, wanted).await,
                false => self.youtube.find(&f.track, wanted).await,
            }
        };
        let found = tokio::select! {
            r = lookup => r,
            () = stopped(stop) => return Err(Stop::Cancelled),
        };
        match found {
            Ok(Some(found)) => {
                self.cache
                    .certify(&f.track, &found.source)
                    .await
                    .map_err(|e| Stop::Failed(reason(&e)))?;
                Ok(found.source)
            }
            Ok(None) => Err(Stop::Failed("no YouTube upload matches this song".into())),
            Err(e) => Err(Stop::Failed(reason(&e))),
        }
    }

    /// One YouTube download into the cache, watched like a transfer: the file grows front to
    /// back and readers serve it as it does. A finished copy in the cache is used as it is.
    /// With `check`, the attempt ends only once the copy's sound check says it is the song (an
    /// official copy is checked while it plays, ADR-0016); one that isn't ends it with
    /// `NOT_THE_SONG`.
    async fn youtube_attempt(
        &self,
        f: &Fetch,
        copy_ref: &SourceRef,
        check: bool,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<PathBuf, Stop> {
        f.on_youtube.store(true, Ordering::Relaxed);
        let failed = |e: Error| Stop::Failed(reason(&e));
        let (Some(copy), Some(source)) = (youtube::Copy::of(copy_ref), bare_source(copy_ref, f.track.duration)) else {
            return Err(Stop::Failed(format!("{} is not a YouTube copy", copy_ref.path)));
        };
        if !self.cache.certified(&f.track, copy_ref).await.map_err(failed)? {
            let found = self
                .youtube
                .find(
                    &f.track,
                    YoutubeWant::Stream {
                        max_kbps: f.profile.max_kbps,
                    },
                )
                .await
                .map_err(failed)?;
            let same = found
                .and_then(|found| youtube::Copy::of(&found.source))
                .is_some_and(|found| found.video == copy.video && found.section == copy.section);
            if !same {
                return Err(Stop::Failed("the selected YouTube copy has no recording match".into()));
            }
            self.cache.certify(&f.track, copy_ref).await.map_err(failed)?;
        }
        // One writer per YouTube copy, whichever route reached it (an automatic start, the
        // listener's pick, an Ask answer): the others wait for it and are served what it
        // finished, below.
        let _writer = self.claim_or_fail(copy_ref, stop).await?;
        let attempt = f.now().attempt + 1;
        let below = !policy::passes(&f.profile, &source, f.track.duration);
        let begin = |p: &mut Progress| {
            p.attempt = attempt;
            p.source = Some(source.clone());
            p.below = below;
            p.choices.clear();
            p.ranges = Ranges::default();
            p.speed = 0;
            p.queue_pos = None;
            p.path = None;
            p.error = None;
        };
        if let Some(e) = self.cache.finished(&f.track.id, copy_ref).await.map_err(failed)? {
            self.update(f, |p| {
                begin(p);
                p.ranges = Ranges::front(copy_ref.size);
                p.path = Some(e.path.clone());
                p.status = Status::Streaming;
            });
            return self.youtube_checked(f, copy_ref, check, e.path, stop).await;
        }
        self.cache.make_room(copy_ref.size).await.map_err(failed)?;
        let dest = self.cache.youtube_file(&copy).await.map_err(failed)?;
        // One physical file, whichever release's play reads it: while another consumer holds it,
        // it is neither unlinked nor rewritten. A finished copy another release recorded is served
        // as it lies (this recording matched the same upload above); an unfinished one is not.
        // The check and the removal of what a cancelled download left are one step under the
        // cache's lock, as a Soulseek copy's are: no reader takes the file between them.
        let admitted = self.cache.write_unless_held(&dest, u32::from(f.holds(&dest)), || {
            // What a cancelled download left is never served as this one's first bytes.
            // (Should it be open elsewhere, the download truncates it as it starts.)
            match std::fs::remove_file(&dest) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    tracing::debug!(error = %e, path = %dest.display(), "removing an old partial YouTube file");
                }
                _ => {}
            }
            Ok(())
        });
        if admitted.map_err(|e| Stop::Failed(e.to_string()))?.is_none() {
            let found = self.cache.finished_file(copy_ref).await.map_err(failed)?;
            let Some(e) = found.filter(|e| e.source == *copy_ref) else {
                return Err(Stop::Failed(
                    "that YouTube copy is being played by another entry".into(),
                ));
            };
            self.update(f, |p| {
                begin(p);
                p.ranges = Ranges::front(copy_ref.size);
                p.path = Some(e.path.clone());
                p.status = Status::Streaming;
            });
            return self.youtube_checked(f, copy_ref, check, e.path, stop).await;
        }
        self.update(f, |p| {
            begin(p);
            p.status = Status::Queued;
        });
        let record = |complete| Entry {
            track: f.track.id.clone(),
            source: copy_ref.clone(),
            path: dest.clone(),
            complete,
            used_at: lull_core::now(),
            ranges: None,
        };
        let download = self.youtube.download(copy_ref, &dest);
        tokio::pin!(download);
        let begun = Instant::now();
        let mut last = (0u64, Instant::now());
        let mut recorded = false;
        let stall = self.rules.get().stall_timeout();
        loop {
            tokio::select! {
                r = &mut download => {
                    r.map_err(|e| Stop::Failed(reason(&e)))?;
                    self.cache.record(record(true)).await.map_err(failed)?;
                    if let Err(e) = self.cache.report().await {
                        tracing::warn!(error = %e, "measuring the stream cache");
                    }
                    return self.youtube_checked(f, copy_ref, check, dest.clone(), stop).await;
                }
                () = tokio::time::sleep(YOUTUBE_POLL) => {}
                // Dropping the download stops yt-dlp; a partial file stays recorded, so evictable.
                () = stopped(stop) => return Err(Stop::Cancelled),
            }
            let received = tokio::fs::metadata(&dest).await.map_or(0, |m| m.len());
            if received > 0 && !recorded {
                self.cache.record(record(false)).await.map_err(failed)?;
                recorded = true;
            }
            if received > last.0 {
                last = (received, Instant::now());
            }
            let quiet = last.1.elapsed();
            if quiet > stall && begun.elapsed() > YOUTUBE_START {
                return Err(Stop::Failed(format!(
                    "YouTube stopped sending at {}%",
                    received.saturating_mul(100) / copy_ref.size.max(1)
                )));
            }
            let speed = received * 1000 / (begun.elapsed().as_millis().max(1) as u64);
            self.update(f, |p| {
                p.ranges = Ranges::front(received);
                p.speed = speed;
                p.path = (received > 0).then(|| dest.clone());
                p.status = match received {
                    0 => Status::Queued,
                    _ if quiet > STALL_NOTICE => Status::Stalled,
                    r if r < BUFFERED => Status::Buffering,
                    _ => Status::Streaming,
                };
            });
        }
    }

    /// The copy's file once its sound check (if one runs) says it is the song; a copy that
    /// isn't leaves the cache.
    async fn youtube_checked(
        &self,
        f: &Fetch,
        copy_ref: &SourceRef,
        check: bool,
        path: PathBuf,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<PathBuf, Stop> {
        if !check {
            return Ok(path);
        }
        let verdict = tokio::select! {
            v = self.youtube.checked(&f.track, copy_ref, &path) => v,
            () = stopped(stop) => return Err(Stop::Cancelled),
        };
        if verdict == Some(false) {
            if let Err(e) = self.drop_from_cache(&f.track, copy_ref, None).await {
                tracing::warn!(error = %e, "dropping a YouTube copy that isn't the song");
            }
            return Err(Stop::Failed(NOT_THE_SONG.into()));
        }
        if verdict.is_none() {
            self.update(f, |p| p.unverified = true);
        }
        Ok(path)
    }

    /// The player's audio failed while it followed job `job_id` (ADR-0008: the job is the one
    /// record of a song's outcome). A job that failed answers its own state, its reason in it;
    /// one whose copy arrived records that `device` can't play it, for Activity, and answers
    /// that. Without a job id (the audio failed before the player heard of its job), the song's
    /// live job, else its latest. `None`: a job the hub no longer knows.
    pub fn output_error(&self, track: &TrackId, job_id: Option<&str>, device: &str) -> Option<serde_json::Value> {
        let is = |f: &Arc<Fetch>| match job_id {
            Some(id) => f.job_id == id,
            None => f.track.id == *track,
        };
        let f = match job_id {
            Some(_) => self.all().into_iter().find(is),
            None => Self::of_id(&self.live, track).into_iter().next(),
        }
        .or_else(|| self.ended_fetches.lock().ok()?.iter().rev().find(|f| is(f)).cloned())?;
        if f.now().status != Status::Failed {
            let format = f.now().source.map(|s| s.facts.format).unwrap_or_default();
            let on = if device.is_empty() { "this player" } else { device };
            let why = format!("this copy can't be played in {on} ({format})");
            tracing::info!(track = %f.track.id, job = f.job_id, why, "a device can't play the copy");
            self.update(&f, |p| p.unplayable = Some(why.clone()));
        }
        Some(stream_event(&f, &f.now()))
    }

    /// A peer's copy the listener picked (`?peer=&path=`), as lull knows it: from the song's
    /// searches, else its finished file in the stream cache. A pick stays with its queue entry
    /// for as long as the queue does, and searches are kept 6 hours: before (2026-11-12), a song
    /// picked one day was refused the next ("not a known source") although all of it was here,
    /// and the player took the refusal for a copy it couldn't play.
    pub async fn picked(&self, track: &Track, wanted: &SourceRef) -> Result<Option<SourceRef>> {
        if let Some(s) = self.sources.get(track, wanted) {
            self.cache.certify_listed(track, &s).await?;
            return Ok(Some(s.source_ref()));
        }
        for entry in self.cache.complete(&track.id).await? {
            if entry.source.user == wanted.user
                && entry.source.path == wanted.path
                && self.cache.certified(track, &entry.source).await?
            {
                return Ok(Some(entry.source));
            }
        }
        Ok(None)
    }

    /// The selected file the song's live play `play` was opened with (`Some(None)`: none), when
    /// that play is running: its range requests keep it whatever the search listing says now.
    pub fn evidence_of_play(&self, track: &TrackId, profile: &StreamProfile, play: &str) -> Option<Option<SourceRef>> {
        let f = self.by_play(&(track.clone(), profile.clone()), play)?;
        Some(f.evidence().first().cloned())
    }

    /// Whether a pick naming `job` still answers its offer: the better copy on its way for `copy`
    /// is that job's, or the entry's own running fetch already plays `copy` (its later range
    /// requests carry the same pick).
    pub fn offer_open(
        &self,
        track: &TrackId,
        profile: &StreamProfile,
        play: Option<&str>,
        copy: &SourceRef,
        job: &str,
    ) -> bool {
        let key: Key = (track.clone(), profile.clone());
        self.upgrade_of(&key, copy).is_some_and(|u| u.job_id == job)
            || play.and_then(|p| self.by_play(&key, p)).is_some_and(|f| {
                // The accepted answer's reopens name the copy the entry's fetch started with, before
                // its source publishes and after a fallback moved it to another peer.
                let named = holds(&f, copy) || f.picked_copy.get() == Some(copy);
                named && (f.job_id == job || f.answers.get().is_some_and(|a| a == job))
            })
    }

    /// Whether a pick naming `job` is refused: its offer is closed while the play that asked still runs. A play
    /// with no running fetch (the player reloaded or restarted and gave the entry a new play, or its fetch was
    /// dropped) has no offer to answer, so its saved pick opens as the listener's own pick, as it always did.
    pub fn offer_closed(
        &self,
        track: &TrackId,
        profile: &StreamProfile,
        play: Option<&str>,
        copy: &SourceRef,
        job: &str,
    ) -> bool {
        let running = play.is_some_and(|p| self.by_play(&(track.clone(), profile.clone()), p).is_some());
        running && !self.offer_open(track, profile, play, copy, job)
    }

    /// The copy the waiting play `play` listed as a choice (Ask) that `pick` names, and whether
    /// that play's own selected file offered it: only the play that asked can accept the answer.
    pub fn offered(
        &self,
        track: &TrackId,
        profile: &StreamProfile,
        play: &str,
        job: Option<&str>,
        pick: &SourceRef,
    ) -> Option<(SourceRef, bool)> {
        let f = self
            .by_play(&(track.clone(), profile.clone()), play)
            .filter(|f| job.is_none_or(|job| f.job_id == job))?;
        let p = f.now();
        let choice = p.choices.iter().find(|c| c.source.is(pick))?;
        Some((choice.source.source_ref(), f.evidence_names(pick)))
    }

    /// The recording the song's live fetch for a device of `profile` is playing, and the copy it
    /// has now with the file it plays (the audio the listener heard), read from that one fetch: what the listener's answers about the sound ("Right
    /// song?") are about, whichever track record the id resolves to now, and never a copy of
    /// another fetch.
    pub fn playing(&self, track: &TrackId, profile: &StreamProfile, heard: Heard<'_>) -> Option<Playing> {
        let key = (track.clone(), profile.clone());
        let f = match heard.play.filter(|p| !p.is_empty()) {
            Some(play) => self.by_play(&key, play)?,
            None => self.live(&key)?,
        };
        // One reading of the fetch: the attempt that was heard and the copy it names are the
        // same moment's, so a fallback between two reads can't pair an old attempt with a new copy.
        let now = f.now();
        if f.job_id != heard.job || now.attempt != heard.attempt {
            return None;
        }
        let copy = now.source.map(|s| s.source_ref());
        // The file only once the play finished: until then there is no audio to have heard whole.
        let file = now.path.zip(f.stamp.lock().ok().and_then(|s| *s));
        let hold = file.as_ref().map(|(path, _)| self.cache.hold_file(path));
        Some(Playing {
            track: f.track.clone(),
            copy,
            file,
            hold,
        })
    }

    /// The listener said a copy isn't the song ("Right song? No", ADR-0016): it leaves the cache
    /// and the song's live fetch lets go of it, so the player's next opening takes the next copy.
    pub async fn refused(&self, track: &Track, copy: &SourceRef, answered: Option<(&str, Option<&str>)>) -> Result<()> {
        for f in self.all().iter().filter(|f| answers(f, track, copy, answered)) {
            // An entry's late No leaves the other entries that play through the same fetch their
            // transfer: only the one who heard it stops.
            if let Some((_, Some(heard))) = answered
                && f.plays().iter().any(|other| other != heard)
            {
                f.release_play(heard);
                f.refuse_for(heard);
                continue;
            }
            self.replace(f);
            self.forget(f);
        }
        self.drop_from_cache(track, copy, answered).await
    }

    /// The cache's refusal of `copy` for `track`, which every recording's later play honours. The
    /// file holds of the fetches carrying exactly this recording and copy go first (the listener
    /// said no to what they carry; with `answered`, only the attempt the listener answered: a
    /// newer play of the same copy, started before the late No, is left to the one who hears it);
    /// a file another song's, release's or recording's fetch holds is theirs, whatever this
    /// song's evidence says, and stays until its last reader is done.
    async fn drop_from_cache(
        &self,
        track: &Track,
        copy: &SourceRef,
        answered: Option<(&str, Option<&str>)>,
    ) -> Result<()> {
        for f in self.all().iter().filter(|f| answers(f, track, copy, answered)) {
            if let Some((_, Some(heard))) = answered
                && f.plays().iter().any(|other| other != heard)
            {
                continue;
            }
            f.release_file();
        }
        self.cache.refuse(track, copy).await
    }

    /// A Soulseek copy that arrived is checked by its sound, out of the way (ADR-0016): one that
    /// isn't the song is never offered for it again and leaves the cache. The play goes on.
    /// When it is the better copy beside the song the player streams, it leaves that place and
    /// the next copy worth switching to is fetched (`better_later`). Before (2026-11-11), it
    /// held the song's one upgrade: the hub went on offering a copy it knew wasn't the song, and
    /// a right copy shared by other peers was never fetched during the play.
    fn check_soulseek_copy(&self, f: &Arc<Fetch>, path: &std::path::Path) {
        let Some(copy) = f.now().source.map(|s| s.source_ref()) else {
            return;
        };
        if youtube::is_youtube(&copy) {
            return;
        }
        let (this, f, path) = (self.clone(), f.clone(), path.to_owned());
        tokio::spawn(async move {
            let track = &f.track;
            if this.youtube.check_file(track, &path).await != Some(false) {
                return;
            }
            tracing::info!(track = %track.id, peer = copy.user, path = copy.path, "a Soulseek copy isn't the song by its sound");
            this.sources.mark_wrong(track, &copy);
            f.release_file();
            if let Err(e) = this.drop_from_cache(track, &copy, None).await {
                tracing::warn!(error = %e, "dropping a Soulseek copy that isn't the song");
            }
            if let Some(live) = this.played_beside(&f) {
                this.forget(&f);
                // The race's winner wasn't the song: it didn't switch, so a race may run again.
                live.raced.store(false, Ordering::Relaxed);
                this.better_later(&live);
            }
        });
    }

    /// The claim on `copy`'s file once its holder lets go; `None` when it hasn't within `within`.
    async fn wait_for_claim(
        &self,
        copy: &SourceRef,
        within: Duration,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<Option<lanes::Claim>, Stop> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let mut released = std::pin::pin!(self.lanes.release_wait());
            released.as_mut().enable();
            if let Some(claim) = self.lanes.claim(&copy.user, &copy.path) {
                return Ok(Some(claim));
            }
            tokio::select! {
                () = released => {}
                () = tokio::time::sleep_until(deadline) => return Ok(None),
                () = stopped(stop) => return Err(Stop::Cancelled),
            }
        }
    }

    /// `wait_for_claim` for a copy that must be had: a hold that doesn't end is a failure.
    async fn claim_or_fail(&self, copy: &SourceRef, stop: &mut watch::Receiver<bool>) -> Result<lanes::Claim, Stop> {
        self.wait_for_claim(copy, CLAIM_WAIT, stop).await?.ok_or_else(|| {
            Stop::Failed(format!(
                "{} is being fetched by another transfer; try again in a moment",
                copy.path
            ))
        })
    }

    /// Peers in the profile's order, falling back from one to the next: a song's start, a
    /// preload, the listener's pick, a save's copy. A better copy is raced instead (`better_copy`).
    async fn soulseek(
        &self,
        f: &Fetch,
        pick: Option<SourceRef>,
        mut stop: watch::Receiver<bool>,
    ) -> Result<PathBuf, Stop> {
        if let Some(bar) = &f.bar {
            return self.better_copy(f, bar, &mut stop).await;
        }
        // A copy lull chose gives way when no byte comes in 6 s; the listener's pick and a save's
        // named copy keep today's patience (ADR-0018).
        let patience = match f.purpose == Purpose::Stream && pick.is_none() {
            true => Patience::Brisk,
            false => Patience::Patient,
        };
        let mut tried: Vec<SourceRef> = Vec::new();
        // Peers asked: a hedged start asks several in one go (ADR-0019).
        let mut asks = 0;
        while asks < MAX_ATTEMPTS {
            let mut next = self.next_source(f, pick.as_ref(), &tried, &mut stop).await?;
            tried.push(next.source_ref());
            // A copy a race (or another fetch's start) holds is not taken: the claim is kept for
            // the whole transfer, so no lane rewrites or deletes the file this fetch plays. A
            // named copy (the listener's pick, a save's) waits for its holder instead.
            let mut claim = if youtube::is_youtube(&next.source_ref()) {
                None
            } else {
                self.lanes.claim(&next.user, &next.path)
            };
            if claim.is_none() && !youtube::is_youtube(&next.source_ref()) {
                // A held copy keeps its place in the ordinary order: its holder is waited for
                // (and what it finishes is served), a copy lull chose for only as long as a peer
                // gets to send its first byte, and then the next copy is tried. A named copy (a
                // pick, a save's) waits as long as `CLAIM_WAIT`: two transfers to one cache file
                // would truncate each other. A YouTube copy is claimed where it is written.
                let another = !self.untried(f, &tried, &self.rules_of(f)).0.is_empty();
                if patience == Patience::Brisk && another {
                    claim = self
                        .wait_for_claim(&next.source_ref(), self.rules_of(f).first_byte_timeout(), &mut stop)
                        .await?;
                    if claim.is_none() {
                        tracing::debug!(peer = %next.user, "a copy another fetch holds is passed over");
                        continue;
                    }
                } else {
                    claim = Some(self.claim_or_fail(&next.source_ref(), &mut stop).await?);
                }
            }
            // Only a request that can be made counts against the start's budget: a copy passed
            // over for another fetch's claim is contention, not an ask that failed.
            asks += 1;
            // What another transfer finished while this one waited for the file is served as it
            // is, when matching vouched for it: no second request goes to the peer.
            if !youtube::is_youtube(&next.source_ref())
                && let Some(path) = self.finished_copy(f, &next).await?
            {
                drop(claim);
                return Ok(path);
            }
            // A song's start asks a second peer while the first is silent (ADR-0019); what sends
            // first carries on below as the copy.
            let mut started = None;
            if self.hedges(f, patience, &next).await
                && let Some(claimed) = claim.take()
            {
                match self
                    .hedge(f, next.clone(), claimed, &mut tried, &mut asks, &mut stop)
                    .await?
                {
                    race::Hedged::Won(winner) => {
                        let winner = *winner;
                        next = winner.source;
                        started = Some(winner.started);
                    }
                    // Found finished while a peer was silent: served as it is, not left to a fresh
                    // ranking that a newly listed peer could win.
                    // The very file the hedge found, held since: never looked up again after the
                    // hedge let go of its claim.
                    race::Hedged::Finished(found) => {
                        let (copy, path, hold) = *found;
                        self.publish_finished(f, &copy, &path);
                        drop(hold);
                        return Ok(path);
                    }
                    race::Hedged::Gave => continue,
                }
            }
            // Counted across sources (YouTube included): a reader of an older attempt has the
            // wrong file. A hedged start counted its own when it began.
            let attempt = f.now().attempt + u32::from(started.is_none());
            // A copy named for this fetch (the listener's pick, a save's) is kept however slow;
            // otherwise the fastest copy left is what a slow one could give way to.
            let faster = match pick {
                Some(_) => 0.0,
                None => {
                    let (left, _) = self.untried(f, &tried, &self.rules_of(f));
                    left.iter().map(|r| r.expected).fold(0.0, f64::max)
                }
            };
            // A copy of YouTube's (the better copy the policy named, or the listener's choice
            // when asked) downloads as YouTube's always do; failing, the next copy is tried.
            // Only a copy matching vouched for is remembered for ordinary playback and saves; one
            // only a search result named stays that result's.
            self.certify_matched(f, &next).await?;
            // Certified just now, a copy another release's play finished is this recording's too:
            // served as it lies, never opened for a second write.
            if started.is_none()
                && !youtube::is_youtube(&next.source_ref())
                && let Some(path) = self.finished_copy(f, &next).await?
            {
                drop(claim);
                return Ok(path);
            }
            let got = if youtube::is_youtube(&next.source_ref()) {
                match self.youtube_attempt(f, &next.source_ref(), true, &mut stop).await {
                    Err(Stop::Failed(why)) => Err(Ok(Skip::Unavailable(why))),
                    Err(other) => Err(Err(other)),
                    Ok(path) => Ok(path),
                }
            } else {
                // The request is a lane of the hub's budget until its first byte (saves aside); a
                // hedged start's winner has sent.
                let lane = match f.purpose {
                    _ if started.is_some() => None,
                    Purpose::Stream => Some(tokio::select! {
                        lane = self.lanes.acquire(priority_of(f)) => lane,
                        () = stopped(&mut stop) => return Err(Stop::Cancelled),
                    }),
                    Purpose::Save => None,
                };
                self.legs(f, attempt, &next, faster, patience, started, lane, &mut stop)
                    .await
            };
            drop(claim);
            match got {
                Ok(path) => return Ok(path),
                // A save's named copy is the only copy it may keep: when that one can't be had,
                // the save fails rather than fetching a substitute.
                Err(Ok(
                    Skip::Busy(reason) | Skip::Stalled(reason) | Skip::Unavailable(reason) | Skip::Slow(reason),
                )) if f.purpose == Purpose::Save && pick.is_some() => {
                    return Err(Stop::Failed(reason));
                }
                Err(Ok(Skip::Busy(reason))) => {
                    tracing::info!(peer = %next.user, reason, "a copy another entry is playing is passed over");
                }
                Err(Ok(skip)) => {
                    let (reason, stalled) = match skip {
                        Skip::Busy(r) => (r, false),
                        Skip::Stalled(r) => (r, true),
                        Skip::Unavailable(r) | Skip::Slow(r) => (r, false),
                    };
                    tracing::info!(peer = %next.user, reason, "falling back to the next source");
                    if stalled && let Err(e) = self.peers.stalled(&next.user).await {
                        tracing::warn!(error = %e, "recording a stalled peer");
                    }
                    self.update(f, |p| {
                        p.failed_peers.push(FailedPeer {
                            peer: next.user.clone(),
                            at: p.pct(),
                        });
                        p.status = Status::Fallback;
                        p.error = Some(reason);
                    });
                }
                Err(Err(stop)) => return Err(stop),
            }
        }
        Err(Stop::Failed(format!(
            "{MAX_ATTEMPTS} peers tried, none delivered the song"
        )))
    }

    /// Remembers a copy matching vouched for as evidence for this recording; a result-only copy
    /// and a YouTube one are left alone.
    async fn certify_matched(&self, f: &Fetch, next: &Source) -> Result<(), Stop> {
        let source = next.source_ref();
        if !youtube::is_youtube(&source) && self.sources.get(&f.track, &source).is_some() {
            self.cache
                .certify_listed(&f.track, next)
                .await
                .map_err(|e| Stop::Failed(reason(&e)))?;
        }
        Ok(())
    }

    /// The whole copy of `next` in the cache, published nowhere, when matching
    /// vouched for it for this recording (never a result-only file's bytes, which have no
    /// provenance to reuse).
    ///
    /// A cache that can't be read is an error, never "nothing finished": the caller would go on to
    /// write the very file the cache could not be asked about.
    async fn finished_entry(&self, f: &Fetch, next: &Source) -> Result<Option<(PathBuf, FileHold)>, Stop> {
        let source = next.source_ref();
        let read = |e: Error| Stop::Failed(reason(&e));
        let certified = self.cache.certified(&f.track, &source).await.map_err(read)?;
        // One physical file per peer path: another release's finished copy of exactly this source
        // is this recording's too, when its own recording was vouched for and matching vouches for
        // this one now. A file only a search result named has no such evidence and is never reused.
        let found = if certified {
            match self.cache.finished(&f.track.id, &source).await.map_err(read)? {
                Some(entry) => Some(entry),
                None => self.cache.finished_file(&source).await.map_err(read)?,
            }
        } else if self.sources.get(&f.track, &source).is_some() {
            let entry = self.cache.finished_file(&source).await.map_err(read)?;
            if entry.is_some() {
                self.certify_matched(f, next).await?;
            }
            entry
        } else {
            None
        }
        .filter(|entry| entry.source == source);
        let Some(entry) = found else {
            return Ok(None);
        };
        // Held from here until the fetch has published it (and holds it itself): eviction or
        // another fetch's writer cannot take the file in between. The hold comes first and the
        // cache is asked again after, so a file retired before the hold is no copy.
        let hold = self.cache.hold_file(&entry.path);
        let still = self.cache.finished_file(&source).await.map_err(read)?;
        Ok(still
            .filter(|now| now.path == entry.path && entry.path.exists())
            .map(|now| (now.path, hold)))
    }

    /// `finished_entry`, shown as this fetch's own attempt: the copy is selected.
    async fn finished_copy(&self, f: &Fetch, next: &Source) -> Result<Option<PathBuf>, Stop> {
        let Some((path, hold)) = self.finished_entry(f, next).await? else {
            return Ok(None);
        };
        self.publish_finished(f, next, &path);
        drop(hold);
        Ok(Some(path))
    }

    /// Shows the finished copy `path` of `next` as the fetch's attempt, once it is selected: a
    /// lookup that only considers a copy publishes nothing.
    fn publish_finished(&self, f: &Fetch, next: &Source, path: &std::path::Path) {
        let (attempt, below) = (f.now().attempt + 1, !next.meets(&f.profile.minimum, f.track.duration));
        let size = next.source_ref().size;
        self.update(f, |p| {
            p.attempt = attempt;
            p.source = Some(next.clone());
            p.below = below;
            p.choices.clear();
            p.ranges = Ranges::front(size);
            p.speed = 0;
            p.queue_pos = None;
            p.path = Some(path.to_path_buf());
            p.error = None;
            p.status = Status::Streaming;
        });
    }

    /// Whether the start on `next` is hedged (ADR-0019): a playing song's start on a copy lull
    /// chose, from a peer. Not a preload or a side fetch (nobody waits on them), nor a copy whose
    /// first bytes are already here from an earlier fetch: it plays them at once.
    async fn hedges(&self, f: &Fetch, patience: Patience, next: &Source) -> bool {
        if patience != Patience::Brisk || priority_of(f) != Priority::Start || youtube::is_youtube(&next.source_ref()) {
            return false;
        }
        let source = next.source_ref();
        // A whole file another release left in the cache is no start to hedge: it is used as it
        // lies, or waited for, never opened by a second writer.
        if self.sources.get(&f.track, &source).is_some()
            && self.cache.finished_file(&source).await.is_ok_and(|e| e.is_some())
        {
            return false;
        }
        let partial = self.cache.partial(&f.track.id, &source).await;
        // A cache that can't be read hedges nothing: the one leg that follows meets the error.
        partial.is_ok_and(|e| !e.and_then(|e| e.ranges).is_some_and(|r| r.has(0)))
    }

    /// The listener's pick first, then the first untried copy in the profile's order that
    /// passes its minimum. With nothing known about the song, searches for it first
    /// ("finding"). When copies exist but none passes, the profile's `below` rule decides.
    async fn next_source(
        &self,
        f: &Fetch,
        pick: Option<&SourceRef>,
        tried: &[SourceRef],
        stop: &mut watch::Receiver<bool>,
    ) -> Result<Source, Stop> {
        if let Some(pick) = pick.filter(|p| !tried.contains(p)) {
            // A named size is part of the copy: a listing of another size at that path is another
            // upload's.
            let independently_matched = self
                .sources
                .get(&f.track, pick)
                .filter(|s| pick.size == 0 || s.size == pick.size);
            if let Some(source) = independently_matched.as_ref() {
                self.cache
                    .certify_listed(&f.track, source)
                    .await
                    .map_err(|e| Stop::Failed(reason(&e)))?;
                return Ok(source.clone());
            }
            // A copy the play's own selected file named, offered to it and answered by it.
            if f.evidence_names(pick)
                && let Some(source) = self.sources.get_for_result(&f.track, pick)
            {
                return Ok(source);
            }
            if self
                .cache
                .certified(&f.track, pick)
                .await
                .map_err(|e| Stop::Failed(reason(&e)))?
            {
                return bare_source(pick, f.track.duration)
                    .ok_or_else(|| Stop::Failed(format!("{} is not audio lull can play", pick.path)));
            }
            return Err(Stop::Failed("the selected copy has no recording match".into()));
        }
        let rules = self.rules_of(f);
        let mut searches = 0;
        loop {
            let (mut copies, skipped) = self.untried(f, tried, &rules);
            // A preload goes straight for the preset's highest band, in the order within it.
            if want(f, |w| w.prefetch_only()) {
                copies.sort_by_key(|r| {
                    (
                        policy::lengthless(&r.source, f.track.duration),
                        std::cmp::Reverse(policy::band(&r.source, f.track.duration)),
                    )
                });
            }
            if copies.is_empty() && skipped.none() && tried.is_empty() && searches == 0 {
                // One beside YouTube's lookup that ended since the fetch began is its search.
                if !self.sources.searched_since(&f.track, f.opened) {
                    self.find(f, stop).await?;
                }
                searches += 1;
                continue;
            }
            let peers = copies.len() + tried.len();
            self.update(f, |p| p.peers_found = peers);
            if let Some(passing) = first_choice(&copies, &rules.stream, f.track.duration).filter(|r| r.meets) {
                return Ok(passing.source.clone());
            }
            let Some(best) = copies.first() else {
                return Err(Stop::Failed(
                    match (skipped.queued_out, skipped.left_out, tried.is_empty()) {
                        (0, 0, true) => self.sources.nothing_to_play(&f.track).into(),
                        (0, 0, false) => "no other peer shares this song right now".into(),
                        (0, n, _) => format!(
                            "{n} more {} of this song, but none in a format you stream ({})",
                            if n == 1 {
                                "peer shares a copy"
                            } else {
                                "peers share copies"
                            },
                            rules.stream.minimum.formats_named()
                        ),
                        (n, _, _) => format!(
                            "{n} more peers share this song, each with more than {} people waiting",
                            rules.max_peer_queue
                        ),
                    },
                ));
            };
            if f.racing.load(Ordering::Relaxed) && !policy::may_start(&rules.stream, &best.source, f.track.duration) {
                // Racing YouTube: a copy below the minimum races only under `playBest`.
                return Err(Stop::Failed(format!(
                    "no Soulseek copy meets your streaming minimum ({})",
                    rules.stream.minimum
                )));
            }
            let prefetch_only = want(f, |w| w.prefetch_only());
            match below(f.purpose, &rules, prefetch_only) {
                Below::Take => return Ok(best.source.clone()),
                Below::Search if searches < KEEP_LOOKING_SEARCHES => {
                    if searches > 0 {
                        tokio::select! {
                            _ = tokio::time::sleep(KEEP_LOOKING_GAP) => {}
                            _ = stopped(stop) => return Err(Stop::Cancelled),
                        }
                    }
                    self.find(f, stop).await?;
                    searches += 1;
                }
                Below::Search => {
                    return Err(Stop::Failed(format!(
                        "no copy meets your streaming minimum ({}) after {searches} searches",
                        rules.stream.minimum
                    )));
                }
                Below::Ask => return self.ask(f, copies, stop).await,
                Below::Refuse => {
                    return Err(Stop::Failed(format!(
                        "no other copy meets your saving minimum ({})",
                        rules.save.minimum
                    )));
                }
                Below::Later => {
                    return Err(Stop::Failed(format!(
                        "no copy meets your streaming minimum ({}); it is looked for again when it plays",
                        rules.stream.minimum
                    )));
                }
            }
        }
    }

    /// Copies of peers not tried yet, in the profile's order, and how many were left out for a
    /// long queue. A copy another fetch of the song is transferring keeps its place: `soulseek` waits
    /// for its claim, then serves what the holder finished.
    /// A peer that didn't deliver one copy isn't asked for its others: one that never connected
    /// or kept us queued does the same with the next, which cost a start 6 s more each time.
    fn untried(&self, f: &Fetch, tried: &[SourceRef], rules: &Rules) -> (Vec<Ranked>, Skipped) {
        let untried = self
            .sources
            .ordered(&f.track, rules, f.purpose)
            .into_iter()
            .filter(|r| !tried.iter().any(|t| t.user == r.source.user));
        usable(untried)
    }

    /// Searches Soulseek for the song ("finding").
    async fn find(&self, f: &Fetch, stop: &mut watch::Receiver<bool>) -> Result<(), Stop> {
        self.update(f, |p| p.status = Status::Finding);
        tokio::select! {
            r = self.searches.resolve(&f.track) => r.map_err(|e| Stop::Failed(reason(&e))),
            _ = stopped(stop) => Err(Stop::Cancelled),
        }
    }

    /// `ask`: offers the copies found in the `stream` event. The listener answers by playing
    /// one (`GET /api/stream/{id}?peer=&path=`), which replaces this fetch, or by skipping.
    async fn ask(&self, f: &Fetch, copies: Vec<Ranked>, stop: &mut watch::Receiver<bool>) -> Result<Source, Stop> {
        self.update(f, |p| {
            p.status = Status::Choosing;
            p.choices = copies.into_iter().take(CHOICES).collect();
        });
        tokio::select! {
            _ = tokio::time::sleep(CHOOSE_WAIT) => Err(Stop::Failed(format!(
                "no copy meets your streaming minimum ({}), and none was chosen",
                f.profile.minimum
            ))),
            _ = stopped(stop) => Err(Stop::Cancelled),
        }
    }

    /// Applies a change and publishes `stream`, `transfer` and `job` events when it matters.
    fn update(&self, f: &Fetch, change: impl FnOnce(&mut Progress)) {
        let before = f.now();
        // The file is held before the new path is visible to anyone: no writer or retirement
        // can take it between the path's publication and its hold.
        f.progress.send_modify(|p| {
            change(p);
            if p.path != before.path
                && let (Some(path), Ok(mut file)) = (&p.path, f.file.lock())
            {
                *file = Some(self.cache.hold_file(path));
            }
        });
        let p = f.now();
        if p.ended() {
            f.settle_file();
        }
        if p.status == Status::Done
            && (before.status != Status::Done || p.path != before.path)
            && let Ok(mut stamp) = f.stamp.lock()
        {
            *stamp = p.path.as_deref().and_then(stamp_of);
        }
        let moved = p.status != before.status
            || p.ranges != before.ranges
            || p.ahead != before.ahead
            || p.queue_pos != before.queue_pos
            || p.attempt != before.attempt
            || p.failed_peers.len() != before.failed_peers.len()
            || p.unverified != before.unverified
            || p.unplayable != before.unplayable
            || p.note != before.note;
        if !moved {
            return;
        }
        let streaming = f.want.lock().is_ok_and(|w| w.streaming);
        if streaming && p.status != Status::Cancelled {
            self.bus.publish("stream", self.player_event(f, &p));
            if p.attempt != before.attempt {
                self.better_later(f);
            }
        } else if let Some(live) = self.played_beside(f) {
            // The better copy moved: the player hears how far it is, and when it's ready.
            self.bus.publish("stream", self.player_event(&live, &live.now()));
        }
        self.bus.publish("transfer", transfer_event(f, &p));
        self.bus.publish("job", job_row(f, &p));
    }
}

/// Copies a fetch passes over without trying: their peer's queue is too long, (streaming) their
/// format is switched off.
#[derive(Debug, Default, Clone, Copy)]
struct Skipped {
    queued_out: usize,
    left_out: usize,
}

impl Skipped {
    fn none(&self) -> bool {
        self.queued_out == 0 && self.left_out == 0
    }
}

/// The copies a fetch may take, in their order: none whose format is switched off or whose peer's
/// queue is too long, and how many were left out for each.
fn usable(ordered: impl IntoIterator<Item = Ranked>) -> (Vec<Ranked>, Skipped) {
    let mut skipped = Skipped::default();
    let copies = ordered
        .into_iter()
        .filter(|r| {
            skipped.left_out += usize::from(r.left_out);
            skipped.queued_out += usize::from(r.queue_too_long && !r.left_out);
            !r.left_out && !r.queue_too_long
        })
        .collect();
    (copies, skipped)
}

/// What a fetch by `p` takes first of `copies` (in its order, usable): the first passing the
/// minimum within the cap; one passing above the cap only when no copy within it may start the
/// song; else, under `playBest`, the first of them. `None` leaves it to the `below` rule.
fn first_choice<'a>(copies: &'a [Ranked], p: &StreamProfile, duration: Option<u32>) -> Option<&'a Ranked> {
    if let Some(passing) = copies.iter().find(|r| r.meets && !r.above_max) {
        return Some(passing);
    }
    let within_may_start = copies
        .iter()
        .any(|r| !r.above_max && policy::may_start(p, &r.source, duration));
    if !within_may_start && let Some(passing) = copies.iter().find(|r| r.meets) {
        return Some(passing);
    }
    copies.first().filter(|_| p.below == StreamBelow::PlayBest)
}

/// Where a fetch gets the song, by the listener's YouTube mode (docs/context/youtube.md).
#[derive(Debug, PartialEq, Eq)]
enum Route {
    /// The copy named is a YouTube one (a save's, or the listener's pick).
    Youtube(SourceRef),
    /// Soulseek peers only: YouTube is off, a save named a peer's copy, the listener picked one,
    /// or it fetches a better copy.
    Soulseek,
    /// Soulseek, then YouTube when no peer delivers; with a wait, also when none starts in time.
    SoulseekThenYoutube(Option<Duration>),
    /// Start fast: YouTube and Soulseek at once, whichever sends first plays.
    Race,
}

fn route(
    purpose: Purpose,
    pick: Option<&SourceRef>,
    yt: &youtube::Settings,
    prefetch_only: bool,
    beside: bool,
) -> Route {
    if let Some(copy) = pick.filter(|p| youtube::is_youtube(p)) {
        return Route::Youtube(copy.clone());
    }
    // A copy beside the player's (a better copy, start fast's Soulseek side) is a Soulseek one.
    if purpose != Purpose::Stream || pick.is_some() || beside {
        return Route::Soulseek;
    }
    match yt.mode {
        Mode::Off => Route::Soulseek,
        Mode::Fallback => Route::SoulseekThenYoutube(Some(Duration::from_secs(u64::from(yt.wait_s)))),
        // A preload gets Soulseek's copy, YouTube's only when Soulseek has none; the song's
        // YouTube match is warmed meanwhile, so playing it still starts at once.
        Mode::StartFast if prefetch_only => Route::SoulseekThenYoutube(None),
        Mode::StartFast => Route::Race,
    }
}

/// What to do when copies exist but none passes the profile's minimum.
enum Below {
    /// Take the best of them (`playBest`, `saveBestUpgrade`).
    Take,
    /// Search again for a passing copy (`keepLooking`).
    Search,
    /// Offer them to the listener (`ask`).
    Ask,
    /// A save's fallback: library already applied `wait` or `ask` before it started.
    Refuse,
    /// A preload under `keepLooking` or `ask`: don't search on or wait for an answer nobody is
    /// there to give; the player's own fetch applies the rule when the song plays.
    Later,
}

fn below(purpose: Purpose, rules: &Rules, prefetch_only: bool) -> Below {
    if prefetch_only && purpose == Purpose::Stream {
        return match rules.stream.below {
            StreamBelow::PlayBest => Below::Take,
            StreamBelow::KeepLooking | StreamBelow::Ask => Below::Later,
        };
    }
    match purpose {
        Purpose::Stream => match rules.stream.below {
            StreamBelow::PlayBest => Below::Take,
            StreamBelow::KeepLooking => Below::Search,
            StreamBelow::Ask => Below::Ask,
        },
        Purpose::Save => match rules.save.below {
            SaveBelow::SaveBestUpgrade => Below::Take,
            SaveBelow::Wait | SaveBelow::Ask => Below::Refuse,
        },
    }
}

/// Why neither Soulseek nor YouTube played the song, as one clause the player shows whole: "no
/// peer shares this song right now, and no YouTube upload matches this song". A YouTube reason
/// that doesn't name YouTube ("rate limited") is said as YouTube's.
fn both(soulseek: &str, youtube: &str) -> String {
    if youtube.contains("YouTube") {
        format!("{soulseek}, and {youtube}")
    } else {
        format!("{soulseek}, and YouTube: {youtube}")
    }
}

/// An error as the fetch's `error`: the bare reason. "soulseek failed: " is added once, where
/// the error leaves this crate (the stream response, a save), never twice.
pub(crate) fn reason(e: &Error) -> String {
    match e {
        Error::Upstream { reason, .. } | Error::Unavailable { reason, .. } => reason.clone(),
        other => other.to_string(),
    }
}

/// Who a fetch's requests count as in the hub's lane budget (ADR-0018): a song's own start before
/// a better copy raced for the song playing, before a preload or a copy fetched for later.
fn priority_of(f: &Fetch) -> Priority {
    if want(f, |w| w.prefetch_only()) {
        return Priority::Later;
    }
    match (f.bar.is_some(), f.beside) {
        (true, _) | (_, Some(Beside::Better)) => Priority::Race,
        (_, Some(Beside::StartFast)) => Priority::Later,
        _ => Priority::Start,
    }
}

/// Resolves once `stop` is set (or its sender is gone).
pub async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|s| *s).await;
}

fn want<T>(f: &Fetch, change: impl FnOnce(&mut Want) -> T) -> T {
    let mut w = f.want.lock().unwrap_or_else(|p| p.into_inner());
    change(&mut w)
}

/// A source known only by reference (picked before a restart, named by a save, a YouTube copy):
/// its facts come from the file name alone, a YouTube copy's from its format and the song's length.
pub(crate) fn bare_source(r: &SourceRef, duration: Option<u32>) -> Option<Source> {
    if let Some(copy) = youtube::Copy::of(r) {
        return Some(Source {
            user: r.user.clone(),
            path: r.path.clone(),
            size: r.size,
            facts: copy.facts(r.size, duration),
            ext: copy.ext,
            upload_speed: 0,
            free_slot: true,
            queue: 0,
            length: duration,
        });
    }
    let ext = files::extension(&r.path)?;
    let facts = files::facts(&ext, r.size, files::Attributes::default())?;
    Some(Source {
        user: r.user.clone(),
        path: r.path.clone(),
        size: r.size,
        ext,
        facts,
        upload_speed: 0,
        free_slot: false,
        queue: 0,
        length: None,
    })
}

/// Whether the player can switch to a better copy: all of it is here, or it arrives at least
/// `OUTRUN` times faster than it plays, so from wherever the song is it stays ahead. The player
/// still checks that what arrived covers where the song is.
fn upgrade_ready(p: &Progress, duration: Option<u32>) -> bool {
    match p.status {
        Status::Done => true,
        Status::Streaming => duration
            .filter(|d| *d > 0)
            .is_some_and(|d| p.speed as f64 * f64::from(d) >= OUTRUN * p.size() as f64),
        _ => false,
    }
}

/// Whether the fetch has (or had) `copy`.
fn holds(f: &Fetch, copy: &SourceRef) -> bool {
    f.now().source.is_some_and(|s| s.is(copy))
}

/// Whether `f` has exactly `copy`: peer, path and size, for a refusal, which names one file and
/// not another size a peer shared under the same path.
/// Whether a refusal answered for `copy` of `track` (by the job the listener heard, when given) is
/// about the fetch `f`.
fn answers(f: &Fetch, track: &Track, copy: &SourceRef, answered: Option<(&str, Option<&str>)>) -> bool {
    same_recording(f, track) && holds_exactly(f, copy) && answered.is_none_or(|(job, _)| f.job_id == job)
}

fn holds_exactly(f: &Fetch, copy: &SourceRef) -> bool {
    f.now().source.is_some_and(|s| s.is(copy) && s.size == copy.size)
}

/// Cached copies, best first by `rank` (lowest first), then the most recently played.
fn best_first<K: Ord>(mut entries: Vec<Entry>, rank: impl Fn(&Entry) -> K) -> Vec<Entry> {
    entries.sort_by_cached_key(|e| (rank(e), -e.used_at));
    entries
}

/// `fallback`: resolves once `wait` has passed since the song's copies were known and no peer is
/// sending (queued, between peers, or `keepLooking` searching again). Never without a `wait`.
///
/// The search that first finds the copies doesn't count: one queued behind others in slskd, or a
/// looser second one, would otherwise use up the wait before any peer was asked, and the song
/// would turn to YouTube while hundreds of peers share it. That search ends on its own
/// (`search.rs`), and one that finds no copy fails the attempt at once, so YouTube still follows
/// without waiting.
async fn too_slow(mut progress: watch::Receiver<Progress>, wait: Option<Duration>) {
    let Some(wait) = wait else {
        return std::future::pending().await;
    };
    let _ = progress
        .wait_for(|p| p.status != Status::Finding || p.peers_found > 0)
        .await;
    tokio::time::sleep(wait).await;
    let _ = progress
        .wait_for(|p| matches!(p.status, Status::Finding | Status::Queued | Status::Fallback))
        .await;
}

/// Why `too_slow` gave Soulseek up, from where it stood then: peers asked that never sent, or
/// copies found that none of which passes the streaming minimum (`keepLooking` still searching).
fn too_slow_why(at: &Progress, wait: Duration) -> String {
    let s = wait.as_secs();
    let queued = at.source.as_ref().filter(|_| at.status == Status::Queued);
    let mut peers: Vec<&str> = at.failed_peers.iter().map(|p| p.peer.as_str()).collect();
    peers.extend(queued.map(|s| s.user.as_str()));
    peers.extend(at.asking.iter().map(String::as_str));
    peers.sort_unstable();
    peers.dedup();
    match peers.len() {
        0 => format!("no Soulseek copy that meets your streaming minimum turned up within {s} s"),
        1 => format!("the Soulseek peer asked didn't start sending within {s} s"),
        n => format!("none of the {n} Soulseek peers asked started sending within {s} s"),
    }
}

/// Whether the song's first bytes are here to play: what the player's response waits for.
fn sent(p: &Progress) -> bool {
    p.path.is_some() && p.ranges.has(0)
}

/// Start fast's race: resolves with whether Soulseek's side (`u`) sent the song's first bytes
/// (true), or ended without them, or turned to YouTube itself (false). Never without a side.
async fn soulseek_sends(u: Option<Arc<Fetch>>) -> bool {
    let Some(u) = u else {
        return std::future::pending().await;
    };
    let mut progress = u.progress();
    let first = progress.wait_for(|p| p.ended() || sent(p)).await.map(|p| p.clone());
    first.is_ok_and(|p| (sent(&p) || p.status == Status::Done) && !u.on_youtube.load(Ordering::Relaxed))
}

/// Why the player couldn't switch to the better copy mid-song (`POST /api/stream/{id}/not-switched`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NotSwitched {
    /// The two copies didn't line up closely enough to switch without a jump.
    Mismatch,
    /// The song was too near its end.
    NearEnd,
    /// The player can't play two copies side by side (the Android app's own player).
    CantSwitch,
    /// It was tried and didn't work out (the player was busy, the copy too slow to start).
    Failed,
}

impl NotSwitched {
    fn words(self) -> &'static str {
        match self {
            NotSwitched::Mismatch => "the two copies couldn't be lined up closely enough to switch without a jump",
            NotSwitched::NearEnd => "the song was nearly over",
            NotSwitched::CantSwitch => "this player can't line two copies up",
            NotSwitched::Failed => "switching didn't work out",
        }
    }
}

/// Whether `f` plays for the queue entry a request names: the same `play` when both carry one,
/// and the same selected file (or none) always. A file alone is no identity: two entries may
/// choose it.
fn same_entry(f: &Fetch, evidence: Option<&SourceRef>, play: Option<&str>) -> bool {
    let own = f.evidence();
    let same_file = match evidence {
        Some(file) => {
            own.len() == 1
                && own
                    .iter()
                    .all(|known| known.user == file.user && known.path == file.path)
        }
        None => own.is_empty(),
    };
    // Two entries with no selected file of their own want the same ordinary copy of the
    // recording: they share the transfer (the later one joins it), never a file one selected.
    let bare = evidence.is_none() && f.evidence().is_empty();
    same_file && (bare || f.play.get().is_none() || play.is_none_or(|theirs| f.has_play(theirs)))
}

/// Whether a fetch beside the play (a race, a better copy, a preload) is for `play`'s entry and
/// recording: it never carries another entry's evidence or hands over to another entry.
fn beside_of(side: &Fetch, play: &Fetch) -> bool {
    same_recording(side, &play.track)
        && same_entry(side, play.evidence().first(), play.play.get().map(String::as_str))
        && side.evidence().len() == play.evidence().len()
}

/// Whether `f` transfers the recording `track` names: the same id under other facts is another.
fn same_recording(f: &Fetch, track: &Track) -> bool {
    lull_core::catalog::recording_key(&f.track) == lull_core::catalog::recording_key(track)
}

/// Where a fetch is a running fetch in `map`, not one that failed or was cancelled.
fn running(map: &Mutex<HashMap<Key, Arc<Fetch>>>, key: &Key) -> Option<Arc<Fetch>> {
    let m = map.lock().ok()?;
    m.get(key)
        .filter(|f| !matches!(f.now().status, Status::Failed | Status::Cancelled))
        .cloned()
}

fn stream_status(s: Status) -> &'static str {
    match s {
        Status::Finding => "finding",
        Status::Choosing => "choose",
        Status::Queued => "queued",
        Status::Buffering => "buffering",
        Status::Streaming | Status::Done => "streaming",
        Status::Stalled => "stalled",
        Status::Fallback => "fallback",
        Status::Failed | Status::Cancelled => "failed",
    }
}

fn transfer_state(s: Status) -> &'static str {
    match s {
        Status::Finding | Status::Choosing | Status::Queued => "queued",
        Status::Buffering | Status::Streaming => "transferring",
        Status::Stalled | Status::Fallback => "stalled",
        Status::Done => "done",
        Status::Failed => "failed",
        Status::Cancelled => "cancelled",
    }
}

/// What a listener's answer about the sound ("Right song?") says they heard: the queue
/// entry's play, the fetch's job and its attempt (each fallback is another attempt, another copy).
#[derive(Clone, Copy)]
pub struct Heard<'a> {
    pub play: Option<&'a str>,
    pub job: &'a str,
    pub attempt: u32,
}

/// What one fetch is playing, read at one moment: the recording, the copy it has now and, once
/// the play finished, the file that was heard with what it was then.
pub struct Playing {
    pub track: Track,
    pub copy: Option<SourceRef>,
    pub file: Option<(PathBuf, FileStamp)>,
    /// Keeps the heard file in place until the answer about it is done: the fetch that played it
    /// may end meanwhile, and no writer or eviction takes a file somebody holds.
    pub hold: Option<crate::cache::FileHold>,
}

fn stamp_of(path: &std::path::Path) -> Option<FileStamp> {
    std::fs::metadata(path).ok().map(|m| FileStamp::of(&m))
}

pub fn stream_event(f: &Fetch, p: &Progress) -> serde_json::Value {
    let mut event = json!({
        "trackId": f.track.id,
        "jobId": f.job_id,
        "status": stream_status(p.status),
        "peer": p.source.as_ref().map(|s| &s.user),
        "format": p.source.as_ref().map(|s| &s.facts.format),
        "peersFound": p.peers_found,
        "queuePos": p.queue_pos,
        "received": p.received(),
        "ranges": p.ranges.fractions(p.size()),
        "size": p.size(),
        "speed": p.speed,
        "attempt": p.attempt,
        "failedPeers": p.failed_peers,
        "error": p.error,
        "belowMinimum": p.below,
        "seekAheadS": p.ahead,
        "youtube": p.source.as_ref().is_some_and(|s| youtube::is_youtube(&s.source_ref())),
        "unverified": p.unverified,
        "unplayable": p.unplayable,
        "replaces": f.replaces.get(),
        "play": f.play.get(),
        "plays": f.plays(),
    });
    if p.status == Status::Choosing {
        event["choices"] = json!(p.choices);
    }
    event
}

fn transfer_event(f: &Fetch, p: &Progress) -> serde_json::Value {
    json!({
        "jobId": f.job_id,
        "trackId": f.track.id,
        "peer": p.source.as_ref().map(|s| &s.user),
        "state": transfer_state(p.status),
        "queuePos": p.queue_pos,
        "received": p.received(),
        "size": p.size(),
        "speed": p.speed,
        "error": p.error,
    })
}

/// The Activity panel's row (`MOCK.activity` shape), also published as the `job` event.
fn job_row(f: &Fetch, p: &Progress) -> serde_json::Value {
    json!({
        "jobId": f.job_id,
        "kind": "transfer",
        "trackId": f.track.id,
        "peer": p.source.as_ref().map(|s| &s.user),
        "speed": (p.speed as f64 / 100_000.0).round() / 10.0,
        "pct": p.pct(),
        "state": transfer_state(p.status),
        "queuePos": p.queue_pos,
        "started": f.started,
        "error": p.error,
        "unplayable": p.unplayable,
        "note": p.note,
    })
}

/// Tests play as a device of the hub's own profile (Desktop's, or the one a test's rules set),
/// unless they say which.
#[cfg(test)]
impl Fetcher {
    pub async fn play(&self, track: Track, pick: Option<SourceRef>) -> Result<Arc<Fetch>> {
        let profile = self.rules.get().stream;
        self.stream(track, pick, &profile).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_stream_reads_as_one_sentence() {
        let inner = Error::upstream("soulseek", "answered 500 Internal Server Error");
        let shown = Error::upstream("soulseek", reason(&inner)).to_string();
        assert_eq!(shown, "soulseek failed: answered 500 Internal Server Error");
        let disk = Error::unavailable("soulseek", "the transfers disk is full");
        assert_eq!(reason(&disk), "the transfers disk is full");
    }

    #[test]
    fn both_sources_failing_reads_as_one_clause() {
        assert_eq!(
            both(
                "no peer shares this song right now",
                "no YouTube upload matches this song"
            ),
            "no peer shares this song right now, and no YouTube upload matches this song"
        );
        assert_eq!(
            both("no peer shares this song right now", "rate limited"),
            "no peer shares this song right now, and YouTube: rate limited"
        );
    }

    /// The skip seen live: a search queued in slskd plus a looser one used up `fallback`'s 10 s
    /// before any peer was asked, while 300 peers shared the song.
    #[tokio::test(start_paused = true)]
    async fn the_fallback_wait_counts_from_when_the_copies_are_known_not_from_the_search() {
        let wait = Duration::from_secs(10);
        let (tx, rx) = watch::channel(Progress::new(Status::Finding));
        let slow = tokio::spawn(too_slow(rx, Some(wait)));
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(!slow.is_finished(), "a search still running uses up none of the wait");

        tx.send_modify(|p| p.peers_found = 77);
        tokio::time::sleep(Duration::from_secs(1)).await;
        tx.send_modify(|p| p.status = Status::Queued);
        tokio::time::sleep(Duration::from_secs(8)).await;
        assert!(!slow.is_finished(), "the peers asked get the whole wait");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(slow.is_finished(), "no peer sending once it's up: YouTube's turn");

        let (tx, rx) = watch::channel(Progress::new(Status::Queued));
        let slow = tokio::spawn(too_slow(rx, Some(wait)));
        tx.send_modify(|p| p.status = Status::Streaming);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!slow.is_finished(), "a peer sending is never given up on");
    }

    #[test]
    fn giving_soulseek_up_says_whether_peers_were_asked() {
        let wait = Duration::from_secs(10);
        let failed = |peer: &str| FailedPeer {
            peer: peer.into(),
            at: 0,
        };
        let looking = Progress {
            peers_found: 4,
            ..Progress::new(Status::Finding)
        };
        assert_eq!(
            too_slow_why(&looking, wait),
            "no Soulseek copy that meets your streaming minimum turned up within 10 s"
        );
        let asking = Progress {
            source: Some(peer_copy("a", "mp3", 1)),
            ..Progress::new(Status::Queued)
        };
        assert_eq!(
            too_slow_why(&asking, wait),
            "the Soulseek peer asked didn't start sending within 10 s"
        );
        let between = Progress {
            failed_peers: vec![failed("a"), failed("a"), failed("b")],
            source: Some(peer_copy("c", "mp3", 1)),
            ..Progress::new(Status::Queued)
        };
        assert_eq!(
            too_slow_why(&between, wait),
            "none of the 3 Soulseek peers asked started sending within 10 s",
            "a peer asked for two of its copies counts once"
        );
    }

    #[test]
    fn the_youtube_mode_decides_where_the_players_fetch_looks_and_saves_keep_their_copy() {
        let peer = SourceRef {
            user: "peer".into(),
            path: "Music\\A\\01 - Song.flac".into(),
            size: 1,
        };
        let yt_copy = youtube::Copy {
            video: "LUjGtyYEi90".into(),
            format: "251".into(),
            ext: "webm".into(),
            section: None,
        }
        .source_ref(5_730_310);
        let mut yt = youtube::Settings::default();
        let player = |yt: &youtube::Settings, preload: bool| route(Purpose::Stream, None, yt, preload, false);

        assert_eq!(player(&yt, false), Route::Soulseek, "off by default");
        yt.mode = Mode::Fallback;
        yt.wait_s = 25;
        assert_eq!(
            player(&yt, false),
            Route::SoulseekThenYoutube(Some(Duration::from_secs(25)))
        );
        assert_eq!(
            player(&yt, true),
            Route::SoulseekThenYoutube(Some(Duration::from_secs(25)))
        );
        yt.mode = Mode::StartFast;
        assert_eq!(player(&yt, false), Route::Race);
        assert_eq!(
            player(&yt, true),
            Route::SoulseekThenYoutube(None),
            "a preload fetches Soulseek's copy; YouTube only when there is none"
        );
        assert_eq!(
            route(Purpose::Stream, None, &yt, false, true),
            Route::Soulseek,
            "a copy beside the player's (a better copy, start fast's Soulseek side) is a Soulseek one, whatever the mode"
        );
        assert_eq!(
            route(Purpose::Save, None, &yt, false, false),
            Route::Soulseek,
            "a save never turns to YouTube by itself"
        );
        assert_eq!(
            route(Purpose::Stream, Some(&peer), &yt, false, false),
            Route::Soulseek,
            "the listener's pick"
        );
        assert_eq!(
            route(
                Purpose::Save,
                Some(&yt_copy),
                &youtube::Settings::default(),
                false,
                false
            ),
            Route::Youtube(yt_copy.clone()),
            "a save that named a YouTube copy gets it"
        );
    }

    #[test]
    fn a_youtube_copy_carries_its_own_badge_and_plays_its_native_type() {
        let r = youtube::Copy {
            video: "LUjGtyYEi90".into(),
            format: "140".into(),
            ext: "m4a".into(),
            section: None,
        }
        .source_ref(5_152_490);
        let s = bare_source(&r, Some(318));
        assert_eq!(s.as_ref().map(|s| s.facts.format.as_str()), Some("YouTube · AAC 128"));
        assert_eq!(s.as_ref().map(|s| s.ext.as_str()), Some("m4a"));
        assert_eq!(s.map(|s| s.user), Some(youtube::PEER.to_owned()));
    }

    fn peer_copy(user: &str, ext: &str, size: u64) -> Source {
        copy_of(
            &SourceRef {
                user: user.into(),
                path: format!("Music\\A\\01 - Song.{ext}"),
                size,
            },
            ext,
        )
    }

    /// A copy as a search reports it; its bitrate comes from its size and the song's length.
    fn copy_of(r: &SourceRef, ext: &str) -> Source {
        let lossless = ext == "flac";
        Source {
            user: r.user.clone(),
            path: r.path.clone(),
            size: r.size,
            ext: ext.into(),
            facts: lull_core::model::FileFacts {
                format: ext.to_uppercase(),
                codec: ext.to_uppercase(),
                lossless,
                khz: Some(44.1),
                bits: lossless.then_some(16),
                kbps: None,
                size_bytes: Some(r.size),
            },
            upload_speed: 0,
            free_slot: true,
            queue: 0,
            length: Some(200),
        }
    }

    fn playing(source: Source, status: Status, received: u64, speed: u64) -> Progress {
        Progress {
            attempt: 1,
            ranges: Ranges::front(received),
            speed,
            source: Some(source),
            ..Progress::new(status)
        }
    }

    #[test]
    fn a_better_copy_is_ready_once_all_of_it_is_here_or_it_outruns_the_song() {
        // 30 MB of FLAC for a 200 s song plays at 150 KB/s.
        let flac = peer_copy("peer", "flac", 30_000_000);
        let at = |status, speed| upgrade_ready(&playing(flac.clone(), status, 5_000_000, speed), Some(200));
        assert!(at(Status::Done, 0), "all of it is here");
        assert!(
            at(Status::Streaming, 400_000),
            "arriving 2.7 times faster than it plays"
        );
        assert!(
            !at(Status::Streaming, 200_000),
            "1.3 times: from late in the song it might not stay ahead"
        );
        assert!(!at(Status::Stalled, 400_000), "a stalled transfer isn't ready");
        assert!(!at(Status::Buffering, 400_000), "nor one that has only started");
        assert!(
            !upgrade_ready(&playing(flac, Status::Streaming, 5_000_000, 400_000), None),
            "without the song's length, only a finished copy"
        );
    }

    #[test]
    fn a_later_play_takes_the_best_cached_copy_not_the_latest() {
        let entry = |user: &str, ext: &str, used_at| Entry {
            track: TrackId("t".into()),
            source: peer_copy(user, ext, 9_000_000).source_ref(),
            path: PathBuf::from(format!("{user}.{ext}")),
            complete: true,
            used_at,
            ranges: None,
        };
        let yt = Entry {
            source: youtube::Copy {
                video: "LUjGtyYEi90".into(),
                format: "251".into(),
                ext: "webm".into(),
                section: None,
            }
            .source_ref(5_730_310),
            ..entry("x", "mp3", 400)
        };
        let below = entry("below", "mp3", 300);
        let second = entry("second", "mp3", 200);
        let first = entry("first", "flac", 100);
        // The profile ranks first, then second; below fails the minimum.
        let rank = |e: &Entry| match e.source.user.as_str() {
            "first" => (false, 0),
            "second" => (false, 1),
            "below" => (true, 2),
            _ => (false, usize::MAX),
        };
        let users = |v: Vec<Entry>| v.into_iter().map(|e| e.source.user).collect::<Vec<_>>();
        let best = best_first(vec![yt, below, second, first], rank);
        assert_eq!(
            users(best),
            ["first", "second", youtube::PEER, "below"],
            "passing before below whatever the source, Soulseek before YouTube, then the profile's order, whatever was played last"
        );
    }

    #[test]
    fn a_preload_never_waits_for_a_choice_or_keeps_searching() {
        let mut rules = Rules::default();
        rules.stream.below = StreamBelow::PlayBest;
        assert!(matches!(below(Purpose::Stream, &rules, true), Below::Take));
        rules.stream.below = StreamBelow::KeepLooking;
        assert!(matches!(below(Purpose::Stream, &rules, true), Below::Later));
        rules.stream.below = StreamBelow::Ask;
        assert!(matches!(below(Purpose::Stream, &rules, true), Below::Later));
        assert!(
            matches!(below(Purpose::Stream, &rules, false), Below::Ask),
            "once the player streams it, the listener is asked"
        );
    }

    mod against_slskd {
        use std::collections::HashMap;
        use std::sync::{Arc, RwLock};
        use std::time::Duration;

        use async_trait::async_trait;
        use lull_core::events::Bus;
        use lull_core::ids::{AlbumId, ArtistId, TrackId};
        use lull_core::model::{SourceRef, Track};
        use lull_core::seams::Youtube;
        use lull_core::status::Status as Services;
        use lull_core::youtube::{Found, Want};
        use lull_core::{Error, Result};

        use super::super::{Fetch, Fetcher, Status};
        use crate::cache::Cache;
        use crate::fake_slskd::{Fake, Peer};
        use crate::peers::Peers;
        use crate::rules::{Current, Rules};
        use crate::search::Searches;
        use crate::sources::{Source, Sources};

        const REMOTE: &str = "Music\\Artist\\Album\\01 - Song.mp3";

        struct NoYoutube;

        #[async_trait]
        impl Youtube for NoYoutube {
            async fn find(&self, _: &Track, _: Want) -> Result<Option<Found>> {
                Ok(None)
            }
            async fn download(&self, _: &SourceRef, _: &std::path::Path) -> Result<()> {
                Err(Error::unavailable("youtube", "not in tests"))
            }
        }

        fn track() -> Track {
            Track {
                id: TrackId("t-1".into()),
                title: "Song".into(),
                artist_id: ArtistId("ar-1".into()),
                artist: "Artist".into(),
                album_id: AlbumId("al-1".into()),
                album: "Album".into(),
                year: None,
                no: Some(1),
                disc: None,
                duration: Some(200),
                tags: Vec::new(),
                saved: false,
                file: None,
            }
        }

        async fn fetcher(fake: &Fake, rules: Rules) -> Result<Fetcher> {
            let db = lull_core::db::Db::memory()?;
            db.migrate(&crate::MIGRATIONS)?;
            let bus = Bus::new();
            let cache = Cache::new(db.clone(), Services::new(bus.clone()), fake.root.clone(), u64::MAX / 2);
            let peers = Peers::load(db.clone()).await?;
            let sources = Sources::new(peers.clone(), Vec::new());
            let searches = Searches::new(fake.slskd.clone(), bus.clone(), db, sources.clone());
            Ok(Fetcher::new(
                fake.slskd.clone(),
                Arc::new(RwLock::new(fake.layout.clone())),
                cache,
                peers,
                sources,
                searches,
                bus,
                Current::from(rules),
                Arc::new(NoYoutube),
            ))
        }

        /// How the song's fetch ended: the one the player follows, through start fast's race
        /// handing it to Soulseek's copy (`last`).
        async fn ended(f: &Arc<Fetch>) -> Result<super::super::Progress> {
            let mut f = f.clone();
            loop {
                let mut rx = f.progress();
                let ended = tokio::time::timeout(Duration::from_secs(30), rx.wait_for(|p| p.ended())).await;
                let p = ended
                    .map_err(|_| Error::internal("the fetch never ended"))?
                    .map_err(|_| Error::internal("gone"))?
                    .clone();
                match f.successor() {
                    Some(next) => f = next,
                    None => return Ok(p),
                }
            }
        }

        /// Waits until `f` has picked the copy it fetches: a fetch starts in `Finding` with none.
        async fn picked(f: &Arc<Fetch>) -> Result<super::super::Source> {
            let mut rx = f.progress();
            let p = tokio::time::timeout(Duration::from_secs(30), rx.wait_for(|p| p.source.is_some()))
                .await
                .map_err(|_| Error::internal("the fetch never picked a copy"))?
                .map_err(|_| Error::internal("gone"))?
                .clone();
            p.source.ok_or_else(|| Error::internal("picked no copy"))
        }

        /// The fetch that took over from `f`, and from it, and so on: the one the player follows.
        fn last(f: &Arc<Fetch>) -> Arc<Fetch> {
            let mut f = f.clone();
            while let Some(next) = f.successor() {
                f = next;
            }
            f
        }

        /// Two uploads of the song: `find` gives the first until it is dropped for the song, then
        /// the second. The first's sound isn't the song (ADR-0016).
        struct TwoUploads {
            finds: std::sync::atomic::AtomicUsize,
        }

        const SIZE: u64 = 40_000;

        fn upload(video: &str) -> SourceRef {
            lull_core::youtube::Copy {
                video: video.into(),
                format: "140".into(),
                ext: "m4a".into(),
                section: None,
            }
            .source_ref(SIZE)
        }

        #[async_trait]
        impl Youtube for TwoUploads {
            async fn find(&self, _: &Track, _: Want) -> Result<Option<Found>> {
                let n = self.finds.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(Some(Found {
                    source: upload(if n == 0 { "wrongupload" } else { "rightupload" }),
                    title: "Song".into(),
                    channel: "Artist - Topic".into(),
                    official: true,
                }))
            }
            async fn download(&self, _: &SourceRef, dest: &std::path::Path) -> Result<()> {
                std::fs::write(dest, vec![7u8; SIZE as usize]).map_err(|e| Error::internal(e.to_string()))
            }
            async fn checked(&self, _: &Track, source: &SourceRef, _: &std::path::Path) -> Option<bool> {
                Some(!source.path.contains("wrongupload"))
            }
        }

        async fn with_youtube(fake: &Fake, rules: Rules, youtube: Arc<dyn Youtube>) -> Result<Fetcher> {
            with_db(fake, lull_core::db::Db::memory()?, rules, youtube).await
        }

        /// A hub over `db`: a restart reopens the same database file and the same cache folder.
        async fn with_db(
            fake: &Fake,
            db: lull_core::db::Db,
            rules: Rules,
            youtube: Arc<dyn Youtube>,
        ) -> Result<Fetcher> {
            db.migrate(&crate::MIGRATIONS)?;
            let bus = Bus::new();
            let cache = Cache::new(db.clone(), Services::new(bus.clone()), fake.root.clone(), u64::MAX / 2);
            let peers = Peers::load(db.clone()).await?;
            let sources = Sources::new(peers.clone(), Vec::new());
            let searches = Searches::new(fake.slskd.clone(), bus.clone(), db, sources.clone());
            Ok(Fetcher::new(
                fake.slskd.clone(),
                Arc::new(RwLock::new(fake.layout.clone())),
                cache,
                peers,
                sources,
                searches,
                bus,
                Current::from(rules),
                youtube,
            ))
        }

        #[tokio::test]
        async fn an_official_youtube_copy_that_isnt_the_song_gives_way_to_the_next() -> Result<()> {
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::new(), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let mut rules = Rules::default();
            rules.youtube.mode = lull_core::youtube::Mode::StartFast;
            let youtube = Arc::new(TwoUploads {
                finds: Default::default(),
            });
            let fetcher = with_youtube(&fake, rules, youtube).await?;
            let p = ended(&fetcher.play(track(), None).await?).await?;
            assert_eq!(p.status, Status::Done, "{:?}", p.error);
            let playing = p.source.map(|s| s.source_ref().path).unwrap_or_default();
            assert!(playing.contains("rightupload"), "{playing}");
            // A second attempt: the player reopens the song on it.
            assert_eq!(p.attempt, 2);
            Ok(())
        }

        #[tokio::test]
        async fn a_youtube_copy_the_listener_picked_plays_whatever_its_check_says() -> Result<()> {
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::new(), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let mut rules = Rules::default();
            rules.youtube.mode = lull_core::youtube::Mode::StartFast;
            let youtube = Arc::new(TwoUploads {
                finds: Default::default(),
            });
            let fetcher = with_youtube(&fake, rules, youtube).await?;
            let p = ended(&fetcher.play(track(), Some(upload("wrongupload"))).await?).await?;
            assert_eq!(p.status, Status::Done, "{:?}", p.error);
            assert_eq!(p.attempt, 1);
            Ok(())
        }

        /// YouTube's lookup as it was live for a song it couldn't match (2026-11-06): it takes
        /// `LOOKUP` (several yt-dlp runs), then finds an upload of the song, or (`found` false) none.
        struct SlowLookup {
            found: bool,
        }

        const LOOKUP: Duration = Duration::from_secs(3);

        #[async_trait]
        impl Youtube for SlowLookup {
            async fn find(&self, _: &Track, _: Want) -> Result<Option<Found>> {
                tokio::time::sleep(LOOKUP).await;
                Ok(self.found.then(|| Found {
                    source: upload("rightupload"),
                    title: "Song".into(),
                    channel: "Artist - Topic".into(),
                    official: true,
                }))
            }
            async fn download(&self, _: &SourceRef, dest: &std::path::Path) -> Result<()> {
                std::fs::write(dest, vec![7u8; SIZE as usize]).map_err(|e| Error::internal(e.to_string()))
            }
        }

        async fn start_fast(found: bool) -> Result<(Fake, Fetcher)> {
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), vec![5u8; 40_000])]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let mut rules = Rules::default();
            rules.youtube.mode = lull_core::youtube::Mode::StartFast;
            let fetcher = with_youtube(&fake, rules, Arc::new(SlowLookup { found })).await?;
            Ok((fake, fetcher))
        }

        #[tokio::test]
        async fn a_song_youtube_cant_match_starts_on_soulseek_without_waiting_out_the_lookup() -> Result<()> {
            // Live: 久石譲's 風のとおり道 (Acoustic Version) took 15 s to start, YouTube's lookup
            // first and only then Soulseek's search. Now they run at once.
            let (fake, fetcher) = start_fast(false).await?;
            let t0 = std::time::Instant::now();
            let p = ended(&fetcher.play(track(), None).await?).await?;
            let took = t0.elapsed();
            assert_eq!(p.status, Status::Done, "{:?}", p.error);
            assert_eq!(p.source.map(|s| s.user), Some("peer".to_owned()));
            assert_eq!(fake.searches().len(), 1, "one search: {:?}", fake.searches());
            // In order it took the lookup and the search, one after the other.
            assert!(
                took < LOOKUP + crate::fake_slskd::SEARCH_TAKES,
                "{took:?}: the search waited for YouTube's lookup"
            );
            Ok(())
        }

        #[tokio::test]
        async fn start_fasts_race_takes_the_search_that_ran_beside_youtubes_lookup() -> Result<()> {
            // Nothing known: the one search finds the peer's copy (1 s) while YouTube's lookup
            // takes 3 s, so Soulseek's copy starts the song and YouTube's never downloads.
            let (fake, fetcher) = start_fast(true).await?;
            let opened = fetcher.play(track(), None).await?;
            let p = ended(&opened).await?;
            assert_eq!(p.status, Status::Done, "{:?}", p.error);
            assert_eq!(p.source.map(|s| s.user), Some("peer".to_owned()));
            assert_eq!(fake.searches().len(), 1, "no second search: {:?}", fake.searches());
            assert_eq!(opened.now().status, Status::Cancelled, "YouTube's side stopped");
            Ok(())
        }

        /// One official upload of the song, always the song.
        struct OneUpload;

        #[async_trait]
        impl Youtube for OneUpload {
            async fn find(&self, _: &Track, _: Want) -> Result<Option<Found>> {
                Ok(Some(Found {
                    source: upload("rightupload"),
                    title: "Song".into(),
                    channel: "Artist - Topic".into(),
                    official: true,
                }))
            }
            async fn download(&self, _: &SourceRef, dest: &std::path::Path) -> Result<()> {
                std::fs::write(dest, vec![7u8; SIZE as usize]).map_err(|e| Error::internal(e.to_string()))
            }
        }

        /// The copy as the song's own search found it: a pick is played only when matching knows it.
        fn found_by_search(fetcher: &Fetcher, pick: &SourceRef) {
            fetcher
                .sources
                .add(HashMap::from([(track().id, vec![super::copy_of(pick, "mp3")])]));
        }

        fn shared(user: &str, path: &str, size: u64, ext: &str, kbps: Option<u32>, lossless: bool) -> Source {
            Source {
                user: user.into(),
                path: path.into(),
                size,
                ext: ext.into(),
                facts: lull_core::model::FileFacts {
                    format: ext.to_uppercase(),
                    codec: ext.to_uppercase(),
                    lossless,
                    khz: Some(44.1),
                    bits: lossless.then_some(16),
                    kbps,
                    size_bytes: Some(size),
                },
                upload_speed: 2_000_000,
                free_slot: true,
                queue: 0,
                length: Some(200),
            }
        }

        /// Controls for a song's stream (stop, switch, the answer to "Right song?") act on the
        /// queue entry that owns the live fetch only: another entry of the same song, or the
        /// same entry after a fallback to another attempt, changes nothing.
        #[tokio::test]
        async fn a_control_from_another_entry_of_the_song_never_acts_on_the_live_play() -> Result<()> {
            let bytes: Vec<u8> = vec![7u8; 300_000];
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let db = lull_core::db::Db::memory()?;
            db.migrate(&crate::MIGRATIONS)?;
            let bus = Bus::new();
            let cache = Cache::new(db.clone(), Services::new(bus.clone()), fake.root.clone(), u64::MAX / 2);
            let peers = Peers::load(db.clone()).await?;
            let sources = Sources::new(peers.clone(), Vec::new());
            let hub = Fetcher::new(
                fake.slskd.clone(),
                Arc::new(RwLock::new(fake.layout.clone())),
                cache.clone(),
                peers.clone(),
                sources.clone(),
                Searches::new(fake.slskd.clone(), bus.clone(), db.clone(), sources),
                bus.clone(),
                Current::from(Rules::default()),
                Arc::new(NoYoutube),
            );
            let mut file = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            file.length = None;
            let profile = Rules::default().stream;
            hub.sources.add(HashMap::from([(track().id, vec![file.clone()])]));
            hub.sources.mark_exact(&track(), &file.source_ref());
            let entry = crate::fetch::Opening {
                evidence: Some(file.source_ref()),
                play: Some("a".into()),
                ..Default::default()
            };
            let first = hub.stream_entry(track(), entry, &profile).await?;
            let id = track().id;

            let key: crate::fetch::Key = (id.clone(), profile.clone());
            assert!(
                matches!(hub.checked(&key, Some("a")), Ok(Some(_))),
                "its own entry gets its own fetch"
            );
            assert!(
                hub.checked(&key, Some("b")).is_err(),
                "another entry of the song is refused, never handed the live fetch"
            );
            assert!(
                matches!(hub.checked(&key, None), Ok(Some(_))),
                "a caller with no entry acts on the song's live fetch"
            );
            hub.stop_play(&id, &profile, Some("b"));
            assert!(
                hub.live(&key).is_some_and(|f| !f.now().ended()),
                "another entry's stop leaves the play running"
            );
            let heard = |play, job, attempt| crate::fetch::Heard { play, job, attempt };
            let (job, attempt) = (first.job_id.clone(), first.now().attempt);
            assert!(hub.playing(&id, &profile, heard(Some("a"), &job, attempt)).is_some());
            assert!(
                hub.playing(&id, &profile, heard(Some("b"), &job, attempt)).is_none(),
                "another entry's answer"
            );
            assert!(
                hub.playing(&id, &profile, heard(Some("a"), "other-job", attempt))
                    .is_none(),
                "another job"
            );
            assert!(
                hub.playing(&id, &profile, heard(Some("a"), &job, attempt + 1))
                    .is_none(),
                "an attempt that is not the one heard"
            );
            ended(&first).await?;
            // The heard file is the one the play finished, as it was then.
            let file = hub
                .playing(&id, &profile, heard(Some("a"), &job, first.now().attempt))
                .ok_or_else(|| Error::internal("the play is gone"))?
                .file;
            let (path, stamp) = file.ok_or_else(|| Error::internal("a finished play has no heard file"))?;
            // The answer's own hold keeps the file when the fetch that played it is gone.
            let heard = hub
                .playing(&id, &profile, heard(Some("a"), &job, first.now().attempt))
                .ok_or_else(|| Error::internal("the play is gone"))?;
            let before = hub.cache.holders(&path);
            drop(heard);
            assert_eq!(
                hub.cache.holders(&path) + 1,
                before,
                "the heard answer holds the file while it is being answered"
            );
            assert_eq!(
                Some(stamp),
                super::stamp_of(&path),
                "the stamp is the finished file's own"
            );
            Ok(())
        }

        /// A range request carries its queue entry's selected file and is the play running. A
        /// request without it is another entry (a replay, the song through an album): it is its
        /// own fetch.
        #[tokio::test]
        async fn a_range_request_joins_its_entrys_play_and_another_entry_is_its_own_fetch() -> Result<()> {
            let bytes: Vec<u8> = vec![7u8; 300_000];
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let db = lull_core::db::Db::memory()?;
            db.migrate(&crate::MIGRATIONS)?;
            let bus = Bus::new();
            let cache = Cache::new(db.clone(), Services::new(bus.clone()), fake.root.clone(), u64::MAX / 2);
            let peers = Peers::load(db.clone()).await?;
            let sources = Sources::new(peers.clone(), Vec::new());
            let hub = Fetcher::new(
                fake.slskd.clone(),
                Arc::new(RwLock::new(fake.layout.clone())),
                cache.clone(),
                peers.clone(),
                sources.clone(),
                Searches::new(fake.slskd.clone(), bus.clone(), db.clone(), sources),
                bus.clone(),
                Current::from(Rules::default()),
                Arc::new(NoYoutube),
            );
            let mut file = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            file.length = None;
            let profile = Rules::default().stream;
            hub.sources.add(HashMap::from([(track().id, vec![file.clone()])]));
            hub.sources.mark_exact(&track(), &file.source_ref());

            let first = hub.stream_result(track(), file.source_ref(), &profile).await?;
            assert!(!first.now().ended(), "the play is still running");
            let again = hub.stream_result(track(), file.source_ref(), &profile).await?;
            assert!(
                Arc::ptr_eq(&first, &again),
                "the same entry's range request is the same play"
            );
            let (chunk, _) = first_bytes(&again).await?;
            assert!(chunk.iter().all(|b| *b == 7), "and it serves the selected file's bytes");
            assert_eq!(ended(&first).await?.status, Status::Done);

            if let Ok(other) = hub.stream(track(), None, &profile).await {
                assert!(!Arc::ptr_eq(&first, &other), "another entry is its own fetch");
            }
            Ok(())
        }

        /// A file a search listed with no length is an ordinary source of its song (ranked last
        /// where another copy's length agrees): a plain play serves its bytes. After a restart the
        /// cached file replays for its own recording and is never lent to another edit.
        #[tokio::test]
        async fn a_search_row_with_no_length_plays_as_an_ordinary_source_and_its_cached_bytes_stay_with_its_recording()
        -> Result<()> {
            let bytes: Vec<u8> = vec![7u8; 300_000];
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let db_dir = fake.root.join("hub-db");
            let hub = with_db(
                &fake,
                lull_core::db::Db::open(&db_dir)?,
                Rules::default(),
                Arc::new(NoYoutube),
            )
            .await?;
            let mut file = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            file.length = None;
            let profile = Rules::default().stream;
            hub.sources.add(HashMap::from([(track().id, vec![file.clone()])]));
            let f = hub.stream(track(), None, &profile).await?;
            let (chunk, _) = first_bytes(&f).await?;
            assert!(
                chunk.iter().all(|b| *b == 7),
                "the plain play serves the listed file's bytes"
            );
            assert_eq!(ended(&f).await?.status, Status::Done);
            assert!(
                fake.searches().is_empty(),
                "the listing alone was the source: no search ran"
            );

            let served = |played: Result<Arc<Fetch>>| async move {
                match played {
                    Ok(f) => ended(&f).await.map(|p| p.status == Status::Done).unwrap_or(false),
                    Err(_) => false,
                }
            };
            // The hub restarts from its database file and cache folder alone, and the peer is no
            // longer asked for anything: the replay is the cached file.
            let started = fake.starts().len();
            drop(hub);
            let restarted = with_db(
                &fake,
                lull_core::db::Db::open(&db_dir)?,
                Rules::default(),
                Arc::new(NoYoutube),
            )
            .await?;
            let replay = restarted.stream(track(), None, &profile).await?;
            assert_eq!(
                drained(open_range(&replay, "bytes=0-").await?).await?,
                bytes,
                "the same recording replays the cached file's bytes after a restart"
            );
            // A background search for a better copy may run beside the replay; no peer sent a byte.
            assert_eq!(
                fake.starts().len(),
                started,
                "the replay was served from the cache, not a peer"
            );
            let mut other_edit = track();
            other_edit.duration = other_edit.duration.map(|d| d + 60);
            assert!(
                !served(restarted.stream(other_edit, None, &profile).await).await,
                "another edit under the same id is not lent the recording's bytes"
            );
            Ok(())
        }

        /// Two ordinary entries of one song (no selected file) both open; stopping one before either
        /// has its bytes leaves the other served its own range.
        #[tokio::test]
        async fn stopping_one_of_two_ordinary_entries_leaves_the_other_served_its_range() -> Result<()> {
            let bytes: Vec<u8> = (0..300_000usize).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 4_096,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let hub = with_youtube(&fake, Rules::default(), Arc::new(NoYoutube)).await?;
            let mut file = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            file.length = None;
            let profile = Rules::default().stream;
            hub.sources.add(HashMap::from([(track().id, vec![file])]));
            let entry = |play: &str| crate::fetch::Opening {
                play: Some(play.into()),
                ..Default::default()
            };
            let first = hub.stream_entry(track(), entry("a"), &profile).await?;
            let a_range = open_range(&first, "bytes=0-199999").await?;
            let second = hub.stream_entry(track(), entry("b"), &profile).await?;
            let b_range = open_range(&second, "bytes=120000-").await?;
            let key: crate::fetch::Key = (track().id, profile.clone());
            for play in ["a", "b"] {
                assert!(
                    hub.checked(&key, Some(play)).is_ok_and(|f| f.is_some()),
                    "entry {play} is open"
                );
            }
            // Entry a stops while both players' requests are open and before either has its
            // bytes: b is still served its own slice.
            hub.stop_play(&track().id, &profile, Some("a"));
            drop(a_range);
            assert!(
                hub.checked(&key, Some("b"))
                    .is_ok_and(|f| f.is_some_and(|f| Arc::ptr_eq(&f, &second))),
                "stopping a leaves b owning its play"
            );
            assert!(
                drained(b_range).await? == bytes[120_000..],
                "entry b is served its own slice after a stopped"
            );
            assert_eq!(ended(&second).await?.status, Status::Done, "b plays through");
            Ok(())
        }

        /// The last two entries of one song stop together while another entry is opening: the
        /// transfer ends when the last entry leaves and an entry arriving after that is served by
        /// a fetch of its own, never one being cancelled.
        #[tokio::test]
        async fn the_last_two_entries_stopping_together_end_the_transfer_and_a_late_entry_gets_its_own() -> Result<()> {
            let bytes: Vec<u8> = (0..300_000usize).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 4_096,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let hub = Arc::new(with_youtube(&fake, Rules::default(), Arc::new(NoYoutube)).await?);
            let mut file = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            file.length = None;
            let profile = Rules::default().stream;
            hub.sources.add(HashMap::from([(track().id, vec![file])]));
            let entry = |play: &str| crate::fetch::Opening {
                play: Some(play.into()),
                ..Default::default()
            };
            let first = hub.stream_entry(track(), entry("a"), &profile).await?;
            hub.stream_entry(track(), entry("b"), &profile).await?;
            let stops: Vec<_> = ["a", "b"]
                .into_iter()
                .map(|play| {
                    let (hub, profile) = (hub.clone(), profile.clone());
                    tokio::task::spawn_blocking(move || hub.stop_play(&track().id, &profile, Some(play)))
                })
                .collect();
            for stop in stops {
                stop.await.map_err(|e| Error::internal(e.to_string()))?;
            }
            assert_eq!(
                ended(&first).await?.status,
                Status::Cancelled,
                "the last stop cancelled the job both entries played"
            );
            let late = hub.stream_entry(track(), entry("c"), &profile).await?;
            assert!(
                !Arc::ptr_eq(&late, &first),
                "a late entry never joins the fetch that ended"
            );
            assert_eq!(
                drained(open_range(&late, "bytes=0-").await?).await?,
                bytes,
                "the late entry is served the whole file"
            );
            Ok(())
        }

        /// Two entries of one song (a repeat, the song in an album and in a mix) with a selected
        /// file each keep their own transfer, range and play: a control from one finds its own
        /// fetch, stopping one leaves the other running, and an entry that never opened is refused.
        #[tokio::test]
        async fn repeated_entries_keep_their_own_transfer_and_stopping_one_leaves_the_other() -> Result<()> {
            // Every offset holds its own byte, so a range that is served another range's bytes,
            // or the file's head, differs from the slice it asked for.
            let bytes: Vec<u8> = (0..300_000usize).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 4_096,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let hub = with_youtube(&fake, Rules::default(), Arc::new(NoYoutube)).await?;
            let file = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);

            let profile = Rules::default().stream;
            hub.sources.add(HashMap::from([(track().id, vec![file.clone()])]));
            hub.sources.mark_exact(&track(), &file.source_ref());
            let entry = |play: &str| crate::fetch::Opening {
                evidence: Some(file.source_ref()),
                play: Some(play.into()),
                ..Default::default()
            };
            let first = hub.stream_entry(track(), entry("a"), &profile).await?;
            // The first player's request is open (its reader is what keeps its entry's transfer
            // when the song is opened again).
            let a_range = open_range(&first, "bytes=0-199999").await?;
            assert_ne!(
                first.now().status,
                Status::Done,
                "the first entry's transfer is still running"
            );
            let second = hub.stream_entry(track(), entry("b"), &profile).await?;
            assert!(!Arc::ptr_eq(&first, &second), "each entry has its own transfer");
            let key: crate::fetch::Key = (track().id, profile.clone());
            for (play, fetch) in [("a", &first), ("b", &second)] {
                assert!(
                    hub.checked(&key, Some(play))
                        .is_ok_and(|f| f.is_some_and(|f| Arc::ptr_eq(&f, fetch))),
                    "entry {play} finds its own fetch"
                );
            }
            assert!(
                hub.checked(&key, Some("c")).is_err(),
                "an entry that never opened is refused"
            );
            // Both players' requests are open before either entry has a byte: b's waits for the
            // file's writer, a's is the writer's, and each is served its own slice.
            let (one, two) = tokio::join!(drained(a_range), async {
                drained(open_range(&second, "bytes=120000-").await?).await
            });
            assert!(one? == bytes[..200_000], "entry a's range is its own slice of the file");
            assert!(
                two? == bytes[120_000..],
                "entry b's range is its own slice, from its offset"
            );
            assert_eq!(
                fake.starts().len(),
                1,
                "the file is requested from the peer once: b is served what a finished"
            );
            hub.stop_play(&track().id, &profile, Some("a"));
            assert!(
                first.now().ended() || first.now().status == Status::Done,
                "the stopped entry's own fetch lets go"
            );
            assert!(
                !matches!(second.now().status, Status::Failed | Status::Cancelled),
                "stopping one entry leaves the other playing"
            );
            assert!(
                hub.checked(&key, Some("b"))
                    .is_ok_and(|f| f.is_some_and(|f| Arc::ptr_eq(&f, &second))),
                "the other entry still owns its fetch, still wanted by its player"
            );
            assert!(
                crate::fetch::want(&second, |w| w.streaming),
                "the other entry's player still wants its stream"
            );
            assert_eq!(ended(&second).await?.status, Status::Done, "and it plays through");
            Ok(())
        }

        /// A late "Right song? No" is the listener's answer about the attempt they heard: the copy
        /// is refused for the recording, but another entry's newer play of the same copy goes on.
        #[tokio::test]
        async fn a_late_no_stops_only_the_attempt_it_answers() -> Result<()> {
            let bytes: Vec<u8> = (0..300_000usize).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 4_096,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let hub = with_youtube(&fake, Rules::default(), Arc::new(NoYoutube)).await?;
            let file = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            let profile = Rules::default().stream;
            hub.sources.add(HashMap::from([(track().id, vec![file.clone()])]));
            hub.sources.mark_exact(&track(), &file.source_ref());
            let entry = |play: &str| crate::fetch::Opening {
                evidence: Some(file.source_ref()),
                play: Some(play.into()),
                ..Default::default()
            };
            let first = hub.stream_entry(track(), entry("a"), &profile).await?;
            let _a_range = open_range(&first, "bytes=0-199999").await?;
            let second = hub.stream_entry(track(), entry("b"), &profile).await?;
            let key: crate::fetch::Key = (track().id, profile.clone());
            for f in [&first, &second] {
                let mut rx = f.progress();
                tokio::time::timeout(Duration::from_secs(10), rx.wait_for(|p| p.source.is_some()))
                    .await
                    .map_err(|_| Error::internal("a play never got its copy"))?
                    .map_err(|e| Error::internal(e.to_string()))?;
            }
            hub.refused(&track(), &file.source_ref(), Some((&first.job_id, None)))
                .await?;
            assert!(
                hub.checked(&key, Some("a")).is_err() || hub.checked(&key, Some("a")).is_ok_and(|f| f.is_none()),
                "the answered attempt is let go"
            );
            assert!(
                hub.checked(&key, Some("b"))
                    .is_ok_and(|f| f.is_some_and(|f| Arc::ptr_eq(&f, &second))),
                "the newer play of the same copy was not the one answered: it keeps its fetch"
            );
            assert_eq!(ended(&second).await?.status, Status::Done, "and it plays through");
            Ok(())
        }

        /// A late "Right song? No" from one of two entries sharing a transfer ends that entry's open
        /// response (it said this isn't the song) and leaves the other entry's response to the end.
        #[tokio::test]
        async fn a_late_no_ends_only_the_response_of_the_entry_that_said_it() -> Result<()> {
            let bytes: Vec<u8> = (0..300_000usize).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 4_096,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let hub = with_youtube(&fake, Rules::default(), Arc::new(NoYoutube)).await?;
            let file = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            let profile = Rules::default().stream;
            let other = shared("peer2", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            hub.sources
                .add(HashMap::from([(track().id, vec![file.clone(), other.clone()])]));
            // No selected file of their own: the entries share the ordinary copy's transfer.
            let entry = |play: &str| crate::fetch::Opening {
                play: Some(play.into()),
                ..Default::default()
            };
            let first = hub.stream_entry(track(), entry("a"), &profile).await?;
            let second = hub.stream_entry(track(), entry("b"), &profile).await?;
            assert!(Arc::ptr_eq(&first, &second), "no reader yet: b joins a's transfer");
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(
                axum::http::header::RANGE,
                axum::http::HeaderValue::from_static("bytes=0-"),
            );
            let a = crate::stream::serve(first.clone(), &headers, Some("a")).await?;
            let b = crate::stream::serve(first.clone(), &headers, Some("b")).await?;
            hub.refused(&track(), &file.source_ref(), Some((&first.job_id, Some("a"))))
                .await?;
            // The entry that said No reopens (the player reloads it with its entry named): it is
            // never put back on the transfer carrying the copy it refused.
            let again = hub.stream_entry(track(), entry("a"), &profile).await?;
            assert!(
                !Arc::ptr_eq(&first, &again),
                "a's reopen does not rejoin the refused copy's fetch"
            );
            // The other entry's seek or reopen still finds its own transfer, not a's new fetch.
            let b_again = hub.stream_entry(track(), entry("b"), &profile).await?;
            assert!(
                Arc::ptr_eq(&first, &b_again),
                "b's reopen after a's No is still its own transfer"
            );
            assert!(
                drained(a.into_body().into_data_stream()).await.is_err(),
                "the entry that said No has its response ended"
            );
            assert!(
                drained(b.into_body().into_data_stream()).await? == bytes,
                "the other entry's response goes on to the whole file"
            );
            Ok(())
        }

        /// Downloads slowly and counts them: one YouTube copy has one writer however many queue
        /// entries select it.
        struct Counting(Arc<std::sync::atomic::AtomicUsize>);

        #[async_trait]
        impl Youtube for Counting {
            async fn find(&self, _: &Track, _: Want) -> Result<Option<Found>> {
                Ok(Some(Found {
                    source: upload("rightupload"),
                    title: "Song".into(),
                    channel: "Artist - Topic".into(),
                    official: true,
                }))
            }
            async fn download(&self, _: &SourceRef, dest: &std::path::Path) -> Result<()> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(300)).await;
                std::fs::write(dest, vec![7u8; SIZE as usize]).map_err(|e| Error::internal(e.to_string()))
            }
        }

        #[tokio::test]
        async fn an_automatic_youtube_start_and_an_explicit_pick_of_one_upload_download_it_once() -> Result<()> {
            let downloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (_fake, hub) = racing(
                HashMap::from([(REMOTE.to_owned(), vec![5u8; 40_000])]),
                start_fast_rules(),
                Arc::new(Counting(downloads.clone())),
            )
            .await?;
            let profile = start_fast_rules().stream;
            let pick = upload("rightupload");
            let entry = |play: &str| crate::fetch::Opening {
                evidence: Some(pick.clone()),
                play: Some(play.into()),
                ..Default::default()
            };
            // One entry's automatic start, and another's explicit pick of the same upload.
            let picked = crate::fetch::Opening {
                pick: Some(pick.clone()),
                play: Some("b".into()),
                ..Default::default()
            };
            let first = hub.stream_entry(track(), entry("a"), &profile).await?;
            let _held = first.reading();
            let second = hub.stream_entry(track(), picked, &profile).await?;
            assert!(!Arc::ptr_eq(&first, &second), "each entry has its own fetch");
            let (a, b) = tokio::join!(ended(&first), ended(&second));
            let (a, b) = (a?, b?);
            assert_eq!(a.status, Status::Done, "a: {:?}", a.error);
            assert_eq!(b.status, Status::Done, "b: {:?}", b.error);
            assert_eq!(
                downloads.load(std::sync::atomic::Ordering::Relaxed),
                1,
                "the second entry waits for the writer and is served the finished file"
            );
            Ok(())
        }

        /// A second release of the same upload plays while the first release's response is still being
        /// sent: one physical file means one download, and the second is served the file as it lies.
        #[tokio::test]
        async fn another_releases_youtube_play_never_rewrites_the_file_a_response_is_sending() -> Result<()> {
            let downloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (_fake, hub) = racing(
                HashMap::from([(REMOTE.to_owned(), vec![5u8; 40_000])]),
                start_fast_rules(),
                Arc::new(Counting(downloads.clone())),
            )
            .await?;
            let profile = start_fast_rules().stream;
            let album = Track {
                id: TrackId("t-2".into()),
                album_id: AlbumId("al-2".into()),
                album: "Collected".into(),
                ..track()
            };
            let entry = |play: &str| crate::fetch::Opening {
                evidence: Some(upload("rightupload")),
                play: Some(play.into()),
                ..Default::default()
            };
            let first = hub.stream_entry(track(), entry("single"), &profile).await?;
            let done = ended(&first).await?;
            assert_eq!(done.status, Status::Done, "{:?}", done.error);
            let sending = open_range(&first, "bytes=0-").await?;
            let second = hub.stream_entry(album, entry("album"), &profile).await?;
            let again = ended(&second).await?;
            assert_eq!(again.status, Status::Done, "{:?}", again.error);
            assert_eq!(again.path, done.path, "the second release is served the same file");
            assert_eq!(
                downloads.load(std::sync::atomic::Ordering::Relaxed),
                1,
                "no second writer touched the file a response was sending"
            );
            assert_eq!(
                drained(sending).await?,
                vec![7u8; SIZE as usize],
                "the response got every byte"
            );
            Ok(())
        }

        /// A save returns the copy it named, never the file the song's own play settled on: with a
        /// better copy of the song already played, saving the other copy fetches that one.
        #[tokio::test]
        async fn a_save_returns_the_copy_it_named_not_the_one_playing() -> Result<()> {
            const OTHER: &str = "Music\\Artist\\Album\\02 - Song.mp3";
            let (a, b): (Vec<u8>, Vec<u8>) = (vec![1u8; 200_000], vec![2u8; 200_000]);
            let peer = Peer {
                per_tick: 65_536,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(
                HashMap::from([(REMOTE.to_owned(), a.clone()), (OTHER.to_owned(), b.clone())]),
                peer,
            )
            .await
            .map_err(|e| Error::internal(e.to_string()))?;
            let hub = with_youtube(&fake, Rules::default(), Arc::new(NoYoutube)).await?;
            let profile = Rules::default().stream;
            let song = track();
            let named = shared("peer", OTHER, b.len() as u64, "mp3", Some(256), false);
            let playing = shared("peer", REMOTE, a.len() as u64, "mp3", Some(320), false);
            hub.sources
                .add(HashMap::from([(song.id.clone(), vec![playing.clone(), named.clone()])]));
            for file in [&playing, &named] {
                hub.sources.mark_exact(&song, &file.source_ref());
            }
            let first = hub.stream(song.clone(), None, &profile).await?;
            assert_eq!(ended(&first).await?.status, Status::Done);
            let (saved, hold) = hub.complete(song, named.source_ref()).await?;
            assert_eq!(
                std::fs::read(&saved).map_err(|e| Error::internal(e.to_string()))?,
                b,
                "the file saved is the named copy's bytes"
            );
            // The save keeps the file until the library has consumed it: eviction and other
            // writers leave a held file be.
            let held = hub.cache.holders(&saved);
            assert!(held >= 1, "the save's own hold is on the file it named");
            drop(hold);
            assert_eq!(hub.cache.holders(&saved), held - 1, "and the hold is that save's alone");
            Ok(())
        }

        /// The same for Soulseek: another release's play of a file the first release's response is
        /// still sending uses it as it lies and asks the peer for nothing.
        #[tokio::test]
        async fn another_releases_soulseek_play_never_rewrites_the_file_a_response_is_sending() -> Result<()> {
            let bytes: Vec<u8> = (0..300_000usize).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 65_536,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let hub = with_youtube(&fake, Rules::default(), Arc::new(NoYoutube)).await?;
            let profile = Rules::default().stream;
            let single = track();
            let album = Track {
                id: TrackId("t-2".into()),
                album_id: AlbumId("al-2".into()),
                album: "Collected".into(),
                ..track()
            };
            let file = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            for t in [&single, &album] {
                hub.sources.add(HashMap::from([(t.id.clone(), vec![file.clone()])]));
                hub.sources.mark_exact(t, &file.source_ref());
            }
            let entry = |play: &str| crate::fetch::Opening {
                evidence: Some(file.source_ref()),
                play: Some(play.into()),
                ..Default::default()
            };
            let first = hub.stream_entry(single.clone(), entry("single"), &profile).await?;
            let done = ended(&first).await?;
            assert_eq!(done.status, Status::Done, "{:?}", done.error);
            let sending = open_range(&first, "bytes=0-").await?;
            let second = hub.stream_entry(album, entry("album"), &profile).await?;
            let again = ended(&second).await?;
            assert_eq!(again.status, Status::Done, "{:?}", again.error);
            assert_eq!(again.path, done.path, "the second release is served the same file");
            assert_eq!(fake.starts().len(), 1, "the peer was asked once");
            assert_eq!(drained(sending).await?, bytes, "the response got every byte");
            Ok(())
        }

        /// A player's request that streams its body into `got` until the response ends or fails.
        fn stream_into(
            f: &Arc<Fetch>,
            range: &'static str,
            got: Arc<std::sync::Mutex<Vec<u8>>>,
        ) -> tokio::task::JoinHandle<()> {
            use futures_util::StreamExt;
            let f = f.clone();
            tokio::spawn(async move {
                let Ok(mut body) = open_range(&f, range).await else {
                    return;
                };
                while let Some(Ok(chunk)) = body.next().await {
                    if let Ok(mut all) = got.lock() {
                        all.extend_from_slice(&chunk);
                    }
                }
            })
        }

        /// Two plays of one file overlap for real: the second opens while the first's request still
        /// waits for its first byte, and the first stops in the middle of its body.
        #[tokio::test]
        async fn a_play_opened_before_the_first_byte_keeps_the_waiting_one_and_stopping_it_mid_body_leaves_the_other()
        -> Result<()> {
            let bytes: Vec<u8> = (0..300_000usize).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 8_192,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            // The peer queues the request for 400 ms before its first byte.
            let slow = crate::fake_slskd::Behaviour::QueuedThen(Duration::from_millis(400), 8_192);
            let answers = vec![crate::fake_slskd::Answer::new("peer", slow, &[(REMOTE, Some(320))])];
            let fake = Fake::start_peers(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer, answers)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let hub = with_youtube(&fake, Rules::default(), Arc::new(NoYoutube)).await?;
            let file = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            let profile = Rules::default().stream;
            hub.sources.add(HashMap::from([(track().id, vec![file.clone()])]));
            hub.sources.mark_exact(&track(), &file.source_ref());
            let entry = |play: &str| crate::fetch::Opening {
                evidence: Some(file.source_ref()),
                play: Some(play.into()),
                ..Default::default()
            };
            let first = hub.stream_entry(track(), entry("a"), &profile).await?;
            let a_got = Arc::new(std::sync::Mutex::new(Vec::new()));
            let a_task = stream_into(&first, "bytes=0-", a_got.clone());
            while first.readers.load(std::sync::atomic::Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(
                a_got.lock().is_ok_and(|g| g.is_empty()),
                "the first entry has no byte yet when the second opens"
            );
            let second = hub.stream_entry(track(), entry("b"), &profile).await?;
            assert!(!Arc::ptr_eq(&first, &second));
            assert!(
                !first.now().ended() && hub.by_play(&(track().id, profile.clone()), "a").is_some(),
                "the request waiting for its first byte keeps its entry's transfer"
            );
            let b_got = Arc::new(std::sync::Mutex::new(Vec::new()));
            let b_task = stream_into(&second, "bytes=120000-", b_got.clone());
            while a_got.lock().is_ok_and(|g| g.len() < 20_000) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            hub.stop_play(&track().id, &profile, Some("a"));
            tokio::time::timeout(Duration::from_secs(30), a_task)
                .await
                .map_err(|_| Error::internal("the stopped entry's response never ended"))?
                .map_err(|e| Error::internal(e.to_string()))?;
            let a = a_got.lock().map(|g| g.clone()).unwrap_or_default();
            assert!(
                !a.is_empty() && a.len() < bytes.len() && a == bytes[..a.len()],
                "the stopped entry got its own bytes, up to where it stopped ({} of {})",
                a.len(),
                bytes.len()
            );
            tokio::time::timeout(Duration::from_secs(60), b_task)
                .await
                .map_err(|_| Error::internal("the other entry's response never ended"))?
                .map_err(|e| Error::internal(e.to_string()))?;
            assert!(
                b_got.lock().is_ok_and(|g| *g == bytes[120_000..]),
                "the other entry is served its own range, whole, after the first stopped"
            );
            assert_eq!(ended(&second).await?.status, Status::Done);
            Ok(())
        }

        /// An automatic start and the listener's explicit pick of the same file (another entry of the
        /// song) share one writer: the pick waits for the start's transfer and is served what it
        /// finished, each with its own bytes, and the peer is asked once.
        #[tokio::test]
        async fn an_automatic_start_and_an_explicit_pick_of_one_file_download_it_once() -> Result<()> {
            let bytes: Vec<u8> = (0..300_000usize).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 8_192,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let hub = with_youtube(&fake, Rules::default(), Arc::new(NoYoutube)).await?;
            let file = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            let profile = Rules::default().stream;
            hub.sources.add(HashMap::from([(track().id, vec![file.clone()])]));
            hub.sources.mark_exact(&track(), &file.source_ref());
            let automatic = crate::fetch::Opening {
                evidence: Some(file.source_ref()),
                play: Some("auto".into()),
                ..Default::default()
            };
            let picked = crate::fetch::Opening {
                pick: Some(file.source_ref()),
                play: Some("pick".into()),
                ..Default::default()
            };
            let first = hub.stream_entry(track(), automatic, &profile).await?;
            let a_got = Arc::new(std::sync::Mutex::new(Vec::new()));
            let a_task = stream_into(&first, "bytes=0-", a_got.clone());
            while first.readers.load(std::sync::atomic::Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let second = hub.stream_entry(track(), picked, &profile).await?;
            assert!(!Arc::ptr_eq(&first, &second), "the pick is its own entry's fetch");
            let b_got = Arc::new(std::sync::Mutex::new(Vec::new()));
            let b_task = stream_into(&second, "bytes=100000-", b_got.clone());
            for task in [a_task, b_task] {
                tokio::time::timeout(Duration::from_secs(60), task)
                    .await
                    .map_err(|_| Error::internal("a response never ended"))?
                    .map_err(|e| Error::internal(e.to_string()))?;
            }
            assert!(
                a_got.lock().is_ok_and(|g| *g == bytes),
                "the automatic start plays the whole file"
            );
            assert!(
                b_got.lock().is_ok_and(|g| *g == bytes[100_000..]),
                "the pick is served its own range of the same file"
            );
            assert_eq!(fake.starts().len(), 1, "the peer is asked for the file once");
            Ok(())
        }

        /// A refusal of one release's copy leaves the very file another release's play is still
        /// reading: the physical file is protected, not just its row.
        #[tokio::test]
        async fn refusing_a_copy_leaves_the_file_another_releases_reader_still_holds() -> Result<()> {
            let bytes: Vec<u8> = (0..300_000usize).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 16_384,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let hub = with_youtube(&fake, Rules::default(), Arc::new(NoYoutube)).await?;
            let profile = Rules::default().stream;
            let single = track();
            let album = Track {
                id: TrackId("t-2".into()),
                album_id: AlbumId("al-2".into()),
                album: "Collected".into(),
                duration: Some(201),
                ..track()
            };
            let file = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            for t in [&single, &album] {
                hub.sources.add(HashMap::from([(t.id.clone(), vec![file.clone()])]));
                hub.sources.mark_exact(t, &file.source_ref());
            }
            let entry = |play: &str| crate::fetch::Opening {
                evidence: Some(file.source_ref()),
                play: Some(play.into()),
                ..Default::default()
            };
            let first = hub.stream_entry(single.clone(), entry("single"), &profile).await?;
            drained(open_range(&first, "bytes=0-").await?).await?;
            // The last byte is served before the transfer records the finished file, so the song is
            // in the cache only once the fetch has ended.
            tokio::time::timeout(Duration::from_secs(10), async {
                while !first.now().ended() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .map_err(|_| Error::internal("the single's transfer did not finish"))?;
            let on_disk = first
                .now()
                .path
                .ok_or_else(|| Error::internal("the single's play has no file"))?;
            // The cache keeps the file under the album's row (the other release wrote it last)
            // with no play of the album anywhere, so no pin of the album's song holds it; the
            // single's evidence is gone. Only the single's reader can protect the file.
            let (user, path) = (file.user.clone(), file.path.clone());
            hub.cache
                .db()
                .call(move |c| {
                    c.execute(
                        "UPDATE soulseek_files SET track_id = 't-2' WHERE user = ?1 AND remote_path = ?2",
                        rusqlite::params![user, path],
                    )?;
                    Ok(())
                })
                .await?;
            hub.cache.refuse(&single, &file.source_ref()).await?;
            hub.cache.certify(&album, &file.source_ref()).await?;
            assert!(!hub.cache.is_pinned(&album.id), "nothing pins the album's song");
            // The single's fetch has left the maps; its open response is the last reader.
            let held = open_range(&first, "bytes=0-").await?;
            hub.forget(&first);
            hub.refused(&album, &file.source_ref(), None).await?;
            assert!(on_disk.exists(), "the refusal removed a file another release reads");
            assert_eq!(drained(held).await?, bytes, "the reader got the whole file");

            // The last reader is done: the same refusal now retires exactly that file.
            // The fetch's own task and the hub's history of ended fetches are the other handles on
            // it. The task is still finishing when the reader is done (it files the fetch in that
            // history as it ends), so the history is cleared until the fetch is gone.
            let weak = Arc::downgrade(&first);
            drop(first);
            tokio::time::timeout(Duration::from_secs(10), async {
                while weak.strong_count() > 0 {
                    if let Ok(mut ended) = hub.ended_fetches.lock() {
                        ended.clear();
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .map_err(|_| Error::internal("a handle on the single's fetch outlived its last reader"))?;
            hub.cache.certify(&album, &file.source_ref()).await?;
            hub.refused(&album, &file.source_ref(), None).await?;
            assert!(!on_disk.exists(), "nothing holds the file any more");
            Ok(())
        }

        /// An entry only a search result names (or another release's) must not open the
        /// file another play is still reading to start it over: the reader's bytes are the song's to the last read.
        #[tokio::test]
        async fn a_result_only_entry_never_opens_the_file_another_play_reads_to_start_over() -> Result<()> {
            let bytes: Vec<u8> = (0..300_000usize).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 16_384,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let hub = with_youtube(&fake, Rules::default(), Arc::new(NoYoutube)).await?;
            let profile = Rules::default().stream;
            let single = track();
            let album = Track {
                id: TrackId("t-2".into()),
                album_id: AlbumId("al-2".into()),
                album: "Collected".into(),
                ..track()
            };
            let file = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            hub.sources
                .add(HashMap::from([(single.id.clone(), vec![file.clone()])]));
            hub.sources.mark_exact(&single, &file.source_ref());
            let first = hub
                .stream_entry(
                    single.clone(),
                    crate::fetch::Opening {
                        evidence: Some(file.source_ref()),
                        play: Some("single".into()),
                        ..Default::default()
                    },
                    &profile,
                )
                .await?;
            let mut reading = open_range(&first, "bytes=0-").await?;
            let mut got: Vec<u8> = Vec::new();
            {
                use futures_util::StreamExt;
                let head = tokio::time::timeout(Duration::from_secs(30), reading.next())
                    .await
                    .map_err(|_| Error::internal("no bytes"))?
                    .ok_or_else(|| Error::internal("the play sent nothing"))?
                    .map_err(|e| Error::internal(e.to_string()))?;
                got.extend_from_slice(&head);
            }
            // Only the result names the file for the album's entry.
            let second = hub
                .stream_entry(
                    album,
                    crate::fetch::Opening {
                        pick: Some(file.source_ref()),
                        evidence: Some(file.source_ref()),
                        play: Some("album".into()),
                        ..Default::default()
                    },
                    &profile,
                )
                .await?;
            let _ = ended(&second).await;
            got.extend(drained(reading).await?);
            assert_eq!(got, bytes, "the first play still got every byte of its song");
            assert_eq!(fake.starts().len(), 1, "no second transfer wrote the file");
            Ok(())
        }

        /// A copy another entry is transferring keeps its place in the source order: the second
        /// entry waits for it and is served what it finished, instead of taking the next peer's
        /// worse copy.
        #[tokio::test]
        async fn a_held_copy_keeps_its_place_in_the_source_order() -> Result<()> {
            let bytes: Vec<u8> = (0..300_000usize).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 8_192,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let sends = crate::fake_slskd::Behaviour::Sends(8_192);
            let answers = ["best", "worse"]
                .map(|user| crate::fake_slskd::Answer::new(user, sends, &[(REMOTE, Some(320))]))
                .to_vec();
            let fake = Fake::start_peers(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer, answers)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let hub = with_youtube(&fake, Rules::default(), Arc::new(NoYoutube)).await?;
            let best = shared("best", REMOTE, bytes.len() as u64, "flac", Some(900), true);
            let worse = shared("worse", REMOTE, bytes.len() as u64, "mp3", Some(128), false);
            let profile = Rules::default().stream;
            hub.sources
                .add(HashMap::from([(track().id, vec![best.clone(), worse.clone()])]));
            hub.sources.mark_exact(&track(), &best.source_ref());
            hub.sources.mark_exact(&track(), &worse.source_ref());
            let entry = |play: &str, file: &Source| crate::fetch::Opening {
                evidence: Some(file.source_ref()),
                play: Some(play.into()),
                ..Default::default()
            };
            let first = hub.stream_entry(track(), entry("a", &best), &profile).await?;
            let a_got = Arc::new(std::sync::Mutex::new(Vec::new()));
            let a_task = stream_into(&first, "bytes=0-", a_got.clone());
            while first.readers.load(std::sync::atomic::Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let second = hub.stream_entry(track(), entry("b", &worse), &profile).await?;
            let b_got = Arc::new(std::sync::Mutex::new(Vec::new()));
            let b_task = stream_into(&second, "bytes=0-", b_got.clone());
            for task in [a_task, b_task] {
                tokio::time::timeout(Duration::from_secs(60), task)
                    .await
                    .map_err(|_| Error::internal("a response never ended"))?
                    .map_err(|e| Error::internal(e.to_string()))?;
            }
            assert!(
                b_got.lock().is_ok_and(|g| *g == bytes),
                "the second entry plays the whole file"
            );
            assert!(
                second.now().source.is_some_and(|s| s.user == "best"),
                "the second entry plays the best copy the first transferred, not the next peer's"
            );
            assert!(fake.starts_of("worse").is_empty(), "the worse copy is never asked for");
            assert_eq!(fake.starts_of("best").len(), 1, "the best copy is asked for once");
            Ok(())
        }

        /// Start Fast's and a race's fetch beside the play is for the same queue entry: it chooses
        /// among copies with the entry's selected file in them. A save's never does.
        #[tokio::test]
        async fn a_fetch_beside_the_play_carries_its_entrys_file_and_a_saves_never_does() -> Result<()> {
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), vec![7u8; 300_000])]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let db = lull_core::db::Db::memory()?;
            db.migrate(&crate::MIGRATIONS)?;
            let bus = Bus::new();
            let cache = Cache::new(db.clone(), Services::new(bus.clone()), fake.root.clone(), u64::MAX / 2);
            let peers = Peers::load(db.clone()).await?;
            let sources = Sources::new(peers.clone(), Vec::new());
            let hub = Fetcher::new(
                fake.slskd.clone(),
                Arc::new(RwLock::new(fake.layout.clone())),
                cache,
                peers,
                sources.clone(),
                Searches::new(fake.slskd.clone(), bus.clone(), db, sources),
                bus,
                Current::from(Rules::default()),
                Arc::new(NoYoutube),
            );
            let file = shared("peer", REMOTE, 300_000, "mp3", Some(320), false).source_ref();
            let profile = Rules::default().stream;
            let evidence = std::slice::from_ref(&file);
            let racer = hub
                .start_upgrade(
                    track(),
                    super::super::Purpose::Stream,
                    None,
                    std::time::Instant::now(),
                    super::super::Beside::Racer,
                    (&profile, evidence, None),
                )
                .ok_or_else(|| Error::internal("no racer"))?;
            assert_eq!(racer.evidence(), vec![file.clone()]);
            hub.forget(&racer);
            let save = hub
                .start_upgrade(
                    track(),
                    super::super::Purpose::Save,
                    None,
                    std::time::Instant::now(),
                    super::super::Beside::StartFast,
                    (&profile, evidence, None),
                )
                .ok_or_else(|| Error::internal("no save"))?;
            assert!(
                save.evidence().is_empty(),
                "a save keeps no bytes on a result's say alone"
            );
            Ok(())
        }

        /// A source has one writer: what one fetch of the song transfers, another of the same
        /// profile (a racer, a second queue entry) does not take too.
        #[tokio::test]
        async fn a_file_one_fetch_transfers_is_not_taken_by_another_of_the_same_profile() -> Result<()> {
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), vec![7u8; 6_000_000])]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let db = lull_core::db::Db::memory()?;
            db.migrate(&crate::MIGRATIONS)?;
            let bus = Bus::new();
            let cache = Cache::new(db.clone(), Services::new(bus.clone()), fake.root.clone(), u64::MAX / 2);
            let peers = Peers::load(db.clone()).await?;
            let sources = Sources::new(peers.clone(), Vec::new());
            let hub = Fetcher::new(
                fake.slskd.clone(),
                Arc::new(RwLock::new(fake.layout.clone())),
                cache,
                peers,
                sources.clone(),
                Searches::new(fake.slskd.clone(), bus.clone(), db, sources),
                bus,
                Current::from(Rules::default()),
                Arc::new(NoYoutube),
            );
            let mut file = shared("peer", REMOTE, 6_000_000, "mp3", Some(320), false);
            file.length = None;
            let profile = Rules::default().stream;
            hub.sources.add(HashMap::from([(track().id, vec![file.clone()])]));
            hub.sources.mark_exact(&track(), &file.source_ref());
            let writer = hub.stream_result(track(), file.source_ref(), &profile).await?;
            first_bytes(&writer).await?;
            let second = hub.new_fetch(
                track(),
                super::super::Purpose::Stream,
                super::super::Progress::new(Status::Finding),
                super::super::Want::default(),
                super::super::Slot::Upgrade,
                &profile,
            );
            assert_eq!(hub.held_elsewhere(&second), vec![file.source_ref()]);
            Ok(())
        }

        /// The same id is not the same recording: after a restart the hub still plays the pick
        /// for the recording it was accepted for, and none of it for another length of the song.
        #[tokio::test]
        async fn a_restart_serves_a_pick_to_its_own_recording_and_never_to_another_of_the_same_id() -> Result<()> {
            let bytes: Vec<u8> = vec![5u8; 300_000];
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let db = lull_core::db::Db::memory()?;
            db.migrate(&crate::MIGRATIONS)?;
            let bus = Bus::new();
            let cache = Cache::new(db.clone(), Services::new(bus.clone()), fake.root.clone(), u64::MAX / 2);
            let peers = Peers::load(db.clone()).await?;
            let hub = || {
                let sources = Sources::new(peers.clone(), Vec::new());
                Fetcher::new(
                    fake.slskd.clone(),
                    Arc::new(RwLock::new(fake.layout.clone())),
                    cache.clone(),
                    peers.clone(),
                    sources.clone(),
                    Searches::new(fake.slskd.clone(), bus.clone(), db.clone(), sources),
                    bus.clone(),
                    Current::from(Rules::default()),
                    Arc::new(NoYoutube),
                )
            };
            let copy = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            let before = hub();
            before.sources.add(HashMap::from([(track().id, vec![copy.clone()])]));
            let f = before.play(track(), Some(copy.source_ref())).await?;
            assert_eq!(ended(&f).await?.status, Status::Done);

            // Same artist, title, album and id, a different edit: 200 s against 280 s.
            let mut other = track();
            other.duration = Some(280);
            assert_ne!(track().duration, other.duration);
            let after = hub();
            let named = SourceRef {
                user: "peer".into(),
                path: REMOTE.into(),
                size: 0,
            };
            let pick = after
                .picked(&track(), &named)
                .await?
                .ok_or_else(|| Error::internal("its own recording lost the pick"))?;
            let replay = after.play(track(), Some(pick)).await?;
            let (chunk, _) = first_bytes(&replay).await?;
            assert!(
                chunk.iter().all(|b| *b == 5),
                "its own recording is served the picked bytes"
            );
            assert_eq!(fake.starts_of("peer").len(), 1, "from the cache, after the restart");
            assert!(
                after.picked(&other, &named).await?.is_none(),
                "another recording of the id has no evidence for the cached file"
            );
            let played = after.play(other, None).await;
            let served = match played {
                Ok(f) => ended(&f).await.map(|p| p.status == Status::Done).unwrap_or(false),
                Err(_) => false,
            };
            assert!(
                !served,
                "the cached file of the other recording is not served without a match"
            );
            Ok(())
        }

        const EDIT: &str = "Music\\Artist\\Album\\02 - Song (Edit).mp3";

        /// "Song (Edit)": another recording of the song search folds into the song's row
        /// (song groups, ADR-0037), with a track of its own.
        fn edit() -> Track {
            Track {
                id: TrackId("t-2".into()),
                title: "Song (Edit)".into(),
                tags: vec!["edit".into()],
                no: Some(2),
                duration: Some(150),
                ..track()
            }
        }

        /// The hub with the page's lookups done for a song and its edit (song groups): each track's
        /// own sources hold the file its search found.
        async fn song_and_edit(fake: &Fake) -> Result<(Fetcher, Source, Source)> {
            let hub = fetcher(fake, Rules::default()).await?;
            let song_copy = shared("peer", REMOTE, 300_000, "mp3", Some(320), false);
            let mut edit_copy = shared("peer", EDIT, 200_000, "mp3", Some(320), false);
            edit_copy.length = Some(150);
            hub.sources.add(HashMap::from([(track().id, vec![song_copy.clone()])]));
            hub.sources.add(HashMap::from([(edit().id, vec![edit_copy.clone()])]));
            Ok((hub, song_copy, edit_copy))
        }

        #[tokio::test]
        async fn a_file_found_for_another_version_plays_that_versions_own_track() -> Result<()> {
            // Song groups (ADR-0037): the player's source list holds the files of every copy in a
            // song's search row. The hub accepts a file only for the recording it belongs to, so
            // the page plays another version's file under that version's own track.
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let files = HashMap::from([
                (REMOTE.to_owned(), vec![5u8; 300_000]),
                (EDIT.to_owned(), vec![7u8; 200_000]),
            ]);
            let fake = Fake::start(files, peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let (hub, _, edit_copy) = song_and_edit(&fake).await?;

            // Under the song's track the edit's file is no source: the refusal "not a known source for this song".
            assert!(
                hub.picked(&track(), &edit_copy.source_ref()).await?.is_none(),
                "another recording's file is not a source of the song"
            );
            // Under the edit's own track it is, and it plays the edit's bytes.
            let pick = hub
                .picked(&edit(), &edit_copy.source_ref())
                .await?
                .ok_or_else(|| Error::internal("the edit's file was refused for the edit"))?;
            let f = hub.play(edit(), Some(pick)).await?;
            let (chunk, _) = first_bytes(&f).await?;
            assert!(chunk.iter().all(|b| *b == 7), "the edit's own bytes play");
            assert_eq!(fake.starts_of("peer").len(), 1, "one transfer, of the edit's file");
            Ok(())
        }

        #[tokio::test]
        async fn an_edit_with_no_reported_length_plays_only_as_the_edit() -> Result<()> {
            // A peer's "Song (Edit)" that reports no length shares the song's id (a
            // search folded it in) and, with nothing to tell the lengths apart, played as the plain
            // song. Automatic playback of the song never asks for it; the catalog track that names
            // the edit still plays it.
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let files = HashMap::from([
                (REMOTE.to_owned(), vec![5u8; 300_000]),
                (EDIT.to_owned(), vec![7u8; 200_000]),
            ]);
            let fake = Fake::start(files, peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let hub = fetcher(&fake, Rules::default()).await?;
            let song_copy = shared("song-peer", REMOTE, 300_000, "mp3", Some(320), false);
            let mut edit_copy = shared("edit-peer", EDIT, 200_000, "mp3", Some(320), false);
            edit_copy.length = None;
            let mut lossless_edit = edit_copy.clone();
            lossless_edit.facts.lossless = true;
            lossless_edit.facts.format = "FLAC".into();
            hub.sources.add(HashMap::from([(
                track().id,
                vec![song_copy.clone(), lossless_edit.clone()],
            )]));
            hub.sources.add(HashMap::from([(edit().id, vec![edit_copy.clone()])]));

            let f = hub.play(track(), None).await?;
            let (chunk, _) = first_bytes(&f).await?;
            assert!(
                chunk.iter().all(|b| *b == 5),
                "the plain song plays the song's own file"
            );
            assert!(
                fake.starts_of("edit-peer").is_empty(),
                "the edit's file is never requested for the plain song"
            );

            let pick = hub
                .picked(&edit(), &edit_copy.source_ref())
                .await?
                .ok_or_else(|| Error::internal("the named edit lost its own file"))?;
            let f = hub.play(edit(), Some(pick)).await?;
            let (chunk, _) = first_bytes(&f).await?;
            assert!(chunk.iter().all(|b| *b == 7), "the edit's own bytes play for the edit");
            assert_eq!(fake.starts_of("edit-peer").len(), 1, "one transfer, of the edit's file");
            Ok(())
        }

        #[tokio::test]
        async fn a_pick_kept_past_its_search_plays_its_finished_copy() -> Result<()> {
            // Live (2026-11-12): a copy of TLC's "No Scrubs" picked the day before, all of it in
            // the cache, was refused ("not a known source for this song"): the search that found
            // it was forgotten after 6 hours, and the queue kept the pick.
            let bytes: Vec<u8> = vec![5u8; 300_000];
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let db = lull_core::db::Db::memory()?;
            db.migrate(&crate::MIGRATIONS)?;
            let bus = Bus::new();
            let cache = Cache::new(db.clone(), Services::new(bus.clone()), fake.root.clone(), u64::MAX / 2);
            let peers = Peers::load(db.clone()).await?;
            // The hub as it was, then as it is a day later: the same cache, its searches forgotten.
            let hub = || {
                let sources = Sources::new(peers.clone(), Vec::new());
                Fetcher::new(
                    fake.slskd.clone(),
                    Arc::new(RwLock::new(fake.layout.clone())),
                    cache.clone(),
                    peers.clone(),
                    sources.clone(),
                    Searches::new(fake.slskd.clone(), bus.clone(), db.clone(), sources),
                    bus.clone(),
                    Current::from(Rules::default()),
                    Arc::new(NoYoutube),
                )
            };
            let yesterday = hub();
            let copy = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            yesterday.sources.add(HashMap::from([(track().id, vec![copy.clone()])]));
            let f = yesterday.play(track(), Some(copy.source_ref())).await?;
            assert_eq!(ended(&f).await?.status, Status::Done);

            let today = hub();
            // The pick as the player's address names it: peer and path.
            let named = SourceRef {
                user: "peer".into(),
                path: REMOTE.into(),
                size: 0,
            };
            let pick = today
                .picked(&track(), &named)
                .await?
                .ok_or_else(|| Error::internal("the picked copy in the cache isn't known"))?;
            let f = today.play(track(), Some(pick)).await?;
            let (chunk, _) = first_bytes(&f).await?;
            assert!(chunk.iter().all(|b| *b == 5), "the picked copy plays");
            assert_eq!(
                fake.starts_of("peer").len(),
                1,
                "from the cache: the peer wasn't asked again"
            );

            let elsewhere = SourceRef {
                user: "nobody".into(),
                path: REMOTE.into(),
                size: 0,
            };
            assert!(
                today.picked(&track(), &elsewhere).await?.is_none(),
                "a copy lull never had"
            );
            Ok(())
        }

        #[tokio::test]
        async fn a_picked_flac_that_plays_beside_start_fasts_upgrade_plays_on_with_one_transfer() -> Result<()> {
            // The owner's path (2026-11-05): start fast plays the YouTube copy, then the listener
            // picks a peer's FLAC in Pick a source. It played, then fetches from that peer failed
            // and started again about 1,400 times.
            const FLAC: &str = "Music\\Artist\\Album\\01 - Song.flac";
            let bytes: Vec<u8> = (0..1_500_000).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 16_384,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(FLAC.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let mut rules = Rules::default();
            rules.youtube.mode = lull_core::youtube::Mode::StartFast;
            let fetcher = with_youtube(&fake, rules, Arc::new(OneUpload)).await?;
            let flac = shared("trisska", FLAC, bytes.len() as u64, "flac", None, true);
            fetcher.sources.add(HashMap::from([(track().id, vec![flac.clone()])]));
            // The YouTube copy plays; start fast fetches Soulseek's copy beside it.
            let yt = fetcher.play(track(), None).await?;
            let _ = ended(&yt).await?;
            tokio::time::sleep(Duration::from_millis(300)).await;
            // The listener picks the FLAC.
            let picked = fetcher.play(track(), Some(flac.source_ref())).await?;
            let p = ended(&picked).await?;
            assert_eq!(p.status, Status::Done, "{:?}", p.error);
            tokio::time::sleep(Duration::from_secs(2)).await;
            let starts = fake.starts_of("trisska");
            assert!(
                starts.len() <= 2,
                "the peer was asked {} times: {starts:?}",
                starts.len()
            );
            Ok(())
        }

        #[tokio::test]
        async fn a_picked_peer_that_stalls_falls_back_once_and_the_players_reopen_starts_nothing_new() -> Result<()> {
            // The picked peer stalls, the fetch falls back to another peer (a new attempt), and the
            // player reopens the song with its pick, as it does on every new attempt.
            const FLAC: &str = "Music\\Artist\\Album\\01 - Song.flac";
            let bytes: Vec<u8> = (0..600_000).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 16_384,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start_with(
                HashMap::from([(FLAC.to_owned(), bytes.clone())]),
                peer,
                HashMap::from([("trisska".to_owned(), 0)]),
            )
            .await
            .map_err(|e| Error::internal(e.to_string()))?;
            let rules = Rules {
                stall_timeout: 1,
                ..Rules::default()
            };
            let fetcher = with_youtube(&fake, rules, Arc::new(NoYoutube)).await?;
            let picked = shared("trisska", FLAC, bytes.len() as u64, "flac", None, true);
            let other = shared("goodpeer", FLAC, bytes.len() as u64, "flac", None, true);
            fetcher
                .sources
                .add(HashMap::from([(track().id, vec![picked.clone(), other])]));
            let mut f = fetcher.play(track(), Some(picked.source_ref())).await?;
            let mut jobs = vec![f.job_id.clone()];
            let mut seen = 0;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            while !f.now().ended() && tokio::time::Instant::now() < deadline {
                let mut rx = f.progress();
                let _ = tokio::time::timeout(Duration::from_millis(500), rx.changed()).await;
                let attempt = f.now().attempt;
                if attempt > seen {
                    seen = attempt;
                    // The player's reopen: the same song, its pick still in the address.
                    f = fetcher.play(track(), Some(picked.source_ref())).await?;
                    if !jobs.contains(&f.job_id) {
                        jobs.push(f.job_id.clone());
                        seen = 0;
                    }
                }
            }
            assert!(jobs.len() == 1, "{} fetches started: {jobs:?}", jobs.len());
            let p = f.now();
            assert_eq!(p.status, Status::Done, "{:?}", p.error);
            Ok(())
        }

        /// YouTube as it answers: its lookup takes `lookup`, then an upload of the song is found
        /// (or, `found` false, none). Counts its downloads.
        struct Timed {
            lookup: Duration,
            found: bool,
            /// Its copy is Opus 160 (format 251), else AAC 128 (140).
            opus: bool,
            downloads: std::sync::atomic::AtomicUsize,
        }

        impl Timed {
            fn new(lookup: Duration, found: bool) -> Arc<Timed> {
                Arc::new(Timed {
                    lookup,
                    found,
                    opus: false,
                    downloads: Default::default(),
                })
            }

            fn opus(lookup: Duration) -> Arc<Timed> {
                Arc::new(Timed {
                    lookup,
                    found: true,
                    opus: true,
                    downloads: Default::default(),
                })
            }
        }

        #[async_trait]
        impl Youtube for Timed {
            async fn find(&self, _: &Track, _: Want) -> Result<Option<Found>> {
                tokio::time::sleep(self.lookup).await;
                let source = match self.opus {
                    true => lull_core::youtube::Copy {
                        video: "rightupload".into(),
                        format: "251".into(),
                        ext: "webm".into(),
                        section: None,
                    }
                    .source_ref(SIZE),
                    false => upload("rightupload"),
                };
                Ok(self.found.then(|| Found {
                    source,
                    title: "Song".into(),
                    channel: "Artist - Topic".into(),
                    official: true,
                }))
            }
            async fn download(&self, _: &SourceRef, dest: &std::path::Path) -> Result<()> {
                self.downloads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                std::fs::write(dest, vec![7u8; SIZE as usize]).map_err(|e| Error::internal(e.to_string()))
            }
        }

        /// The first bytes a response to the player's request gets, and how long they took.
        /// A player's `Range` request, answered and held open.
        async fn open_range(f: &Arc<Fetch>, range: &str) -> Result<axum::body::BodyDataStream> {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(
                axum::http::header::RANGE,
                range.parse().map_err(|_| Error::internal("a bad range"))?,
            );
            let response = crate::stream::serve(f.clone(), &headers, None).await?;
            Ok(response.into_body().into_data_stream())
        }

        /// What a held request's response carries to its end.
        async fn drained(mut body: axum::body::BodyDataStream) -> Result<Vec<u8>> {
            use futures_util::StreamExt;
            let mut all = Vec::new();
            while let Some(chunk) = tokio::time::timeout(Duration::from_secs(30), body.next())
                .await
                .map_err(|_| Error::internal("no bytes"))?
            {
                all.extend_from_slice(&chunk.map_err(|e| Error::internal(e.to_string()))?);
            }
            Ok(all)
        }

        async fn first_bytes(f: &Arc<Fetch>) -> Result<(Vec<u8>, Duration)> {
            use futures_util::StreamExt;
            let t0 = std::time::Instant::now();
            let response = crate::stream::serve(f.clone(), &axum::http::HeaderMap::new(), None).await?;
            let mut body = response.into_body().into_data_stream();
            let chunk = tokio::time::timeout(Duration::from_secs(30), body.next())
                .await
                .map_err(|_| Error::internal("no bytes"))?
                .ok_or_else(|| Error::internal("an empty response"))?
                .map_err(|e| Error::internal(e.to_string()))?;
            Ok((chunk.to_vec(), t0.elapsed()))
        }

        async fn racing(
            files: HashMap<String, Vec<u8>>,
            rules: Rules,
            youtube: Arc<dyn Youtube>,
        ) -> Result<(Fake, Fetcher)> {
            let peer = Peer {
                per_tick: 16_384,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(files, peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let fetcher = with_youtube(&fake, rules, youtube).await?;
            Ok((fake, fetcher))
        }

        /// Start fast, with a minimum YouTube's copy here (AAC 128) passes: it may start the song.
        fn start_fast_rules() -> Rules {
            let mut rules = Rules::default();
            rules.youtube.mode = lull_core::youtube::Mode::StartFast;
            rules.stream.minimum.kbps = 128;
            rules
        }

        #[tokio::test]
        async fn start_fast_plays_a_known_soulseek_copy_without_waiting_for_youtubes_lookup() -> Result<()> {
            // Live (2026-11-07): Beach House's "Baseball Diamond" took 16 s to start. Its Soulseek
            // copies were known from an earlier search, but the hub waited for YouTube's lookup
            // (about 15 s) before it asked a peer. Now both start at once and the first to send plays.
            let bytes: Vec<u8> = vec![5u8; 300_000];
            let youtube = Timed::new(Duration::from_secs(15), true);
            let (_fake, fetcher) = racing(
                HashMap::from([(REMOTE.to_owned(), bytes.clone())]),
                start_fast_rules(),
                youtube.clone(),
            )
            .await?;
            let known = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            fetcher.sources.add(HashMap::from([(track().id, vec![known])]));
            fetcher.sources.mark_searched(&track());

            let opened = fetcher.play(track(), None).await?;
            let (chunk, took) = first_bytes(&opened).await?;
            assert!(chunk.iter().all(|b| *b == 5), "the response serves the peer's copy");
            assert!(
                took < Duration::from_secs(3),
                "{took:?}: the song waited for YouTube's lookup"
            );

            let playing = last(&opened);
            assert!(
                !Arc::ptr_eq(&playing, &opened),
                "Soulseek's side became the player's fetch"
            );
            let event = fetcher.event(&playing);
            assert_eq!(event["peer"], "peer");
            assert_eq!(event["replaces"], serde_json::json!(opened.job_id), "{event}");
            assert_eq!(opened.now().status, Status::Cancelled);
            assert_eq!(
                opened.now().note.as_deref(),
                Some("Soulseek's copy started the song first"),
                "Activity says why YouTube's side stopped"
            );
            let p = ended(&opened).await?;
            assert_eq!(p.status, Status::Done, "{:?}", p.error);
            assert_eq!(
                youtube.downloads.load(std::sync::atomic::Ordering::Relaxed),
                0,
                "YouTube's copy was never downloaded"
            );
            Ok(())
        }

        /// The job a player follows through `stream` events, as `LullRules.followEvent` does
        /// (web/player-rules.js): the first it sees, then that job's, or one that took over from
        /// it. Panics on an event of `playing` it would drop.
        fn followed(events: &[serde_json::Value], playing: &str) -> Option<serde_json::Value> {
            let (mut job, mut last) = (None::<String>, None);
            for ev in events {
                let id = ev["jobId"].as_str().map(str::to_owned);
                let follows = match &job {
                    None => true,
                    Some(j) => id.as_ref() == Some(j) || ev["replaces"].as_str() == Some(j.as_str()),
                };
                assert!(
                    follows || id.as_deref() != Some(playing),
                    "the player drops the copy playing: following {job:?}, it got {ev}"
                );
                if follows {
                    job = id;
                    last = Some(ev.clone());
                }
            }
            last
        }

        #[tokio::test]
        async fn two_openings_at_once_are_one_fetch_and_the_player_follows_the_copy_playing() -> Result<()> {
            // Live (2026-11-08): Grouper's "Poison Tree" played on from Soulseek while the player
            // showed what had arrived frozen and kept a seek to 2:29 past 2:32. Two openings at once
            // had each started a fetch; the race handed the song to Soulseek's copy as the first
            // one's, and the player, following the second, dropped all of that copy's events.
            let bytes: Vec<u8> = vec![5u8; 2_000_000];
            let (_fake, fetcher) = racing(
                HashMap::from([(REMOTE.to_owned(), bytes.clone())]),
                start_fast_rules(),
                Timed::new(Duration::from_secs(15), true),
            )
            .await?;
            let known = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            fetcher.sources.add(HashMap::from([(track().id, vec![known])]));
            fetcher.sources.mark_searched(&track());
            let mut rx = fetcher.bus.subscribe();

            let (a, b) = tokio::join!(fetcher.play(track(), None), fetcher.play(track(), None));
            let (a, b) = (a?, b?);
            assert!(
                Arc::ptr_eq(&a, &b),
                "one song, one fetch: {} and {}",
                a.job_id,
                b.job_id
            );
            let (chunk, _) = first_bytes(&a).await?;
            assert!(chunk.iter().all(|x| *x == 5), "Soulseek's copy plays");
            let playing = last(&a);
            assert!(!Arc::ptr_eq(&playing, &a), "Soulseek's side won the race");
            assert_eq!(ended(&playing).await?.status, Status::Done);

            let mut events = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                if ev.topic == "stream" {
                    events.push(ev.data);
                }
            }
            let seen = followed(&events, &playing.job_id)
                .ok_or_else(|| Error::internal("the player heard nothing of the song"))?;
            assert_eq!(seen["jobId"], serde_json::json!(playing.job_id), "{seen}");
            assert_eq!(
                seen["ranges"],
                serde_json::json!([[0.0, 1.0]]),
                "the player saw all of it arrive"
            );
            assert!(seen["speed"].as_u64().is_some_and(|s| s > 0), "and how fast: {seen}");
            Ok(())
        }

        #[tokio::test]
        async fn youtube_sending_first_plays_and_soulseeks_copy_carries_on_as_the_better_copy() -> Result<()> {
            // Nothing known: Soulseek's copy needs the search (1 s), YouTube's lookup is quick.
            // The owner streams at most 320 kbps: Soulseek's side takes the MP3 320, not the FLAC.
            // The FLAC is on another album: a peer sharing one song twice on one album counts once
            // in a search (`search::merge` keeps the first file it lists, and a folder's format tag
            // such as "(Lossless)" names no other album), so both there would leave whichever the
            // stand-in happened to list first.
            const FLAC: &str = "Music\\Artist\\Collected\\01 - Song.flac";
            let flac_bytes: Vec<u8> = (0..900_000).map(|i| (i % 251) as u8).collect();
            let mp3_bytes: Vec<u8> = (0..300_000).map(|i| (i % 241) as u8).collect();
            let mut rules = start_fast_rules();
            rules.stream.max_kbps = 320;
            let (fake, fetcher) = racing(
                HashMap::from([(FLAC.to_owned(), flac_bytes), (REMOTE.to_owned(), mp3_bytes)]),
                rules,
                Timed::new(Duration::ZERO, true),
            )
            .await?;
            let yt = fetcher.play(track(), None).await?;
            let (chunk, _) = first_bytes(&yt).await?;
            assert!(chunk.iter().all(|b| *b == 7), "YouTube's copy plays");
            assert!(yt.successor().is_none());
            let up = fetcher
                .upgrade(&(track().id, fetcher.rules.get().stream))
                .ok_or_else(|| Error::internal("Soulseek's copy stopped"))?;
            let u = ended(&up).await?;
            assert_eq!(u.status, Status::Done, "{:?}", u.error);
            let found: Vec<String> = fetcher
                .sources
                .ordered(&track(), &fetcher.rules.get(), crate::rules::Purpose::Stream)
                .into_iter()
                .map(|r| r.source.ext)
                .collect();
            assert_eq!(
                found,
                ["mp3", "flac"],
                "the search found both, the one within the cap first"
            );
            assert_eq!(
                u.source.map(|s| s.ext).unwrap_or_default(),
                "mp3",
                "the copy within the cap"
            );
            let offer = fetcher.event(&yt);
            assert_eq!(offer["upgrade"]["peer"], "peer", "{offer}");
            assert_eq!(offer["upgrade"]["ready"], true);
            assert_eq!(fake.searches().len(), 1, "one search: {:?}", fake.searches());

            // The player switches: it follows the new job, which names the one it replaces, and
            // Activity says what happened.
            let copy = up
                .now()
                .source
                .map(|s| s.source_ref())
                .ok_or_else(|| Error::internal("no copy"))?;
            // The offer names the job that made it; a request naming another job (an earlier
            // offer of the same file) is not an answer to this one.
            assert_eq!(offer["upgrade"]["jobId"], serde_json::json!(up.job_id), "{offer}");
            let stream = fetcher.rules.get().stream;
            let (other, own) = (Some("job-of-an-earlier-offer"), Some(up.job_id.as_str()));
            assert!(fetcher.copy(&track().id, &stream, &copy, None, other).is_err());
            assert!(matches!(
                fetcher.adopt(&track().id, &stream, &copy, false, None, other),
                Err(Error::Conflict(_))
            ));
            assert!(matches!(
                fetcher.not_switched(
                    &track().id,
                    &stream,
                    &copy,
                    super::super::NotSwitched::Failed,
                    None,
                    other
                ),
                Err(Error::Conflict(_))
            ));
            assert!(!fetcher.offer_open(&track().id, &stream, None, &copy, "job-of-an-earlier-offer"));
            assert!(fetcher.offer_open(&track().id, &stream, None, &copy, &up.job_id));
            assert!(fetcher.copy(&track().id, &stream, &copy, None, own).is_ok());
            let switched = fetcher.adopt(&track().id, &stream, &copy, false, None, own)?;
            let event = fetcher.event(&switched);
            assert_eq!(event["replaces"], serde_json::json!(yt.job_id), "{event}");
            let note = switched.now().note.unwrap_or_default();
            assert!(
                note.starts_with("switched to ") && note.ends_with(" from peer"),
                "{note}"
            );
            Ok(())
        }

        /// The hub's own routes over a real socket, on the fetcher a test already runs: what a player (the
        /// web page or the native Classic one) sends reaches the offer, or is refused, as it would live.
        async fn hub_over(fake: &Fake, fetcher: &Fetcher) -> Result<String> {
            let data = fake.root.join("hub-data");
            let vars: std::collections::BTreeMap<String, String> = [
                ("LULL_SLSKD_URL", "http://slskd".to_owned()),
                ("LULL_SLSKD_API_KEY", "k".to_owned()),
                ("LULL_DATA_DIR", data.to_string_lossy().into_owned()),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect();
            let ctx = lull_core::Ctx::new(
                lull_core::config::Config::from_vars(vars).map_err(|e| Error::internal(e.to_string()))?,
                lull_core::db::Db::memory()?,
                lull_core::http::Http::new()?,
                fetcher.bus.clone(),
            );
            let svc = Arc::new(crate::Service {
                ctx,
                slskd: fetcher.slskd.clone(),
                online: Default::default(),
                searches: fetcher.searches.clone(),
                sources: fetcher.sources.clone(),
                fetcher: fetcher.clone(),
                cache: fetcher.cache.clone(),
                rules: fetcher.rules.clone(),
                relogged: Default::default(),
                saving: Default::default(),
                prefetch: Default::default(),
                album_checks: tokio::sync::Mutex::new(()),
                song_checks: tokio::sync::Mutex::new(()),
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let base = format!(
                "http://{}",
                listener.local_addr().map_err(|e| Error::internal(e.to_string()))?
            );
            tokio::spawn(async move {
                let _ = axum::serve(listener, crate::api::router(svc)).await;
            });
            Ok(base)
        }

        async fn post_json(base: &str, path: &str, body: serde_json::Value) -> Result<(u16, String)> {
            let sent = reqwest::Client::new()
                .post(format!("{base}{path}"))
                .header("content-type", "application/json")
                .body(body.to_string())
                .send()
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let status = sent.status().as_u16();
            Ok((status, sent.text().await.map_err(|e| Error::internal(e.to_string()))?))
        }

        #[tokio::test]
        async fn a_better_copy_on_its_way_is_switched_to_over_http_only_by_the_job_that_offered_it() -> Result<()> {
            // The routes refuse a request that names no job (the native Classic player's
            // old form) or another job, and act on the live offer when its own job is named.
            let mp3_bytes: Vec<u8> = (0..300_000).map(|i| (i % 241) as u8).collect();
            let (fake, fetcher) = racing(
                HashMap::from([(REMOTE.to_owned(), mp3_bytes)]),
                start_fast_rules(),
                Timed::new(Duration::ZERO, true),
            )
            .await?;
            let base = hub_over(&fake, &fetcher).await?;
            // The routes stream by the asking device's preset, as a player's requests do.
            let profile = fetcher.rules.get().profile_for(None, &axum::http::HeaderMap::new());
            let yt = fetcher.stream(track(), None, &profile).await?;
            first_bytes(&yt).await?;
            let up = fetcher
                .upgrade(&(track().id, profile.clone()))
                .ok_or_else(|| Error::internal("Soulseek's copy stopped"))?;
            ended(&up).await?;
            let offer = fetcher.event(&yt)["upgrade"].clone();
            let (peer, path, job) = (offer["peer"].clone(), offer["path"].clone(), offer["jobId"].clone());
            assert_eq!(job, serde_json::json!(up.job_id), "{offer}");
            let id = track().id;
            let (switch, report) = (
                format!("/api/stream/{id}/switch"),
                format!("/api/stream/{id}/not-switched"),
            );
            let copy = |extra: serde_json::Value| {
                let mut body = serde_json::json!({ "peer": peer, "path": path });
                if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
                    body.extend(extra.clone());
                }
                body
            };
            let failed = serde_json::json!({ "why": "failed" });
            let (earlier, own) = (
                serde_json::json!({ "job": "job-of-an-earlier-offer" }),
                serde_json::json!({ "job": job }),
            );
            let with = |a: &serde_json::Value, b: &serde_json::Value| {
                let mut body = copy(a.clone());
                if let (Some(body), Some(b)) = (body.as_object_mut(), b.as_object()) {
                    body.extend(b.clone());
                }
                body
            };

            let none = serde_json::json!({});
            assert_eq!(post_json(&base, &switch, copy(none.clone())).await?.0, 400, "no job");
            assert_eq!(post_json(&base, &report, with(&failed, &none)).await?.0, 400, "no job");
            assert_eq!(
                post_json(&base, &switch, copy(earlier.clone())).await?.0,
                409,
                "an earlier offer"
            );
            assert_eq!(
                post_json(&base, &report, with(&failed, &earlier)).await?.0,
                409,
                "an earlier offer"
            );
            let before = up.now().note;
            assert!(before.as_deref().is_none_or(|n| !n.contains("not switched")));

            let (status, body) = post_json(&base, &report, with(&failed, &own)).await?;
            assert_eq!(status, 204, "its own job: {body}");
            assert!(
                up.now().note.is_some_and(|n| n.contains("not switched")),
                "the report reached the offer"
            );
            let (status, body) = post_json(&base, &switch, copy(own)).await?;
            assert_eq!(status, 200, "{body}");
            let event: serde_json::Value = serde_json::from_str(&body).map_err(|e| Error::internal(e.to_string()))?;
            assert_eq!(event["replaces"], serde_json::json!(yt.job_id), "{event}");
            Ok(())
        }

        #[tokio::test]
        async fn a_better_copy_another_transfer_finished_is_the_race_winner_without_a_second_request() -> Result<()> {
            // The race started its lanes although the better copy was whole in
            // the cache, asking the peer for the file again and truncating the cached one.
            let mp3_bytes: Vec<u8> = (0..300_000).map(|i| (i % 241) as u8).collect();
            let (fake, fetcher) = racing(
                HashMap::from([(REMOTE.to_owned(), mp3_bytes.clone())]),
                start_fast_rules(),
                Timed::new(Duration::ZERO, true),
            )
            .await?;
            let yt = fetcher.play(track(), None).await?;
            first_bytes(&yt).await?;
            let key = (track().id, fetcher.rules.get().stream);
            let first = fetcher
                .upgrade(&key)
                .ok_or_else(|| Error::internal("Soulseek's copy stopped"))?;
            let done = ended(&first).await?;
            assert_eq!(done.status, Status::Done, "{:?}", done.error);
            assert_eq!(fake.starts().len(), 1, "the first transfer asked the peer once");

            // The song's race runs again (the first fetch is gone; the copy is on disk).
            fetcher.forget(&first);
            yt.raced.store(false, std::sync::atomic::Ordering::Relaxed);
            fetcher.better_later(&yt);
            let again = fetcher
                .upgrade(&key)
                .ok_or_else(|| Error::internal("the race did not start"))?;
            let reused = ended(&again).await?;
            assert_eq!(reused.status, Status::Done, "{:?}", reused.error);
            assert_eq!(reused.path, done.path, "the cached file is the winner as it lies");
            assert_eq!(
                fake.starts().len(),
                1,
                "the peer was not asked again: {:?}",
                fake.starts()
            );
            let file = done.path.ok_or_else(|| Error::internal("no path"))?;
            assert_eq!(
                std::fs::read(file).map_err(|e| Error::internal(e.to_string()))?,
                mp3_bytes
            );
            Ok(())
        }

        #[tokio::test]
        async fn a_finished_copy_of_a_lower_band_does_not_end_a_race_a_higher_band_is_in() -> Result<()> {
            // A finished 320 kbps copy lay in the cache while a lossless copy
            // from another peer was known: the lossless band is the race's to ask, and the
            // finished lower copy is not the winner.
            const FLAC: &str = "Music\\Artist\\Album\\01 - Song.flac";
            let mp3_bytes: Vec<u8> = (0..300_000).map(|i| (i % 241) as u8).collect();
            let flac_bytes: Vec<u8> = (0..400_000).map(|i| (i % 239) as u8).collect();
            let (fake, fetcher) = racing(
                HashMap::from([(REMOTE.to_owned(), mp3_bytes), (FLAC.to_owned(), flac_bytes.clone())]),
                start_fast_rules(),
                Timed::new(Duration::ZERO, true),
            )
            .await?;
            // Only the 320 kbps copy is known at first, so it is the one that finishes.
            let known = shared("peer", REMOTE, 300_000, "mp3", Some(320), false);
            fetcher.sources.add(HashMap::from([(track().id, vec![known])]));
            fetcher.sources.mark_searched(&track());
            let yt = fetcher.play(track(), None).await?;
            first_bytes(&yt).await?;
            let key = (track().id, fetcher.rules.get().stream);
            let first = fetcher
                .upgrade(&key)
                .ok_or_else(|| Error::internal("Soulseek's copy stopped"))?;
            let done = ended(&first).await?;
            assert_eq!(done.status, Status::Done, "{:?}", done.error);
            assert_eq!(fake.starts().len(), 1);

            let lossless = shared("other-peer", FLAC, flac_bytes.len() as u64, "flac", None, true);
            fetcher.sources.add(HashMap::from([(track().id, vec![lossless])]));
            fetcher.forget(&first);
            yt.raced.store(false, std::sync::atomic::Ordering::Relaxed);
            fetcher.better_later(&yt);
            let again = fetcher
                .upgrade(&key)
                .ok_or_else(|| Error::internal("the race did not start"))?;
            let raced = ended(&again).await?;
            assert_eq!(raced.status, Status::Done, "{:?}", raced.error);
            assert_ne!(raced.path, done.path, "the finished lower band won the race");
            assert_eq!(
                fake.starts().len(),
                2,
                "the lossless peer was asked: {:?}",
                fake.starts()
            );
            Ok(())
        }

        #[tokio::test]
        async fn a_finished_copy_of_a_peer_the_race_would_not_ask_still_wins_its_band() -> Result<()> {
            // The finished check looked only at the copies the lanes would ask,
            // so a finished copy of a peer lull had cancelled on too often today was passed over
            // (and, as the band's only copy, the race failed with "no better copy").
            let bytes: Vec<u8> = (0..300_000).map(|i| (i % 241) as u8).collect();
            let (fake, fetcher) = racing(
                HashMap::from([(REMOTE.to_owned(), bytes.clone())]),
                start_fast_rules(),
                Timed::new(Duration::ZERO, true),
            )
            .await?;
            let known = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            fetcher.sources.add(HashMap::from([(track().id, vec![known])]));
            fetcher.sources.mark_searched(&track());
            let yt = fetcher.play(track(), None).await?;
            first_bytes(&yt).await?;
            let key = (track().id, fetcher.rules.get().stream);
            let first = fetcher
                .upgrade(&key)
                .ok_or_else(|| Error::internal("Soulseek's copy stopped"))?;
            let done = ended(&first).await?;
            assert_eq!(done.status, Status::Done, "{:?}", done.error);

            for _ in 0..3 {
                fetcher.lanes.cancelled("peer");
            }
            fetcher.forget(&first);
            yt.raced.store(false, std::sync::atomic::Ordering::Relaxed);
            fetcher.better_later(&yt);
            let again = fetcher
                .upgrade(&key)
                .ok_or_else(|| Error::internal("the race did not start"))?;
            let reused = ended(&again).await?;
            assert_eq!(reused.status, Status::Done, "{:?}", reused.error);
            assert_eq!(reused.path, done.path, "the finished copy wins as it lies");
            assert_eq!(fake.starts().len(), 1, "the peer was not asked again");
            Ok(())
        }

        #[tokio::test]
        async fn a_finished_copy_of_the_next_band_wins_when_the_higher_band_gives_way() -> Result<()> {
            // The finished copy is checked when its own band's turn comes, not once before the
            // race: the lossless peer sends nothing, and the 320 kbps band after it is whole in
            // the cache, so it wins as it lies and its peer is not asked a second time.
            const FLAC: &str = "Music\\Artist\\Album\\01 - Song.flac";
            let bytes: Vec<u8> = (0..300_000).map(|i| (i % 241) as u8).collect();
            let (fake, fetcher) = racing(
                HashMap::from([(REMOTE.to_owned(), bytes.clone())]),
                start_fast_rules(),
                Timed::new(Duration::ZERO, true),
            )
            .await?;
            let known = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            fetcher.sources.add(HashMap::from([(track().id, vec![known])]));
            fetcher.sources.mark_searched(&track());
            let yt = fetcher.play(track(), None).await?;
            first_bytes(&yt).await?;
            let key = (track().id, fetcher.rules.get().stream);
            let first = fetcher
                .upgrade(&key)
                .ok_or_else(|| Error::internal("Soulseek's copy stopped"))?;
            let done = ended(&first).await?;
            assert_eq!(done.status, Status::Done, "{:?}", done.error);

            let lossless = shared("other-peer", FLAC, 400_000, "flac", None, true);
            fetcher.sources.add(HashMap::from([(track().id, vec![lossless])]));
            fetcher.forget(&first);
            yt.raced.store(false, std::sync::atomic::Ordering::Relaxed);
            fetcher.better_later(&yt);
            let again = fetcher
                .upgrade(&key)
                .ok_or_else(|| Error::internal("the race did not start"))?;
            let reused = ended(&again).await?;
            assert_eq!(reused.status, Status::Done, "{:?}", reused.error);
            assert_eq!(reused.path, done.path, "the next band's finished copy wins as it lies");
            assert_eq!(
                fake.starts_of("peer").len(),
                1,
                "the finished copy's peer was not asked again"
            );
            let file = done.path.ok_or_else(|| Error::internal("no path"))?;
            assert_eq!(std::fs::read(file).map_err(|e| Error::internal(e.to_string()))?, bytes);
            Ok(())
        }

        #[tokio::test]
        async fn a_cache_that_cannot_be_read_stops_the_better_copy_race_and_starts_no_transfer() -> Result<()> {
            // An unreadable cache read as "nothing finished", and the race went
            // on to ask the peer for a file that may already lie in the cache.
            let bytes: Vec<u8> = (0..300_000).map(|i| (i % 241) as u8).collect();
            let (fake, fetcher) = racing(
                HashMap::from([(REMOTE.to_owned(), bytes.clone())]),
                start_fast_rules(),
                Timed::new(Duration::ZERO, true),
            )
            .await?;
            let known = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            fetcher.sources.add(HashMap::from([(track().id, vec![known.clone()])]));
            fetcher.sources.mark_searched(&track());
            let yt = fetcher.play(track(), None).await?;
            first_bytes(&yt).await?;
            let key = (track().id, fetcher.rules.get().stream);
            let first = fetcher
                .upgrade(&key)
                .ok_or_else(|| Error::internal("Soulseek's copy stopped"))?;
            assert_eq!(ended(&first).await?.status, Status::Done);
            let asked = fake.starts().len();

            fetcher
                .cache
                .db()
                .call(|c| {
                    c.execute_batch("DROP TABLE soulseek_match_evidence")?;
                    Ok(())
                })
                .await?;
            // The song's race runs again over the unreadable cache: it stops, and asks nobody.
            fetcher.forget(&first);
            yt.raced.store(false, std::sync::atomic::Ordering::Relaxed);
            fetcher.better_later(&yt);
            let again = fetcher
                .upgrade(&key)
                .ok_or_else(|| Error::internal("the race did not start"))?;
            let stopped = ended(&again).await?;
            assert_eq!(stopped.status, Status::Failed, "an unreadable cache stops the race");
            // The race itself ends with the cache's own error, before it opens any lane: a race
            // that went on would end with "no better copy sent in time".
            assert!(
                stopped.error.as_deref().is_some_and(|e| e.contains("no such table")),
                "the race stopped on the read error: {:?}",
                stopped.error
            );
            assert_eq!(fake.starts().len(), asked, "no transfer was started");
            Ok(())
        }

        #[tokio::test]
        async fn a_copy_above_the_streaming_cap_is_never_offered_mid_song() -> Result<()> {
            // Only a FLAC is shared and the cap is 320 kbps: Soulseek's side fetches it, as a
            // Soulseek play would with nothing within the cap, for later plays and saves; the
            // player is never offered it while YouTube's copy plays.
            const FLAC: &str = "Music\\Artist\\Album\\01 - Song.flac";
            let mut rules = start_fast_rules();
            rules.stream.max_kbps = 320;
            let (_fake, fetcher) = racing(
                HashMap::from([(FLAC.to_owned(), (0..900_000).map(|i| (i % 251) as u8).collect())]),
                rules,
                Timed::new(Duration::ZERO, true),
            )
            .await?;
            let yt = fetcher.play(track(), None).await?;
            let (chunk, _) = first_bytes(&yt).await?;
            assert!(chunk.iter().all(|b| *b == 7), "YouTube's copy plays");
            let up = fetcher
                .upgrade(&(track().id, fetcher.rules.get().stream))
                .ok_or_else(|| Error::internal("Soulseek's copy stopped"))?;
            assert_eq!(picked(&up).await?.ext, "flac");
            for _ in 0..20 {
                assert!(fetcher.event(&yt)["upgrade"].is_null(), "offered a copy above the cap");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok(())
        }

        #[tokio::test]
        async fn youtube_below_the_minimum_first_follows_the_below_rule_under_start_fast() -> Result<()> {
            // YouTube's AAC 128 is ready at once, below a 192 minimum; a passing MP3 320 from a
            // peer comes after it. At the start lull can't know a passing copy will come, so "none
            // is good enough yet", and `below` decides (policy.rs's table, run for real here).
            use lull_core::quality::StreamBelow;
            for below in [StreamBelow::PlayBest, StreamBelow::KeepLooking, StreamBelow::Ask] {
                let bytes: Vec<u8> = vec![5u8; 300_000];
                let youtube = Timed::new(Duration::ZERO, true);
                let mut rules = start_fast_rules();
                rules.stream.minimum.kbps = 192;
                rules.stream.below = below;
                let (_fake, fetcher) = racing(
                    HashMap::from([(REMOTE.to_owned(), bytes.clone())]),
                    rules,
                    youtube.clone(),
                )
                .await?;
                let known = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
                fetcher.sources.add(HashMap::from([(track().id, vec![known])]));
                fetcher.sources.mark_searched(&track());

                let opened = fetcher.play(track(), None).await?;
                let (chunk, _) = first_bytes(&opened).await?;
                let playing = last(&opened);
                let event = fetcher.event(&playing);
                if below == StreamBelow::PlayBest {
                    // The first ready plays, marked below; the passing copy is fetched beside it
                    // and offered as the better copy.
                    assert!(chunk.iter().all(|b| *b == 7), "{below:?}: YouTube's copy plays");
                    assert_eq!(event["belowMinimum"], true, "{below:?}: {event}");
                    let up = fetcher
                        .upgrade(&(track().id, fetcher.rules.get().stream))
                        .ok_or_else(|| Error::internal("no passing copy beside"))?;
                    assert_eq!(ended(&up).await?.status, Status::Done);
                    assert_eq!(fetcher.event(&playing)["upgrade"]["peer"], "peer", "{below:?}");
                } else {
                    // Only passing copies start the song: the peer's, and YouTube's is never fetched.
                    assert!(
                        chunk.iter().all(|b| *b == 5),
                        "{below:?}: the passing peer's copy plays"
                    );
                    assert_eq!(event["belowMinimum"], false, "{below:?}: {event}");
                    assert_eq!(ended(&playing).await?.status, Status::Done);
                    assert_eq!(
                        youtube.downloads.load(std::sync::atomic::Ordering::Relaxed),
                        0,
                        "{below:?}"
                    );
                }
            }
            Ok(())
        }

        #[tokio::test]
        async fn with_no_copy_passing_start_fast_follows_the_below_rule() -> Result<()> {
            // Nobody on Soulseek shares the song, and YouTube's AAC 128 is below a 192 minimum.
            let below = |rule| {
                let mut rules = start_fast_rules();
                rules.stream.minimum.kbps = 192;
                rules.stream.below = rule;
                rules
            };
            // `keepLooking`: only a passing copy plays, so YouTube's never does.
            let youtube = Timed::new(Duration::ZERO, true);
            let (_fake, fetcher) = racing(
                HashMap::new(),
                below(lull_core::quality::StreamBelow::KeepLooking),
                youtube.clone(),
            )
            .await?;
            let f = fetcher.play(track(), None).await?;
            let p = ended(&f).await?;
            assert_eq!(p.status, Status::Failed, "{p:?}");
            assert_eq!(youtube.downloads.load(std::sync::atomic::Ordering::Relaxed), 0);

            // `playBest`: the best copy found plays, YouTube's here, marked below the minimum.
            let youtube = Timed::new(Duration::ZERO, true);
            let (_fake, fetcher) = racing(
                HashMap::new(),
                below(lull_core::quality::StreamBelow::PlayBest),
                youtube.clone(),
            )
            .await?;
            let f = fetcher.play(track(), None).await?;
            let (chunk, _) = first_bytes(&f).await?;
            assert!(chunk.iter().all(|b| *b == 7), "YouTube's copy plays");
            assert_eq!(fetcher.event(&last(&f))["belowMinimum"], true, "and says it is below");

            // `ask`: YouTube's copy is one of the copies offered.
            let (_fake, fetcher) = racing(
                HashMap::new(),
                below(lull_core::quality::StreamBelow::Ask),
                Timed::new(Duration::ZERO, true),
            )
            .await?;
            let profile = fetcher.rules.get().stream;
            let entry = crate::fetch::Opening {
                play: Some("entry-a".into()),
                ..crate::fetch::Opening::default()
            };
            let f = fetcher.stream_entry(track(), entry, &profile).await?;
            let mut rx = f.progress();
            let asked = tokio::time::timeout(Duration::from_secs(10), rx.wait_for(|p| p.status == Status::Choosing))
                .await
                .map_err(|_| Error::internal("the listener was never asked"))?
                .map(|p| p.choices.iter().map(|c| c.peer.clone()).collect::<Vec<_>>())
                .map_err(|e| Error::internal(e.to_string()))?;
            assert_eq!(asked, [lull_core::youtube::PEER]);
            // The answer is the asking job's: the event names it, and an answer carrying an
            // earlier ask's job (the entry asked again since) is nobody's.
            let choice = SourceRef {
                user: lull_core::youtube::PEER.into(),
                path: f.now().choices[0].source.path.clone(),
                size: 0,
            };
            assert_eq!(fetcher.event(&f)["jobId"], serde_json::json!(f.job_id));
            assert!(
                fetcher
                    .offered(&track().id, &profile, "entry-a", Some("job-of-an-earlier-ask"), &choice)
                    .is_none()
            );
            assert!(
                fetcher
                    .offered(&track().id, &profile, "entry-a", Some(&f.job_id), &choice)
                    .is_some()
            );
            // The answer is accepted once, against the waiting job. The fetch it opens keeps that
            // job valid, so the player's later byte requests (a seek), which still carry it in
            // their address, are the same answer and not a 409.
            let (copy, _) = fetcher
                .offered(&track().id, &profile, "entry-a", Some(&f.job_id), &choice)
                .ok_or_else(|| Error::internal("the choice is not offered"))?;
            let answer = || crate::fetch::Opening {
                pick: Some(copy.clone()),
                play: Some("entry-a".into()),
                job: Some(f.job_id.clone()),
                ..crate::fetch::Opening::default()
            };
            let answered = fetcher.stream_entry(track(), answer(), &profile).await?;
            let mut rx = answered.progress();
            tokio::time::timeout(Duration::from_secs(10), rx.wait_for(|p| p.source.is_some()))
                .await
                .map_err(|_| Error::internal("the answered copy never started"))?
                .map_err(|e| Error::internal(e.to_string()))?;
            assert!(
                fetcher.offer_open(&track().id, &profile, Some("entry-a"), &copy, &f.job_id),
                "the answered fetch still answers the asking job"
            );
            let seek = fetcher.stream_entry(track(), answer(), &profile).await?;
            assert!(
                Arc::ptr_eq(&answered, &seek),
                "a later request joins the answered fetch"
            );
            // A second answer to the same ask, naming another copy, is nobody's: it neither opens
            // that copy nor disturbs the one answered.
            let again = crate::fetch::Opening {
                pick: Some(SourceRef {
                    user: "someone-else".into(),
                    path: choice.path.clone(),
                    size: 0,
                }),
                ..answer()
            };
            let refused = fetcher.stream_entry(track(), again, &profile).await;
            assert!(
                matches!(refused, Err(Error::Conflict(_))),
                "a repeated answer naming another copy is refused"
            );
            assert!(
                fetcher
                    .by_play(&(track().id, profile.clone()), "entry-a")
                    .is_some_and(|f| Arc::ptr_eq(&f, &answered)),
                "and the answered fetch stays the entry's"
            );
            Ok(())
        }

        #[tokio::test]
        async fn no_switch_mid_song_for_a_tiny_gain() -> Result<()> {
            // YouTube's AAC 128 starts the song; Soulseek's side brings an MP3 of 144 kbps, within
            // the cap and passing the minimum, but only an eighth more: no switch is offered.
            let bytes: Vec<u8> = vec![5u8; 300_000];
            let (_fake, fetcher) = racing(
                HashMap::from([(REMOTE.to_owned(), bytes.clone())]),
                start_fast_rules(),
                Timed::new(Duration::ZERO, true),
            )
            .await?;
            let known = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(144), false);
            fetcher.sources.add(HashMap::from([(track().id, vec![known])]));
            fetcher.sources.mark_searched(&track());
            let yt = fetcher.play(track(), None).await?;
            let (chunk, _) = first_bytes(&yt).await?;
            assert!(chunk.iter().all(|b| *b == 7), "YouTube's copy plays");
            let up = fetcher
                .upgrade(&(track().id, fetcher.rules.get().stream))
                .ok_or_else(|| Error::internal("Soulseek's copy stopped"))?;
            assert_eq!(ended(&up).await?.status, Status::Done, "it is kept for later plays");
            for _ in 0..10 {
                assert!(fetcher.event(&yt)["upgrade"].is_null(), "offered a tiny gain");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok(())
        }

        #[tokio::test]
        async fn a_copy_above_the_streaming_cap_never_starts_the_song_while_youtube_has_one_within_it() -> Result<()> {
            // Live (2026-11-12): Marlon Funaki's "Metaphor", under a 320 kbps minimum and cap and
            // `playBest`, started on a peer's FLAC: Soulseek's side sent before YouTube's Opus 160
            // and the race handed it the song, though the cap is a maximum.
            const FLAC: &str = "Music\\Artist\\Album\\01 - Song.flac";
            let mut rules = start_fast_rules();
            rules.stream.minimum.kbps = 320;
            rules.stream.max_kbps = 320;
            rules.stream.below = lull_core::quality::StreamBelow::PlayBest;
            let bytes: Vec<u8> = (0..900_000).map(|i| (i % 251) as u8).collect();
            let (_fake, fetcher) = racing(
                HashMap::from([(FLAC.to_owned(), bytes.clone())]),
                rules,
                Timed::opus(Duration::from_secs(1)),
            )
            .await?;
            let flac = shared("peer", FLAC, bytes.len() as u64, "flac", None, true);
            fetcher.sources.add(HashMap::from([(track().id, vec![flac])]));
            fetcher.sources.mark_searched(&track());

            let opened = fetcher.play(track(), None).await?;
            let (chunk, _) = first_bytes(&opened).await?;
            let playing = last(&opened);
            let event = fetcher.event(&playing);
            assert_eq!(event["peer"], lull_core::youtube::PEER, "{event}");
            assert!(chunk.iter().all(|b| *b == 7), "YouTube's copy within the cap plays");
            assert!(event["upgrade"].is_null(), "the FLAC is never offered: {event}");
            Ok(())
        }

        #[tokio::test]
        async fn a_format_switched_off_never_streams_even_when_its_copy_sends_first() -> Result<()> {
            // A listener (2026-11-12): "It's playing FLAC on my phone even though I have FLAC off".
            // Under `playBest`, a copy in a format switched off only failed the minimum, so a
            // peer's FLAC that sent before YouTube's Opus started the song.
            const FLAC: &str = "Music\\Artist\\Album\\01 - Song.flac";
            let mut rules = start_fast_rules();
            rules.stream.minimum.formats = vec!["mp3".into(), "opus".into()];
            rules.stream.below = lull_core::quality::StreamBelow::PlayBest;
            let bytes: Vec<u8> = (0..900_000).map(|i| (i % 251) as u8).collect();
            let (_fake, fetcher) = racing(
                HashMap::from([(FLAC.to_owned(), bytes.clone())]),
                rules,
                Timed::opus(Duration::from_secs(1)),
            )
            .await?;
            let flac = shared("peer", FLAC, bytes.len() as u64, "flac", None, true);
            fetcher.sources.add(HashMap::from([(track().id, vec![flac])]));
            fetcher.sources.mark_searched(&track());

            let opened = fetcher.play(track(), None).await?;
            let (chunk, _) = first_bytes(&opened).await?;
            let playing = last(&opened);
            let event = fetcher.event(&playing);
            assert_eq!(event["peer"], lull_core::youtube::PEER, "{event}");
            assert!(chunk.iter().all(|b| *b == 7), "YouTube's Opus plays, Opus being on");
            assert!(event["upgrade"].is_null(), "the FLAC is never offered: {event}");
            assert!(
                fetcher.upgrade(&(track().id, fetcher.rules.get().stream)).is_none(),
                "nor fetched beside it"
            );
            Ok(())
        }

        #[tokio::test]
        async fn a_later_play_never_takes_a_cached_copy_in_a_format_switched_off() -> Result<()> {
            // A FLAC cached before the listener switched FLAC off (or by a save) stays for saves,
            // but streaming fetches a copy in a format left on instead.
            const FLAC: &str = "Music\\Artist\\Album\\01 - Song.flac";
            let peer = Peer {
                per_tick: 16_384,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::new(), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let mut rules = Rules::default();
            rules.stream.minimum.formats = vec!["mp3".into()];
            let fetcher = fetcher(&fake, rules).await?;
            let flac = shared("peer", FLAC, 3, "flac", None, true);
            fetcher.sources.add(HashMap::from([(track().id, vec![flac.clone()])]));
            let path = fake.root.join("cached.flac");
            std::fs::write(&path, b"abc").map_err(|e| Error::internal(e.to_string()))?;
            fetcher
                .cache
                .record(crate::cache::Entry {
                    track: track().id,
                    source: flac.source_ref(),
                    path,
                    complete: true,
                    used_at: 1,
                    ranges: None,
                })
                .await?;
            let stream = fetcher
                .best_cached(&track(), crate::rules::Purpose::Stream, &fetcher.rules.get())
                .await?;
            let save = fetcher
                .best_cached(&track(), crate::rules::Purpose::Save, &fetcher.rules.get())
                .await?;
            assert!(stream.is_none(), "streaming leaves the FLAC alone");
            assert_eq!(save.map(|e| e.source), Some(flac.source_ref()), "a save still takes it");
            Ok(())
        }

        /// A FLAC and an MP3 320 of the song, from two peers, sent at a pace that keeps a fetch
        /// running while another device opens the song; the hub's own profile (Desktop's) takes
        /// the highest quality first.
        async fn flac_and_mp3() -> Result<(Fake, Fetcher, Source, Source)> {
            const FLAC: &str = "Music\\Artist\\Album\\01 - Song.flac";
            let peer = Peer {
                per_tick: 8_192,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let flac_bytes: Vec<u8> = (0..900_000).map(|i| (i % 251) as u8).collect();
            let mp3_bytes: Vec<u8> = (0..300_000).map(|i| (i % 13) as u8).collect();
            let (flac_len, mp3_len) = (flac_bytes.len() as u64, mp3_bytes.len() as u64);
            let fake = Fake::start(
                HashMap::from([(FLAC.to_owned(), flac_bytes), (REMOTE.to_owned(), mp3_bytes)]),
                peer,
            )
            .await
            .map_err(|e| Error::internal(e.to_string()))?;
            let mut rules = Rules::default();
            rules.stream.pick = lull_core::quality::Pick::Highest;
            let fetcher = fetcher(&fake, rules).await?;
            let flac = shared("flacpeer", FLAC, flac_len, "flac", None, true);
            let mp3 = shared("mp3peer", REMOTE, mp3_len, "mp3", Some(320), false);
            fetcher
                .sources
                .add(HashMap::from([(track().id, vec![flac.clone(), mp3.clone()])]));
            fetcher.sources.mark_searched(&track());
            Ok((fake, fetcher, flac, mp3))
        }

        #[tokio::test]
        async fn a_phone_never_joins_the_desktops_flac_and_each_gets_the_best_its_preset_allows() -> Result<()> {
            // A listener on an iPhone on mobile data got FLAC (2026-11-12): every device streamed
            // by the hub's one profile, and a phone opening a song a desktop was fetching joined
            // its fetch. Phone (ADR-0017): at most 320 kbps, the lossless formats off.
            let (fake, fetcher, flac, mp3) = flac_and_mp3().await?;
            let desktop = fetcher.rules.get().stream;
            let phone = lull_core::presets::phone_from(&desktop);

            let on_desktop = fetcher.stream(track(), None, &desktop).await?;
            let on_phone = fetcher.stream(track(), None, &phone).await?;
            assert!(!Arc::ptr_eq(&on_desktop, &on_phone), "the phone fetches its own copy");
            let (at_desk, at_phone) = (ended(&on_desktop).await?, ended(&on_phone).await?);
            let source = |p: &super::super::Progress| p.source.as_ref().map(|s| s.source_ref());
            assert_eq!(
                source(&at_phone),
                Some(mp3.source_ref()),
                "the phone streams the MP3 320"
            );
            assert_eq!(at_desk.status, Status::Done, "the desktop's FLAC carries on beside it");
            assert_eq!(source(&at_desk), Some(flac.source_ref()));
            assert_eq!(fake.starts().len(), 2, "one transfer of each copy");

            // Later plays: the cache holds both, and each preset takes its own best of them.
            let cached = |profile: &lull_core::quality::StreamProfile| {
                let rules = fetcher.rules.get().with_stream(profile);
                let fetcher = fetcher.clone();
                async move {
                    Ok::<_, Error>(
                        fetcher
                            .best_cached(&track(), crate::rules::Purpose::Stream, &rules)
                            .await?
                            .map(|e| e.source),
                    )
                }
            };
            assert_eq!(cached(&phone).await?, Some(mp3.source_ref()));
            assert_eq!(cached(&desktop).await?, Some(flac.source_ref()));
            Ok(())
        }

        #[tokio::test]
        async fn a_phone_joins_a_desktops_fetch_of_a_copy_its_preset_takes_and_leaves_it_running() -> Result<()> {
            // Only the MP3 320 is shared: it suits both presets, so it crosses the network once,
            // and the phone moving on leaves the desktop's song playing.
            let (fake, fetcher, flac, mp3) = flac_and_mp3().await?;
            fetcher.sources.mark_wrong(&track(), &flac.source_ref());
            let desktop = fetcher.rules.get().stream;
            let phone = lull_core::presets::phone_from(&desktop);

            let on_desktop = fetcher.stream(track(), None, &desktop).await?;
            let mut rx = on_desktop.progress();
            tokio::time::timeout(Duration::from_secs(10), rx.wait_for(|p| p.source.is_some()))
                .await
                .map_err(|_| Error::internal("no copy"))?
                .map_err(|_| Error::internal("gone"))?;
            let on_phone = fetcher.stream(track(), None, &phone).await?;
            assert!(Arc::ptr_eq(&on_desktop, &on_phone), "one fetch for both");
            fetcher.stop_streaming(&track().id, &phone);
            let at_desk = ended(&on_desktop).await?;
            assert_eq!(at_desk.status, Status::Done, "the desktop still plays it");
            assert_eq!(at_desk.source.map(|s| s.source_ref()), Some(mp3.source_ref()));
            assert_eq!(fake.starts().len(), 1, "one transfer");
            Ok(())
        }

        /// YouTube's AAC 128 found at once; a Soulseek file in a remaster's folder isn't the song
        /// by its sound (ADR-0016), any other is.
        struct RefusesRemasters;

        #[async_trait]
        impl Youtube for RefusesRemasters {
            async fn find(&self, _: &Track, _: Want) -> Result<Option<Found>> {
                Ok(Some(Found {
                    source: upload("rightupload"),
                    title: "Song".into(),
                    channel: "Artist - Topic".into(),
                    official: true,
                }))
            }
            async fn download(&self, _: &SourceRef, dest: &std::path::Path) -> Result<()> {
                std::fs::write(dest, vec![7u8; SIZE as usize]).map_err(|e| Error::internal(e.to_string()))
            }
            async fn check_file(&self, _: &Track, path: &std::path::Path) -> Option<bool> {
                Some(!path.to_string_lossy().contains("Remaster"))
            }
        }

        #[tokio::test]
        async fn a_better_copy_that_isnt_the_song_gives_way_to_the_next() -> Result<()> {
            // Live (2026-11-11): TLC's "No Scrubs" started on YouTube; Soulseek's side brought a
            // peer's "re-mastered version", which the player couldn't line up and the sound check
            // then refused. It kept the song's one upgrade, so the hub went on offering it and
            // never fetched the copies other peers shared, which line up with YouTube's.
            const REMASTER: &str = "Music\\Artist\\Album (Remaster)\\01 - Song.mp3";
            let remaster: Vec<u8> = vec![3u8; 300_000];
            let right: Vec<u8> = vec![5u8; 300_000];
            let (_fake, fetcher) = racing(
                HashMap::from([
                    (REMASTER.to_owned(), remaster.clone()),
                    (REMOTE.to_owned(), right.clone()),
                ]),
                start_fast_rules(),
                Arc::new(RefusesRemasters),
            )
            .await?;
            // The remaster's peer is the faster, so Soulseek's side takes it first.
            let mut fast = shared("remasterer", REMASTER, remaster.len() as u64, "mp3", Some(320), false);
            fast.upload_speed = 8_000_000;
            let other = shared("peer", REMOTE, right.len() as u64, "mp3", Some(320), false);
            fetcher.sources.add(HashMap::from([(track().id, vec![fast, other])]));
            fetcher.sources.mark_searched(&track());

            let yt = fetcher.play(track(), None).await?;
            let (chunk, _) = first_bytes(&yt).await?;
            assert!(chunk.iter().all(|b| *b == 7), "YouTube's copy plays");
            let up = fetcher
                .upgrade(&(track().id, fetcher.rules.get().stream))
                .ok_or_else(|| Error::internal("Soulseek's copy stopped"))?;
            assert_eq!(picked(&up).await?.user, "remasterer");
            assert_eq!(ended(&up).await?.status, Status::Done);

            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            let offer = loop {
                let event = fetcher.event(&yt);
                let right_ready = event["upgrade"]["peer"] == "peer" && event["upgrade"]["ready"] == true;
                if right_ready || tokio::time::Instant::now() > deadline {
                    break event;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            assert_eq!(
                offer["upgrade"]["peer"], "peer",
                "the copy that isn't the song is still offered: {offer}"
            );
            assert_eq!(offer["upgrade"]["ready"], true, "{offer}");
            Ok(())
        }

        #[tokio::test]
        async fn a_skip_leaves_start_fasts_soulseek_copy_running_for_later_plays() -> Result<()> {
            let bytes: Vec<u8> = vec![5u8; 300_000];
            let (_fake, fetcher) = racing(
                HashMap::from([(REMOTE.to_owned(), bytes)]),
                start_fast_rules(),
                Timed::new(Duration::ZERO, true),
            )
            .await?;
            let yt = fetcher.play(track(), None).await?;
            first_bytes(&yt).await?;
            let up = fetcher
                .upgrade(&(track().id, fetcher.rules.get().stream))
                .ok_or_else(|| Error::internal("no Soulseek copy beside"))?;
            // The listener skips while Soulseek's copy is still on its way.
            fetcher.stop_streaming(&track().id, &fetcher.rules.get().stream);
            let u = ended(&up).await?;
            assert_eq!(u.status, Status::Done, "{:?}", u.error);
            let cached = fetcher
                .best_cached(&track(), crate::rules::Purpose::Stream, &fetcher.rules.get())
                .await?;
            assert_eq!(
                cached.map(|e| e.source.user),
                Some("peer".to_owned()),
                "the next play takes it"
            );
            Ok(())
        }

        #[tokio::test]
        async fn youtube_with_no_copy_hands_the_song_to_soulseeks_copy_still_on_its_way() -> Result<()> {
            let bytes: Vec<u8> = vec![5u8; 300_000];
            let (_fake, fetcher) = racing(
                HashMap::from([(REMOTE.to_owned(), bytes)]),
                start_fast_rules(),
                Timed::new(Duration::ZERO, false),
            )
            .await?;
            let opened = fetcher.play(track(), None).await?;
            // The player's request was made before YouTube said it has nothing: it gets the peer's copy.
            let (chunk, _) = first_bytes(&opened).await?;
            assert!(chunk.iter().all(|b| *b == 5));
            assert_eq!(
                opened.now().note.as_deref(),
                Some("YouTube: no YouTube upload matches this song")
            );
            assert_eq!(ended(&opened).await?.status, Status::Done);
            Ok(())
        }

        #[tokio::test]
        async fn a_copy_below_the_minimum_searches_again_for_a_better_one() -> Result<()> {
            // Before, a copy below the minimum was only ever upgraded to a better copy already
            // known, so with none known it never was.
            const LOW: &str = "Music\\Artist\\Rips\\01 - Song.mp3";
            let bytes: Vec<u8> = vec![5u8; 200_000];
            let mut rules = Rules::default();
            rules.stream.minimum.kbps = 320;
            let (fake, fetcher) = racing(
                HashMap::from([
                    (format!("low|{LOW}"), bytes.clone()),
                    (REMOTE.to_owned(), bytes.clone()),
                ]),
                rules,
                Arc::new(NoYoutube),
            )
            .await?;
            let low = shared("low", LOW, bytes.len() as u64, "mp3", Some(128), false);
            fetcher.sources.add(HashMap::from([(track().id, vec![low])]));
            let f = fetcher.play(track(), None).await?;
            assert_eq!(ended(&f).await?.source.map(|s| s.user), Some("low".to_owned()));
            let mut up = None;
            for _ in 0..100 {
                up = fetcher.upgrade(&(track().id, fetcher.rules.get().stream));
                if up.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let up = up.ok_or_else(|| Error::internal("no better copy looked for"))?;
            let u = ended(&up).await?;
            assert_eq!(u.status, Status::Done, "{:?}", u.error);
            assert_eq!(
                u.source.map(|s| s.user),
                Some("peer".to_owned()),
                "the search's 320 kbps copy"
            );
            assert_eq!(fake.searches().len(), 1, "{:?}", fake.searches());
            assert_eq!(fetcher.event(&f)["upgrade"]["peer"], "peer");
            Ok(())
        }

        /// Start fast's start, before and after the race (ADR-0012): a Soulseek copy known from an
        /// earlier search and a YouTube lookup that takes 15 s, as Beach House's "Baseball
        /// Diamond" had (2026-11-07). Prints the time to the first byte of the player's response.
        /// `cargo test -p lull-soulseek start_fast_start_time -- --ignored --nocapture`
        #[tokio::test]
        #[ignore = "a measurement, not a check"]
        async fn start_fast_start_time() -> Result<()> {
            let bytes: Vec<u8> = vec![5u8; 300_000];
            let youtube = Timed::new(Duration::from_secs(15), true);
            let (_fake, fetcher) = racing(
                HashMap::from([(REMOTE.to_owned(), bytes.clone())]),
                start_fast_rules(),
                youtube,
            )
            .await?;
            let known = shared("peer", REMOTE, bytes.len() as u64, "mp3", Some(320), false);
            fetcher.sources.add(HashMap::from([(track().id, vec![known])]));
            fetcher.sources.mark_searched(&track());
            let opened = fetcher.play(track(), None).await?;
            let (chunk, took) = first_bytes(&opened).await?;
            println!(
                "start fast, known Soulseek copy, 15 s YouTube lookup: first byte after {:.2} s, from {}",
                took.as_secs_f64(),
                if chunk.iter().all(|b| *b == 5) {
                    "Soulseek"
                } else {
                    "YouTube"
                }
            );
            Ok(())
        }

        /// Uploads no reference can check: the first, then (once it is refused) the second.
        struct Unchecked {
            finds: std::sync::atomic::AtomicUsize,
        }

        #[async_trait]
        impl Youtube for Unchecked {
            async fn find(&self, _: &Track, _: Want) -> Result<Option<Found>> {
                let n = self.finds.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(Some(Found {
                    source: upload(if n == 0 { "firstupload" } else { "otherupload" }),
                    title: "Song".into(),
                    channel: "a fan".into(),
                    official: false,
                }))
            }
            async fn download(&self, _: &SourceRef, dest: &std::path::Path) -> Result<()> {
                std::fs::write(dest, vec![7u8; SIZE as usize]).map_err(|e| Error::internal(e.to_string()))
            }
        }

        #[tokio::test]
        async fn a_copy_no_reference_checks_plays_unverified_and_a_no_moves_the_song_on() -> Result<()> {
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::new(), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let mut rules = Rules::default();
            rules.youtube.mode = lull_core::youtube::Mode::StartFast;
            let youtube = Arc::new(Unchecked {
                finds: Default::default(),
            });
            let fetcher = with_youtube(&fake, rules, youtube).await?;
            let f = fetcher.play(track(), None).await?;
            let p = ended(&f).await?;
            assert_eq!(p.status, Status::Done, "{:?}", p.error);
            assert!(p.unverified, "the player asks: right song?");
            assert_eq!(super::super::stream_event(&f, &p)["unverified"], true);
            // "No": the copy leaves, and the song's next opening takes the next upload.
            let first = upload("firstupload");
            fetcher.refused(&track(), &first, None).await?;
            let next = ended(&fetcher.play(track(), None).await?).await?;
            let playing = next.source.map(|s| s.source_ref().path).unwrap_or_default();
            assert!(playing.contains("otherupload"), "{playing}");
            Ok(())
        }

        #[tokio::test]
        async fn the_job_answers_why_a_song_stopped_and_records_a_device_that_cant_play_it() -> Result<()> {
            // The hub failed the song: its own reason answers, YouTube's part included, unchanged.
            // No search finds the song (the file is one peer's own); picking it still fetches it.
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::from([(format!("peer|{REMOTE}"), vec![5u8; 50_000])]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let mut rules = Rules::default();
            rules.youtube.mode = lull_core::youtube::Mode::StartFast;
            let fetcher = fetcher(&fake, rules).await?;
            let opened = fetcher.play(track(), None).await?;
            let p = ended(&opened).await?;
            // YouTube had no copy, so Soulseek's side of the race became the player's fetch.
            let failed = last(&opened);
            assert_eq!(p.status, Status::Failed);
            let answer = fetcher
                .output_error(&track().id, Some(&failed.job_id), "Kitchen")
                .ok_or_else(|| Error::internal("no answer"))?;
            assert_eq!(answer["status"], "failed");
            assert_eq!(answer["error"], serde_json::json!(p.error));
            assert!(
                answer["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("no YouTube upload matches")),
                "{answer}"
            );
            assert_eq!(answer["unplayable"], serde_json::Value::Null);
            // The copy arrived, but this device can't play it: recorded on the job.
            let pick = SourceRef {
                user: "peer".into(),
                path: REMOTE.into(),
                size: 50_000,
            };
            found_by_search(&fetcher, &pick);
            let done = fetcher.play(track(), Some(pick)).await?;
            assert_eq!(ended(&done).await?.status, Status::Done);
            let answer = fetcher
                .output_error(&track().id, Some(&done.job_id), "Kitchen")
                .ok_or_else(|| Error::internal("no answer"))?;
            assert_eq!(answer["status"], "streaming");
            let why = answer["unplayable"].as_str().unwrap_or_default();
            assert!(why.starts_with("this copy can't be played in Kitchen"), "{why}");
            assert_eq!(done.now().unplayable.as_deref(), Some(why), "the job's own record");
            assert!(fetcher.output_error(&track().id, Some("job-gone"), "Kitchen").is_none());
            // Before the player heard of its job: the song's own.
            let latest = fetcher
                .output_error(&track().id, None, "Kitchen")
                .ok_or_else(|| Error::internal("no answer"))?;
            assert_eq!(latest["jobId"], serde_json::json!(done.job_id));
            Ok(())
        }

        #[tokio::test]
        async fn start_fast_with_no_youtube_match_and_no_peer_says_why_youtube_failed_too() -> Result<()> {
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::ZERO,
            };
            let fake = Fake::start(HashMap::new(), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let mut rules = Rules::default();
            rules.youtube.mode = lull_core::youtube::Mode::StartFast;
            let f = fetcher(&fake, rules).await?.play(track(), None).await?;
            let p = ended(&f).await?;
            assert_eq!(p.status, Status::Failed);
            let error = p.error.unwrap_or_default();
            assert!(error.ends_with(", and no YouTube upload matches this song"), "{error}");
            Ok(())
        }

        #[tokio::test]
        async fn a_download_slskd_calls_done_before_it_has_moved_the_file_still_lands_whole() -> Result<()> {
            let bytes: Vec<u8> = (0..300_000).map(|i| (i % 251) as u8).collect();
            // slskd reads Succeeded two seconds before it moves the file and says where: lull
            // looks once a second, so it sees the transfer done with nowhere to find it yet.
            let peer = Peer {
                per_tick: 32_768,
                overwrite: false,
                reported: None,
                settles: Duration::from_secs(2),
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let fetcher = fetcher(&fake, Rules::default()).await?;
            let pick = SourceRef {
                user: "peer".into(),
                path: REMOTE.into(),
                size: bytes.len() as u64,
            };
            found_by_search(&fetcher, &pick);
            let f = fetcher.play(track(), Some(pick)).await?;
            let p = ended(&f).await?;
            assert_eq!(p.status, Status::Done, "the fetch failed: {:?}", p.error);
            let path = p.path.ok_or_else(|| Error::internal("no file"))?;
            assert_eq!(std::fs::read(&path).map_err(|e| Error::internal(e.to_string()))?, bytes);
            Ok(())
        }

        #[tokio::test]
        async fn a_reader_streaming_the_song_as_slskd_finishes_and_moves_it_gets_every_byte() -> Result<()> {
            let bytes: Vec<u8> = (0..600_000).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 8_192,
                overwrite: false,
                reported: None,
                settles: Duration::from_secs(2),
            };
            let fake = Fake::start(HashMap::from([(REMOTE.to_owned(), bytes.clone())]), peer)
                .await
                .map_err(|e| Error::internal(e.to_string()))?;
            let fetcher = fetcher(&fake, Rules::default()).await?;
            let pick = SourceRef {
                user: "peer".into(),
                path: REMOTE.into(),
                size: bytes.len() as u64,
            };
            found_by_search(&fetcher, &pick);
            let f = fetcher.play(track(), Some(pick)).await?;
            // The player's request from the start, read while the transfer runs, finishes and
            // the file moves under it.
            let resp = crate::stream::serve(f.clone(), &axum::http::HeaderMap::new(), None).await?;
            let body = tokio::time::timeout(
                Duration::from_secs(30),
                axum::body::to_bytes(resp.into_body(), usize::MAX),
            )
            .await
            .map_err(|_| Error::internal("the body never ended"))?
            .map_err(|e| Error::internal(format!("the body failed: {e}")))?;
            assert!(
                body.as_ref() == bytes.as_slice(),
                "{} of {} bytes, or different ones",
                body.len(),
                bytes.len()
            );
            assert_eq!(ended(&f).await?.status, Status::Done);
            Ok(())
        }

        /// A copy as a search answer offers it: `claims` is the speed the peer reports, MB/s.
        fn offered(user: &str, size: u64, claims: f64) -> Source {
            Source {
                user: user.into(),
                path: REMOTE.into(),
                size,
                ext: "mp3".into(),
                facts: lull_core::model::FileFacts {
                    format: "MP3 320".into(),
                    codec: "MP3".into(),
                    lossless: false,
                    khz: Some(44.1),
                    bits: None,
                    kbps: Some(320),
                    size_bytes: Some(size),
                },
                upload_speed: (claims * 1_000_000.0) as u64,
                free_slot: true,
                queue: 0,
                length: Some(20),
            }
        }

        /// A 2 MB song of 20 s (it needs 100 KB/s), from a peer that claims 8.6 MB/s and sends
        /// 50 KB/s, and one that claims 4.7 MB/s and sends about 1 MB/s.
        async fn liar_and_honest() -> Result<(Fake, Fetcher, Track, Vec<u8>)> {
            let bytes: Vec<u8> = (0..2_000_000).map(|i| (i % 251) as u8).collect();
            let peer = Peer {
                per_tick: 20_000,
                overwrite: false,
                reported: None,
                settles: Duration::from_millis(100),
            };
            let fake = Fake::start_with(
                HashMap::from([(REMOTE.to_owned(), bytes.clone())]),
                peer,
                HashMap::from([("liar".to_owned(), 1_000)]),
            )
            .await
            .map_err(|e| Error::internal(e.to_string()))?;
            let fetcher = fetcher(&fake, Rules::default()).await?;
            let song = Track {
                duration: Some(20),
                ..track()
            };
            let size = bytes.len() as u64;
            fetcher.sources.add(HashMap::from([(
                song.id.clone(),
                vec![offered("liar", size, 8.6), offered("honest", size, 4.7)],
            )]));
            Ok((fake, fetcher, song, bytes))
        }

        #[tokio::test]
        async fn a_peer_sending_slower_than_the_song_gives_way_and_is_ranked_by_what_it_sent_next_time() -> Result<()> {
            let (_fake, fetcher, song, bytes) = liar_and_honest().await?;
            let f = fetcher.play(song.clone(), None).await?;
            let p = ended(&f).await?;
            assert_eq!(p.status, Status::Done, "{:?}", p.error);
            assert_eq!(
                p.source.as_ref().map(|s| s.user.as_str()),
                Some("honest"),
                "the slow peer gave way"
            );
            assert_eq!(
                p.failed_peers.iter().map(|f| f.peer.as_str()).collect::<Vec<_>>(),
                ["liar"]
            );
            assert!(
                !fetcher.peers.stalled_before("liar"),
                "slow is remembered as a speed, not a stall"
            );
            let path = p.path.ok_or_else(|| Error::internal("no file"))?;
            assert_eq!(std::fs::read(&path).map_err(|e| Error::internal(e.to_string()))?, bytes);
            // Next time, the measured 50 KB/s ranks it under the honest peer's figure.
            let ranked = fetcher
                .sources
                .ordered(&song, &fetcher.rules.get(), super::super::Purpose::Stream);
            assert_eq!(ranked.first().map(|r| r.peer.as_str()), Some("honest"));
            let liar = ranked
                .iter()
                .find(|r| r.peer == "liar")
                .ok_or_else(|| Error::internal("no liar"))?;
            assert!(
                liar.speed_measured && liar.speed < 0.2,
                "shown as measured: {} MB/s",
                liar.speed
            );
            Ok(())
        }

        #[tokio::test]
        async fn a_peer_the_listener_picked_is_kept_however_slow() -> Result<()> {
            let (_fake, fetcher, song, _) = liar_and_honest().await?;
            let pick = SourceRef {
                user: "liar".into(),
                path: REMOTE.into(),
                size: 2_000_000,
            };
            let f = fetcher.play(song, Some(pick)).await?;
            tokio::time::sleep(Duration::from_secs(13)).await;
            let p = f.now();
            assert_eq!(p.source.as_ref().map(|s| s.user.as_str()), Some("liar"));
            assert!(p.failed_peers.is_empty(), "{:?}", p.failed_peers);
            Ok(())
        }

        /// Plays the fetch as a listener would, from the progress it reports: starts at 256 KB, plays
        /// at the song's rate, stalls when it reaches what has arrived and resumes 2 s of song later.
        /// Returns seconds to first sound, the stalls, and seconds stalled.
        async fn listen(f: &Arc<Fetch>, size: f64, seconds: f64) -> (f64, u32, f64) {
            let rate = size / seconds;
            let start = tokio::time::Instant::now();
            let (mut first, mut stalls, mut stalled, mut pos, mut playing, mut attempt) = (None, 0, 0.0, 0.0, false, 0);
            let tick = Duration::from_millis(50);
            while pos < size && start.elapsed() < Duration::from_secs(120) {
                tokio::time::sleep(tick).await;
                let p = f.now();
                // A new source restarts the file: the player reopens at the same place.
                let arrived = if p.attempt == attempt { p.received() as f64 } else { 0.0 };
                attempt = p.attempt.max(attempt);
                let have = if p.status == Status::Done { size } else { arrived };
                if playing {
                    pos += rate * tick.as_secs_f64();
                    if pos >= have && have < size {
                        playing = false;
                        stalls += 1;
                    }
                } else if have >= (pos + 2.0 * rate).min(size) && have >= 256_000.0 {
                    first.get_or_insert(start.elapsed().as_secs_f64());
                    playing = true;
                } else if first.is_some() {
                    stalled += tick.as_secs_f64();
                }
            }
            (first.unwrap_or(f64::NAN), stalls, stalled)
        }

        /// The before/after for ADR-0015, printed: `cargo test -p lull-soulseek before_and_after -- --ignored --nocapture`.
        /// Before: the peer's own figures rank the liar first and nothing makes it give way (as a
        /// pick, which the give-way rule leaves alone, it plays as the old fetch did). After: the
        /// first play gives way after 10 s; the second is ranked by what each peer sent.
        #[tokio::test]
        #[ignore = "a report, about two minutes"]
        async fn before_and_after_a_peer_that_claims_fast_and_sends_slow() -> Result<()> {
            let (_fake, fetcher, song, bytes) = liar_and_honest().await?;
            let size = bytes.len() as f64;
            let liar = SourceRef {
                user: "liar".into(),
                path: REMOTE.into(),
                size: bytes.len() as u64,
            };
            let f = fetcher.play(song.clone(), Some(liar)).await?;
            let before = listen(&f, size, 20.0).await;
            fetcher.cancel_fetch(&f);
            // A fresh hub's first play of the song, then a second play once lull has measured both.
            let (fake2, fetcher2, song2, _) = liar_and_honest().await?;
            let f = fetcher2.play(song2.clone(), None).await?;
            let first = listen(&f, size, 20.0).await;
            ended(&f).await?;
            fetcher2.cancel_fetch(&f);
            fetcher2.forget(&f);
            // Played again from Soulseek, not the cache: what is measured decides the order.
            fetcher2
                .cache
                .forget(&SourceRef {
                    user: "honest".into(),
                    path: REMOTE.into(),
                    size: bytes.len() as u64,
                })
                .await?;
            for e in std::fs::read_dir(fake2.root.join("complete")).map_err(|e| Error::internal(e.to_string()))? {
                let path = e.map_err(|e| Error::internal(e.to_string()))?.path();
                std::fs::remove_file(path).map_err(|e| Error::internal(e.to_string()))?;
            }
            let f = fetcher2.play(song2, None).await?;
            let second = listen(&f, size, 20.0).await;
            for (what, (first_sound, stalls, stalled)) in [
                ("before", before),
                ("after, first play", first),
                ("after, measured", second),
            ] {
                println!("{what:>18}: first sound {first_sound:.1} s, {stalls} stalls, {stalled:.1} s stalled");
            }
            Ok(())
        }
    }
}
