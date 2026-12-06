//! The better-copy race (ADR-0018): the mechanics beneath `Fetch`. Given rounds of candidate
//! copies (a quality band each, in the order to ask), it runs up to `LANES_PER_ROUND` lanes at
//! once, each a request to a distinct peer. A lane with no byte within the first-byte timeout
//! of its request (`Rules::first_byte_timeout`, 6 s unless the listener set another) gives its
//! place to the next candidate; one that has sent for `JUDGE_AFTER` passes when the
//! bytes of its last `JUDGE_WINDOW` are at least `OUTRUN` times what the song plays in that time
//! (lull's own count, never slskd's or the peer's figure); one that has sent for `SLOW_AFTER`
//! without passing gives way too. The first to pass wins and the others are cancelled at once,
//! their partial files forgotten. A round asks at most `ROUND_PEERS` peers; when it fails the
//! next (lower) round runs. When no round has a sender, one queue is kept.
//!
//! Of the settings it reads only the timeouts; `plan.rs` reads the device's preset and hands it
//! the rounds.
//! The winner's running leg goes to `Fetcher::legs`, which carries on and never asks again.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use lull_core::quality::Band;
use tokio::sync::watch;

use super::lanes::{Claim, Permit, Priority};
use crate::cache::FileHold;
use super::legs::{Copy, Leg, OpenError, Started, Watch, watch_leg};
use super::{Fetch, Fetcher, OUTRUN, POLL, SLOW_AFTER, Stop, reason, stopped};
use crate::slskd::{Phase, Transfer};
use crate::sources::Source;

mod hedge;
pub(super) use hedge::Hedged;

/// Lanes a round runs at once.
pub(super) const LANES_PER_ROUND: usize = 3;
/// Peers a round asks in all.
pub(super) const ROUND_PEERS: usize = 6;
/// A lane is judged once it has sent this long...
const JUDGE_AFTER: Duration = Duration::from_secs(3);
/// ...by the bytes of its last this long.
const JUDGE_WINDOW: Duration = Duration::from_secs(2);
/// How long a candidate another fetch has in use is waited for before it is passed over.
const BLOCKED_FOR: Duration = Duration::from_secs(12);
/// How often a lane's file is looked at.
const TICK: Duration = Duration::from_millis(250);

/// Candidates of one quality band, in the order to ask them.
pub(super) struct Round {
    pub band: Band,
    pub candidates: Vec<Source>,
    /// Every copy of the band, whoever its peer and whatever the lanes' limits: a finished copy in
    /// the cache asks nobody, so none of those limits applies to reusing it.
    pub cached: Vec<Source>,
}

/// What a race came to.
pub(super) enum Raced {
    /// A lane passed the gate.
    Won(Box<Winner>),
    /// No lane sent; one queue is kept (the shortest, at the best band tried).
    Kept(Box<Lane>),
    /// Nothing sent.
    Lost,
    /// A copy of the band whose turn it was lay finished in the cache: nobody was asked.
    Finished(Box<Source>, PathBuf, FileHold),
}

/// The copy that won: its source and what it has running.
pub(super) struct Winner {
    pub source: Source,
    pub started: Started,
}

/// What a race did, for its one log line.
#[derive(Default, Clone)]
pub(super) struct Report {
    pub bands: Vec<Band>,
    pub asked: usize,
    pub cancelled: usize,
    /// From the race's start to the winner passing the gate, or to its end without one.
    pub took: Duration,
    pub winner: Option<String>,
    /// The race's one line is written.
    pub said: bool,
}

#[derive(Default)]
struct Counts {
    won_at: Mutex<Option<Instant>>,
    asked: AtomicUsize,
    cancelled: AtomicUsize,
    /// A finished copy found at a band's entry or after a lane's claim, and its peer.
    finished: Mutex<Option<(Source, PathBuf, FileHold)>>,
}

/// One request to a peer, running.
pub(super) struct Lane {
    source: Source,
    copy: Copy,
    /// The file is this lane's own: no partial or finished copy was there to begin with, and
    /// nothing else uses it (the claim), so cancelling the lane forgets it.
    created: bool,
    claim: Claim,
    leg: Leg,
    t: Option<Transfer>,
    polled: Instant,
    asked: Instant,
    first_byte: Option<Instant>,
    /// What had arrived at each look, newest last: the gate counts over the last `JUDGE_WINDOW`.
    samples: VecDeque<(Instant, u64)>,
    /// The peer keeps the request queued (as slskd last said).
    queued: bool,
    /// Bytes a second the song plays at.
    needs: f64,
    /// The hub's lane budget; given back when the lane is kept as a queue.
    permit: Option<Permit>,
}

impl Lane {
    /// Whether the lane's own bytes of the last `JUDGE_WINDOW` outrun the song by `OUTRUN`.
    fn passes(&self, now: Instant) -> bool {
        let Some(first) = self.first_byte else {
            return false;
        };
        if now.duration_since(first) < JUDGE_AFTER {
            return false;
        }
        let before = self
            .samples
            .iter()
            .rev()
            .find(|(at, _)| now.duration_since(*at) >= JUDGE_WINDOW)
            .map_or(self.leg.start, |(_, front)| *front);
        let got = self.leg.front.saturating_sub(before);
        got as f64 >= OUTRUN * self.needs * JUDGE_WINDOW.as_secs_f64()
    }

    /// The lane as the copy that won, its leg running, for `legs` to carry on.
    fn winner(self) -> Winner {
        let Lane {
            source,
            copy,
            leg,
            claim,
            ..
        } = self;
        Winner {
            source,
            started: Started {
                copy,
                leg: Some(leg),
                claim: Some(claim),
            },
        }
    }

    fn sending_for(&self, now: Instant) -> Option<Duration> {
        self.first_byte.map(|at| now.duration_since(at))
    }

    fn sample(&mut self, now: Instant) {
        self.samples.push_back((now, self.leg.front));
        while self.samples.len() > 1 && now.duration_since(self.samples[1].0) >= JUDGE_WINDOW {
            self.samples.pop_front();
        }
    }
}

/// How a lane ended.
enum LaneEnd {
    /// It outran the song, or all of it arrived (a start's: its first byte came).
    Passed,
    /// No byte within the first-byte timeout.
    Silent,
    /// It sent for `SLOW_AFTER` without passing.
    Slow,
    Failed(String),
    /// The round was won elsewhere.
    Over,
    /// The fetch was stopped.
    Stopped,
}

/// How a lane is held to account.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// In a round: no byte within the first-byte timeout ends it.
    Round,
    /// The kept queue: it waits for its turn as long as the song plays.
    Kept,
    /// A song's start (`hedge`): its first byte wins; none within the first-byte timeout ends it.
    Hedge,
}

struct Ctx<'a> {
    candidates: Mutex<VecDeque<Source>>,
    left: AtomicUsize,
    over: watch::Sender<bool>,
    band: Band,
    priority: Priority,
    kept: &'a Mutex<Option<(Band, Box<Lane>)>>,
    counts: &'a Counts,
}

impl Ctx<'_> {
    /// The next candidate no lane or other fetch has, claimed. A candidate in use elsewhere waits
    /// its turn (the other race may let it go) for a while, then is passed over.
    async fn next(&self, fetcher: &Fetcher, f: &Fetch, over: &mut watch::Receiver<bool>) -> Option<(Source, Claim)> {
        let began = Instant::now();
        loop {
            if self.left.load(Ordering::Relaxed) == 0 || *over.borrow() {
                return None;
            }
            let held = fetcher.held_elsewhere(f);
            let blocked = {
                let mut queue = self.candidates.lock().ok()?;
                let found = queue.iter().enumerate().find_map(|(i, s)| {
                    if held.iter().any(|h| s.is(h)) {
                        return None;
                    }
                    fetcher.lanes.claim(&s.user, &s.path).map(|c| (i, c))
                });
                if let Some((i, claim)) = found {
                    let source = queue.remove(i)?;
                    self.left.fetch_sub(1, Ordering::Relaxed);
                    return Some((source, claim));
                }
                if queue.is_empty() {
                    return None;
                }
                began.elapsed() < BLOCKED_FOR
            };
            if !blocked {
                return None;
            }
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(200)) => {}
                _ = over.wait_for(|o| *o) => return None,
            }
        }
    }
}

impl Fetcher {
    /// Races the `rounds`, highest band first. `Won` hands the winner over; with none, `Kept` has
    /// the one queue to keep while the song plays (`wait_kept`).
    pub(super) async fn race_lanes(
        &self,
        f: &Fetch,
        rounds: Vec<Round>,
        priority: Priority,
        stop: &mut watch::Receiver<bool>,
        report: &mut Report,
    ) -> Result<Raced, Stop> {
        let began = Instant::now();
        let counts = Counts::default();
        let kept: Mutex<Option<(Band, Box<Lane>)>> = Mutex::new(None);
        let mut outcome: Result<Option<Lane>, Stop> = Ok(None);
        for round in rounds {
            report.bands.push(round.band);
            // Each band gets its turn at what already lies in the cache, highest first, so a
            // lower band's finished copy never ends a race a higher band is still entered in.
            let cached = round.cached.clone();
            match self.finished_in(f, &cached).await {
                Ok(None) => {}
                Ok(Some(found)) => {
                    if let Ok(mut at) = counts.finished.lock() {
                        *at = Some(found);
                    }
                    break;
                }
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            }
            match self.round(f, round, priority, &kept, &counts, stop).await {
                Ok(None) => {}
                other => {
                    outcome = other;
                    break;
                }
            }
            // A copy that finished while the band's lanes were asked is the band's too, before a
            // lower band is entered.
            if counts.finished.lock().is_ok_and(|found| found.is_none()) {
                match self.finished_in(f, &cached).await {
                    Ok(found) => {
                        if let (Some(found), Ok(mut at)) = (found, counts.finished.lock()) {
                            *at = Some(found);
                        }
                    }
                    Err(e) => {
                        outcome = Err(e);
                        break;
                    }
                }
            }
            if counts.finished.lock().is_ok_and(|found| found.is_some()) {
                break;
            }
        }
        let finished = counts.finished.lock().ok().and_then(|mut found| found.take());
        let kept = kept.into_inner().ok().flatten();
        let won_at = counts.won_at.lock().ok().and_then(|w| *w);
        let done = |report: &mut Report, counts: &Counts, to: Option<Instant>, winner: Option<String>| {
            report.asked = counts.asked.load(Ordering::Relaxed);
            report.cancelled = counts.cancelled.load(Ordering::Relaxed);
            report.took = to.unwrap_or_else(Instant::now).duration_since(began);
            report.winner = winner;
        };
        if let (Some((source, path, hold)), Ok(None)) = (finished, &outcome) {
            if let Some((_, lane)) = kept {
                self.cancel_lane(*lane, &counts, true).await;
            }
            done(report, &counts, None, Some(source.user.clone()));
            return Ok(Raced::Finished(Box::new(source), path, hold));
        }
        match outcome {
            Ok(Some(lane)) => {
                if let Some((_, lane)) = kept {
                    self.cancel_lane(*lane, &counts, true).await;
                }
                done(report, &counts, won_at, Some(lane.source.user.clone()));
                Ok(Raced::Won(Box::new(lane.winner())))
            }
            Ok(None) => {
                done(report, &counts, None, None);
                Ok(match kept {
                    Some((_, lane)) => Raced::Kept(lane),
                    None => Raced::Lost,
                })
            }
            Err(e) => {
                if let Some((_, lane)) = kept {
                    self.cancel_lane(*lane, &counts, true).await;
                }
                done(report, &counts, None, None);
                Err(e)
            }
        }
    }

    /// The first copy of the band's round that lies finished in the cache and that matching
    /// vouched for, best first. A cache that can't be read is the race's error, never a miss.
    async fn finished_in(&self, f: &Fetch, cached: &[Source]) -> Result<Option<(Source, PathBuf, FileHold)>, Stop> {
        for source in cached {
            if let Some((path, hold)) = self.finished_entry(f, source).await? {
                return Ok(Some((source.clone(), path, hold)));
            }
        }
        Ok(None)
    }

    /// One round: up to `LANES_PER_ROUND` lanes at once over `ROUND_PEERS` peers; the first lane
    /// to pass wins and the rest are cancelled together.
    async fn round(
        &self,
        f: &Fetch,
        round: Round,
        priority: Priority,
        kept: &Mutex<Option<(Band, Box<Lane>)>>,
        counts: &Counts,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<Option<Lane>, Stop> {
        let ctx = Ctx {
            candidates: Mutex::new(round.candidates.into()),
            left: AtomicUsize::new(ROUND_PEERS),
            over: watch::channel(false).0,
            band: round.band,
            priority,
            kept,
            counts,
        };
        let mut workers = FuturesUnordered::new();
        for _ in 0..LANES_PER_ROUND {
            workers.push(self.worker(f, &ctx, stop.clone()));
        }
        let mut won: Option<Lane> = None;
        let mut error: Option<Stop> = None;
        while let Some(done) = workers.next().await {
            match done {
                Ok(Some(lane)) if won.is_none() => {
                    if let Ok(mut at) = counts.won_at.lock() {
                        *at = Some(Instant::now());
                    }
                    won = Some(lane);
                    ctx.over.send_replace(true);
                }
                // Two lanes passed together: the second didn't win.
                Ok(Some(lane)) => self.cancel_lane(lane, counts, true).await,
                Ok(None) => {}
                Err(stop) => {
                    error.get_or_insert(stop);
                    ctx.over.send_replace(true);
                }
            }
        }
        match (error, won) {
            (Some(e), won) => {
                if let Some(lane) = won {
                    self.cancel_lane(lane, counts, true).await;
                }
                Err(e)
            }
            (None, won) => Ok(won),
        }
    }

    /// One lane's worker: asks the round's next candidate, tends it, and takes the next when it
    /// gives way, until the round is over or the candidates are. A lane is cancelled before its
    /// replacement is requested, so a peer count never overshoots for a moment.
    async fn worker(&self, f: &Fetch, ctx: &Ctx<'_>, mut stop: watch::Receiver<bool>) -> Result<Option<Lane>, Stop> {
        let mut over = ctx.over.subscribe();
        loop {
            if *over.borrow() {
                return Ok(None);
            }
            let Some((source, claim)) = ctx.next(self, f, &mut over).await else {
                return Ok(None);
            };
            let permit = tokio::select! {
                permit = self.lanes.acquire(ctx.priority) => permit,
                _ = over.wait_for(|o| *o) => return Ok(None),
                () = stopped(&mut stop) => return Err(Stop::Cancelled),
            };
            let mut lane = match self.open_lane(f, source, claim, permit).await {
                Ok(lane) => lane,
                Err(Skipped::Peer(why) | Skipped::Busy(why)) => {
                    tracing::debug!(why, "a lane's peer didn't take the request");
                    continue;
                }
                Err(Skipped::Race(stop)) => return Err(stop),
                Err(Skipped::Done(source, path, hold)) => {
                    if let Ok(mut found) = ctx.counts.finished.lock() {
                        found.get_or_insert((*source, path, hold));
                    }
                    ctx.over.send_replace(true);
                    return Ok(None);
                }
            };
            ctx.counts.asked.fetch_add(1, Ordering::Relaxed);
            match self.tend(f, &mut lane, Mode::Round, &mut over, &mut stop).await {
                LaneEnd::Passed => return Ok(Some(lane)),
                LaneEnd::Silent if lane.queued => self.keep_queue(lane, ctx).await,
                LaneEnd::Silent | LaneEnd::Slow => self.cancel_lane(lane, ctx.counts, true).await,
                // The peer dropped the request: not lull's cancel.
                LaneEnd::Failed(_) => self.cancel_lane(lane, ctx.counts, false).await,
                LaneEnd::Over => {
                    self.cancel_lane(lane, ctx.counts, true).await;
                    return Ok(None);
                }
                LaneEnd::Stopped => {
                    self.cancel_lane(lane, ctx.counts, true).await;
                    return Err(Stop::Cancelled);
                }
            }
        }
    }

    /// Requests `source`: room in the cache, lull's file for it, the first leg.
    async fn open_lane(&self, f: &Fetch, source: Source, claim: Claim, permit: Permit) -> Result<Lane, Skipped> {
        let failed = |e: lull_core::Error| Skipped::Race(Stop::Failed(reason(&e)));
        let copy_ref = source.source_ref();
        // A copy another transfer finished while this lane waited for its claim is reused as it
        // lies, vouched for or not: a lane never rewrites a finished file.
        if let Some((path, hold)) = self.finished_entry(f, &source).await.map_err(Skipped::Race)? {
            return Err(Skipped::Done(Box::new(source), path, hold));
        }
        if self
            .cache
            .finished(&f.track.id, &copy_ref)
            .await
            .map_err(failed)?
            .is_some()
        {
            return Err(Skipped::Peer("the copy is already here".into()));
        }
        let created = self
            .cache
            .partial(&f.track.id, &copy_ref)
            .await
            .map_err(failed)?
            .is_none();
        self.cache
            .make_room(source.size.saturating_mul(2))
            .await
            .map_err(failed)?;
        let copy = match self.open_copy(f, &source).await {
            Ok(copy) => copy,
            Err(OpenError::Busy(why)) => return Err(Skipped::Busy(why)),
            Err(OpenError::Failed(e)) => return Err(failed(e)),
        };
        let leg = match self
            .start_leg(&source, copy.ranges.next_missing(0, source.size).unwrap_or(0))
            .await
        {
            Ok(leg) => leg,
            Err(Ok(skip)) => {
                let why = match skip {
                    super::Skip::Stalled(r)
                    | super::Skip::Unavailable(r)
                    | super::Skip::Slow(r)
                    | super::Skip::Busy(r) => r,
                };
                self.forget_copy(&source, copy, created).await;
                return Err(Skipped::Peer(why));
            }
            Err(Err(stop)) => {
                self.forget_copy(&source, copy, created).await;
                return Err(Skipped::Race(stop));
            }
        };
        let needs = f
            .track
            .duration
            .or(source.length)
            .filter(|&d| d > 0)
            .map_or(0.0, |d| source.size as f64 / f64::from(d));
        let now = Instant::now();
        Ok(Lane {
            samples: VecDeque::from([(now, leg.front)]),
            source,
            copy,
            created,
            claim,
            leg,
            t: None,
            polled: now - POLL,
            asked: now,
            first_byte: None,
            queued: false,
            needs,
            permit: Some(permit),
        })
    }

    /// Watches a lane every `TICK` until it ends: its bytes are copied as they land (lull's own
    /// count), slskd is asked how it stands every `POLL`.
    async fn tend(
        &self,
        f: &Fetch,
        lane: &mut Lane,
        mode: Mode,
        over: &mut watch::Receiver<bool>,
        stop: &mut watch::Receiver<bool>,
    ) -> LaneEnd {
        let rules = self.rules.get();
        loop {
            tokio::select! {
                () = tokio::time::sleep(TICK) => {}
                _ = over.wait_for(|o| *o) => return LaneEnd::Over,
                () = stopped(stop) => return LaneEnd::Stopped,
            }
            if let Err(e) = self
                .copy_leg(&mut lane.copy, &mut lane.leg, super::legs::From::Own)
                .await
            {
                return LaneEnd::Failed(reason(&e));
            }
            let now = Instant::now();
            lane.sample(now);
            if lane.first_byte.is_none() && lane.leg.front > lane.leg.start {
                lane.first_byte = Some(now);
                if mode == Mode::Kept {
                    f.keeps_running.store(true, Ordering::Relaxed);
                }
                if mode == Mode::Hedge {
                    return LaneEnd::Passed;
                }
            }
            if lane.polled.elapsed() >= POLL {
                lane.polled = now;
                let t = match self.slskd.download(&lane.source.user, &lane.leg.id).await {
                    Ok(t) => t,
                    Err(e) => return LaneEnd::Failed(reason(&e)),
                };
                lane.queued = t.phase() == Phase::Queued;
                let watched = watch_leg(&mut lane.leg, &t, rules.stall_timeout(), Duration::MAX);
                lane.t = Some(t);
                match watched {
                    // All of it arrived: the lane has outrun the song.
                    Watch::Done => return LaneEnd::Passed,
                    Watch::Gone(_) => return LaneEnd::Failed(format!("{} dropped the request", lane.source.user)),
                    Watch::Running(..) => {}
                }
            }
            if lane.passes(now) {
                return LaneEnd::Passed;
            }
            if mode != Mode::Kept
                && lane.first_byte.is_none()
                && now.duration_since(lane.asked) > rules.first_byte_timeout()
            {
                return LaneEnd::Silent;
            }
            // The kept queue stays on as long as the song plays; a round's lane gives way.
            if mode == Mode::Round && lane.sending_for(now).is_some_and(|s| s >= SLOW_AFTER) {
                return LaneEnd::Slow;
            }
        }
    }

    /// A lane that gave way while queued at the peer: kept as the one queue when it is the best
    /// seen (the highest band, then the shortest), else cancelled.
    async fn keep_queue(&self, mut lane: Lane, ctx: &Ctx<'_>) {
        lane.permit = None;
        let rank = |band: Band, lane: &Lane| (band, std::cmp::Reverse(lane.source.queue));
        let loser = {
            let Ok(mut kept) = ctx.kept.lock() else {
                return self.cancel_lane(lane, ctx.counts, true).await;
            };
            match kept.take() {
                Some((band, old)) if rank(band, &old) >= rank(ctx.band, &lane) => {
                    *kept = Some((band, old));
                    Box::new(lane)
                }
                old => {
                    *kept = Some((ctx.band, Box::new(lane)));
                    match old {
                        Some((_, old)) => old,
                        None => return,
                    }
                }
            }
        };
        self.cancel_lane(*loser, ctx.counts, true).await;
    }

    /// The kept queue, while the song plays: it wins if it starts sending and passes the gate
    /// (a copy all here does too); once it has sent it runs on after the song ends, and a queue
    /// place never reached is left when the fetch stops.
    pub(super) async fn wait_kept(
        &self,
        f: &Fetch,
        mut lane: Lane,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<Winner, Stop> {
        let (_hold, mut over) = watch::channel(false);
        let counts = Counts::default();
        match self.tend(f, &mut lane, Mode::Kept, &mut over, stop).await {
            LaneEnd::Passed => Ok(lane.winner()),
            LaneEnd::Failed(why) => {
                self.cancel_lane(lane, &counts, false).await;
                Err(Stop::Failed(why))
            }
            LaneEnd::Stopped | LaneEnd::Silent | LaneEnd::Slow | LaneEnd::Over => {
                self.cancel_lane(lane, &counts, true).await;
                Err(Stop::Cancelled)
            }
        }
    }

    /// Cancels a lane's request and forgets what it brought: its partial file is deleted, never
    /// cached, when the file is the lane's own. `own`: lull cancelled it (not the peer dropping
    /// it); a peer cancelled that way while it was sending is counted against its day (`lanes`).
    async fn cancel_lane(&self, mut lane: Lane, counts: &Counts, own: bool) {
        let sent = lane.leg.front > lane.leg.start;
        self.end_leg(&lane.source, &mut lane.leg, lane.t.as_ref()).await;
        if sent && own {
            self.lanes.cancelled(&lane.source.user);
        }
        counts.cancelled.fetch_add(1, Ordering::Relaxed);
        self.forget_copy(&lane.source, lane.copy, lane.created).await;
    }

    /// Deletes lull's file for a copy nobody will play and its cache record, if any.
    async fn forget_copy(&self, source: &Source, copy: Copy, created: bool) {
        if !created {
            // A partial an earlier fetch left stays: it is its own.
            return;
        }
        let path = copy.path.clone();
        drop(copy);
        if let Err(e) = tokio::fs::remove_file(&path).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(error = %e, file = %path.display(), "removing a cancelled lane's file");
        }
        if let Err(e) = self.cache.forget(&source.source_ref()).await {
            tracing::debug!(error = %e, "forgetting a cancelled lane's copy");
        }
    }
}

/// Why a candidate wasn't raced.
enum Skipped {
    /// The peer refused or isn't there: the next candidate.
    Peer(String),
    /// The file is in use by another entry: this copy is passed over, its peer not blamed.
    Busy(String),
    /// Something that ends the race (slskd is down, the disk is full).
    Race(Stop),
    /// The copy lay finished in the cache: it wins as it is.
    Done(Box<Source>, PathBuf, FileHold),
}
