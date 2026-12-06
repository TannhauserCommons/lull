//! Checking a copy is the song by its sound (ADR-0016, docs/context/youtube.md#sound-checks).
//! The references are the catalog's own 30 s previews of the track (`Previews`: Apple's, then
//! Deezer's); without one, AcoustID when lull has a key; without that, nothing, and the words
//! decide as before. A Soulseek file is checked on the file itself.
//!
//! A fan upload is checked before it plays, on its AAC copy; an official one (YouTube Music, a
//! Topic channel, music metadata, the artist's own channel) plays at once and is checked on the
//! file that plays once it is downloaded, so it costs YouTube nothing more; a miss drops it for
//! the song (soulseek then moves the song to the next copy). Verdicts are kept per
//! (track, upload) a month, references a month (no reference: a day).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use lull_core::http::Limit;
use lull_core::ids::{loose_artist, loose_title};
use lull_core::model::Track;
use lull_core::seams::FileStamp;
use lull_core::seams::{Copies, Library, Previews};
use lull_core::youtube::{Format, Reference, Want};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

use crate::sound::{self, Print, Zone};
use crate::ytdlp::Problem;
use crate::{Service, formats, search};

/// A verdict is good for a month; "couldn't check" is tried again after a day.
const VERDICT_FOR: i64 = 30 * 86_400;
const UNCHECKED_FOR: i64 = 86_400;
const REFERENCE_FOR: i64 = 30 * 86_400;
const NO_REFERENCE_FOR: i64 = 86_400;
/// A preview is about 1 MB; anything much larger isn't one.
const PREVIEW_MAX: usize = 4 * 1024 * 1024;
const PREVIEW_TIME: Duration = Duration::from_secs(20);
/// How long a second asker waits for a check in flight.
const WAIT_FOR_CHECK: Duration = Duration::from_secs(45);
/// A Soulseek file is fingerprinted over its first this many seconds: every preview the trial
/// met starts before 3:10, and a long file costs no more.
const FILE_SPAN_S: f64 = 240.0;

/// How far the decoded audio's length may be from the recording's before the file is not that
/// recording's audio (intros and silences differ by seconds, another edit by more).
const AUDIO_LENGTH_SLACK_S: f64 = 10.0;

/// Whether audio decoded for `seconds` (all of the file, or the `span` of it that was read) is
/// as long as `track` says it is: the proof that the bytes opened are the recording they stand
/// for. A track with no length has nothing to compare, so nothing to prove.
fn is_the_audio(track: &Track, seconds: f64, span: Option<f64>) -> Option<bool> {
    let length = f64::from(track.duration.filter(|d| *d > 0)?);
    let expected = span.map_or(length, |s| length.min(s));
    Some((seconds - expected).abs() <= AUDIO_LENGTH_SLACK_S)
}
/// After this many tracks looked up and none with a reference, the status says sound checks
/// are idle here (a store that answers nothing).
const IDLE_AFTER: u32 = 10;
const ACOUSTID: &str = "https://api.acoustid.org/v2/lookup";
const ACOUSTID_SUBMIT: &str = "https://api.acoustid.org/v2/submit";
/// AcoustID asks for at most 3 requests a second.
const ACOUSTID_LIMIT: Limit = Limit {
    service: "acoustid",
    per: 3,
    every: Duration::from_secs(1),
};
/// An AcoustID match counts from this score (0-1).
const ACOUSTID_SURE: f64 = 0.8;

/// What a copy's sound says of it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Verdict {
    /// The recording (score under `sound::SAME`).
    Same(f64),
    /// Another master or mix of it: taken when the words agree too.
    Near(f64),
    /// Another recording.
    Other(f64),
    /// No reference, or audio that can't be read: the words decide.
    Unchecked,
}

impl Verdict {
    fn of(score: f64) -> Verdict {
        match Zone::of(score) {
            Zone::Same => Verdict::Same(score),
            Zone::Near => Verdict::Near(score),
            Zone::Other => Verdict::Other(score),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Verdict::Same(_) => "same",
            Verdict::Near(_) => "near",
            Verdict::Other(_) => "other",
            Verdict::Unchecked => "unchecked",
        }
    }

    fn score(self) -> Option<f64> {
        match self {
            Verdict::Same(s) | Verdict::Near(s) | Verdict::Other(s) => Some(s),
            Verdict::Unchecked => None,
        }
    }

    fn from_row(name: &str, score: Option<f64>) -> Verdict {
        match (name, score) {
            ("same", Some(s)) => Verdict::Same(s),
            ("near", Some(s)) => Verdict::Near(s),
            ("other", Some(s)) => Verdict::Other(s),
            _ => Verdict::Unchecked,
        }
    }
}

/// Whether a copy is taken, by its sound and whether today's word rules take it
/// (`matching::judge`): the recording is taken whatever its title says, another master or mix of
/// it only when the words agree, another recording never. `None`: unchecked, the words decide.
pub fn takes(verdict: Verdict, words_agree: bool) -> Option<bool> {
    match verdict {
        Verdict::Same(_) => Some(true),
        Verdict::Near(_) => Some(words_agree),
        Verdict::Other(_) => Some(false),
        Verdict::Unchecked => None,
    }
}

/// The check state the service keeps: the previews seam (bound once discovery runs), checks
/// in flight, and counts for the status.
#[derive(Default)]
pub struct Checks {
    previews: OnceLock<Arc<dyn Previews>>,
    library: OnceLock<Arc<dyn Library>>,
    copies: OnceLock<Arc<dyn Copies>>,
    running: Mutex<HashMap<(String, String), Pending>>,
    counts: Mutex<Counts>,
}

/// A check in flight for (track, upload): its verdict once measured.
type Pending = watch::Receiver<Option<Verdict>>;

/// Since the hub started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub checked: u32,
    pub refused: u32,
    /// Tracks looked up that no catalog has a preview of.
    pub without_reference: u32,
    pub with_reference: u32,
}

impl Counts {
    /// No reference for any of the last tracks looked up: a store that answers nothing here.
    pub fn idle(&self) -> bool {
        self.with_reference == 0 && self.without_reference >= IDLE_AFTER
    }
}

impl Checks {
    pub fn bind(&self, previews: Arc<dyn Previews>) {
        let _ = self.previews.set(previews);
    }

    pub fn bind_library(&self, library: Arc<dyn Library>) {
        let _ = self.library.set(library);
    }

    pub fn bind_copies(&self, copies: Arc<dyn Copies>) {
        let _ = self.copies.set(copies);
    }

    pub fn counts(&self) -> Counts {
        self.counts.lock().map(|c| *c).unwrap_or_default()
    }

    fn count(&self, f: impl FnOnce(&mut Counts)) {
        if let Ok(mut c) = self.counts.lock() {
            f(&mut c);
        }
    }
}

/// A reference's fingerprint, as kept. `source`: "listener", "library", "apple", "deezer",
/// "soulseek" or "youtube" (an official upload); `key` names the file it came from.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Kept {
    source: String,
    id: String,
    print: String,
    #[serde(default)]
    key: String,
}

/// What a check leaves out of the references: the copy being checked.
#[derive(Clone, Copy)]
enum Itself<'a> {
    Upload(&'a str),
    File(&'a Path),
}

/// The upload's verdict for the track: remembered, else measured now (one check per upload at
/// a time; a second asker waits for the first).
pub async fn verdict(svc: &Service, track: &Track, video: &str) -> Result<Verdict, Problem> {
    if let Some(v) = remembered(svc, track, video).await {
        return Ok(v);
    }
    let key = (stamp(track), video.to_owned());
    let waiting = svc.checks.running.lock().ok().and_then(|r| r.get(&key).cloned());
    if let Some(mut rx) = waiting {
        if let Ok(Ok(Some(v))) = tokio::time::timeout(WAIT_FOR_CHECK, rx.wait_for(Option::is_some))
            .await
            .map(|r| r.map(|v| *v))
        {
            return Ok(v);
        }
        return Ok(Verdict::Unchecked);
    }
    let (tx, rx) = watch::channel(None);
    if let Ok(mut r) = svc.checks.running.lock() {
        r.insert(key.clone(), rx);
    }
    let measured = measure(svc, track, video).await;
    let v = *measured.as_ref().unwrap_or(&Verdict::Unchecked);
    tx.send_replace(Some(v));
    if let Ok(mut r) = svc.checks.running.lock() {
        r.remove(&key);
    }
    measured
}

/// An official copy, judged on the file that plays once it is downloaded (no second download):
/// a miss drops its match for the song. A fan upload's verdict is known already.
pub async fn played(svc: &Service, track: &Track, video: &str, path: &Path) -> Option<bool> {
    if let Some(v) = remembered(svc, track, video).await {
        return takes(v, true);
    }
    let refs = references(svc, track, Itself::Upload(video)).await;
    let print = {
        let path = path.to_owned();
        match tokio::task::spawn_blocking(move || sound::print_file(&path, Some(FILE_SPAN_S))).await {
            Ok(Ok(print)) => Some(print),
            Ok(Err(why)) => {
                tracing::info!(video, why, "can't fingerprint the YouTube copy");
                None
            }
            Err(_) => None,
        }
    };
    let (v, reference) = print.as_ref().map_or((Verdict::Unchecked, None), |p| against(&refs, p));
    svc.checks.count(|c| {
        c.checked += u32::from(v != Verdict::Unchecked);
        c.refused += u32::from(matches!(v, Verdict::Other(_)));
    });
    // The artist's own upload anchors the song's fan uploads from now on (ADR-0016).
    if let Some(p) = &print
        && !matches!(v, Verdict::Other(_))
    {
        keep_print(svc, &official_key(track, video), &p.items).await;
    }
    remember(svc, track, video, v, reference).await;
    if let Verdict::Other(score) = v {
        tracing::info!(track = %track.id, video, score, "the official YouTube copy isn't the song by its sound");
        if let Err(e) = search::forget_match(svc, track).await {
            tracing::warn!(error = %e, "dropping a YouTube match");
        }
    }
    // An official copy was taken by the words already, so another master of it stands.
    takes(v, true)
}

/// A downloaded file (a Soulseek copy) against the track's references.
pub async fn file(svc: &Service, track: &Track, path: &Path) -> Option<bool> {
    let refs = references(svc, track, Itself::File(path)).await;
    if refs.is_empty() {
        return None;
    }
    let path = path.to_owned();
    let print = tokio::task::spawn_blocking(move || sound::print_file(&path, Some(FILE_SPAN_S)))
        .await
        .ok()?
        .map_err(|why| tracing::debug!(why, "fingerprinting a Soulseek copy"))
        .ok()?;
    let (v, _) = against(&refs, &print);
    svc.checks.count(|c| {
        c.checked += 1;
        c.refused += u32::from(matches!(v, Verdict::Other(_)));
    });
    takes(v, true)
}

async fn measure(svc: &Service, track: &Track, video: &str) -> Result<Verdict, Problem> {
    let refs = references(svc, track, Itself::Upload(video)).await;
    let acoustid = svc.ctx.config.youtube.acoustid_key.clone();
    if refs.is_empty() && acoustid.is_none() {
        remember(svc, track, video, Verdict::Unchecked, None).await;
        return Ok(Verdict::Unchecked);
    }
    let path = copy_file(svc, video).await?;
    let printed = {
        let path = path.clone();
        tokio::task::spawn_blocking(move || sound::print_file(&path, None))
            .await
            .map_err(|e| Problem::Other(format!("fingerprinting: {e}")))?
    };
    if let Err(e) = tokio::fs::remove_file(&path).await {
        tracing::debug!(error = %e, path = %path.display(), "removing a checked copy");
    }
    let print = match printed {
        Ok(p) => p,
        Err(why) => {
            tracing::info!(video, why, "can't fingerprint the YouTube copy");
            remember(svc, track, video, Verdict::Unchecked, None).await;
            return Ok(Verdict::Unchecked);
        }
    };
    let (v, reference) = if refs.is_empty() {
        let key = acoustid.as_ref().map(|k| k.expose().to_owned()).unwrap_or_default();
        (
            acoustid_verdict(svc, &key, track, &print).await,
            Some("acoustid".to_owned()),
        )
    } else {
        against(&refs, &print)
    };
    svc.checks.count(|c| {
        c.checked += 1;
        c.refused += u32::from(matches!(v, Verdict::Other(_)));
    });
    remember(svc, track, video, v, reference).await;
    Ok(v)
}

/// The best verdict over the references, and which one gave it: a copy is the recording when
/// any of them says so.
fn against(refs: &[Kept], print: &Print) -> (Verdict, Option<String>) {
    refs.iter()
        .filter_map(|r| Some((r, sound::align(&sound::decode(&r.print)?, &print.items)?.score)))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map_or((Verdict::Unchecked, None), |(r, score)| {
            (Verdict::of(score), Some(format!("{}:{}", r.source, r.id)))
        })
}

/// The references a copy is checked against (ADR-0016), in order: the listener's own copy
/// (confirmed copies, the saved library file), the catalog's previews, and two or more of the
/// song's Soulseek copies that match each other. With no catalog preview, any one Soulseek copy
/// and the artist's own uploads that played count too. The copy being checked is never its own
/// reference.
async fn references(svc: &Service, track: &Track, itself: Itself<'_>) -> Vec<Kept> {
    let mut refs = own_refs(svc, track).await;
    let catalog = catalog_refs(svc, track).await;
    let soulseek = soulseek_refs(svc, track, itself).await;
    let official = match itself {
        Itself::Upload(video) => prints_like(svc, &format!("youtube:{}:", stamp(track)))
            .await
            .into_iter()
            .filter(|k| !k.key.ends_with(&format!(":{video}")))
            .collect(),
        Itself::File(_) => prints_like(svc, &format!("youtube:{}:", stamp(track))).await,
    };
    refs.extend(chosen(catalog, soulseek, official));
    refs
}

/// Which of the catalog's previews, Soulseek's copies and the artist's own uploads count: the
/// previews; Soulseek copies that match another peer's copy; and, with no preview, any one
/// Soulseek copy and the artist's own uploads.
fn chosen(catalog: Vec<Kept>, soulseek: Vec<Kept>, official: Vec<Kept>) -> Vec<Kept> {
    let none_from_catalog = catalog.is_empty();
    let mut refs = catalog;
    refs.extend(agreeing(&soulseek));
    if none_from_catalog {
        for k in soulseek.into_iter().chain(official) {
            if !refs.iter().any(|r| r.key == k.key) {
                refs.push(k);
            }
        }
    }
    refs
}

/// The Soulseek copies among `copies` that match another peer's copy: strong evidence together.
fn agreeing(copies: &[Kept]) -> Vec<Kept> {
    let prints: Vec<Option<Vec<u32>>> = copies.iter().map(|k| sound::decode(&k.print)).collect();
    copies
        .iter()
        .enumerate()
        .filter(|(i, k)| {
            copies.iter().enumerate().any(|(j, other)| {
                j != *i
                    && other.id != k.id
                    && matches!((&prints[*i], &prints[j]), (Some(a), Some(b))
                        if sound::align(a, b).is_some_and(|s| Zone::of(s.score) == Zone::Same))
            })
        })
        .map(|(_, k)| k.clone())
        .collect()
}

/// Confirmed copies and the saved library file.
async fn own_refs(svc: &Service, track: &Track) -> Vec<Kept> {
    let mut refs = prints_like(svc, &format!("listener:{}:", stamp(track))).await;
    if let Some(k) = library_ref(svc, track).await {
        refs.push(k);
    }
    refs
}

/// The saved row under the track's id when it is this very recording (artist, title, album and
/// a real length, not another sharing the id), with its file's size when the library knows it.
async fn saved_recording(library: &Arc<dyn Library>, track: &Track) -> Option<SavedFile> {
    let recording = lull_core::catalog::recording_key(track);
    let saved = library.saved(std::slice::from_ref(&track.id)).await.ok()?;
    let row = saved.iter().find(|t| {
        t.id == track.id && t.duration.is_some_and(|d| d > 0) && lull_core::catalog::recording_key(t) == recording
    })?;
    Some(SavedFile {
        file: row.file.clone()?,
    })
}

/// The saved row's file as the library reports it: what a read of the file must still agree with.
#[derive(PartialEq)]
struct SavedFile {
    file: lull_core::model::FileFacts,
}

/// The most a library file may be for it to be staged and fingerprinted (a lossless album track
/// fits well within it).
const MAX_STAGED_BYTES: u64 = 256 * 1024 * 1024;

/// The song's saved library file, fingerprinted once (its first 4 minutes).
async fn library_ref(svc: &Service, track: &Track) -> Option<Kept> {
    let library = svc.checks.library.get()?.clone();
    let row = saved_recording(&library, track).await?;
    // The row must name its file's size: the bytes read are the row's file only when they are as
    // many as it says, whichever file the library's stream chose.
    let size = row.file.size_bytes?;
    // Staging is bounded: a file larger than any song worth checking is never copied whole.
    if size == 0 || size > MAX_STAGED_BYTES {
        return None;
    }
    // A kept print is of the saved file the library named when it was made: its item (the entity
    // tag and last modification the library sends for the Jellyfin item) and its size. A size or
    // one validator alone can carry a print across a replaced file, so a library that does not
    // send both has no reference: the file cannot be told from another.
    let first = item_of(
        &library
            .stream(&track.id, Some(axum::http::HeaderValue::from_static("bytes=0-0")))
            .await
            .ok()?,
    );
    let key = format!("library:{}:{size}:{}", stamp(track), first.identity()?);
    if let Some(items) = kept_print(svc, &key).await {
        return Some(kept("library", track.id.as_str(), &key, &items));
    }
    let resp = library.stream(&track.id, None).await.ok()?;
    let item = item_of(&resp);
    // The file read is the item named first.
    if item.identity() != first.identity() {
        return None;
    }
    let dir = svc.dir.join("check");
    tokio::fs::create_dir_all(&dir).await.ok()?;
    // One file per read: two checks of the same song never write or remove each other's bytes.
    static READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let read = READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Removed when its owner ends however it does: this check, or the decoder it is handed to.
    let scratch = Scratch(dir.join(format!("library-{}-{read}", plain(&stamp(track)))));
    let written = copy_body(resp.into_body(), &scratch.0, size).await?;
    // A read shorter than the row's size is not its file.
    if written != size {
        return None;
    }
    // The handle decoded is the one whose bytes were measured; the path is not opened again.
    let handle = std::fs::File::open(&scratch.0).ok()?;
    if handle.metadata().ok()?.len() != size {
        return None;
    }
    // The one read is of the row validated first when the row is the same after it and the
    // library still names the same item: a probe of the first byte compares the validators it
    // sends (entity tag, last modification), those it sends at all.
    let probe = library
        .stream(&track.id, Some(axum::http::HeaderValue::from_static("bytes=0-0")))
        .await
        .ok()?;
    let steady = item_of(&probe).identity() == first.identity()
        && saved_recording(&library, track).await.is_some_and(|now| now == row);
    if !steady {
        return None;
    }
    // The decoder owns the scratch file from here: a check dropped while it decodes leaves the file
    // to it, and it is removed when decoding ends.
    let extension = scratch.0.extension().and_then(|e| e.to_str()).map(str::to_owned);
    let print = tokio::task::spawn_blocking(move || {
        let _owned = scratch;
        sound::print_open(handle, extension.as_deref(), Some(FILE_SPAN_S))
    })
    .await
    .ok()?
    .map_err(|why| tracing::debug!(why, "fingerprinting the library's copy"))
    .ok()?;
    // The decoded audio is as long as the saved recording: the bytes are its own.
    if is_the_audio(track, print.seconds, Some(FILE_SPAN_S)) != Some(true) {
        return None;
    }
    keep_print(svc, &key, &print.items).await;
    Some(kept("library", track.id.as_str(), &key, &print.items))
}

/// What a library response says about the file it serves: its entity tag and last modification,
/// as the library sent them, either of which it may leave out.
#[derive(PartialEq)]
struct Item {
    etag: Option<String>,
    modified: Option<String>,
}

impl Item {
    /// What names the item: its entity tag and its modification time together. Either alone can
    /// stay the same across a same-size replacement (a tag derived from the item's id, a time two
    /// files share), so a library that sends only one names no item and gives no reference.
    fn identity(&self) -> Option<String> {
        Some(format!("{}|{}", self.etag.as_ref()?, self.modified.as_ref()?))
    }
}

fn item_of(resp: &axum::response::Response) -> Item {
    let text = |name| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    Item {
        etag: text(axum::http::header::ETAG),
        modified: text(axum::http::header::LAST_MODIFIED),
    }
}

/// A scratch file that goes with its owner, whether the check finishes, fails or is dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Writes a response body to `path`, no more than `at_most` bytes, and answers how many it wrote
/// (`None` when it failed or ran past the limit): streamed, so a long file is never held in memory.
async fn copy_body(body: axum::body::Body, path: &Path, at_most: u64) -> Option<u64> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let mut out = tokio::fs::File::create(path).await.ok()?;
    let mut stream = body.into_data_stream();
    let mut written = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        written += chunk.len() as u64;
        if written > at_most {
            return None;
        }
        out.write_all(&chunk).await.ok()?;
    }
    out.flush().await.ok()?;
    Some(written)
}

/// The song's finished Soulseek copies, each fingerprinted once (but the one being checked).
async fn soulseek_refs(svc: &Service, track: &Track, itself: Itself<'_>) -> Vec<Kept> {
    let Some(copies) = svc.checks.copies.get().cloned() else {
        return Vec::new();
    };
    let mut refs = Vec::new();
    for (source, path) in copies.finished(track).await {
        if matches!(itself, Itself::File(p) if p == path) {
            continue;
        }
        let key = format!("soulseek:{}\n{}", source.user, source.path);
        let items = match kept_print(svc, &key).await {
            Some(items) => items,
            None => {
                let p = path.clone();
                let Ok(Ok(print)) = tokio::task::spawn_blocking(move || sound::print_file(&p, Some(FILE_SPAN_S))).await
                else {
                    continue;
                };
                keep_print(svc, &key, &print.items).await;
                print.items
            }
        };
        refs.push(kept("soulseek", &source.user, &key, &items));
    }
    refs
}

fn kept(source: &str, id: &str, key: &str, items: &[u32]) -> Kept {
    Kept {
        source: source.to_owned(),
        id: id.to_owned(),
        print: sound::encode(items),
        key: key.to_owned(),
    }
}

/// What remembered sound evidence is filed under: the recording, not the song's id. Two
/// recordings (another edit, another length) can share an id, and one's verdict, previews and
/// prints say nothing of the other.
fn stamp(track: &Track) -> String {
    let hash = lull_core::catalog::recording_key(track)
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{}~{hash:016x}", track.id.as_str())
}

/// The key an official upload's print is kept under for the song.
fn official_key(track: &Track, video: &str) -> String {
    format!("youtube:{}:{video}", stamp(track))
}

/// The key a copy the listener confirmed is kept under for the song.
pub fn listener_key(track: &Track, copy: &str) -> String {
    format!("listener:{}:{copy}", stamp(track))
}

async fn kept_print(svc: &Service, key: &str) -> Option<Vec<u32>> {
    let key = key.to_owned();
    let text: Option<String> = svc
        .ctx
        .db
        .call(move |c| {
            Ok(
                c.query_row("SELECT print FROM youtube_prints WHERE key = ?1", params![key], |r| {
                    r.get(0)
                })
                .optional()?,
            )
        })
        .await
        .ok()
        .flatten();
    sound::decode(&text?)
}

/// Kept prints whose key starts with `prefix`, as references.
async fn prints_like(svc: &Service, prefix: &str) -> Vec<Kept> {
    let (like, source) = (
        format!("{prefix}%"),
        prefix.split(':').next().unwrap_or_default().to_owned(),
    );
    let rows: Vec<(String, String)> = svc
        .ctx
        .db
        .call(move |c| {
            let mut q = c.prepare("SELECT key, print FROM youtube_prints WHERE key LIKE ?1")?;
            let rows = q.query_map(params![like], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
        .await
        .unwrap_or_default();
    rows.into_iter()
        .map(|(key, print)| Kept {
            id: key.rsplit(':').next().unwrap_or_default().to_owned(),
            source: source.clone(),
            print,
            key,
        })
        .collect()
}

pub async fn keep_print(svc: &Service, key: &str, items: &[u32]) {
    let (key, print) = (key.to_owned(), sound::encode(items));
    let stored = svc
        .ctx
        .db
        .call(move |c| {
            c.execute(
                "INSERT INTO youtube_prints (key, print, checked_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET print = excluded.print, checked_at = excluded.checked_at",
                params![key, print, lull_core::now()],
            )?;
            Ok(())
        })
        .await;
    if let Err(e) = stored {
        tracing::warn!(error = %e, "keeping a fingerprint");
    }
}

/// The upload's AAC audio in `<data>/youtube/check`, for fingerprinting.
async fn copy_file(svc: &Service, video: &str) -> Result<PathBuf, Problem> {
    let (info, json) = search::info(svc, video, false).await?;
    let chosen = formats::choose(&info, Want::Save, Format::Aac)
        .ok_or_else(|| Problem::Other("the upload has no AAC copy to check".into()))?;
    let dir = svc.dir.join("check");
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| Problem::Other(format!("creating {}: {e}", dir.display())))?;
    let dest = dir.join(format!("{video}.{}", chosen.copy.ext));
    let _turn = svc
        .downloads
        .acquire()
        .await
        .map_err(|_| Problem::Other("youtube downloads closed".into()))?;
    svc.pipe(&json, &chosen.copy.format, &dest, chosen.size)
        .await
        .map_err(|(_, p)| p)?;
    Ok(dest)
}

/// The catalog's reference prints: kept, else its previews fetched and fingerprinted.
async fn catalog_refs(svc: &Service, track: &Track) -> Vec<Kept> {
    let id = stamp(track);
    let kept: Option<(String, i64)> = svc
        .ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT refs, checked_at FROM youtube_references WHERE track_id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
        })
        .await
        .ok()
        .flatten();
    if let Some((json, at)) = kept {
        let refs: Vec<Kept> = serde_json::from_str(&json).unwrap_or_default();
        let keep = if refs.is_empty() {
            NO_REFERENCE_FOR
        } else {
            REFERENCE_FOR
        };
        if lull_core::now() - at < keep {
            return refs;
        }
    }
    let Some(previews) = svc.checks.previews.get().cloned() else {
        return Vec::new();
    };
    let found = match previews.previews(track).await {
        Ok(found) => found,
        Err(e) => {
            tracing::debug!(error = %e, track = %track.id, "the catalog's previews");
            return Vec::new();
        }
    };
    let mut refs = Vec::new();
    for r in found {
        match print_preview(svc, &r).await {
            Ok(print) => refs.push(Kept {
                key: format!("{}:{}", r.source, r.id),
                source: r.source,
                id: r.id,
                print: sound::encode(&print.items),
            }),
            Err(why) => tracing::debug!(why, source = r.source, "a preview lull can't use"),
        }
    }
    svc.checks.count(|c| {
        if refs.is_empty() {
            c.without_reference += 1;
        } else {
            c.with_reference += 1;
        }
    });
    let (id, json) = (stamp(track), serde_json::to_string(&refs).unwrap_or_default());
    let stored = svc
        .ctx
        .db
        .call(move |c| {
            c.execute(
                "INSERT INTO youtube_references (track_id, refs, checked_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(track_id) DO UPDATE SET refs = excluded.refs, checked_at = excluded.checked_at",
                params![id, json, lull_core::now()],
            )?;
            Ok(())
        })
        .await;
    if let Err(e) = stored {
        tracing::warn!(error = %e, "keeping a track's references");
    }
    svc.report();
    refs
}

async fn print_preview(svc: &Service, r: &Reference) -> Result<Print, String> {
    let url = r.url.clone();
    let resp = svc
        .ctx
        .http
        .send("previews", |c| c.get(&url).timeout(PREVIEW_TIME))
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("the preview answered {}", resp.status()));
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    if bytes.len() > PREVIEW_MAX {
        return Err("the preview is too large".into());
    }
    let ext = if r.source == "deezer" { "mp3" } else { "m4a" };
    let dir = svc.dir.join("check");
    tokio::fs::create_dir_all(&dir).await.map_err(|e| e.to_string())?;
    let path = dir.join(format!("preview-{}-{}.{ext}", r.source, plain(&r.id)));
    tokio::fs::write(&path, &bytes).await.map_err(|e| e.to_string())?;
    let p = path.clone();
    let print = tokio::task::spawn_blocking(move || sound::print_file(&p, None))
        .await
        .map_err(|e| e.to_string())?;
    let _ = tokio::fs::remove_file(&path).await;
    print
}

fn plain(id: &str) -> String {
    id.chars().filter(char::is_ascii_alphanumeric).take(32).collect()
}

async fn remembered(svc: &Service, track: &Track, video: &str) -> Option<Verdict> {
    let (id, video) = (stamp(track), video.to_owned());
    let row: Option<(String, Option<f64>, i64)> = svc
        .ctx
        .db
        .call(move |c| {
            Ok(c.query_row(
                "SELECT verdict, score, checked_at FROM youtube_checks WHERE track_id = ?1 AND video_id = ?2",
                params![id, video],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
        })
        .await
        .ok()
        .flatten();
    let (name, score, at) = row?;
    let v = Verdict::from_row(&name, score);
    let keep = if v == Verdict::Unchecked {
        UNCHECKED_FOR
    } else {
        VERDICT_FOR
    };
    (lull_core::now() - at < keep).then_some(v)
}

/// The listener's answer for an upload no reference could check (ADR-0016). Yes: the song, and
/// its file the song's reference from now on. No: never offered for the song again.
pub async fn confirm(svc: &Service, track: &Track, video: &str, heard: Option<(&Path, FileStamp)>, yes: bool) {
    let listener = Some("listener".to_owned());
    if !yes {
        remember(svc, track, video, Verdict::Other(1.0), listener).await;
        if let Err(e) = search::forget_match(svc, track).await {
            tracing::warn!(error = %e, "dropping a YouTube match");
        }
        return;
    }
    remember(svc, track, video, Verdict::Same(0.0), listener).await;
    let Some((path, stamp)) = heard else { return };
    // The file is opened once and the print is of that handle's audio, streamed (a long mix is
    // never held in memory). The handle must be the file that was heard: its length and last
    // write are what the play found when it finished, so a file replaced at the path afterwards
    // (a re-download, even one of the same length) is not fingerprinted as that audio.
    let extension = path.extension().and_then(|e| e.to_str()).map(str::to_owned);
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) => return tracing::info!(video, error = %e, "can't open the confirmed copy"),
    };
    if file.metadata().map(|m| FileStamp::of(&m)).ok() != Some(stamp) {
        return tracing::info!(video, "the confirmed file is not the one that was heard");
    }
    let whole = match tokio::task::spawn_blocking(move || sound::print_open(file, extension.as_deref(), None)).await {
        Ok(Ok(print)) => print,
        Ok(Err(why)) => return tracing::info!(video, why, "can't fingerprint the confirmed copy"),
        Err(_) => return,
    };
    if is_the_audio(track, whole.seconds, None) == Some(false) {
        return tracing::info!(
            video,
            seconds = whole.seconds,
            "the confirmed file is not as long as the song"
        );
    }
    let span = whole.items.len().min((FILE_SPAN_S / sound::item_s()) as usize);
    keep_print(svc, &listener_key(track, video), &whole.items[..span]).await;
    contribute(svc, track, &whole).await;
}

/// With "Contribute to AcoustID" on and both keys set, a confirmed song AcoustID didn't know is
/// submitted: its whole fingerprint, length, and the catalog's artist, title and album.
async fn contribute(svc: &Service, track: &Track, print: &Print) {
    let config = &svc.ctx.config.youtube;
    let (Some(client), Some(user)) = (&config.acoustid_key, &config.acoustid_user_key) else {
        return;
    };
    if !svc.settings().contribute {
        return;
    }
    if acoustid_verdict(svc, client.expose(), track, print).await != Verdict::Unchecked {
        return;
    }
    svc.ctx.http.window(ACOUSTID_LIMIT).await;
    let form = submission(client.expose(), user.expose(), track, print);
    let body = match reqwest::Url::parse_with_params(ACOUSTID_SUBMIT, &form) {
        Ok(u) => u.query().unwrap_or_default().to_owned(),
        Err(_) => return,
    };
    let sent: Result<Value, _> = svc
        .ctx
        .http
        .json("acoustid", |c| {
            c.post(ACOUSTID_SUBMIT)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(body.clone())
        })
        .await;
    match sent {
        Ok(a) if a["status"] == "ok" => tracing::info!(track = %track.id, "submitted the song to AcoustID"),
        Ok(a) => tracing::info!(answer = %a, "AcoustID refused the submission"),
        Err(e) => tracing::info!(error = %e, "submitting to AcoustID"),
    }
}

/// AcoustID's submission form for one confirmed copy.
fn submission(client: &str, user: &str, track: &Track, print: &Print) -> Vec<(&'static str, String)> {
    let mut form = vec![
        ("client", client.to_owned()),
        ("user", user.to_owned()),
        ("format", "json".to_owned()),
        ("duration.0", (print.seconds.round() as u64).to_string()),
        ("fingerprint.0", sound::acoustid_form(&print.items)),
        ("track.0", track.title.clone()),
        ("artist.0", track.artist.clone()),
    ];
    if !track.album.is_empty() {
        form.push(("album.0", track.album.clone()));
    }
    form
}

/// Whether the upload was found not to be the song: such an upload is never offered for it.
pub async fn refused(svc: &Service, track: &Track, video: &str) -> bool {
    matches!(remembered(svc, track, video).await, Some(Verdict::Other(_)))
}

async fn remember(svc: &Service, track: &Track, video: &str, v: Verdict, reference: Option<String>) {
    let (id, video, name, score) = (stamp(track), video.to_owned(), v.name(), v.score());
    let stored = svc
        .ctx
        .db
        .call(move |c| {
            c.execute(
                "INSERT INTO youtube_checks (track_id, video_id, verdict, score, reference, checked_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(track_id, video_id) DO UPDATE SET verdict = excluded.verdict,
                   score = excluded.score, reference = excluded.reference, checked_at = excluded.checked_at",
                params![id, video, name, score, reference, lull_core::now()],
            )?;
            Ok(())
        })
        .await;
    if let Err(e) = stored {
        tracing::warn!(error = %e, "keeping a sound check");
    }
}

/// AcoustID, for a track no catalog has a preview of: the upload is the song when AcoustID is
/// sure it is a recording of that title by that artist, another recording when it is sure of
/// others only.
async fn acoustid_verdict(svc: &Service, key: &str, track: &Track, print: &Print) -> Verdict {
    if key.is_empty() {
        return Verdict::Unchecked;
    }
    svc.ctx.http.window(ACOUSTID_LIMIT).await;
    let form = [
        ("client", key.to_owned()),
        ("duration", (print.seconds.round() as u64).to_string()),
        ("fingerprint", sound::acoustid_form(&print.items)),
        ("meta", "recordings".to_owned()),
        ("format", "json".to_owned()),
    ];
    // The form encoded as a query would be; the fingerprint is too long for a GET.
    let body = match reqwest::Url::parse_with_params(ACOUSTID, &form) {
        Ok(u) => u.query().unwrap_or_default().to_owned(),
        Err(_) => return Verdict::Unchecked,
    };
    let answer: Result<Value, _> = svc
        .ctx
        .http
        .json("acoustid", |c| {
            c.post(ACOUSTID)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(body.clone())
        })
        .await;
    match answer {
        Ok(a) => acoustid_says(&a, track),
        Err(e) => {
            tracing::info!(error = %e, "AcoustID's lookup");
            Verdict::Unchecked
        }
    }
}

/// An AcoustID answer for the track (see `acoustid_verdict`). The score it gives is turned to
/// lull's scale: sure and named as the song is `Same`, sure of other names only is `Other`.
pub fn acoustid_says(answer: &Value, track: &Track) -> Verdict {
    let (title, artist) = (loose_title(&track.title), loose_artist(&track.artist));
    let sure: Vec<&Value> = answer["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["score"].as_f64().is_some_and(|s| s >= ACOUSTID_SURE))
        .collect();
    if sure.is_empty() {
        return Verdict::Unchecked;
    }
    let named = sure
        .iter()
        .flat_map(|r| r["recordings"].as_array().into_iter().flatten())
        .any(|rec| {
            rec["title"].as_str().is_some_and(|t| loose_title(t) == title)
                && rec["artists"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a["name"].as_str())
                    .any(|a| loose_artist(a) == artist)
        });
    if named { Verdict::Same(0.0) } else { Verdict::Other(1.0) }
}

#[cfg(test)]
pub(crate) mod tests {
    use lull_core::ids::{AlbumId, ArtistId, TrackId};
    use serde_json::json;

    use super::*;

    /// The trial's fingerprints (tests/fingerprint-trial, 2026-11-05): Apple's previews and
    /// YouTube uploads, fingerprinted. No audio is kept, only the prints.
    fn prints() -> HashMap<String, Vec<u32>> {
        let raw: HashMap<String, Value> =
            serde_json::from_str(include_str!("../fixtures/prints.json")).unwrap_or_default();
        raw.into_iter()
            .filter_map(|(k, v)| Some((k, sound::decode(v["items"].as_str()?)?)))
            .collect()
    }

    fn verdict_of(reference: &str, copy: &str) -> Verdict {
        let p = prints();
        let refs = [Kept {
            source: "apple".into(),
            id: "1".into(),
            key: "apple:1".into(),
            print: sound::encode(&p[reference]),
        }];
        against(
            &refs,
            &Print {
                items: p[copy].clone(),
                seconds: 0.0,
            },
        )
        .0
    }

    #[test]
    fn a_song_only_its_own_upload_sounds_like_is_found() {
        // Germany Germany's "LENA": its Topic upload is the recording; another artist's "Lena"
        // (Apple's preview of it) and Lena's Eurovision video are not.
        assert!(matches!(verdict_of("lena.apple", "lena.topic"), Verdict::Same(_)));
        assert!(matches!(
            verdict_of("lena.apple", "lena.namesake-apple"),
            Verdict::Other(_)
        ));
        assert!(matches!(
            verdict_of("lena.apple", "lena.namesake-satellite"),
            Verdict::Other(_)
        ));
    }

    #[test]
    fn a_re_recording_under_the_same_title_and_length_is_refused() {
        // Today's word rules take "Love Story (Taylor's Version)" for the 2008 "Love Story"
        // (same title, same length); its sound doesn't. The 2008 song's own fan upload is
        // another master of it, taken since its words agree.
        let tv = verdict_of("lovestory-2008.apple", "lovestory-taylors-version");
        assert!(matches!(tv, Verdict::Other(_)), "{tv:?}");
        assert_eq!(takes(tv, true), Some(false));
        let own = verdict_of("lovestory-2008.apple", "lovestory-2008.lyrics");
        assert!(matches!(own, Verdict::Same(_) | Verdict::Near(_)), "{own:?}");
        assert_eq!(takes(own, true), Some(true));
    }

    #[test]
    fn other_takes_are_refused_and_an_instrumental_is_left_to_the_words() {
        assert!(matches!(
            verdict_of("apocalypse.apple", "apocalypse.lyrics"),
            Verdict::Same(_)
        ));
        assert!(matches!(
            verdict_of("apocalypse.apple", "apocalypse.sped-up"),
            Verdict::Other(_)
        ));
        assert!(matches!(
            verdict_of("apocalypse.apple", "apocalypse.live"),
            Verdict::Other(_)
        ));
        // The sound can't hear a removed vocal: the instrumental sounds like the song, so its
        // title's "Instrumental" is what refuses it (`matching::judge`, `matching::plausible`).
        assert!(matches!(
            verdict_of("apocalypse.apple", "apocalypse.instrumental"),
            Verdict::Same(_)
        ));
    }

    #[test]
    fn the_words_decide_only_another_master_and_an_unchecked_copy() {
        assert_eq!(
            takes(Verdict::Same(0.05), false),
            Some(true),
            "the recording, however titled"
        );
        assert_eq!(takes(Verdict::Near(0.19), true), Some(true));
        assert_eq!(takes(Verdict::Near(0.19), false), Some(false));
        assert_eq!(
            takes(Verdict::Other(0.28), true),
            Some(false),
            "a re-recording, however titled"
        );
        assert_eq!(takes(Verdict::Unchecked, true), None);
    }

    /// The youtube service on an in-memory database and its own data folder (nothing reaches
    /// YouTube until asked).
    pub(crate) async fn service(
        name: &str,
    ) -> std::result::Result<(Arc<Service>, PathBuf), Box<dyn std::error::Error>> {
        let data = std::env::temp_dir().join(format!("lull-check-{name}-{}", std::process::id()));
        let mut vars: std::collections::BTreeMap<String, String> =
            [("LULL_SLSKD_URL", "http://slskd"), ("LULL_SLSKD_API_KEY", "k")]
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
        vars.insert("LULL_DATA_DIR".into(), data.to_string_lossy().into_owned());
        for k in ["LULL_YTDLP", "LULL_DENO"] {
            if let Ok(v) = std::env::var(k) {
                vars.insert(k.into(), v);
            }
        }
        let config = lull_core::config::Config::from_vars(vars)?;
        let db = lull_core::db::Db::memory()?;
        for m in [&lull_core::db::CORE, &crate::MIGRATIONS] {
            db.migrate(m)?;
        }
        let ctx = lull_core::Ctx::new(config, db, lull_core::http::Http::new()?, lull_core::events::Bus::new());
        Ok((crate::start(&ctx).await?, data))
    }

    fn song() -> Track {
        Track {
            id: TrackId("t-song".into()),
            title: "Song".into(),
            artist_id: ArtistId("a".into()),
            artist: "Artist".into(),
            album_id: AlbumId("al".into()),
            album: String::new(),
            year: None,
            no: None,
            disc: None,
            duration: Some(20),
            tags: vec![],
            saved: false,
            file: None,
        }
    }

    /// A 20 s WAV of a rising tone.
    fn tone(path: &Path) -> std::io::Result<()> {
        let rate = 11_025u32;
        let samples: Vec<i16> = (0..rate * 20)
            .map(|i| {
                let t = f64::from(i) / f64::from(rate);
                ((t * (300.0 + 40.0 * t) * std::f64::consts::TAU).sin() * 12_000.0) as i16
            })
            .collect();
        let data_len = (samples.len() * 2) as u32;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        for v in [
            16u32.to_le_bytes().to_vec(),
            1u16.to_le_bytes().to_vec(),
            1u16.to_le_bytes().to_vec(),
        ] {
            wav.extend_from_slice(&v);
        }
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for v in samples {
            wav.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(path, wav)
    }

    fn stamped(path: &Path) -> std::io::Result<FileStamp> {
        Ok(FileStamp::of(&std::fs::metadata(path)?))
    }

    #[tokio::test]
    async fn the_listeners_yes_makes_the_copy_the_songs_reference_and_a_no_refuses_it()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (svc, data) = service("confirm").await?;
        let track = song();
        let file = data.join("upload.wav");
        tone(&file)?;
        assert!(own_refs(&svc, &track).await.is_empty(), "no reference before");
        confirm(&svc, &track, "fanupload01", Some((&file, stamped(&file)?)), true).await;
        let refs = own_refs(&svc, &track).await;
        assert_eq!(refs.iter().map(|k| k.source.as_str()).collect::<Vec<_>>(), ["listener"]);
        assert!(matches!(
            remembered(&svc, &track, "fanupload01").await,
            Some(Verdict::Same(_))
        ));
        // The confirmed copy now checks the song's other copies: itself, it matches.
        let print = sound::print_file(&file, None)?;
        assert!(matches!(against(&refs, &print).0, Verdict::Same(_)));
        confirm(&svc, &track, "fanupload02", None, false).await;
        assert!(refused(&svc, &track, "fanupload02").await);
        let _ = std::fs::remove_dir_all(&data);
        Ok(())
    }

    /// Apple's preview of the track, as discovery's `Previews` gives it, found by the trial.
    struct OnePreview(&'static str);

    #[async_trait::async_trait]
    impl Previews for OnePreview {
        async fn previews(&self, _: &Track) -> lull_core::Result<Vec<Reference>> {
            let body: Value = reqwest::get(format!(
                "https://itunes.apple.com/search?term={}&entity=song&limit=5&country=US",
                self.0
            ))
            .await
            .map_err(|e| lull_core::Error::internal(e.to_string()))?
            .json()
            .await
            .map_err(|e| lull_core::Error::internal(e.to_string()))?;
            Ok(body["results"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|r| r["artistName"] == "Germany Germany" && r["trackName"] == "Lena")
                .filter_map(|r| {
                    Some(Reference {
                        source: "apple".into(),
                        id: r["trackId"].to_string(),
                        url: r["previewUrl"].as_str()?.to_owned(),
                    })
                })
                .collect())
        }
    }

    /// The whole path, live: Apple's preview, the upload's AAC copy through yt-dlp, the verdict.
    /// Needs the network and yt-dlp (`LULL_YTDLP`, `LULL_DENO`); run by hand.
    #[tokio::test]
    #[ignore = "network: Apple's preview and two YouTube downloads"]
    async fn the_live_check_takes_the_topic_upload_and_refuses_a_namesake()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (svc, data) = service("live").await?;
        svc.use_previews(Arc::new(OnePreview("Germany+Germany+LENA")));
        let track = Track {
            id: TrackId("t-lena".into()),
            title: "LENA".into(),
            artist_id: ArtistId("a".into()),
            artist: "Germany Germany".into(),
            album_id: AlbumId("al".into()),
            album: "Electrolove".into(),
            year: None,
            no: None,
            disc: None,
            duration: Some(161),
            tags: vec![],
            saved: false,
            file: None,
        };
        let topic = verdict(&svc, &track, "xvVAWpRr4U4").await.map_err(|p| p.plain())?;
        assert!(matches!(topic, Verdict::Same(_)), "{topic:?}");
        let eurovision = verdict(&svc, &track, "8QSgNM9yNjo").await.map_err(|p| p.plain())?;
        assert!(matches!(eurovision, Verdict::Other(_)), "{eurovision:?}");
        assert!(refused(&svc, &track, "8QSgNM9yNjo").await, "remembered");
        let _ = std::fs::remove_dir_all(&data);
        Ok(())
    }

    fn ref_of(source: &str, id: &str, print: &str) -> Kept {
        kept(source, id, &format!("{source}:{id}"), &prints()[print])
    }

    #[test]
    fn two_peers_copies_that_match_are_a_reference_one_alone_only_without_a_preview() {
        // The trial's uploads stand in for peers' files: two of one recording agree, a sped-up
        // edit doesn't.
        let a = ref_of("soulseek", "peer-a", "apocalypse.lyrics");
        let b = ref_of("soulseek", "peer-b", "apocalypse.instrumental");
        let c = ref_of("soulseek", "peer-c", "apocalypse.sped-up");
        let agree: Vec<String> = agreeing(&[a.clone(), b.clone(), c.clone()])
            .into_iter()
            .map(|k| k.id)
            .collect();
        assert_eq!(agree, ["peer-a", "peer-b"]);
        let preview = ref_of("apple", "1", "apocalypse.apple");
        let official = ref_of("youtube", "topicupload", "apocalypse.lyrics");
        let ids = |v: Vec<Kept>| v.into_iter().map(|k| k.id).collect::<Vec<_>>();
        // With a preview: the preview and the agreeing pair, never a copy alone.
        assert_eq!(
            ids(chosen(vec![preview.clone()], vec![c.clone()], vec![official.clone()])),
            ["1"]
        );
        assert_eq!(
            ids(chosen(vec![preview], vec![a.clone(), b.clone()], vec![])),
            ["1", "peer-a", "peer-b"]
        );
        // With none: any one copy, and the artist's own upload.
        assert_eq!(ids(chosen(vec![], vec![c], vec![official])), ["peer-c", "topicupload"]);
    }

    #[tokio::test]
    async fn without_acoustid_keys_or_the_switch_nothing_is_sent() -> std::result::Result<(), Box<dyn std::error::Error>>
    {
        let (svc, data) = service("nokeys").await?;
        let print = Print {
            items: prints()["lena.topic"].clone(),
            seconds: 161.0,
        };
        // No application key: the lookup is skipped at once, and so is any submission.
        let quick = Duration::from_millis(200);
        assert_eq!(
            tokio::time::timeout(quick, acoustid_verdict(&svc, "", &song(), &print)).await?,
            Verdict::Unchecked
        );
        tokio::time::timeout(quick, contribute(&svc, &song(), &print)).await?;
        let _ = std::fs::remove_dir_all(&data);
        Ok(())
    }

    #[test]
    fn a_submission_names_the_catalogs_song_and_its_whole_fingerprint() {
        let print = Print {
            items: prints()["lena.topic"].clone(),
            seconds: 161.4,
        };
        let mut track = song();
        track.album = "Electrolove".into();
        let form: HashMap<&str, String> = submission("app", "me", &track, &print).into_iter().collect();
        assert_eq!(form["client"], "app");
        assert_eq!(form["user"], "me");
        assert_eq!(form["duration.0"], "161");
        assert_eq!(
            (form["track.0"].as_str(), form["artist.0"].as_str()),
            ("Song", "Artist")
        );
        assert_eq!(form["album.0"], "Electrolove");
        assert!(!form["fingerprint.0"].is_empty());
    }

    #[test]
    fn acoustid_names_the_song_or_other_recordings() {
        let track = Track {
            id: TrackId("t".into()),
            title: "Mount Airy, Georgia".into(),
            artist_id: ArtistId("a".into()),
            artist: "Clairo".into(),
            album_id: AlbumId("al".into()),
            album: String::new(),
            year: None,
            no: None,
            disc: None,
            duration: Some(251),
            tags: vec![],
            saved: false,
            file: None,
        };
        let answer = |score: f64, title: &str, artist: &str| {
            json!({ "status": "ok", "results": [{ "id": "x", "score": score,
                "recordings": [{ "id": "r", "title": title, "artists": [{ "name": artist }] }] }] })
        };
        assert!(matches!(
            acoustid_says(&answer(0.93, "mount airy, georgia", "Clairo"), &track),
            Verdict::Same(_)
        ));
        assert!(matches!(
            acoustid_says(&answer(0.93, "Georgia", "Someone Else"), &track),
            Verdict::Other(_)
        ));
        assert_eq!(
            acoustid_says(&answer(0.4, "Georgia", "Someone Else"), &track),
            Verdict::Unchecked
        );
        assert_eq!(
            acoustid_says(&json!({ "status": "ok", "results": [] }), &track),
            Verdict::Unchecked
        );
    }
    /// A match accepted for one version of a song is not the answer for another version that
    /// shares its id: the same artist, album and title with another length is another recording.
    #[tokio::test]
    async fn a_remembered_match_is_not_reused_for_another_length_of_the_same_id()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::search::{Matched, remember, remembered};
        use lull_core::youtube::Match;
        let (svc, data) = service("remembered-length").await?;
        let studio = Track {
            duration: Some(252),
            ..song()
        };
        let edit = Track {
            duration: Some(238),
            ..song()
        };
        let matched = Matched {
            video: "ZjYjrTh-5nI".into(),
            official: true,
            section: None,
        };
        remember(&svc, &studio, Match::Close, Some(&matched)).await?;
        let same = remembered(&svc, &studio, Match::Close).await?;
        assert_eq!(same.flatten().map(|m| m.video), Some("ZjYjrTh-5nI".to_owned()));
        assert!(remembered(&svc, &edit, Match::Close).await?.is_none());
        let unknown = Track {
            duration: None,
            ..song()
        };
        assert!(remembered(&svc, &unknown, Match::Close).await?.is_none());
        let _ = std::fs::remove_dir_all(data);
        Ok(())
    }
    /// Sound evidence is for the recording it was measured against: an upload found not to be
    /// the studio take says nothing of another length of the song that shares its id.
    #[tokio::test]
    async fn a_sound_verdict_and_print_are_for_one_recording_not_every_one_of_the_id()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (svc, data) = service("verdict-length").await?;
        let studio = Track {
            duration: Some(252),
            ..song()
        };
        let edit = Track {
            duration: Some(238),
            ..song()
        };
        remember(&svc, &studio, "vid", Verdict::Other(0.1), None).await;
        assert!(refused(&svc, &studio, "vid").await);
        assert!(!refused(&svc, &edit, "vid").await, "another length is not judged by it");
        keep_print(&svc, &official_key(&studio, "vid"), &[1, 2, 3]).await;
        assert_eq!(
            prints_like(&svc, &format!("youtube:{}:", stamp(&studio))).await.len(),
            1
        );
        assert!(
            prints_like(&svc, &format!("youtube:{}:", stamp(&edit)))
                .await
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(data);
        Ok(())
    }

    /// A confirmation or a saved-library fingerprint stands for the recording only when the audio
    /// opened is as long as the recording (whole, or the span read): a short clip, a longer edit
    /// or a different file's bytes under the same name are not that recording's audio.
    #[test]
    fn audio_that_is_not_as_long_as_the_recording_is_not_its_audio() {
        let mut song = song();
        song.duration = Some(200);
        assert_eq!(
            is_the_audio(&song, 203.0, None),
            Some(true),
            "an intro's worth of difference"
        );
        assert_eq!(is_the_audio(&song, 30.0, None), Some(false), "a thirty-second clip");
        assert_eq!(is_the_audio(&song, 400.0, None), Some(false), "a longer edit");
        song.duration = Some(600);
        assert_eq!(
            is_the_audio(&song, FILE_SPAN_S, Some(FILE_SPAN_S)),
            Some(true),
            "the span read of a long mix"
        );
        assert_eq!(
            is_the_audio(&song, 60.0, Some(FILE_SPAN_S)),
            Some(false),
            "a short read of a long mix"
        );
        song.duration = None;
        assert_eq!(is_the_audio(&song, 60.0, None), None, "no length, nothing to compare");
    }

    /// A stand-in library: each saved row it reports and the bytes it serves for that id.
    struct Shelf(Vec<(Track, Vec<u8>)>);

    #[async_trait::async_trait]
    impl Library for Shelf {
        async fn search(&self, _: &str, _: usize) -> lull_core::Result<Vec<Track>> {
            Ok(Vec::new())
        }
        async fn saved(&self, ids: &[TrackId]) -> lull_core::Result<Vec<Track>> {
            Ok(self
                .0
                .iter()
                .filter(|(row, _)| ids.contains(&row.id))
                .map(|(row, _)| row.clone())
                .collect())
        }
        async fn stream(
            &self,
            id: &TrackId,
            _: Option<axum::http::HeaderValue>,
        ) -> lull_core::Result<axum::response::Response> {
            let (_, bytes) = self
                .0
                .iter()
                .find(|(row, _)| row.id == *id)
                .ok_or_else(|| lull_core::Error::NotFound("not saved".into()))?;
            Ok(served(bytes.clone(), Some("\"v1\"")))
        }
    }

    /// The modification time the test library sends with every file.
    const MODIFIED: &str = "Tue, 01 Dec 2026 10:00:00 GMT";

    /// A library's answer for a file: its bytes and, as a real library sends them, the file's
    /// entity tag and modification time.
    fn served(bytes: Vec<u8>, etag: Option<&str>) -> axum::response::Response {
        served_at(bytes, etag, Some(MODIFIED))
    }

    fn served_at(bytes: Vec<u8>, etag: Option<&str>, modified: Option<&str>) -> axum::response::Response {
        let mut response = axum::response::IntoResponse::into_response(bytes);
        if let Some(tag) = etag.and_then(|t| axum::http::HeaderValue::from_str(t).ok()) {
            response.headers_mut().insert(axum::http::header::ETAG, tag);
        }
        if let Some(at) = modified.and_then(|t| axum::http::HeaderValue::from_str(t).ok()) {
            response.headers_mut().insert(axum::http::header::LAST_MODIFIED, at);
        }
        response
    }

    fn saved_as(track: &Track, bytes: &[u8], size: Option<u64>) -> (Track, Vec<u8>) {
        let mut row = track.clone();
        row.saved = true;
        row.file = Some(lull_core::model::FileFacts {
            format: "WAV".into(),
            codec: "pcm".into(),
            lossless: true,
            khz: None,
            bits: None,
            kbps: None,
            size_bytes: size,
        });
        (row, bytes.to_vec())
    }

    /// The saved library's reference is the print of the bytes its row names: the file opened, as
    /// long as the recording and of the size the row reports. Bytes of another length, or of a
    /// size the row doesn't report, are never kept as the song's reference.
    #[tokio::test]
    async fn the_librarys_reference_is_fingerprinted_from_the_saved_file_it_opened()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (svc, data) = service("library").await?;
        let file = data.join("saved.wav");
        std::fs::create_dir_all(&data)?;
        tone(&file)?;
        let bytes = std::fs::read(&file)?;
        let song = song();

        let (other, long, unsized_row) = (
            Track {
                id: TrackId("t-other".into()),
                ..song.clone()
            },
            Track {
                id: TrackId("t-long".into()),
                duration: Some(200),
                ..song.clone()
            },
            Track {
                id: TrackId("t-unsized".into()),
                ..song.clone()
            },
        );
        svc.use_library(Arc::new(Shelf(vec![
            saved_as(&unsized_row, &bytes, None),
            saved_as(&song, &bytes, Some(bytes.len() as u64)),
            saved_as(&other, &bytes, Some(bytes.len() as u64 + 1)),
            saved_as(&long, &bytes, Some(bytes.len() as u64)),
        ])));
        let kept = library_ref(&svc, &song)
            .await
            .ok_or("the saved file is the reference")?;
        assert_eq!(kept.source, "library");
        let heard = sound::print_file(&file, Some(FILE_SPAN_S))?;
        assert!(
            matches!(against(std::slice::from_ref(&kept), &heard).0, Verdict::Same(_)),
            "the kept print is the opened file's own"
        );
        assert!(
            library_ref(&svc, &other).await.is_none(),
            "bytes of another size than the row's are not that saved file"
        );
        assert!(
            library_ref(&svc, &long).await.is_none(),
            "a 20 s file is not the audio of a 200 s recording"
        );
        assert!(
            library_ref(&svc, &unsized_row).await.is_none(),
            "a row that names no size does not say which file the stream chose"
        );
        let _ = std::fs::remove_dir_all(&data);
        Ok(())
    }

    /// A kept library print belongs to the saved file the row named when it was made: the key
    /// carries the row's size, so a row that names another file finds no kept print.
    #[tokio::test]
    async fn a_kept_library_print_is_keyed_to_the_saved_file_the_row_named()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (svc, data) = service("kept-key").await?;
        std::fs::create_dir_all(&data)?;
        let file = data.join("saved.wav");
        tone(&file)?;
        let bytes = std::fs::read(&file)?;
        let song = song();
        let size = bytes.len() as u64;
        svc.use_library(Arc::new(Shelf(vec![saved_as(&song, &bytes, Some(size))])));
        assert!(library_ref(&svc, &song).await.is_some());
        assert!(
            kept_print(&svc, &format!("library:{}:{size}:\"v1\"|{MODIFIED}", stamp(&song)))
                .await
                .is_some()
        );
        assert!(
            kept_print(
                &svc,
                &format!("library:{}:{}:\"v1\"|{MODIFIED}", stamp(&song), size + 1)
            )
            .await
            .is_none(),
            "another size of the saved file has no kept print"
        );
        let _ = std::fs::remove_dir_all(&data);
        Ok(())
    }

    /// A saved file is named by what the library says it is (its entity tag and modification time),
    /// not by its size: a replacement of the same size is another file with its own print, and a
    /// library that names no item gives no reference at all.
    #[tokio::test]
    async fn a_library_print_is_tied_to_the_item_not_its_size() -> std::result::Result<(), Box<dyn std::error::Error>> {
        struct Tagged(Shelf, std::sync::Mutex<(Option<&'static str>, Option<&'static str>)>);
        #[async_trait::async_trait]
        impl Library for Tagged {
            async fn search(&self, q: &str, n: usize) -> lull_core::Result<Vec<Track>> {
                self.0.search(q, n).await
            }
            async fn saved(&self, ids: &[TrackId]) -> lull_core::Result<Vec<Track>> {
                self.0.saved(ids).await
            }
            async fn stream(
                &self,
                id: &TrackId,
                _: Option<axum::http::HeaderValue>,
            ) -> lull_core::Result<axum::response::Response> {
                let bytes = self.0.0.iter().find(|(row, _)| row.id == *id).map(|(_, b)| b.clone());
                let (tag, modified) = *self.1.lock().map_err(|_| lull_core::Error::internal("poisoned"))?;
                Ok(served_at(
                    bytes.ok_or_else(|| lull_core::Error::NotFound("not saved".into()))?,
                    tag,
                    modified,
                ))
            }
        }
        let (svc, data) = service("item-identity").await?;
        std::fs::create_dir_all(&data)?;
        let file = data.join("saved.wav");
        tone(&file)?;
        let bytes = std::fs::read(&file)?;
        let song = song();
        let library = Arc::new(Tagged(
            Shelf(vec![saved_as(&song, &bytes, Some(bytes.len() as u64))]),
            std::sync::Mutex::new((None, None)),
        ));
        svc.use_library(library.clone());
        assert!(
            library_ref(&svc, &song).await.is_none(),
            "a library that names no item says nothing about which file this is"
        );
        // One validator alone, whichever, names no item: a same-size replacement can keep it.
        for only in [(Some("\"v1\""), None), (None, Some(MODIFIED))] {
            *library.1.lock().map_err(|_| "poisoned")? = only;
            assert!(
                library_ref(&svc, &song).await.is_none(),
                "a library that sends only one of the entity tag and modification time names no item"
            );
        }
        *library.1.lock().map_err(|_| "poisoned")? = (Some("\"v1\""), Some(MODIFIED));
        let first = library_ref(&svc, &song)
            .await
            .ok_or("the named item is the reference")?;
        *library.1.lock().map_err(|_| "poisoned")? = (Some("\"v2\""), Some(MODIFIED));
        let second = library_ref(&svc, &song)
            .await
            .ok_or("the replacement is its own reference")?;
        assert_ne!(
            first.key, second.key,
            "a same-size replacement does not inherit the print"
        );
        *library.1.lock().map_err(|_| "poisoned")? = (Some("\"v1\""), Some("Wed, 02 Dec 2026 10:00:00 GMT"));
        let third = library_ref(&svc, &song)
            .await
            .ok_or("a rewritten file under the same tag is its own reference")?;
        assert_ne!(
            first.key, third.key,
            "a same-size, same-tag file written later does not inherit the print"
        );
        let _ = std::fs::remove_dir_all(&data);
        Ok(())
    }

    /// Neither validator alone names an item: a tag can outlive a same-size replacement and a
    /// modification time can be shared by two files, so only both together do.
    #[test]
    fn only_a_tag_and_a_modification_time_together_name_a_library_item() {
        let at = Some("Tue, 01 Dec 2026 10:00:00 GMT".to_owned());
        let tag = Some("\"v1\"".to_owned());
        let item = |etag: &Option<String>, modified: &Option<String>| Item {
            etag: etag.clone(),
            modified: modified.clone(),
        };
        assert_eq!(item(&None, &at).identity(), None);
        assert_eq!(item(&tag, &None).identity(), None);
        assert!(item(&tag, &at).identity().is_some());
    }

    /// Staging is bounded and a short first read ends the check at once: a row naming more bytes
    /// than any song worth checking is never read, and a read shorter than the row's size is not
    /// followed by a second read. Neither leaves a scratch file.
    #[tokio::test]
    async fn a_library_file_too_big_or_short_of_its_row_is_refused_before_a_second_read()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        struct Counting(Shelf, std::sync::atomic::AtomicUsize);
        #[async_trait::async_trait]
        impl Library for Counting {
            async fn search(&self, q: &str, n: usize) -> lull_core::Result<Vec<Track>> {
                self.0.search(q, n).await
            }
            async fn saved(&self, ids: &[TrackId]) -> lull_core::Result<Vec<Track>> {
                self.0.saved(ids).await
            }
            async fn stream(
                &self,
                id: &TrackId,
                range: Option<axum::http::HeaderValue>,
            ) -> lull_core::Result<axum::response::Response> {
                self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.0.stream(id, range).await
            }
        }
        let (svc, data) = service("bounded").await?;
        std::fs::create_dir_all(&data)?;
        let file = data.join("saved.wav");
        tone(&file)?;
        let bytes = std::fs::read(&file)?;
        let (big, short) = (
            Track {
                id: TrackId("t-big".into()),
                ..song()
            },
            Track {
                id: TrackId("t-short".into()),
                ..song()
            },
        );
        let library = Arc::new(Counting(
            Shelf(vec![
                saved_as(&big, &bytes, Some(MAX_STAGED_BYTES + 1)),
                saved_as(&short, &bytes, Some(bytes.len() as u64 + 1)),
            ]),
            std::sync::atomic::AtomicUsize::new(0),
        ));
        svc.use_library(library.clone());
        assert!(
            library_ref(&svc, &big).await.is_none(),
            "a file past the bound is not staged"
        );
        assert_eq!(
            library.1.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "and is never read"
        );
        assert!(
            library_ref(&svc, &short).await.is_none(),
            "a short first read is not the row's file"
        );
        assert_eq!(
            library.1.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "the item probe and the short read are all of it: no further read follows"
        );
        assert!(scratch_files(&svc).is_empty(), "left behind: {:?}", scratch_files(&svc));
        let _ = std::fs::remove_dir_all(&data);
        Ok(())
    }

    /// A library that stops reporting the row after the bytes were read (the saved file removed
    /// in between) leaves no scratch file behind, and no reference.
    #[tokio::test]
    async fn a_library_read_leaves_no_scratch_file_when_the_row_vanishes_after_it()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        struct Vanishing(Shelf, std::sync::atomic::AtomicUsize);
        #[async_trait::async_trait]
        impl Library for Vanishing {
            async fn search(&self, q: &str, n: usize) -> lull_core::Result<Vec<Track>> {
                self.0.search(q, n).await
            }
            async fn saved(&self, ids: &[TrackId]) -> lull_core::Result<Vec<Track>> {
                if self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                    self.0.saved(ids).await
                } else {
                    Ok(Vec::new())
                }
            }
            async fn stream(
                &self,
                id: &TrackId,
                range: Option<axum::http::HeaderValue>,
            ) -> lull_core::Result<axum::response::Response> {
                self.0.stream(id, range).await
            }
        }
        let (svc, data) = service("scratch").await?;
        std::fs::create_dir_all(&data)?;
        let file = data.join("saved.wav");
        tone(&file)?;
        let bytes = std::fs::read(&file)?;
        let song = song();
        svc.use_library(Arc::new(Vanishing(
            Shelf(vec![saved_as(&song, &bytes, Some(bytes.len() as u64))]),
            std::sync::atomic::AtomicUsize::new(0),
        )));
        assert!(
            library_ref(&svc, &song).await.is_none(),
            "the row is gone after the read"
        );
        let left: Vec<_> = std::fs::read_dir(svc.dir.join("check"))?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .filter(|n| n.to_string_lossy().starts_with("library-"))
            .collect();
        assert!(left.is_empty(), "scratch files left behind: {left:?}");
        let _ = std::fs::remove_dir_all(&data);
        Ok(())
    }

    /// A library whose stream goes wrong on purpose: its first read sends a little and then never
    /// ends (`Stall`), its second carries another tag (`Retagged`), or it sends no tag (`Untagged`).
    enum Odd {
        Stall,
        /// The same bytes, but a second read carries another entity tag: the file was rewritten.
        Retagged(()),
        /// A library that sends no validator at all.
        Untagged,
    }

    struct Misbehaving(Shelf, Odd, std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl Library for Misbehaving {
        async fn search(&self, q: &str, n: usize) -> lull_core::Result<Vec<Track>> {
            self.0.search(q, n).await
        }
        async fn saved(&self, ids: &[TrackId]) -> lull_core::Result<Vec<Track>> {
            self.0.saved(ids).await
        }
        async fn stream(
            &self,
            id: &TrackId,
            range: Option<axum::http::HeaderValue>,
        ) -> lull_core::Result<axum::response::Response> {
            use futures_util::StreamExt;
            let call = self.2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match &self.1 {
                Odd::Retagged(_) if call > 1 => {
                    let (_, bytes) = self
                        .0
                        .0
                        .first()
                        .ok_or_else(|| lull_core::Error::NotFound("none".into()))?;
                    Ok(served(bytes.clone(), Some("\"v2\"")))
                }
                Odd::Untagged => {
                    let (_, bytes) = self
                        .0
                        .0
                        .first()
                        .ok_or_else(|| lull_core::Error::NotFound("none".into()))?;
                    Ok(served(bytes.clone(), None))
                }
                Odd::Stall if call == 1 => {
                    let first = futures_util::stream::once(async { Ok::<_, std::io::Error>(vec![0u8; 4096]) });
                    let body = axum::body::Body::from_stream(first.chain(futures_util::stream::pending()));
                    let mut response = axum::response::IntoResponse::into_response(body);
                    response
                        .headers_mut()
                        .insert(axum::http::header::ETAG, axum::http::HeaderValue::from_static("\"v1\""));
                    response.headers_mut().insert(
                        axum::http::header::LAST_MODIFIED,
                        axum::http::HeaderValue::from_static(MODIFIED),
                    );
                    Ok(response)
                }
                _ => self.0.stream(id, range).await,
            }
        }
    }

    /// A library whose row names another file once the second read has been opened: both reads
    /// must be of the row validated, so neither is a reference.
    struct Replaced(Shelf, std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl Library for Replaced {
        async fn search(&self, q: &str, n: usize) -> lull_core::Result<Vec<Track>> {
            self.0.search(q, n).await
        }
        async fn saved(&self, ids: &[TrackId]) -> lull_core::Result<Vec<Track>> {
            let mut rows = self.0.saved(ids).await?;
            if self.1.load(std::sync::atomic::Ordering::Relaxed) >= 3 {
                for file in rows.iter_mut().filter_map(|row| row.file.as_mut()) {
                    file.size_bytes = file.size_bytes.map(|n| n + 1);
                }
            }
            Ok(rows)
        }
        async fn stream(
            &self,
            id: &TrackId,
            range: Option<axum::http::HeaderValue>,
        ) -> lull_core::Result<axum::response::Response> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.stream(id, range).await
        }
    }

    /// LUL2-49 round 14: the two reads and the row check name one item. A row that stops being the
    /// validated one while the second read is made (the library's item replaced) is no reference,
    /// and leaves no scratch copy.
    #[tokio::test]
    async fn both_library_reads_must_be_of_the_row_validated_before_them()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (svc, data) = service("replaced").await?;
        std::fs::create_dir_all(&data)?;
        let file = data.join("saved.wav");
        tone(&file)?;
        let bytes = std::fs::read(&file)?;
        let song = song();
        svc.use_library(Arc::new(Replaced(
            Shelf(vec![saved_as(&song, &bytes, Some(bytes.len() as u64))]),
            std::sync::atomic::AtomicUsize::new(0),
        )));
        assert!(
            library_ref(&svc, &song).await.is_none(),
            "the row changed while the second read was made"
        );
        assert!(scratch_files(&svc).is_empty(), "left behind: {:?}", scratch_files(&svc));
        let _ = std::fs::remove_dir_all(&data);
        Ok(())
    }

    fn scratch_files(svc: &Service) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(svc.dir.join("check"))
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .filter(|n| n.to_string_lossy().starts_with("library-"))
            .collect()
    }

    /// The read and the probe after it must not disagree on the item: a file rewritten between them
    /// (a new entity tag) is no reference, and neither is a library that sends no validator: the
    /// file cannot be told from a replacement of its size.
    #[tokio::test]
    async fn the_library_read_and_its_probe_must_not_disagree_on_the_item()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        // A service binds its library once, so each case gets its own.
        for (name, odd) in [
            ("retagged", Some(Odd::Retagged(()))),
            ("untagged", Some(Odd::Untagged)),
            ("steady", None),
        ] {
            let (svc, data) = service(&format!("one-item-{name}")).await?;
            std::fs::create_dir_all(&data)?;
            let file = data.join("saved.wav");
            tone(&file)?;
            let bytes = std::fs::read(&file)?;
            let song = song();
            let shelf = Shelf(vec![saved_as(&song, &bytes, Some(bytes.len() as u64))]);
            match odd {
                Some(odd) => svc.use_library(Arc::new(Misbehaving(
                    shelf,
                    odd,
                    std::sync::atomic::AtomicUsize::new(0),
                ))),
                None => svc.use_library(Arc::new(shelf)),
            }
            let reference = library_ref(&svc, &song).await;
            assert_eq!(
                reference.is_some(),
                name == "steady",
                "{name}: a library that changes its tag between the reads, or names no item, gives no reference"
            );
            assert!(scratch_files(&svc).is_empty(), "left behind: {:?}", scratch_files(&svc));
            let _ = std::fs::remove_dir_all(&data);
        }
        Ok(())
    }

    /// A check dropped mid-read leaves no scratch copy of the library's file.
    #[tokio::test]
    async fn a_check_dropped_mid_read_leaves_no_scratch_copy_of_the_library_file()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (_, data) = service("odd").await?;
        std::fs::create_dir_all(&data)?;
        let file = data.join("saved.wav");
        tone(&file)?;
        let bytes = std::fs::read(&file)?;
        let song = song();
        let shelf = || Shelf(vec![saved_as(&song, &bytes, Some(bytes.len() as u64))]);

        // A service binds its library once: the stalled read needs its own.
        let (svc, stall_data) = service("odd-stall").await?;
        svc.use_library(Arc::new(Misbehaving(
            shelf(),
            Odd::Stall,
            std::sync::atomic::AtomicUsize::new(0),
        )));
        let dropped = tokio::time::timeout(Duration::from_millis(500), library_ref(&svc, &song)).await;
        assert!(dropped.is_err(), "the stalled read never finished");
        assert!(
            scratch_files(&svc).is_empty(),
            "a dropped check left {:?}",
            scratch_files(&svc)
        );
        let _ = std::fs::remove_dir_all(&stall_data);
        let _ = std::fs::remove_dir_all(&data);
        Ok(())
    }

    /// The listener's yes is kept as their word; the print behind it comes from the file they
    /// heard, and only when that file is as long as the recording.
    #[tokio::test]
    async fn a_confirmed_files_print_is_kept_only_when_the_heard_audio_is_the_recording()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (svc, data) = service("heard").await?;
        std::fs::create_dir_all(&data)?;
        let file = data.join("heard.wav");
        tone(&file)?;
        let long = Track {
            duration: Some(200),
            ..song()
        };
        confirm(&svc, &long, "fanupload09", Some((&file, stamped(&file)?)), true).await;
        assert!(
            matches!(remembered(&svc, &long, "fanupload09").await, Some(Verdict::Same(_))),
            "the listener's word is kept"
        );
        assert!(
            own_refs(&svc, &long).await.is_empty(),
            "the 20 s audio is not a 200 s song's reference"
        );
        let song = song();
        // The file was written again after the play finished, with the same length: it is not
        // the audio that was heard, so nothing is fingerprinted from it.
        let heard = stamped(&file)?;
        std::fs::File::options()
            .write(true)
            .open(&file)?
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))?;
        confirm(&svc, &song, "fanupload09", Some((&file, heard)), true).await;
        assert!(
            own_refs(&svc, &song).await.is_empty(),
            "a file of the same length written after the play is not its audio"
        );
        let heard = stamped(&file)?;
        confirm(&svc, &song, "fanupload09", Some((&file, heard)), true).await;
        assert_eq!(
            own_refs(&svc, &song).await.len(),
            1,
            "the heard file as long as the song is"
        );
        let _ = std::fs::remove_dir_all(&data);
        Ok(())
    }
}
