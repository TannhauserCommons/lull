//! What the better copy's race is for (ADR-0018): the one piece that reads the device's preset.
//! It orders the copies a song may switch to into rounds, a quality band each (`policy::better`,
//! from `StreamProfile::bands`), highest first and never the playing copy's band or lower, one
//! copy per peer (its best), the peers in the order lanes ask them. `race.rs` runs the rounds
//! and knows no settings. Here too is the better copy's fetch: plan, race, then the winner's legs.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Instant;

use tokio::sync::watch;

use super::lanes::Priority;
use super::race::{Raced, Report, Round};
use super::{Fetch, Fetcher, Patience, Skip, Status, Stop, key, reason, stopped};
use crate::budget::Lane as SearchLane;
use crate::policy::{self, Bar};
use crate::rules::Purpose;
use crate::sources::{Ranked, Source};

impl Fetcher {
    /// The copies a song playing `bar.playing` may switch to, by band, highest first: every known
    /// copy the preset allows (`policy::better`), best first in its band: one another fetch is
    /// writing keeps its place (the race waits its turn at the claim). Neither the lanes' politeness nor their one-copy-per-peer rule applies: they limit
    /// who is asked, and a copy already in the cache asks nobody.
    fn bands(&self, f: &Fetch, bar: &Bar) -> Vec<(lull_core::quality::Band, Vec<Ranked>)> {
        let rules = self.rules_of(f);
        let duration = f.track.duration;
        let known = self
            .sources
            .ordered_with(&f.track, &rules, Purpose::Stream, &f.evidence());
        let mut bands: Vec<(lull_core::quality::Band, Vec<Ranked>)> = Vec::new();
        for r in policy::better(&rules.stream, self.sources.preferred(), known, bar, duration) {
            let band = policy::band(&r.source, duration);
            match bands.last_mut() {
                Some((last, copies)) if *last == band => copies.push(r),
                _ => bands.push((band, vec![r])),
            }
        }
        bands
    }

    /// The rounds to race for a song playing `bar.playing`: the bands' copies (`bands`), highest
    /// band first, a round each, one copy per peer (its best), not a peer lull cancelled too often today.
    pub(super) fn rounds(&self, f: &Fetch, bar: &Bar) -> Vec<Round> {
        let mut peers: HashSet<String> = HashSet::new();
        let duration = f.track.duration;
        self.bands(f, bar)
            .into_iter()
            .flat_map(|(band, copies)| {
                // `copies` keeps the policy's order (best sound first), so a peer's first copy is its
                // best; lane readiness only orders who is asked, after that choice.
                let cached = copies.iter().map(|r| r.source.clone()).collect();
                let mut asked: Vec<Ranked> = copies
                    .into_iter()
                    .filter(|r| peers.insert(r.peer.clone()) && self.lanes.polite(&r.peer))
                    .collect();
                asked.sort_by(|a, b| lane_order(a, b, duration));
                band_rounds(band, asked, cached, duration)
            })
            .collect()
    }

    /// The better copy of the song playing (ADR-0018): its candidates are raced, and the winner's
    /// running leg carries on here to the end. Nothing of it touches the playing fetch. However
    /// the race ends, it leaves one line in the log (`said`).
    pub(super) async fn better_copy(
        &self,
        f: &Fetch,
        bar: &Bar,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<PathBuf, Stop> {
        let began = Instant::now();
        let mut report = Report::default();
        let result = self.raced_copy(f, bar, stop, &mut report, began).await;
        if !report.said {
            report.took = began.elapsed();
            self.said(f, &mut report);
        }
        result
    }

    async fn raced_copy(
        &self,
        f: &Fetch,
        bar: &Bar,
        stop: &mut watch::Receiver<bool>,
        report: &mut Report,
        began: Instant,
    ) -> Result<PathBuf, Stop> {
        let mut rounds = self.rounds(f, bar);
        if rounds.is_empty() {
            // Nothing known to switch to: one more search, behind the player's and preloads'.
            self.update(f, |p| p.status = Status::Finding);
            tokio::select! {
                r = self.searches.resolve_again_since(&f.track, SearchLane::Prefetch, f.opened) => {
                    r.map_err(|e| Stop::Failed(reason(&e)))?;
                }
                () = stopped(stop) => return Err(Stop::Cancelled),
            }
            rounds = self.rounds(f, bar);
        }
        if rounds.is_empty() {
            self.stays(f, "no better copy turned up");
            return Err(Stop::Failed("no better copy than the one playing turned up".into()));
        }
        let peers = rounds.iter().map(|r| r.candidates.len()).sum();
        self.update(f, |p| {
            p.status = Status::Finding;
            p.peers_found = peers;
        });
        let winner = match self.race_lanes(f, rounds, Priority::Race, stop, report).await? {
            Raced::Won(winner) => *winner,
            Raced::Kept(lane) => {
                self.stays(
                    f,
                    &format!("no better copy sent in time ({}); a queue is kept", report.summary()),
                );
                let kept = self.wait_kept(f, *lane, stop).await;
                report.took = began.elapsed();
                report.winner = kept.as_ref().ok().map(|w| w.source.user.clone());
                self.said(f, report);
                kept?
            }
            Raced::Finished(source, path, hold) => {
                self.publish_finished(f, &source, &path);
                drop(hold);
                report.winner = Some(source.user.clone());
                self.said(f, report);
                f.won.store(true, Ordering::Relaxed);
                return Ok(path);
            }
            Raced::Lost => {
                self.stays(f, &format!("no better copy sent in time ({})", report.summary()));
                self.said(f, report);
                return Err(Stop::Failed("no better copy sent in time".into()));
            }
        };
        if !report.said {
            self.said(f, report);
        }
        f.won.store(true, Ordering::Relaxed);
        let attempt = f.now().attempt + 1;
        let source = winner.source.clone();
        match self
            .legs(
                f,
                attempt,
                &source,
                0.0,
                Patience::Patient,
                Some(winner.started),
                None,
                stop,
            )
            .await
        {
            Ok(path) => Ok(path),
            Err(Ok(Skip::Stalled(why) | Skip::Unavailable(why) | Skip::Slow(why) | Skip::Busy(why))) => {
                Err(Stop::Failed(why))
            }
            Err(Err(stop)) => Err(stop),
        }
    }

    /// The playing job says why the song stays on its copy (Activity shows it).
    fn stays(&self, f: &Fetch, why: &str) {
        if let Some(live) = self.playing_in(&key(f)) {
            let note = format!("Stays on this copy: {why}");
            self.update(&live, |p| p.note = Some(note));
        }
    }

    /// The one line a race leaves in the log.
    fn said(&self, f: &Fetch, report: &mut Report) {
        report.said = true;
        tracing::info!(
            track = %f.track.id,
            job = f.job_id,
            bands = ?report.bands,
            lanes = report.asked,
            winner = report.winner.as_deref().unwrap_or("none"),
            secs = report.took.as_secs_f32(),
            cancels = report.cancelled,
            "better-copy race"
        );
    }
}

impl Report {
    /// "asked 6 peers for lossless, high lossy": for a note.
    fn summary(&self) -> String {
        let bands: Vec<String> = self.bands.iter().map(|b| format!("{b:?}")).collect();
        format!("asked {} peers: {}", self.asked, bands.join(", "))
    }
}

/// A band's rounds: the copies whose length agrees race first, and the copies with none only
/// after them, so a quicker lengthless lane never wins a round a confirmed copy was entered in.
/// The band's finished copies (`cached`) follow their own tier: a finished copy with no length is
/// judged only in the round that has none, so it never ends the round a confirmed copy is in.
fn band_rounds(
    band: lull_core::quality::Band,
    asked: Vec<Ranked>,
    cached: Vec<Source>,
    duration: Option<u32>,
) -> Vec<Round> {
    let (lengthless, confirmed): (Vec<Ranked>, Vec<Ranked>) =
        asked.into_iter().partition(|r| policy::lengthless(&r.source, duration));
    let (later, first): (Vec<Source>, Vec<Source>) = cached.into_iter().partition(|s| policy::lengthless(s, duration));
    let candidates = |copies: Vec<Ranked>| copies.into_iter().map(|r| r.source).collect::<Vec<_>>();
    // A tier with finished copies but no peer to ask still gets its round: its finished copy is
    // judged after the confirmed tier's lanes, never before them.
    let tiers = [(candidates(confirmed), first), (candidates(lengthless), later)];
    tiers
        .into_iter()
        .filter(|(candidates, cached)| !candidates.is_empty() || !cached.is_empty())
        .map(|(candidates, cached)| Round {
            band,
            candidates,
            cached,
        })
        .collect()
}

/// The order lanes ask peers in: a free slot and no queue first, then the speed lull measured, then
/// what the peer reports, which only breaks ties (ADR-0015); a peer that stalled before goes last.
/// Who is asked first within a band: copies whose length agrees before a copy with none (the
/// ranking's own tier, which lane readiness never reverses), then the peers likeliest to send.
fn lane_order(a: &Ranked, b: &Ranked, duration: Option<u32>) -> std::cmp::Ordering {
    let measured = |r: &Ranked| if r.speed_measured { r.speed } else { 0.0 };
    let lengthless = |r: &Ranked| policy::lengthless(&r.source, duration);
    lengthless(a)
        .cmp(&lengthless(b))
        .then((a.stalled_before, !a.source.starts_promptly()).cmp(&(b.stalled_before, !b.source.starts_promptly())))
        .then(measured(b).total_cmp(&measured(a)))
        .then(b.source.upload_speed.cmp(&a.source.upload_speed))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy with no length is asked after a copy whose length agrees, though its peer is the
    /// faster and promptly serving one: the better-copy race keeps the ranking's length tier.
    #[test]
    fn a_lengthless_copy_is_asked_after_one_whose_length_agrees_however_ready_its_peer() {
        let mut confirmed = crate::sources::tests::ranked_copy("slow", "mp3", 320);
        confirmed.source.length = Some(200);
        confirmed.speed = 0.1;
        let mut lengthless = crate::sources::tests::ranked_copy("fast", "mp3", 320);
        lengthless.source.length = None;
        lengthless.speed = 9.0;
        lengthless.speed_measured = true;
        let mut asked = [lengthless, confirmed];
        asked.sort_by(|a, b| lane_order(a, b, Some(200)));
        assert_eq!(asked[0].peer, "slow", "the length-confirmed copy is asked first");
    }

    /// The lengthless copy is its own later round: a quicker lane of it cannot win the round the
    /// confirmed copy is in. A finished copy is judged in the round of its own length tier.
    #[test]
    fn a_lengthless_copy_races_in_a_round_after_the_confirmed_ones_of_its_band() {
        let mut confirmed = crate::sources::tests::ranked_copy("slow", "mp3", 320);
        confirmed.source.length = Some(200);
        let mut lengthless = crate::sources::tests::ranked_copy("fast", "mp3", 320);
        lengthless.source.length = None;
        let cached = vec![confirmed.source.clone(), lengthless.source.clone()];
        let rounds = band_rounds(
            lull_core::quality::Band::HighLossy,
            vec![confirmed, lengthless],
            cached,
            Some(200),
        );
        let users: Vec<Vec<&str>> = rounds
            .iter()
            .map(|r| r.candidates.iter().map(|c| c.user.as_str()).collect())
            .collect();
        assert_eq!(users, [vec!["slow"], vec!["fast"]]);
        let cached_users: Vec<Vec<&str>> = rounds
            .iter()
            .map(|r| r.cached.iter().map(|c| c.user.as_str()).collect())
            .collect();
        assert_eq!(cached_users, [vec!["slow"], vec!["fast"]]);
    }

    /// A finished copy with no length whose peer is not asked (a second copy of a peer already
    /// entered) is judged in the lengthless round, after the confirmed lane's round.
    #[test]
    fn a_finished_lengthless_copy_without_a_lane_waits_for_the_confirmed_round() {
        let mut confirmed = crate::sources::tests::ranked_copy("slow", "mp3", 320);
        confirmed.source.length = Some(200);
        let mut finished = crate::sources::tests::ranked_copy("slow", "mp3", 320);
        finished.source.path = "Music\\A\\B\\other.mp3".into();
        finished.source.length = None;
        let cached = vec![confirmed.source.clone(), finished.source.clone()];
        let rounds = band_rounds(lull_core::quality::Band::HighLossy, vec![confirmed], cached, Some(200));
        let shape: Vec<(usize, usize)> = rounds.iter().map(|r| (r.candidates.len(), r.cached.len())).collect();
        assert_eq!(shape, [(1, 1), (0, 1)]);
    }
}
