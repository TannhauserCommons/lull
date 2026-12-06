//! The stream cache: every file lull asked slskd (or YouTube) for, capped at `LULL_CACHE_MAX_GB`. The least
//! recently used files go first; a file being played or saved is pinned and never evicted.
//! Only files lull itself requested are ever deleted, so an existing slskd's other downloads
//! are safe (docs/context/cache.md).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use lull_core::db::Db;
use lull_core::ids::TrackId;
use lull_core::model::{SourceRef, Track};
use lull_core::status::{State, Status};
use lull_core::{Error, Result, youtube};
use rusqlite::params;
use serde_json::json;

use crate::ranges::Ranges;

/// Free space kept on the transfers disk beyond the file being fetched, so slskd never writes
/// the disk to the last byte.
const DISK_MARGIN: u64 = 200_000_000;

/// One cached file: where it is on disk and which source it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub track: TrackId,
    pub source: SourceRef,
    pub path: PathBuf,
    pub complete: bool,
    pub used_at: i64,
    /// What of an unfinished copy has arrived; `None` for a file written front to back.
    pub ranges: Option<Ranges>,
}

#[derive(Clone)]
pub struct Cache {
    db: Db,
    status: Status,
    /// Where slskd's files are, as lull sees them.
    root: PathBuf,
    cap: u64,
    pins: Arc<Mutex<HashMap<TrackId, u32>>>,
    /// The physical files fetches transfer or read, by path: a file stays on disk while any
    /// fetch holds it, whichever song, release or recording the fetch is for. Locked after the
    /// pins when both are, never the other way round.
    files: Arc<Mutex<HashMap<PathBuf, u32>>>,
}

/// Keeps one file on disk while a fetch that transfers or reads it lives (until its last
/// response is done: the fetch is dropped with its last reader).
pub struct FileHold {
    files: Arc<Mutex<HashMap<PathBuf, u32>>>,
    path: PathBuf,
}

impl FileHold {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileHold {
    fn drop(&mut self) {
        let Ok(mut files) = self.files.lock() else { return };
        if let Some(n) = files.get_mut(&self.path) {
            *n -= 1;
            if *n == 0 {
                files.remove(&self.path);
            }
        }
    }
}

/// Keeps a track's files from eviction while it lives (playing, or being saved).
pub struct Pin {
    pins: Arc<Mutex<HashMap<TrackId, u32>>>,
    track: TrackId,
}

impl Drop for Pin {
    fn drop(&mut self) {
        let Ok(mut pins) = self.pins.lock() else { return };
        if let Some(n) = pins.get_mut(&self.track) {
            *n -= 1;
            if *n == 0 {
                pins.remove(&self.track);
            }
        }
    }
}

impl Cache {
    pub fn new(db: Db, status: Status, root: PathBuf, cap: u64) -> Self {
        Cache {
            db,
            status,
            root,
            cap,
            pins: Arc::default(),
            files: Arc::default(),
        }
    }

    pub fn hold_file(&self, path: &Path) -> FileHold {
        if let Ok(mut files) = self.files.lock() {
            *files.entry(path.to_owned()).or_default() += 1;
        }
        FileHold {
            files: self.files.clone(),
            path: path.to_owned(),
        }
    }

    /// How many fetches hold `path`; admission goes through `write_unless_held`, never a bare read.
    #[cfg(test)]
    pub fn holders(&self, path: &Path) -> u32 {
        self.files
            .lock()
            .map_or(0, |files| files.get(path).copied().unwrap_or(0))
    }

    /// Admits one writer to `path`: runs `change` (the first destructive step: opening it for
    /// writing, truncating or unlinking it) unless a fetch other than the caller holds the file.
    /// `own` is the holds the caller itself has. The check and `change` share one hold of the
    /// files' lock, so no reader can take the file between them, whichever provider writes it.
    /// `None`: another fetch holds the file and `change` did not run.
    pub fn write_unless_held<T>(
        &self,
        path: &Path,
        own: u32,
        change: impl FnOnce() -> std::io::Result<T>,
    ) -> std::io::Result<Option<T>> {
        let files = self
            .files
            .lock()
            .map_err(|_| std::io::Error::other("the cache's file holds are poisoned"))?;
        if files.get(path).copied().unwrap_or(0) > own {
            return Ok(None);
        }
        change().map(Some)
    }

    /// Unlinks `path` unless a fetch holds it. The hold check and the unlink happen under one
    /// hold of the files' lock, so no fetch can take the file between them. Answers whether it
    /// is gone (or was), and whether this call freed the bytes; an unlink that fails is an error.
    fn unlink_unless_held(&self, path: &Path) -> Result<Unlinked> {
        let files = self
            .files
            .lock()
            .map_err(|_| Error::internal("the cache's file holds are poisoned"))?;
        if files.contains_key(path) {
            return Ok(Unlinked::Held);
        }
        let bytes = std::fs::metadata(path).map_or(0, |m| m.len());
        match std::fs::remove_file(path) {
            Ok(()) => Ok(Unlinked::Freed(bytes)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Unlinked::Missing),
            Err(err) => Err(Error::internal(format!("evict {}: {err}", path.display()))),
        }
    }

    pub fn pin(&self, track: &TrackId) -> Pin {
        if let Ok(mut pins) = self.pins.lock() {
            *pins.entry(track.clone()).or_default() += 1;
        }
        Pin {
            pins: self.pins.clone(),
            track: track.clone(),
        }
    }

    /// The cache's database, for tests that stage rows the fetcher itself would not write.
    #[cfg(test)]
    pub(crate) fn db(&self) -> &Db {
        &self.db
    }

    fn pinned(&self) -> Vec<TrackId> {
        self.pins
            .lock()
            .map(|p| p.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub(crate) fn is_pinned(&self, track: &TrackId) -> bool {
        self.pins.lock().is_ok_and(|p| p.contains_key(track))
    }

    /// Records (or moves) a file lull asked for; it now counts against the cap.
    pub async fn record(&self, e: Entry) -> Result<()> {
        self.db
            .call(move |c| {
                let ranges = e
                    .ranges
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|err| Error::internal(format!("ranges as JSON: {err}")))?;
                c.execute(
                    "INSERT INTO soulseek_files (track_id, user, remote_path, size, local_path, complete, used_at, ranges)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(user, remote_path) DO UPDATE SET track_id = excluded.track_id,
                       size = excluded.size, local_path = excluded.local_path, complete = excluded.complete, used_at = excluded.used_at,
                       ranges = excluded.ranges",
                    params![
                        e.track.as_str(),
                        e.source.user,
                        e.source.path,
                        e.source.size as i64,
                        e.path.to_string_lossy(),
                        e.complete,
                        e.used_at,
                        ranges
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Keeps the exact source only after the recording matcher accepted it.
    pub async fn certify(&self, track: &Track, source: &SourceRef) -> Result<()> {
        let track = track.clone();
        let source = source.clone();
        self.db
            .call(move |conn| certify_source(conn, &track, &source, false))
            .await
    }

    /// The same for a copy a listing reported: it also remembers whether the listing's length
    /// agreed with the recording, which no later read of the file can tell.
    pub async fn certify_listed(&self, track: &Track, listed: &crate::sources::Source) -> Result<()> {
        let agrees = !crate::policy::lengthless(listed, track.duration);
        let track = track.clone();
        let source = listed.source_ref();
        self.db
            .call(move |conn| certify_source(conn, &track, &source, agrees))
            .await
    }

    /// Files finished before match evidence existed keep playing: each complete file with no
    /// evidence of its own is accepted for its track's recording as the catalog knows it, the
    /// acceptance main made when it fetched them. The length tier stays unconfirmed, so such a
    /// copy ranks after any whose listing agreed. Runs once, at the upgrade (a marker row ends it):
    /// a later refusal deletes a copy's evidence, and a file it leaves on disk must stay refused.
    /// Returns how many files were carried over.
    pub async fn carry_over_legacy(&self) -> Result<usize> {
        self.db
            .call(|conn| {
                if conn.query_row("SELECT EXISTS(SELECT 1 FROM soulseek_legacy_carried)", [], |r| {
                    r.get::<_, bool>(0)
                })? {
                    return Ok(0);
                }
                let mut stmt = conn.prepare(
                    "SELECT track_id, user, remote_path, size FROM soulseek_files f WHERE complete = 1
                     AND NOT EXISTS (SELECT 1 FROM soulseek_match_evidence e WHERE e.track_id = f.track_id
                     AND e.user = f.user AND e.remote_path = f.remote_path AND e.size = f.size)",
                )?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                drop(stmt);
                let mut carried = 0;
                for (id, user, path, size) in rows {
                    let Some(track) = lull_core::catalog::track(conn, &TrackId(id))? else {
                        continue;
                    };
                    let source = SourceRef {
                        user,
                        path,
                        size: size.max(0) as u64,
                    };
                    certify_source(conn, &track, &source, false)?;
                    carried += 1;
                }
                conn.execute("INSERT INTO soulseek_legacy_carried (done) VALUES (1)", [])?;
                Ok(carried)
            })
            .await
    }

    /// Whether the listing that vouched for this copy for this recording reported a length that
    /// agreed with it.
    pub async fn length_agreed(&self, track: &Track, source: &SourceRef) -> Result<bool> {
        let track = track.clone();
        let source = source.clone();
        self.db
            .call(move |conn| {
                Ok(conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM soulseek_match_evidence WHERE track_id = ?1 AND user = ?2
                     AND remote_path = ?3 AND size = ?4 AND recording = ?5 AND length_agrees = 1)",
                    params![
                        track.id.as_str(),
                        source.user,
                        source.path,
                        source.size as i64,
                        lull_core::catalog::recording_key(&track)
                    ],
                    |row| row.get(0),
                )?)
            })
            .await
    }

    /// A source's earlier acceptance applies only while the track's recording facts are unchanged.
    pub async fn certified(&self, track: &Track, source: &SourceRef) -> Result<bool> {
        let track = track.clone();
        let source = source.clone();
        self.db.call(move |conn| source_certified(conn, &track, &source)).await
    }

    /// Marks a track's files as just used (it's playing again).
    pub async fn touch(&self, track: &TrackId) -> Result<()> {
        let id = track.as_str().to_owned();
        self.db
            .call(move |c| {
                c.execute(
                    "UPDATE soulseek_files SET used_at = ?2 WHERE track_id = ?1",
                    params![id, lull_core::now()],
                )?;
                Ok(())
            })
            .await
    }

    /// The track's finished files still on disk; which one plays is the fetcher's choice
    /// (`Fetcher::best_cached`).
    pub async fn complete(&self, track: &TrackId) -> Result<Vec<Entry>> {
        let mut found = self.entries_for(track).await?;
        found.retain(|e| e.complete && e.path.is_file());
        Ok(found)
    }

    /// The finished file of exactly this copy, while it is on disk.
    pub async fn finished(&self, track: &TrackId, source: &SourceRef) -> Result<Option<Entry>> {
        Ok(self.complete(track).await?.into_iter().find(|e| e.source == *source))
    }

    /// The finished file of this user's path, whichever song or release it was last recorded
    /// for, when matching vouched for that recording: the one physical file a second release's
    /// play of the same upload shares. Only a file that is on disk.
    pub async fn finished_file(&self, source: &SourceRef) -> Result<Option<Entry>> {
        let (user, path) = (source.user.clone(), source.path.clone());
        self.db
            .call(move |c| {
                let mut stmt = c.prepare_cached(&format!(
                    "{SELECT} WHERE user = ?1 AND remote_path = ?2 AND complete = 1
                     AND EXISTS (SELECT 1 FROM soulseek_match_evidence e
                                 WHERE e.track_id = soulseek_files.track_id AND e.user = soulseek_files.user
                                   AND e.remote_path = soulseek_files.remote_path AND e.size = soulseek_files.size)"
                ))?;
                let rows = stmt.query_map(params![user, path], row)?;
                let rows = rows.collect::<Result<Vec<_>, _>>()?;
                Ok(rows.into_iter().rev().find(|e| e.path.is_file()))
            })
            .await
    }

    /// The unfinished copy of this source lull has on disk, with what of it has arrived: a later
    /// fetch of the same copy fetches only what is missing.
    pub async fn partial(&self, track: &TrackId, source: &SourceRef) -> Result<Option<Entry>> {
        let mut found = self.entries_for(track).await?;
        found.retain(|e| !e.complete && e.source == *source && e.ranges.is_some() && e.path.is_file());
        Ok(found.pop())
    }

    /// Where lull keeps a Soulseek copy while it arrives (ADR-0014): its own file under `lull/`,
    /// beside slskd's folders, so legs from any byte land in one place that never moves.
    pub async fn copy_file(&self, source: &SourceRef) -> Result<PathBuf> {
        let path = crate::layout::beside(&self.root.join("lull"), &source.user, &source.path);
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir)
                .await
                .map_err(|e| Error::unavailable("cache", format!("can't create {}: {e}", dir.display())))?;
        }
        Ok(path)
    }

    /// Where a YouTube copy is written: a `youtube` folder beside slskd's, so it counts against
    /// the same cap and disk and is evicted the same way.
    pub async fn youtube_file(&self, copy: &youtube::Copy) -> Result<PathBuf> {
        let dir = self.root.join("youtube");
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| Error::unavailable("cache", format!("can't create {}: {e}", dir.display())))?;
        let video = match copy.section {
            Some((from, to)) => format!("{}~{from}-{to}", copy.video),
            None => copy.video.clone(),
        };
        Ok(dir.join(format!("{video}.{}.{}", copy.format, copy.ext)))
    }

    async fn entries_for(&self, track: &TrackId) -> Result<Vec<Entry>> {
        let id = track.as_str().to_owned();
        self.db
            .call(move |c| {
                let mut stmt = c.prepare_cached(&format!("{SELECT} WHERE track_id = ?1"))?;
                let rows = stmt.query_map([id], row)?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .await
    }

    /// Makes room for a file of `incoming` bytes: evicts least recently used, unpinned files
    /// until the cache fits under its cap and the disk has room. Errs when the disk can't fit
    /// it even after evicting everything evictable.
    pub async fn make_room(&self, incoming: u64) -> Result<()> {
        let entries = self.on_disk().await?;
        let pinned = self.pinned();
        let free = disk_free(&self.root);
        // Oldest first, until the file fits or nothing evictable is left: a victim a reader holds
        // stays and the next one is tried, and only bytes this call freed count.
        let used_before: u64 = entries.iter().map(|(_, bytes)| bytes).sum();
        let (mut freed, mut removed) = (0, 0);
        for (victim, _) in evictable(&entries, &pinned) {
            if fits(used_before - freed, free.saturating_add(freed), self.cap, incoming) {
                break;
            }
            if let Unlinked::Freed(actual) = self.remove(victim).await? {
                freed += actual;
                removed += 1;
            }
        }
        if removed > 0 {
            tracing::info!(files = removed, "stream cache evicted least recently used audio");
        }
        let disk_short = free.saturating_add(freed) < incoming.saturating_add(DISK_MARGIN);
        self.report_usage(used_before - freed, held(&entries, &pinned), disk_short);
        if disk_short {
            return Err(Error::unavailable(
                "cache",
                "the transfers disk is full; free some space or lower LULL_CACHE_MAX_GB",
            ));
        }
        Ok(())
    }

    /// Recomputes usage and publishes the `cache` status.
    pub async fn report(&self) -> Result<()> {
        let entries = self.on_disk().await?;
        let used = entries.iter().map(|(_, bytes)| bytes).sum();
        self.report_usage(used, held(&entries, &self.pinned()), false);
        Ok(())
    }

    /// Empties the cache on the listener's word (`POST /api/cache/clear`): every file goes but
    /// those of a song playing, preloading or being saved, which stay until nothing holds them.
    pub async fn clear(&self) -> Result<Cleared> {
        let mut cleared = Cleared::default();
        for (e, bytes) in self.on_disk().await? {
            // Asked again for each file: a song may have started playing since the walk began.
            if self.is_pinned(&e.track) {
                cleared.kept_bytes += bytes;
                continue;
            }
            match self.remove(&e).await? {
                Unlinked::Freed(actual) => {
                    cleared.freed_bytes += actual;
                    cleared.files += 1;
                }
                Unlinked::Missing => {}
                Unlinked::Held => cleared.kept_bytes += bytes,
            }
        }
        tracing::info!(
            files = cleared.files,
            bytes = cleared.freed_bytes,
            "stream cache cleared"
        );
        self.report_usage(cleared.kept_bytes, cleared.kept_bytes, false);
        Ok(cleared)
    }

    fn report_usage(&self, used: u64, held: u64, disk_short: bool) {
        let (state, detail) = usage(used, held, self.cap, disk_short);
        self.status.set(
            "cache",
            state,
            detail,
            json!({ "usedBytes": used, "capBytes": self.cap }),
        );
    }

    /// Every recorded file with its bytes on disk. Rows whose file is gone (saved and moved
    /// away, or deleted by hand) are dropped here: the disk is the truth.
    async fn on_disk(&self) -> Result<Vec<(Entry, u64)>> {
        let all = self
            .db
            .call(|c| {
                let mut stmt = c.prepare_cached(SELECT)?;
                let rows = stmt.query_map([], row)?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .await?;
        let mut present = Vec::with_capacity(all.len());
        for e in all {
            match tokio::fs::metadata(&e.path).await {
                // A copy arriving in legs has holes: what arrived is what it holds.
                Ok(m) => {
                    let bytes = e.ranges.as_ref().map_or(m.len(), Ranges::total);
                    present.push((e, bytes));
                }
                // Only a file that is not there retires its own row: another read error says nothing
                // of the file, and a newer row of the same peer and path (another size) is another
                // write's.
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => self.retire(&e).await?,
                Err(_) => {}
            }
        }
        Ok(present)
    }

    /// Evicts one file and its row, unless a fetch holds the file (it stays for a later pass).
    /// Answers whether the file was actually freed.
    ///
    /// A victim chosen from a snapshot is removed only while its row still describes this very
    /// file: one a newer write replaced since is that write's, and its bytes stay. The check, the
    /// unlink and the row's deletion run in one database call, which no other write to the rows
    /// can interleave with.
    async fn remove(&self, e: &Entry) -> Result<Unlinked> {
        let (cache, e) = (self.clone(), e.clone());
        self.db
            .call(move |c| {
                if !is_recorded(c, &e)? {
                    return Ok(Unlinked::Missing);
                }
                let unlinked = cache.unlink_unless_held(&e.path)?;
                if unlinked != Unlinked::Held {
                    retire_row(c, &e)?;
                }
                Ok(unlinked)
            })
            .await
    }

    /// Deletes the row and the evidence of exactly this file once its bytes are gone (none at its
    /// path now): a newer row for the same user and path with another size or file is another
    /// write's and stays.
    async fn retire(&self, e: &Entry) -> Result<()> {
        let e = e.clone();
        self.db.call(move |c| retire_row(c, &e)).await
    }

    /// The listener said this copy isn't `track`: this recording's evidence for exactly this file
    /// (song, user, path and size) goes. The file itself is untouched while any recording still
    /// holds evidence for it, a play, preload or save holds its song, or a fetch holds the very
    /// file (`hold_file`: any release, size or recording, until its last reader is done); with
    /// none it is removed, the checks and the unlink under one hold of the locks so no play or
    /// fetch takes the file between them, and its row stays when the unlink fails or the file is held.
    pub async fn refuse(&self, track: &Track, source: &SourceRef) -> Result<()> {
        let (recording, track_id, user, path, size) = (
            lull_core::catalog::recording_key(track),
            track.id.as_str().to_owned(),
            source.user.clone(),
            source.path.clone(),
            i64::try_from(source.size).unwrap_or(i64::MAX),
        );
        // Evidence of any release, recording or size for the file's path keeps the one file on
        // disk: the cache holds a single copy per user and path.
        let still_held = self
            .db
            .call(move |c| {
                c.execute(
                    "DELETE FROM soulseek_match_evidence
                     WHERE track_id = ?5 AND user = ?1 AND remote_path = ?2 AND size = ?3 AND recording = ?4",
                    params![user, path, size, recording, track_id],
                )?;
                Ok(c.query_row(
                    "SELECT EXISTS (SELECT 1 FROM soulseek_match_evidence
                                    WHERE user = ?1 AND remote_path = ?2)",
                    params![user, path],
                    |row| row.get::<_, bool>(0),
                )?)
            })
            .await?;
        if still_held {
            return Ok(());
        }
        let file = self
            .entries_for(&track.id)
            .await?
            .into_iter()
            .find(|e| e.source.user == source.user && e.source.path == source.path && e.source.size == source.size);
        match file {
            Some(file) => self.remove_unless_pinned(&file).await,
            None => Ok(()),
        }
    }

    /// Removes exactly `e` (its size's row and evidence) unless a play, preload or save holds its
    /// song or a fetch holds its file. The pins stay locked across the unlink, a short
    /// synchronous call, so a pin cannot land between the check and the removal.
    async fn remove_unless_pinned(&self, e: &Entry) -> Result<()> {
        let (cache, e) = (self.clone(), e.clone());
        self.db
            .call(move |c| {
                if !is_recorded(c, &e)? {
                    return Ok(());
                }
                {
                    let pins = cache
                        .pins
                        .lock()
                        .map_err(|_| Error::internal("the cache's pins are poisoned"))?;
                    if pins.contains_key(&e.track) || cache.unlink_unless_held(&e.path)? == Unlinked::Held {
                        return Ok(());
                    }
                }
                retire_row(c, &e)
            })
            .await
    }

    pub async fn forget(&self, source: &SourceRef) -> Result<()> {
        let (user, path) = (source.user.clone(), source.path.clone());
        self.db
            .call(move |c| {
                c.execute(
                    "DELETE FROM soulseek_files WHERE user = ?1 AND remote_path = ?2",
                    params![user, path],
                )?;
                c.execute(
                    "DELETE FROM soulseek_match_evidence WHERE user = ?1 AND remote_path = ?2",
                    params![user, path],
                )?;
                Ok(())
            })
            .await
    }
}

pub(crate) fn certify_source(
    conn: &rusqlite::Connection,
    track: &Track,
    source: &SourceRef,
    length_agrees: bool,
) -> Result<()> {
    // A later acceptance never takes back what an earlier one knew of the length.
    conn.execute(
        "INSERT INTO soulseek_match_evidence
         (track_id, user, remote_path, size, recording, length_agrees) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT DO UPDATE SET length_agrees = MAX(length_agrees, excluded.length_agrees)",
        params![
            track.id.as_str(),
            source.user,
            source.path,
            source.size as i64,
            lull_core::catalog::recording_key(track),
            length_agrees
        ],
    )?;
    Ok(())
}

pub(crate) fn source_certified(conn: &rusqlite::Connection, track: &Track, source: &SourceRef) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM soulseek_match_evidence WHERE track_id = ?1 AND user = ?2
         AND remote_path = ?3 AND size = ?4 AND recording = ?5)",
        params![
            track.id.as_str(),
            source.user,
            source.path,
            source.size as i64,
            lull_core::catalog::recording_key(track)
        ],
        |row| row.get(0),
    )?)
}

/// What `Cache::clear` removed, and what it kept for songs still playing or being saved.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Cleared {
    pub files: u64,
    pub freed_bytes: u64,
    pub kept_bytes: u64,
}

/// The `cache` status for `used` bytes, `held` of them by pinned files. A cache at its cap is
/// working: eviction makes room for each new file, so `ok`. Only pinned files can hold it over
/// the cap (`warn`), and only a full disk stops streaming (`down`).
fn usage(used: u64, held: u64, cap: u64, disk_short: bool) -> (State, String) {
    if disk_short {
        return (
            State::Down,
            "The transfers disk is full: nothing new can stream until there is room".to_owned(),
        );
    }
    if held > cap {
        return (
            State::Warn,
            format!(
                "{} of {} used: music that is playing or being saved holds it over its size until it ends",
                size(used),
                size(cap)
            ),
        );
    }
    (
        State::Ok,
        format!("{} of {} used, oldest audio evicted first", size(used), size(cap)),
    )
}

/// The bytes of the files no eviction may take: those of pinned tracks.
fn held(entries: &[(Entry, u64)], pinned: &[TrackId]) -> u64 {
    entries
        .iter()
        .filter(|(e, _)| pinned.contains(&e.track))
        .map(|(_, bytes)| bytes)
        .sum()
}

/// "640 MB", "3.1 GB": what the status tray shows.
fn size(bytes: u64) -> String {
    match bytes {
        b if b < 1_000_000_000 => format!("{} MB", b / 1_000_000),
        b => format!("{:.1} GB", b as f64 / 1e9),
    }
}

const SELECT: &str =
    "SELECT track_id, user, remote_path, size, local_path, complete, used_at, ranges FROM soulseek_files";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Entry> {
    Ok(Entry {
        track: TrackId(r.get(0)?),
        source: SourceRef {
            user: r.get(1)?,
            path: r.get(2)?,
            size: r.get::<_, i64>(3)? as u64,
        },
        path: PathBuf::from(r.get::<_, String>(4)?),
        complete: r.get(5)?,
        used_at: r.get(6)?,
        // Unreadable ranges trust nothing: the copy is fetched again.
        ranges: r
            .get::<_, Option<String>>(7)?
            .map(|j| serde_json::from_str(&j).unwrap_or_default()),
    })
}

/// Free bytes on the disk holding `root`; unknown counts as plenty, so a filesystem that
/// can't report never blocks streaming (the cap still bounds the cache).
fn disk_free(root: &Path) -> u64 {
    fs4::available_space(root).unwrap_or(u64::MAX)
}

#[derive(Debug, PartialEq)]
#[cfg(test)]
struct Plan {
    evict: Vec<Entry>,
    used_after: u64,
    /// Even with everything evictable gone, the disk can't hold the incoming file.
    disk_short: bool,
}

/// Chooses what to evict: least recently used first, never a pinned track, until
/// `used + incoming` fits the cap and the disk keeps `DISK_MARGIN` free.
#[cfg(test)]
fn plan(entries: &[(Entry, u64)], pinned: &[TrackId], cap: u64, incoming: u64, free: u64) -> Plan {
    let mut used: u64 = entries.iter().map(|(_, b)| b).sum();
    let mut free = free;
    let mut evict = Vec::new();
    for (e, bytes) in evictable(entries, pinned) {
        if fits(used, free, cap, incoming) {
            break;
        }
        used -= bytes;
        free = free.saturating_add(bytes);
        evict.push(e.clone());
    }
    Plan {
        evict,
        used_after: used,
        disk_short: free < incoming.saturating_add(DISK_MARGIN),
    }
}

/// The files that may be evicted, least recently used first: never a pinned track's.
fn evictable<'a>(entries: &'a [(Entry, u64)], pinned: &[TrackId]) -> Vec<(&'a Entry, u64)> {
    let mut found: Vec<(&Entry, u64)> = entries
        .iter()
        .filter(|(e, _)| !pinned.contains(&e.track))
        .map(|(e, bytes)| (e, *bytes))
        .collect();
    found.sort_by_key(|(e, _)| e.used_at);
    found
}

/// Whether `incoming` bytes fit under the cap with the disk keeping its margin.
fn fits(used: u64, free: u64, cap: u64, incoming: u64) -> bool {
    used.saturating_add(incoming) <= cap && free >= incoming.saturating_add(DISK_MARGIN)
}

/// Whether the cache's row for this file's peer and path is still this entry (its size and place
/// on disk).
fn is_recorded(c: &rusqlite::Connection, e: &Entry) -> Result<bool> {
    let n: i64 = c.query_row(
        "SELECT COUNT(*) FROM soulseek_files
         WHERE user = ?1 AND remote_path = ?2 AND size = ?3 AND local_path = ?4",
        params![
            e.source.user,
            e.source.path,
            i64::try_from(e.source.size).unwrap_or(i64::MAX),
            e.path.to_string_lossy()
        ],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// Deletes the row of exactly this file and, with it, the evidence of its peer, path and size.
/// The unlink came first, so a file at the path now is a write that began after it: its row and
/// evidence are that write's to keep.
fn retire_row(c: &rusqlite::Connection, e: &Entry) -> Result<()> {
    if e.path.exists() {
        return Ok(());
    }
    let (user, path, size) = (
        &e.source.user,
        &e.source.path,
        i64::try_from(e.source.size).unwrap_or(i64::MAX),
    );
    let gone = c.execute(
        "DELETE FROM soulseek_files
         WHERE user = ?1 AND remote_path = ?2 AND size = ?3 AND local_path = ?4",
        params![user, path, size, e.path.to_string_lossy()],
    )?;
    if gone > 0 {
        c.execute(
            "DELETE FROM soulseek_match_evidence WHERE user = ?1 AND remote_path = ?2 AND size = ?3",
            params![user, path, size],
        )?;
    }
    Ok(())
}

/// What an unlink did to a file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unlinked {
    /// A fetch still holds it: it stays.
    Held,
    /// This call removed it, and these are the bytes it held when it did (a snapshot's size may
    /// be stale).
    Freed(u64),
    /// It was already gone.
    Missing,
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1_000_000;
    const PLENTY: u64 = u64::MAX / 2;

    fn entry(n: u8, used_at: i64) -> Entry {
        Entry {
            track: TrackId(format!("t-{n}")),
            source: SourceRef {
                user: "peer".into(),
                path: format!("song{n}.flac"),
                size: 30 * MB,
            },
            path: PathBuf::from(format!("song{n}.flac")),
            ranges: None,
            complete: true,
            used_at,
        }
    }

    fn tracks(p: &Plan) -> Vec<&str> {
        p.evict.iter().map(|e| e.track.as_str()).collect()
    }

    #[test]
    fn evicts_least_recently_used_until_the_new_file_fits_the_cap() {
        let files = [
            (entry(1, 300), 30 * MB),
            (entry(2, 100), 30 * MB),
            (entry(3, 200), 30 * MB),
        ];
        // 90 MB cached, cap 100 MB, 30 MB incoming: drop the oldest (t-2) only.
        let p = plan(&files, &[], 100 * MB, 30 * MB, PLENTY);
        assert_eq!(tracks(&p), ["t-2"]);
        assert_eq!(p.used_after, 60 * MB);
        assert!(!p.disk_short);
        // Already fits: nothing goes.
        assert!(plan(&files, &[], 200 * MB, 30 * MB, PLENTY).evict.is_empty());
    }

    #[test]
    fn never_evicts_what_is_playing_or_being_saved() {
        let files = [(entry(1, 100), 50 * MB), (entry(2, 200), 50 * MB)];
        let pinned = [TrackId("t-1".into())];
        let p = plan(&files, &pinned, 60 * MB, 30 * MB, PLENTY);
        // t-1 is oldest but pinned: t-2 goes, and the cache stays over its cap rather than
        // cutting off the song that's playing.
        assert_eq!(tracks(&p), ["t-2"]);
        assert_eq!(p.used_after, 50 * MB);
    }

    #[tokio::test]
    async fn the_cache_lists_finished_copies_and_finds_one_by_its_source() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("lull-cache-youtube-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| Error::internal(e.to_string()))?;
        let db = lull_core::db::Db::memory()?;
        db.migrate(&crate::MIGRATIONS)?;
        let cache = Cache::new(db, Status::new(lull_core::events::Bus::new()), dir.clone(), PLENTY);
        let track = TrackId("t".into());
        let peer = SourceRef {
            user: "peer".into(),
            path: "Music\\A\\01 - Song.mp3".into(),
            size: 3,
        };
        let copy = youtube::Copy {
            video: "LUjGtyYEi90".into(),
            format: "251".into(),
            ext: "webm".into(),
            section: None,
        };
        let yt = copy.source_ref(3);
        for (source, path, used_at) in [
            (&peer, dir.join("song.mp3"), 100),
            (&yt, cache.youtube_file(&copy).await?, 200),
        ] {
            std::fs::write(&path, b"abc").map_err(|e| Error::internal(e.to_string()))?;
            cache
                .record(Entry {
                    track: track.clone(),
                    source: source.clone(),
                    path,
                    complete: true,
                    used_at,
                    ranges: None,
                })
                .await?;
        }
        let all = cache.complete(&track).await?.len();
        let asked = cache.finished(&track, &yt).await?.map(|e| e.source);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(all, 2, "both finished copies");
        assert_eq!(asked, Some(yt), "exactly the copy asked for");
        Ok(())
    }

    /// A cache of `cap` bytes in a folder of its own, and a way to record a finished file of
    /// `bytes` bytes in it for track `t-<n>`.
    struct Fixture {
        dir: PathBuf,
        cache: Cache,
    }

    impl Fixture {
        fn new(name: &str, cap: u64) -> Result<Fixture> {
            let dir = std::env::temp_dir().join(format!("lull-cache-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).map_err(|e| Error::internal(e.to_string()))?;
            let db = lull_core::db::Db::memory()?;
            db.migrate(&crate::MIGRATIONS)?;
            let cache = Cache::new(db, Status::new(lull_core::events::Bus::new()), dir.clone(), cap);
            Ok(Fixture { dir, cache })
        }

        async fn file(&self, n: u8, bytes: usize) -> Result<PathBuf> {
            let mut e = entry(n, i64::from(n));
            e.path = self.dir.join(&e.source.path);
            std::fs::write(&e.path, vec![0u8; bytes]).map_err(|err| Error::internal(err.to_string()))?;
            self.cache.record(e.clone()).await?;
            Ok(e.path)
        }

        fn state(&self) -> Option<State> {
            self.cache.status.snapshot().get("cache").map(|s| s.state)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Songs cached before match evidence existed keep playing from the cache (the captain: a
    /// wrong-match gate must not affect playback): a complete file with no evidence is accepted for
    /// its track once, an unfinished one is not, and a second run adds nothing.
    #[tokio::test]
    async fn files_cached_before_evidence_existed_are_carried_over_once() -> Result<()> {
        let fx = Fixture::new("legacy", 1_000)?;
        fx.cache.db.migrate(&lull_core::catalog::MIGRATIONS)?;
        let track = recording(Some(312));
        fx.cache
            .db
            .call({
                let track = track.clone();
                move |c| lull_core::catalog::remember(c, std::slice::from_ref(&track))
            })
            .await?;
        let file = SourceRef {
            user: "peer".into(),
            path: "Shelter.flac".into(),
            size: 30 * MB,
        };
        let mut done = entry(1, 1);
        done.track = track.id.clone();
        done.source = file.clone();
        done.path = fx.dir.join("shelter.flac");
        std::fs::write(&done.path, [0u8; 10]).map_err(|e| Error::internal(e.to_string()))?;
        fx.cache.record(done).await?;
        let mut partial = entry(2, 2);
        partial.track = track.id.clone();
        partial.complete = false;
        partial.source.path = "Shelter-partial.flac".into();
        fx.cache.record(partial.clone()).await?;
        assert!(
            !fx.cache.certified(&track, &file).await?,
            "no evidence before the upgrade ran"
        );
        assert_eq!(fx.cache.carry_over_legacy().await?, 1);
        assert!(
            fx.cache.certified(&track, &file).await?,
            "the finished file plays again"
        );
        assert!(
            !fx.cache.certified(&track, &partial.source).await?,
            "an unfinished file is no copy"
        );
        assert!(
            !fx.cache.length_agreed(&track, &file).await?,
            "its length tier stays unconfirmed"
        );
        assert_eq!(fx.cache.carry_over_legacy().await?, 0, "a second run adds nothing");
        // A file the listener said No to keeps its row when it is held or cannot be unlinked; the
        // next start must not accept it again.
        fx.cache
            .db
            .call(|c| Ok(c.execute("DELETE FROM soulseek_match_evidence", [])?))
            .await?;
        assert_eq!(fx.cache.carry_over_legacy().await?, 0);
        assert!(
            !fx.cache.certified(&track, &file).await?,
            "a refused file stays refused after a restart"
        );
        Ok(())
    }

    /// A file that is gone retires its own row and evidence when the cache is measured, and only
    /// that one: another row, and a file that is there, stay.
    #[tokio::test]
    async fn a_file_that_is_gone_retires_only_its_own_row() -> Result<()> {
        let fx = Fixture::new("gone", 1_000)?;
        let gone = fx.file(1, 10).await?;
        fx.file(2, 10).await?;
        std::fs::remove_file(&gone).map_err(|e| Error::internal(e.to_string()))?;
        fx.cache.make_room(0).await?;
        assert!(
            fx.cache.entries_for(&TrackId("t-1".into())).await?.is_empty(),
            "the missing file's row is gone"
        );
        assert_eq!(
            fx.cache.entries_for(&TrackId("t-2".into())).await?.len(),
            1,
            "another file's row stays"
        );
        Ok(())
    }

    /// Only a file that is not there retires its row: a path that cannot be read for another reason
    /// (here a folder that is a file) says nothing of the bytes, and the row stays.
    // Unix reports a path below a file as NotADirectory; Windows reports it as not found, so the
    // fixture can only stage "another error" there.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_path_does_not_retire_its_row() -> Result<()> {
        let fx = Fixture::new("unreadable", 1_000)?;
        let blocker = fx.file(1, 10).await?;
        let mut e = entry(3, 3);
        e.path = blocker.join("child");
        fx.cache.record(e).await?;
        fx.cache.make_room(0).await?;
        assert_eq!(
            fx.cache.entries_for(&TrackId("t-3".into())).await?.len(),
            1,
            "a read error other than not-found keeps the row"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_cache_at_its_size_with_nothing_held_is_working() -> Result<()> {
        // Eviction makes room for each new file only as it comes, so a cache in use sits just
        // under its size. Before, anything over 95 % of it read "full, every item in use".
        let fx = Fixture::new("at-size", 100)?;
        fx.file(1, 49).await?;
        fx.file(2, 49).await?;
        fx.cache.report().await?;
        assert_eq!(fx.state(), Some(State::Ok), "98 of 100 bytes, nothing playing");
        fx.cache.make_room(0).await?;
        assert_eq!(fx.state(), Some(State::Ok), "after the minute's housekeeping too");
        Ok(())
    }

    #[tokio::test]
    async fn only_files_held_by_what_plays_can_keep_the_cache_over_its_size() -> Result<()> {
        let fx = Fixture::new("held", 100)?;
        fx.file(1, 120).await?;
        let playing = fx.cache.pin(&TrackId("t-1".into()));
        fx.cache.make_room(0).await?;
        assert_eq!(
            fx.state(),
            Some(State::Warn),
            "a song playing holds 120 bytes of a 100-byte cache"
        );
        drop(playing);
        fx.cache.make_room(0).await?;
        assert_eq!(
            fx.state(),
            Some(State::Ok),
            "once it ends, it is evicted like any other"
        );
        Ok(())
    }

    #[tokio::test]
    async fn clearing_removes_every_file_but_those_of_songs_playing_or_being_saved() -> Result<()> {
        let fx = Fixture::new("clear", 1_000)?;
        let old = fx.file(1, 30).await?;
        let playing = fx.file(2, 20).await?;
        let _pin = fx.cache.pin(&TrackId("t-2".into()));
        let cleared = fx.cache.clear().await?;
        assert_eq!(
            cleared,
            Cleared {
                files: 1,
                freed_bytes: 30,
                kept_bytes: 20
            }
        );
        assert!(!old.exists() && playing.exists(), "the song playing keeps its file");
        assert!(
            fx.cache.complete(&TrackId("t-1".into())).await?.is_empty(),
            "and the index forgets the rest"
        );
        let used = fx
            .cache
            .status
            .snapshot()
            .get("cache")
            .map(|s| s.extra["usedBytes"].clone());
        assert_eq!(used, Some(serde_json::json!(20)), "the status shows what is left");
        Ok(())
    }

    /// A file a reader still holds stays on disk, and neither a clear nor an eviction counts its
    /// bytes as freed: the reported usage is what is really left.
    #[tokio::test]
    async fn a_file_a_reader_holds_survives_a_clear_and_an_eviction_and_is_not_counted_freed() -> Result<()> {
        let fx = Fixture::new("held-reader", 10)?;
        let held = fx.file(1, 30).await?;
        let free = fx.file(2, 20).await?;
        let reader = fx.cache.hold_file(&held);
        fx.cache.make_room(0).await?;
        assert!(held.exists() && !free.exists(), "eviction takes the file nobody holds");
        let used = |fx: &Fixture| {
            fx.cache
                .status
                .snapshot()
                .get("cache")
                .map(|s| s.extra["usedBytes"].clone())
        };
        assert_eq!(
            used(&fx),
            Some(serde_json::json!(30)),
            "the held file's bytes still count"
        );
        let cleared = fx.cache.clear().await?;
        assert_eq!(
            cleared,
            Cleared {
                files: 0,
                freed_bytes: 0,
                kept_bytes: 30
            },
            "nothing was freed"
        );
        assert!(held.exists(), "the reader's file is still there");
        drop(reader);
        let cleared = fx.cache.clear().await?;
        assert_eq!(cleared.freed_bytes, 30, "freed once the reader is done");
        assert!(!held.exists());
        Ok(())
    }

    /// Eviction goes on oldest-first past a victim a reader holds, so an eligible file still
    /// makes the room the plan had counted on the held one for.
    #[tokio::test]
    async fn eviction_tries_the_next_victim_when_the_oldest_is_held() -> Result<()> {
        let fx = Fixture::new("next-victim", 40)?;
        let held = fx.file(1, 30).await?;
        let free = fx.file(2, 20).await?;
        let _reader = fx.cache.hold_file(&held);
        fx.cache.make_room(20).await?;
        assert!(held.exists(), "the held oldest file stays");
        assert!(!free.exists(), "the next oldest is evicted to make the room");
        Ok(())
    }

    /// A victim picked from a snapshot is removed only while its row still describes that file: a
    /// newer write of the same peer and path (another size, the same place on disk) keeps its bytes
    /// and its row, and nothing is counted freed.
    #[tokio::test]
    async fn an_eviction_leaves_a_file_a_newer_write_replaced_after_the_snapshot() -> Result<()> {
        let fx = Fixture::new("replaced-victim", 40)?;
        let path = fx.file(1, 30).await?;
        let snapshot = fx.cache.on_disk().await?;
        let (victim, _) = snapshot.into_iter().next().ok_or_else(|| Error::internal("no entry"))?;
        let mut newer = victim.clone();
        newer.source.size += 7;
        fx.cache.record(newer).await?;
        assert!(matches!(fx.cache.remove(&victim).await?, Unlinked::Missing));
        assert!(path.exists(), "the newer write's bytes stay");
        assert_eq!(fx.cache.entries_for(&TrackId("t-1".into())).await?.len(), 1);
        Ok(())
    }

    /// Only the bytes an eviction removed count as freed: a file that shrank since the snapshot
    /// frees what it held when it was unlinked, not what the snapshot said.
    #[tokio::test]
    async fn an_eviction_counts_the_bytes_it_removed_not_the_snapshots() -> Result<()> {
        let fx = Fixture::new("shrunk-victim", 40)?;
        let path = fx.file(1, 30).await?;
        let (victim, snapshot_bytes) = fx
            .cache
            .on_disk()
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| Error::internal("no entry"))?;
        assert_eq!(snapshot_bytes, 30);
        std::fs::write(&path, [1u8; 5]).map_err(|e| Error::internal(e.to_string()))?;
        assert!(matches!(fx.cache.remove(&victim).await?, Unlinked::Freed(5)));
        Ok(())
    }

    /// A writer is admitted and changes the file under one hold of the files' lock: a reader that
    /// asks for the file during the change waits for it, and one that asked before keeps the
    /// writer out.
    #[test]
    fn a_writer_is_admitted_and_changes_the_file_under_one_lock() -> Result<()> {
        let fx = Fixture::new("writer-admission", 40)?;
        let path = fx.dir.join("one.mp3");
        std::fs::write(&path, b"finished song").map_err(|e| Error::internal(e.to_string()))?;
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let cache = fx.cache.clone();
        let reader_path = path.clone();
        let admitted = fx.cache.write_unless_held(&path, 0, || {
            let reader = std::thread::spawn(move || {
                let hold = cache.hold_file(&reader_path);
                let _ = held_tx.send(());
                hold
            });
            // The reader is already asking: it must not get the file before the change is made.
            let early = held_rx.recv_timeout(std::time::Duration::from_millis(300));
            std::fs::write(&path, b"")?;
            Ok((reader, early))
        });
        let (reader, early) = admitted
            .map_err(|e| Error::internal(e.to_string()))?
            .ok_or_else(|| Error::internal("an unheld file admits its writer"))?;
        assert!(early.is_err(), "the reader took the file in the middle of the change");
        let hold = reader.join().map_err(|_| Error::internal("reader panicked"))?;
        assert_eq!(std::fs::read(&path).map_err(|e| Error::internal(e.to_string()))?, b"");
        // Held by a reader, the file is not changed and its writer is turned away.
        let refused = fx
            .cache
            .write_unless_held(&path, 0, || std::fs::write(&path, b"overwritten"))
            .map_err(|e| Error::internal(e.to_string()))?;
        assert!(refused.is_none(), "a held file admits no other writer");
        assert_eq!(std::fs::read(&path).map_err(|e| Error::internal(e.to_string()))?, b"");
        // The writer's own hold does not count against it.
        let own = fx
            .cache
            .write_unless_held(&path, 1, || Ok(()))
            .map_err(|e| Error::internal(e.to_string()))?;
        assert!(own.is_some());
        drop(hold);
        Ok(())
    }

    #[test]
    fn a_full_disk_evicts_below_the_cap_and_reports_when_even_that_is_not_enough() {
        let files = [(entry(1, 100), 50 * MB), (entry(2, 200), 50 * MB)];
        // Well under the cap, but the disk has only 100 MB free: one file must go to keep the
        // margin for a 30 MB download.
        let p = plan(&files, &[], 10_000 * MB, 30 * MB, 200 * MB);
        assert_eq!(tracks(&p), ["t-1"]);
        assert!(!p.disk_short);
        // Everything pinned and the disk full: nothing to evict, the caller is told.
        let pinned = [TrackId("t-1".into()), TrackId("t-2".into())];
        let p = plan(&files, &pinned, 10_000 * MB, 30 * MB, 10 * MB);
        assert!(p.evict.is_empty() && p.disk_short);
    }
    fn recording(duration: Option<u32>) -> Track {
        use lull_core::ids::{AlbumId, ArtistId};
        Track {
            id: TrackId("t-shelter".into()),
            title: "Shelter".into(),
            artist_id: ArtistId("ar-xx".into()),
            artist: "The xx".into(),
            album_id: AlbumId("al-coexist".into()),
            album: "Coexist".into(),
            year: None,
            no: None,
            disc: None,
            duration,
            tags: Vec::new(),
            saved: false,
            file: None,
        }
    }

    /// What a listing said of the length when it vouched for a copy stays with the acceptance, for a
    /// cache with no listing after a restart: a copy listed with an agreeing length is remembered
    /// as one, a copy listed with none is not, and a later plain acceptance takes nothing back.
    #[tokio::test]
    async fn a_certified_copy_remembers_whether_its_listing_length_agreed() -> Result<()> {
        let db = Db::memory()?;
        db.migrate(&crate::MIGRATIONS)?;
        let cache = Cache::new(db, Status::new(lull_core::events::Bus::new()), std::env::temp_dir(), 0);
        let album = recording(Some(298));
        let listed = |peer: &str, length: Option<u32>| crate::sources::Source {
            user: peer.into(),
            path: "The xx\\Coexist\\02 - Shelter.flac".into(),
            size: 30 * MB,
            ext: "flac".into(),
            facts: lull_core::model::FileFacts {
                format: "FLAC".into(),
                codec: "FLAC".into(),
                lossless: true,
                khz: Some(44.1),
                bits: Some(16),
                kbps: None,
                size_bytes: Some(30 * MB),
            },
            upload_speed: 0,
            free_slot: true,
            queue: 0,
            length,
        };
        let (agrees, silent) = (listed("agrees", Some(298)), listed("silent", None));
        cache.certify_listed(&album, &agrees).await?;
        cache.certify_listed(&album, &silent).await?;
        assert!(cache.length_agreed(&album, &agrees.source_ref()).await?);
        assert!(
            !cache.length_agreed(&album, &silent.source_ref()).await?,
            "no length, no agreement"
        );
        cache.certify(&album, &agrees.source_ref()).await?;
        assert!(
            cache.length_agreed(&album, &agrees.source_ref()).await?,
            "a plain acceptance later does not take the length back"
        );
        Ok(())
    }

    /// Two files may be offered for one id; accepting one is not accepting the other, and a
    /// different length of the same id (the drum edit) never inherits the acceptance.
    #[tokio::test]
    async fn a_certified_copy_serves_only_the_file_and_recording_it_was_accepted_for() -> Result<()> {
        let db = Db::memory()?;
        db.migrate(&crate::MIGRATIONS)?;
        let (album, edit, unknown) = (recording(Some(298)), recording(Some(216)), recording(None));
        let file = |peer: &str| SourceRef {
            user: peer.into(),
            path: "The xx\\Coexist\\02 - Shelter.flac".into(),
            size: 30 * MB,
        };
        let (first, second) = (file("first"), file("second"));
        db.call({
            let (album, first) = (album.clone(), first.clone());
            move |c| certify_source(c, &album, &first, false)
        })
        .await?;
        let asked = |track: Track, source: SourceRef| {
            let db = db.clone();
            async move { db.call(move |c| source_certified(c, &track, &source)).await }
        };
        assert!(asked(album.clone(), first.clone()).await?);
        assert!(!asked(album, second).await?, "another peer's identical file");
        assert!(!asked(edit, first.clone()).await?, "another length of the same id");
        assert!(!asked(unknown, first).await?, "a track with no length");
        Ok(())
    }

    /// LUL2-35's duration cases on the cache: a search result the listener picked for a song the
    /// catalog has no length for is accepted as exactly that file and recording, and a wrong edit
    /// or remix of the same id whose length is missing never inherits another recording's file.
    #[tokio::test]
    async fn a_lengthless_recording_is_certified_for_its_own_file_and_never_shares_one() -> Result<()> {
        let db = Db::memory()?;
        db.migrate(&crate::MIGRATIONS)?;
        let (album, unknown) = (recording(Some(298)), recording(None));
        let (exact, other) = (
            SourceRef {
                user: "peer".into(),
                path: "xx\\Shelter.flac".into(),
                size: 30 * MB,
            },
            SourceRef {
                user: "peer".into(),
                path: "xx\\Shelter (remix).flac".into(),
                size: 20 * MB,
            },
        );
        let cache = Cache::new(db, Status::new(lull_core::events::Bus::new()), std::env::temp_dir(), 0);
        cache.certify(&unknown, &exact).await?;
        assert!(
            cache.certified(&unknown, &exact).await?,
            "the exact file picked for the lengthless song"
        );
        assert!(
            !cache.certified(&album, &exact).await?,
            "a recording with a length never inherits it"
        );
        cache.certify(&album, &other).await?;
        assert!(
            !cache.certified(&unknown, &other).await?,
            "a lengthless remix is not the album's file"
        );
        Ok(())
    }

    /// A listener's "no" about a copy is about the recording they heard and the exact file
    /// (path and size): another recording of the same id keeps its evidence and the cached file
    /// with it; the file goes, through the cache's own removal, only when no recording holds it.
    #[tokio::test]
    async fn refusing_a_copy_forgets_only_the_recording_that_was_refused() -> Result<()> {
        let db = Db::memory()?;
        db.migrate(&crate::MIGRATIONS)?;
        let (album, edit) = (recording(Some(298)), recording(Some(216)));
        let dir = std::env::temp_dir().join(format!("lull-refuse-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| Error::internal(e.to_string()))?;
        let on_disk = dir.join("shelter.flac");
        tokio::fs::write(&on_disk, vec![1u8; 4096])
            .await
            .map_err(|e| Error::internal(e.to_string()))?;
        let file = SourceRef {
            user: "peer".into(),
            path: "The xx\\Coexist\\02 - Shelter.flac".into(),
            size: 4096,
        };
        let cache = Cache::new(
            db.clone(),
            Status::new(lull_core::events::Bus::new()),
            dir.clone(),
            u64::MAX / 2,
        );
        db.call({
            let (file, local) = (file.clone(), on_disk.to_string_lossy().into_owned());
            move |c| {
                c.execute(
                    "INSERT INTO soulseek_files (track_id, user, remote_path, size, local_path, complete, used_at)
                     VALUES ('t-shelter', ?1, ?2, ?3, ?4, 1, 0)",
                    params![file.user, file.path, file.size as i64, local],
                )?;
                Ok(())
            }
        })
        .await?;
        cache.certify(&album, &file).await?;
        cache.certify(&edit, &file).await?;
        assert!(
            cache.certified(&album, &file).await?,
            "the album's evidence is there to refuse"
        );
        assert!(cache.certified(&edit, &file).await?, "and so is the edit's");

        let another_size = SourceRef {
            size: 8192,
            ..file.clone()
        };
        cache.refuse(&album, &another_size).await?;
        assert!(
            cache.certified(&album, &file).await?,
            "another size of the path is another file"
        );

        cache.refuse(&album, &file).await?;
        assert!(!cache.certified(&album, &file).await?, "the refused recording");
        assert!(cache.certified(&edit, &file).await?, "another recording of the id");
        assert!(on_disk.exists(), "the other recording still has its file");

        cache.refuse(&edit, &file).await?;
        assert!(!on_disk.exists(), "no recording holds the file any more");
        let rows = db
            .call(|c| Ok(c.query_row("SELECT COUNT(*) FROM soulseek_files", [], |r| r.get::<_, i64>(0))?))
            .await?;
        assert_eq!(rows, 0, "and the cache no longer tracks it");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(())
    }

    /// A refusal that cannot unlink the file keeps the tracked row (the file is still there to
    /// evict later), and one made while a play holds the song leaves file and row alone; once the
    /// hold ends the same refusal removes it.
    #[tokio::test]
    async fn a_refusal_keeps_a_file_it_cannot_remove_or_a_play_or_reader_holds() -> Result<()> {
        let db = Db::memory()?;
        db.migrate(&crate::MIGRATIONS)?;
        let album = recording(Some(298));
        let dir = std::env::temp_dir().join(format!("lull-refuse-held-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| Error::internal(e.to_string()))?;
        let on_disk = dir.join("shelter.flac");
        tokio::fs::write(&on_disk, vec![1u8; 4096])
            .await
            .map_err(|e| Error::internal(e.to_string()))?;
        let file = SourceRef {
            user: "peer".into(),
            path: "The xx\\Coexist\\02 - Shelter.flac".into(),
            size: 4096,
        };
        let cache = Cache::new(
            db.clone(),
            Status::new(lull_core::events::Bus::new()),
            dir.clone(),
            u64::MAX / 2,
        );
        let rows = || {
            let db = db.clone();
            async move {
                db.call(|c| Ok(c.query_row("SELECT COUNT(*) FROM soulseek_files", [], |r| r.get::<_, i64>(0))?))
                    .await
            }
        };
        let track_id = album.id.as_str().to_owned();
        db.call({
            let (file, local, track_id) = (file.clone(), on_disk.to_string_lossy().into_owned(), track_id);
            move |c| {
                c.execute(
                    "INSERT INTO soulseek_files (track_id, user, remote_path, size, local_path, complete, used_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 1, 0)",
                    params![track_id, file.user, file.path, file.size as i64, local],
                )?;
                Ok(())
            }
        })
        .await?;
        cache.certify(&album, &file).await?;

        let hold = cache.pin(&album.id);
        cache.refuse(&album, &file).await?;
        assert!(on_disk.exists(), "a playing song's file is not removed");
        assert_eq!(rows().await?, 1, "and stays tracked");
        drop(hold);

        // Another release's fetch holds the very file: it stays, tracked, whatever this song's
        // evidence says, until the last reader lets go.
        let reader = cache.hold_file(&on_disk);
        cache.refuse(&album, &file).await?;
        assert!(on_disk.exists(), "a file a fetch holds is not removed");
        assert_eq!(rows().await?, 1, "and stays tracked");
        drop(reader);
        cache.certify(&album, &file).await?;

        // A directory where the file should be: the unlink fails.
        tokio::fs::remove_file(&on_disk)
            .await
            .map_err(|e| Error::internal(e.to_string()))?;
        tokio::fs::create_dir_all(on_disk.join("inside"))
            .await
            .map_err(|e| Error::internal(e.to_string()))?;
        cache.certify(&album, &file).await?;
        assert!(
            cache.refuse(&album, &file).await.is_err(),
            "the failed unlink is reported"
        );
        assert_eq!(rows().await?, 1, "and the row stays");
        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(())
    }
    /// A file is unlinked and its row retired in two steps: a write that put the file back in
    /// between keeps its row and evidence, and the row of a file that stays gone is removed.
    #[tokio::test]
    async fn retiring_a_row_leaves_the_row_of_a_write_that_replaced_the_file() -> Result<()> {
        let db = Db::memory()?;
        db.migrate(&crate::MIGRATIONS)?;
        let album = recording(Some(298));
        let dir = std::env::temp_dir().join(format!("lull-retire-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| Error::internal(e.to_string()))?;
        let on_disk = dir.join("shelter.flac");
        let file = SourceRef {
            user: "peer".into(),
            path: "The xx\\Coexist\\02 - Shelter.flac".into(),
            size: 4096,
        };
        let cache = Cache::new(
            db.clone(),
            Status::new(lull_core::events::Bus::new()),
            dir.clone(),
            u64::MAX / 2,
        );
        db.call({
            let (file, local, id) = (
                file.clone(),
                on_disk.to_string_lossy().into_owned(),
                album.id.as_str().to_owned(),
            );
            move |c| {
                c.execute(
                    "INSERT INTO soulseek_files (track_id, user, remote_path, size, local_path, complete, used_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 1, 0)",
                    params![id, file.user, file.path, file.size as i64, local],
                )?;
                Ok(())
            }
        })
        .await?;
        cache.certify(&album, &file).await?;
        let entry = cache
            .entries_for(&album.id)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| Error::internal("no row"))?;

        std::fs::write(&on_disk, [1u8; 64]).map_err(|e| Error::internal(e.to_string()))?;
        cache.retire(&entry).await?;
        assert!(
            cache.certified(&album, &file).await?,
            "a file is there again: its row stays"
        );
        assert_eq!(cache.entries_for(&album.id).await?.len(), 1);

        std::fs::remove_file(&on_disk).map_err(|e| Error::internal(e.to_string()))?;
        cache.retire(&entry).await?;
        assert!(
            !cache.certified(&album, &file).await?,
            "the file stayed gone: evidence goes"
        );
        assert!(cache.entries_for(&album.id).await?.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// LUL2-49 round 14: writers (evictions and refusals unlink; a finished transfer writes the file
    /// again) racing readers. A reader that holds a file it found on disk finds it there to the end of
    /// its hold: the hold check and the unlink are one step under the files' lock.
    #[test]
    fn writers_never_unlink_a_file_a_reader_holds_while_they_race() -> Result<()> {
        let db = Db::memory()?;
        let dir = std::env::temp_dir().join(format!("lull-hold-race-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| Error::internal(e.to_string()))?;
        let on_disk = dir.join("shared.flac");
        let cache = Cache::new(
            db,
            Status::new(lull_core::events::Bus::new()),
            dir.clone(),
            u64::MAX / 2,
        );
        let done = std::sync::atomic::AtomicBool::new(false);
        let (cache, done, on_disk) = (&cache, &done, &on_disk);
        let torn = std::thread::scope(|scope| {
            let writers: Vec<_> = (0..3)
                .map(|_| {
                    scope.spawn(move || {
                        while !done.load(std::sync::atomic::Ordering::Relaxed) {
                            let _ = std::fs::write(on_disk, [1u8; 64]);
                            let _ = cache.unlink_unless_held(on_disk);
                        }
                    })
                })
                .collect();
            let readers: Vec<_> = (0..3)
                .map(|_| {
                    scope.spawn(move || {
                        let mut torn = 0u32;
                        for _ in 0..4000 {
                            let hold = cache.hold_file(on_disk);
                            if on_disk.exists() {
                                for _ in 0..50 {
                                    if !on_disk.exists() {
                                        torn += 1;
                                    }
                                    std::thread::yield_now();
                                }
                            }
                            drop(hold);
                        }
                        torn
                    })
                })
                .collect();
            let torn: u32 = readers.into_iter().map(|r| r.join().unwrap_or(u32::MAX)).sum();
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            for w in writers {
                let _ = w.join();
            }
            torn
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(torn, 0, "a held file went missing under its reader");
        Ok(())
    }
}
