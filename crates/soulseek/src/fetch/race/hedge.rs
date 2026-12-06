//! A song's start, hedged (ADR-0019): the copy chosen is asked as ever, and while no peer has
//! sent a byte, the next copy that passes the streaming minimum is asked `HEDGE_AFTER` after the
//! latest request went out, up to `IN_FLIGHT` at once, each from a distinct peer. The first byte wins: the other asks are
//! cancelled at once (a sending one counts against its peer's day, `lanes.rs`), and the winner's
//! running leg goes to `Fetcher::legs`, as the race's does. Each ask keeps the first-byte timeout.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use lull_core::model::SourceRef;
use lull_core::youtube;
use tokio::sync::watch;

use super::super::lanes::{Claim, Priority};
use super::super::{FailedPeer, Fetch, Fetcher, MAX_ATTEMPTS, Status, Stop, stopped};
use super::{Counts, Lane, LaneEnd, Mode, Skipped, Winner};
use crate::cache::FileHold;
use crate::policy;
use crate::sources::Source;

/// A second peer is asked when the first has sent nothing this long: a little over the median
/// time real peers took to send (ADR-0018's measurements), so about half of starts ask one.
const HEDGE_AFTER: Duration = Duration::from_secs(2);
/// Asks at once, across the start.
const IN_FLIGHT: usize = 3;

/// The asks' requests so far: how many were made or refused, and when the latest was made. The
/// next hedge counts from a request slskd made, not from the moment lull chose the copy (making
/// room and opening the file come first).
type Requests = watch::Sender<(usize, Option<tokio::time::Instant>)>;

/// How a hedged start ended.
pub(in super::super) enum Hedged {
    /// A copy sent its first byte.
    Won(Box<Winner>),
    /// A copy matching vouched for lay finished in the cache: the start serves that file, held
    /// since the hedge found it, asking nobody.
    Finished(Box<(Source, PathBuf, FileHold)>),
    /// Every ask gave way.
    Gave,
}

/// How one ask ended.
enum Asked {
    /// Its first byte came.
    Sent(Box<Lane>),
    /// It gave way: no byte in time, refused or dropped.
    Gave(Box<Source>, String),
    /// The copy is in use by another fetch and nobody failed: it is passed over.
    Passed(Box<Source>),
    /// The copy lay finished in the cache: this ends the hedge as `Hedged::Finished`.
    Here(Box<(Source, PathBuf, FileHold)>),
    /// Another ask won first.
    Over,
}

impl Fetcher {
    /// Starts the song on `first` (claimed), hedged with the next copies while none sends.
    /// Every peer asked joins `tried`. Each ask counts in `asks`, except one let go because
    /// another sent first: it didn't fail, so it leaves the song its fallbacks. None: every ask
    /// gave way, each recorded in the fetch's failed peers.
    pub(in super::super) async fn hedge(
        &self,
        f: &Fetch,
        first: Source,
        claim: Claim,
        tried: &mut Vec<SourceRef>,
        asks: &mut usize,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<Hedged, Stop> {
        let began = Instant::now();
        let counts = Counts::default();
        let (over, _) = watch::channel(false);
        let (requests, mut requested) = watch::channel((0, None));
        let mut dispatched = 1;
        let mut asking = vec![first.clone()];
        self.show_asking(f, &asking, true);
        let mut flying = FuturesUnordered::new();
        flying.push(self.ask_peer(
            f,
            first,
            claim,
            Priority::Start,
            over.subscribe(),
            stop.clone(),
            &counts,
            &requests,
        ));
        let mut won: Option<Box<Lane>> = None;
        let mut error: Option<Stop> = None;
        // A finished copy turned up: it is handed back as `Hedged::Finished` and served as it is, so
        // no further ask is made and the asks still waiting are let go.
        let mut ready: Option<(Source, PathBuf, FileHold)> = None;
        loop {
            let (settled, latest) = *requested.borrow_and_update();
            // Every ask sent has its request made (or refused) before the next is considered.
            let hedge_at = latest.filter(|_| settled == dispatched).map(|at| at + HEDGE_AFTER);
            let may_hedge =
                won.is_none() && error.is_none() && ready.is_none() && flying.len() < IN_FLIGHT && *asks < MAX_ATTEMPTS;
            tokio::select! {
                done = flying.next() => match done {
                    None => break,
                    Some(Ok(Asked::Sent(lane))) if won.is_none() && error.is_none() => {
                        won = Some(lane);
                        over.send_replace(true);
                    }
                    // Two sent together, or the fetch is ending: this one didn't win.
                    Some(Ok(Asked::Sent(lane))) => self.cancel_lane(*lane, &counts, true).await,
                    Some(Ok(Asked::Gave(source, why))) => {
                        tracing::info!(peer = %source.user, reason = why, "a start's ask gave way");
                        asking.retain(|s| s.user != source.user);
                        self.update(f, |p| {
                            p.failed_peers.push(FailedPeer { peer: source.user.clone(), at: 0 });
                            p.error = Some(why);
                        });
                        self.show_asking(f, &asking, false);
                    }
                    Some(Ok(Asked::Passed(source))) => {
                        *asks = asks.saturating_sub(1);
                        asking.retain(|s| s.user != source.user);
                        self.show_asking(f, &asking, false);
                    }
                    Some(Ok(Asked::Here(found))) => {
                        *asks = asks.saturating_sub(1);
                        asking.retain(|s| s.user != found.0.user);
                        self.show_asking(f, &asking, false);
                        ready.get_or_insert(*found);
                        over.send_replace(true);
                    }
                    Some(Ok(Asked::Over)) => *asks = asks.saturating_sub(1),
                    Some(Err(stop)) => {
                        error.get_or_insert(stop);
                        over.send_replace(true);
                    }
                },
                _ = requested.changed() => {}
                () = sleep_until(hedge_at), if may_hedge => {
                    match self.hedge_candidate(f, tried, &asking) {
                        Some((source, claim)) => {
                            tried.push(source.source_ref());
                            *asks += 1;
                            dispatched += 1;
                            asking.push(source.clone());
                            self.show_asking(f, &asking, false);
                            let (hedge_over, hedge_stop) = (over.subscribe(), stop.clone());
                            flying.push(self.ask_peer(f, source, claim, Priority::Hedge, hedge_over, hedge_stop, &counts, &requests));
                        }
                        // None to hedge with now: look again in a while (a search may add some).
                        None => requests.send_modify(|(_, at)| *at = Some(tokio::time::Instant::now())),
                    }
                }
            }
        }
        self.update(f, |p| p.asking.clear());
        tracing::info!(
            asked = counts.asked.load(std::sync::atomic::Ordering::Relaxed),
            cancelled = counts.cancelled.load(std::sync::atomic::Ordering::Relaxed),
            winner = won.as_ref().map(|l| l.source.user.as_str()),
            took_ms = began.elapsed().as_millis() as u64,
            "a start's asks"
        );
        match (error, won) {
            (Some(e), won) => {
                if let Some(lane) = won {
                    self.cancel_lane(*lane, &counts, true).await;
                }
                Err(e)
            }
            (None, Some(lane)) => Ok(Hedged::Won(Box::new(lane.winner()))),
            (None, None) => Ok(ready.map_or(Hedged::Gave, |found| Hedged::Finished(Box::new(found)))),
        }
    }

    /// One ask: a lane of the hub's budget, the request, and its tending until the first byte.
    #[allow(clippy::too_many_arguments)]
    async fn ask_peer(
        &self,
        f: &Fetch,
        source: Source,
        claim: Claim,
        priority: Priority,
        mut over: watch::Receiver<bool>,
        mut stop: watch::Receiver<bool>,
        counts: &Counts,
        requests: &Requests,
    ) -> Result<Asked, Stop> {
        let permit = tokio::select! {
            permit = self.lanes.acquire(priority) => permit,
            _ = over.wait_for(|o| *o) => return Ok(Asked::Over),
            () = stopped(&mut stop) => return Err(Stop::Cancelled),
        };
        let user = source.user.clone();
        let opened = self.open_lane(f, source.clone(), claim, permit).await;
        requests.send_modify(|(settled, at)| {
            *settled += 1;
            if opened.is_ok() {
                *at = Some(tokio::time::Instant::now());
            }
        });
        let mut lane = match opened {
            Ok(lane) => lane,
            Err(Skipped::Peer(why)) => return Ok(Asked::Gave(Box::new(source), format!("{user}: {why}"))),
            Err(Skipped::Busy(_)) => return Ok(Asked::Passed(Box::new(source))),
            Err(Skipped::Race(stop)) => return Err(stop),
            Err(Skipped::Done(copy, path, hold)) => return Ok(Asked::Here(Box::new((*copy, path, hold)))),
        };
        counts.asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match self.tend(f, &mut lane, Mode::Hedge, &mut over, &mut stop).await {
            LaneEnd::Passed => Ok(Asked::Sent(Box::new(lane))),
            LaneEnd::Silent | LaneEnd::Slow => {
                let why = format!(
                    "{user} sent no byte in {} s",
                    self.rules.get().first_byte_timeout().as_secs()
                );
                self.cancel_lane(lane, counts, true).await;
                Ok(Asked::Gave(Box::new(source), why))
            }
            // The peer dropped the request: not lull's cancel.
            LaneEnd::Failed(why) => {
                self.cancel_lane(lane, counts, false).await;
                Ok(Asked::Gave(Box::new(source), why))
            }
            LaneEnd::Over => {
                self.cancel_lane(lane, counts, true).await;
                Ok(Asked::Over)
            }
            LaneEnd::Stopped => {
                self.cancel_lane(lane, counts, true).await;
                Err(Stop::Cancelled)
            }
        }
    }

    /// The next copy to hedge with, claimed: the first in the profile's order that passes the
    /// streaming minimum within its cap, from a peer not asked yet that may be raced (`polite`).
    /// While a copy whose length agrees is still being asked, no copy with none is hedged in: the
    /// ranking puts it last, and a quicker lengthless peer must not win over the agreeing one.
    /// Never searches or waits: the start's own choice (`next_source`) does.
    fn hedge_candidate(&self, f: &Fetch, tried: &[SourceRef], asking: &[Source]) -> Option<(Source, Claim)> {
        let duration = f.track.duration;
        let confirmed_asked = asking.iter().any(|s| !policy::lengthless(s, duration));
        let (copies, _) = self.untried(f, tried, &self.rules_of(f));
        copies
            .into_iter()
            .filter(|r| r.meets && !r.above_max)
            .filter(|r| !(confirmed_asked && policy::lengthless(&r.source, duration)))
            .filter(|r| !youtube::is_youtube(&r.source.source_ref()) && self.lanes.polite(&r.source.user))
            .find_map(|r| {
                let claim = self.lanes.claim(&r.source.user, &r.source.path)?;
                Some((r.source, claim))
            })
    }

    /// Shows the start waiting on the peers `asking`, the first asked first. `fresh`: the start
    /// begins, so the copy a reader had is no longer the one coming (`attempt`).
    fn show_asking(&self, f: &Fetch, asking: &[Source], fresh: bool) {
        self.update(f, |p| {
            p.asking = asking.iter().map(|s| s.user.clone()).collect();
            let Some(first) = asking.first() else {
                p.status = Status::Fallback;
                return;
            };
            if fresh {
                p.attempt += 1;
                p.ranges = Default::default();
                p.path = None;
                p.speed = 0;
                p.choices.clear();
                p.error = None;
            }
            p.below = !first.meets(&f.profile.minimum, f.track.duration);
            p.source = Some(first.clone());
            p.status = Status::Queued;
            p.queue_pos = None;
        });
    }
}

/// Sleeps until `at`; with none, for ever.
async fn sleep_until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}
