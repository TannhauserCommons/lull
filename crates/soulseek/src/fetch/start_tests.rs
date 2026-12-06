//! A song's start against the stand-in slskd (`fake_slskd`): which peers it asks, in what order,
//! and when its first byte comes.
//!
//! Real time, as the race's tests (ADR-0018): tokio's paused clock would fire every timeout at
//! once while lull waits on the stand-in's sockets. Every candidate copy is 2 MB for a 200 s song.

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
use tokio::time::Instant;

use super::{Fetch, Fetcher};
use crate::cache::Cache;
use crate::fake_slskd::{Answer, Behaviour, Fake, Peer};
use crate::peers::Peers;
use crate::rules::{Current, Rules};
use crate::search::Searches;
use crate::sources::Sources;

const SIZE: usize = 2_000_000;
/// 200 KB/s a 20 ms tick: well ahead of the song.
const FAST: usize = 4_096;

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
        id: TrackId("t-song".into()),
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

/// The song as a 320 MP3 on one of the peer's albums.
fn on(album: &str) -> String {
    format!("Music\\Artist\\{album}\\01 - Song.mp3")
}

/// A peer's own bytes for a path: different peers' files differ, as they do.
fn bytes_of(user: &str, path: &str) -> Vec<u8> {
    let seed = user
        .bytes()
        .chain(path.bytes())
        .fold(7u8, |a, b| a.wrapping_mul(31).wrapping_add(b));
    (0..SIZE).map(|i| seed.wrapping_add((i % 251) as u8)).collect()
}

/// A peer sharing `paths`, behaving `b`, its answer reporting `mbps` MB/s (the order ranking
/// gives peers nobody measured).
fn peer(user: &str, b: Behaviour, mbps: f64, paths: &[String]) -> Answer {
    let files: Vec<(&str, Option<u32>)> = paths.iter().map(|p| (p.as_str(), Some(320))).collect();
    Answer::new(user, b, &files).says((mbps * 1_000_000.0) as u64)
}

struct Hub {
    fake: Fake,
    fetcher: Fetcher,
}

impl Hub {
    /// The peers asked, in order, one entry a request.
    fn asked(&self) -> Vec<String> {
        self.fake.requests().into_iter().map(|r| r.user).collect()
    }
}

async fn hub(rules: Rules, answers: Vec<Answer>) -> Result<Hub> {
    hub_serving(rules, answers, &[]).await
}

/// A hub whose slskd stand-in also serves `(peer, path)` files that no search answers for, so a
/// peer listed later can be reached and contact with it shows in `asked`.
async fn hub_serving(rules: Rules, answers: Vec<Answer>, also: &[(&str, String)]) -> Result<Hub> {
    let mut files = HashMap::new();
    for a in &answers {
        for (path, _) in &a.files {
            files.insert(format!("{}|{path}", a.user), bytes_of(&a.user, path));
        }
    }
    for (user, path) in also {
        files.insert(format!("{user}|{path}"), bytes_of(user, path));
    }
    let unused = Peer {
        per_tick: FAST,
        overwrite: false,
        reported: None,
        settles: Duration::ZERO,
    };
    let fake = Fake::start_peers(files, unused, answers)
        .await
        .map_err(|e| Error::internal(e.to_string()))?;
    let db = lull_core::db::Db::memory()?;
    db.migrate(&crate::MIGRATIONS)?;
    let bus = Bus::new();
    let cache = Cache::new(db.clone(), Services::new(bus.clone()), fake.root.clone(), u64::MAX / 2);
    let peers = Peers::load(db.clone()).await?;
    let preferred = ["flac", "mp3", "opus", "ogg", "m4a"].map(String::from).to_vec();
    let sources = Sources::new(peers.clone(), preferred);
    let searches = Searches::new(fake.slskd.clone(), bus.clone(), db, sources.clone());
    let fetcher = Fetcher::new(
        fake.slskd.clone(),
        Arc::new(RwLock::new(fake.layout.clone())),
        cache,
        peers,
        sources,
        searches,
        bus,
        Current::from(rules),
        Arc::new(NoYoutube),
    );
    Ok(Hub { fake, fetcher })
}

/// Plays the song and waits for its first byte; how long that took from the play, or None by
/// `within`.
async fn first_byte(h: &Hub, within: Duration) -> Result<(Arc<Fetch>, Option<Duration>)> {
    let opened = Instant::now();
    let f = h.fetcher.play(track(), None).await?;
    while !f.now().ranges.has(0) {
        if opened.elapsed() > within {
            return Ok((f, None));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok((f, Some(opened.elapsed())))
}

#[tokio::test]
async fn a_peer_that_sent_nothing_is_not_asked_for_its_other_copies() -> Result<()> {
    let h = hub(
        Rules::default(),
        vec![
            peer("silent", Behaviour::Silent, 9.0, &[on("Album"), on("Best Of")]),
            peer("fast", Behaviour::Sends(FAST), 1.0, &[on("Album")]),
        ],
    )
    .await?;
    let (_f, at) = first_byte(&h, Duration::from_secs(20)).await?;
    assert!(at.is_some(), "the song started");
    assert_eq!(h.asked(), ["silent", "fast"], "the silent peer is asked once");
    Ok(())
}

#[tokio::test]
async fn a_silent_peer_gives_way_after_the_listeners_start_timeout() -> Result<()> {
    let rules = Rules {
        first_byte_timeout: 3,
        ..Rules::default()
    };
    let h = hub(
        rules,
        vec![
            peer("silent", Behaviour::Silent, 9.0, &[on("Album")]),
            peer("quiet", Behaviour::Silent, 5.0, &[on("Album")]),
            peer("hushed", Behaviour::Silent, 1.0, &[on("Album")]),
        ],
    )
    .await?;
    let _ = first_byte(&h, Duration::from_secs(6)).await?;
    let first = h.fake.requests().into_iter().next();
    let held = first
        .as_ref()
        .and_then(|r| r.ended.map(|e| e.duration_since(r.at).as_secs_f64()))
        .unwrap_or(f64::MAX);
    assert_eq!(first.map(|r| r.user).as_deref(), Some("silent"));
    assert!(
        (2.5..4.5).contains(&held),
        "the silent request was let go after {held:.1} s: the 3 s timeout, not the 6 s default"
    );
    Ok(())
}

#[tokio::test]
async fn a_start_whose_first_peer_sends_asks_no_other() -> Result<()> {
    let h = hub(
        Rules::default(),
        vec![
            peer("fast", Behaviour::Sends(FAST), 9.0, &[on("Album")]),
            peer("other", Behaviour::Sends(FAST), 1.0, &[on("Album")]),
        ],
    )
    .await?;
    let (_f, at) = first_byte(&h, Duration::from_secs(10)).await?;
    assert!(at.is_some(), "the song started");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(h.asked(), ["fast"]);
    Ok(())
}

#[tokio::test]
async fn a_silent_first_peer_is_hedged_after_two_seconds_and_let_go_when_the_second_sends() -> Result<()> {
    let h = hub(
        Rules::default(),
        vec![
            peer("silent", Behaviour::Silent, 9.0, &[on("Album")]),
            peer("fast", Behaviour::Sends(FAST), 1.0, &[on("Album")]),
        ],
    )
    .await?;
    let (f, at) = first_byte(&h, Duration::from_secs(10)).await?;
    let at = at.map_or(f64::MAX, |d| d.as_secs_f64());
    let r = h.fake.requests();
    assert_eq!(h.asked(), ["silent", "fast"]);
    let hedged = r[1].at.duration_since(r[0].at).as_secs_f64();
    assert!(
        (1.8..3.0).contains(&hedged),
        "the second peer was asked {hedged:.1} s after the first"
    );
    assert!(at < 4.5, "the song started {at:.1} s in");
    assert!(r[0].cancelled, "the silent ask is cancelled once the second sends");
    let p = f.now();
    assert_eq!(
        p.source.map(|s| s.user).as_deref(),
        Some("fast"),
        "the song plays the copy that sent"
    );
    assert!(
        p.failed_peers.is_empty(),
        "a peer let go because another won didn't fail"
    );
    Ok(())
}

#[tokio::test]
async fn a_start_asks_at_most_three_distinct_peers_at_once_and_five_in_all() -> Result<()> {
    let peers: Vec<Answer> = (0..7)
        .map(|i| {
            peer(
                &format!("silent{i}"),
                Behaviour::Silent,
                9.0 - f64::from(i),
                &[on("Album")],
            )
        })
        .collect();
    let h = hub(Rules::default(), peers).await?;
    let (f, at) = first_byte(&h, Duration::from_secs(25)).await?;
    assert!(at.is_none(), "no silent peer starts the song");
    let _ = tokio::time::timeout(Duration::from_secs(10), f.progress().wait_for(|p| p.ended())).await;
    let r = h.fake.requests();
    let mut users: Vec<&str> = r.iter().map(|q| q.user.as_str()).collect();
    assert_eq!(users.len(), 5, "MAX_ATTEMPTS asks in all: {users:?}");
    users.dedup();
    assert_eq!(users.len(), 5, "each a distinct peer");
    for q in &r {
        let flying = r
            .iter()
            .filter(|o| o.at <= q.at && o.ended.is_none_or(|e| e > q.at))
            .count();
        assert!(flying <= 3, "{flying} asks in flight when {} was asked", q.user);
    }
    Ok(())
}

#[tokio::test]
async fn a_peer_cancelled_three_times_today_is_not_asked_as_a_hedge() -> Result<()> {
    let h = hub(
        Rules::default(),
        vec![
            peer("silent", Behaviour::Silent, 9.0, &[on("Album")]),
            peer("tired", Behaviour::Sends(FAST), 5.0, &[on("Album")]),
            peer("fast", Behaviour::Sends(FAST), 1.0, &[on("Album")]),
        ],
    )
    .await?;
    for _ in 0..super::lanes::CANCELS_A_DAY {
        h.fetcher.lanes.cancelled("tired");
    }
    let (_f, at) = first_byte(&h, Duration::from_secs(10)).await?;
    assert!(at.is_some(), "the song started");
    assert_eq!(h.asked(), ["silent", "fast"]);
    Ok(())
}

#[tokio::test]
async fn an_ask_let_go_for_the_winner_leaves_the_song_its_fallbacks() -> Result<()> {
    let one = [on("Album")];
    let h = hub(
        Rules::default(),
        vec![
            peer("silent", Behaviour::Silent, 9.0, &one),
            peer("drops", Behaviour::Drops(FAST, 300_000), 8.0, &one),
            peer("quiet", Behaviour::Silent, 7.0, &one),
            peer("hushed", Behaviour::Silent, 6.0, &one),
            peer("mute", Behaviour::Silent, 5.0, &one),
            peer("fast", Behaviour::Sends(FAST), 1.0, &one),
        ],
    )
    .await?;
    let f = h.fetcher.play(track(), None).await?;
    let p = tokio::time::timeout(Duration::from_secs(40), f.progress().wait_for(|p| p.ended()))
        .await
        .map_err(|_| Error::internal("the fetch never ended"))?
        .map_err(|_| Error::internal("gone"))?
        .clone();
    assert_eq!(p.status, super::Status::Done, "{:?}; asked {:?}", p.error, h.asked());
    assert_eq!(p.source.map(|s| s.user).as_deref(), Some("fast"));
    Ok(())
}

/// Plays the song, and once its first byte is here a reader asks for the middle: how many
/// requests `user` got by the time the middle arrived (None: it never did).
async fn seek_to_the_middle(h: &Hub, user: &str) -> Result<Option<usize>> {
    let (f, at) = first_byte(h, Duration::from_secs(15)).await?;
    if at.is_none() {
        return Ok(None);
    }
    let middle = (SIZE / 2) as u64;
    let _waiting = f.ask_for(middle);
    let asked = Instant::now();
    while !f.now().ranges.has(middle) {
        if asked.elapsed() > Duration::from_secs(20) {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(Some(h.fake.requests_of(user).len()))
}

#[tokio::test]
async fn a_seek_the_running_leg_reaches_soon_keeps_the_leg() -> Result<()> {
    let h = hub(
        Rules::default(),
        vec![peer("fast", Behaviour::Sends(FAST), 9.0, &[on("Album")])],
    )
    .await?;
    assert_eq!(seek_to_the_middle(&h, "fast").await?, Some(1), "asked {:?}", h.asked());
    Ok(())
}

#[tokio::test]
async fn a_seek_right_after_a_hedged_start_keeps_the_winners_leg() -> Result<()> {
    let h = hub(
        Rules::default(),
        vec![
            peer("silent", Behaviour::Silent, 9.0, &[on("Album")]),
            peer("fast", Behaviour::Sends(FAST), 1.0, &[on("Album")]),
        ],
    )
    .await?;
    assert_eq!(seek_to_the_middle(&h, "fast").await?, Some(1), "asked {:?}", h.asked());
    Ok(())
}

#[tokio::test]
async fn a_seek_is_judged_on_the_bytes_that_came_not_on_slskds_early_average() -> Result<()> {
    // Early in a transfer slskd's averageSpeed lags far behind the bytes (seen on the hub: a peer
    // sending 2.6 MB/s was restarted for a seek a second in, and refused the new request).
    let h = hub(
        Rules::default(),
        vec![peer("fast", Behaviour::Sends(FAST), 9.0, &[on("Album")]).reports(20_000.0)],
    )
    .await?;
    assert_eq!(seek_to_the_middle(&h, "fast").await?, Some(1), "asked {:?}", h.asked());
    Ok(())
}

/// A fetch of the song that runs nothing: only what a hedged start's asks act on.
fn lone_fetch(h: &Hub) -> Arc<Fetch> {
    h.fetcher.new_fetch(
        track(),
        crate::rules::Purpose::Stream,
        super::Progress::new(super::Status::Finding),
        super::Want::default(),
        super::Slot::Live,
        &h.fetcher.rules.get().stream,
    )
}

/// The hedged start's one ask, against `user`'s copy of the song, as the start's order passes it.
async fn hedged_ask(h: &Hub, f: &Fetch, source: &super::Source) -> Result<(super::race::Hedged, Vec<SourceRef>)> {
    let claim = h
        .fetcher
        .lanes
        .claim(&source.user, &source.path)
        .ok_or_else(|| Error::internal("claimed already"))?;
    let mut tried = vec![source.source_ref()];
    let mut asks = 1;
    let (_stop_tx, mut stop) = tokio::sync::watch::channel(false);
    let won = h
        .fetcher
        .hedge(f, source.clone(), claim, &mut tried, &mut asks, &mut stop)
        .await
        .map_err(|_| Error::internal("the hedge stopped"))?;
    Ok((won, tried))
}

/// Hedging: a copy another transfer finished before the ask could open it is the song's already.
/// The ask fails no peer and the copy goes back for the start's own order, which serves it.
#[tokio::test]
async fn a_hedged_ask_that_meets_a_finished_copy_blames_no_peer_and_puts_it_back() -> Result<()> {
    let h = hub(
        Rules::default(),
        vec![peer("ready", Behaviour::Silent, 1.0, &[on("Album")])],
    )
    .await?;
    let f = lone_fetch(&h);
    let copy = SourceRef {
        user: "ready".into(),
        path: on("Album"),
        size: SIZE as u64,
    };
    let source = super::bare_source(&copy, Some(200)).ok_or_else(|| Error::internal("not audio"))?;
    let path = h.fake.root.join("finished.mp3");
    std::fs::write(&path, bytes_of("ready", &on("Album"))).map_err(|e| Error::internal(e.to_string()))?;
    h.fetcher
        .cache
        .record(crate::cache::Entry {
            track: f.track.id.clone(),
            source: copy.clone(),
            path,
            complete: true,
            used_at: 0,
            ranges: None,
        })
        .await?;
    h.fetcher.cache.certify(&f.track, &copy).await?;

    let (hedged, _) = hedged_ask(&h, &f, &source).await?;
    let super::race::Hedged::Finished(found) = hedged else {
        return Err(Error::internal(
            "the finished copy is handed back for the start to serve",
        ));
    };
    assert_eq!(found.0.source_ref(), copy, "the copy handed back is the finished one");
    // Between the hedge's find and the start's serve, the file is held: eviction cannot take it
    // while the start still has only the path.
    assert_eq!(h.fetcher.cache.holders(&found.1), 1, "the handed-back file is held");
    assert!(h.asked().is_empty(), "no request went to the peer: {:?}", h.asked());
    assert!(
        f.now().failed_peers.is_empty(),
        "no peer failed: {:?}",
        f.now().failed_peers
    );
    Ok(())
}

/// Hedging: a file another entry is playing is passed over, and its peer is not blamed.
#[tokio::test]
async fn a_hedged_ask_that_meets_a_busy_file_blames_no_peer() -> Result<()> {
    let h = hub(
        Rules::default(),
        vec![peer("busy", Behaviour::Silent, 1.0, &[on("Album")])],
    )
    .await?;
    let f = lone_fetch(&h);
    let copy = SourceRef {
        user: "busy".into(),
        path: on("Album"),
        size: SIZE as u64,
    };
    let source = super::bare_source(&copy, Some(200)).ok_or_else(|| Error::internal("not audio"))?;
    let path = h.fetcher.cache.copy_file(&copy).await?;
    let _reader = h.fetcher.cache.hold_file(&path);

    let (won, tried) = hedged_ask(&h, &f, &source).await?;
    assert!(matches!(won, super::race::Hedged::Gave));
    assert!(h.asked().is_empty(), "no request went to the peer: {:?}", h.asked());
    let p = f.now();
    assert!(p.failed_peers.is_empty(), "no peer failed: {:?}", p.failed_peers);
    assert!(p.error.is_none(), "and no error is shown: {:?}", p.error);
    assert_eq!(tried, [copy], "a busy copy is not asked again by this start");
    Ok(())
}

/// Local playback: a partial copy another entry is reading is not resumed either. Writing its missing
/// bytes into the file the reader holds would change a file under its Range body.
#[tokio::test]
async fn a_partial_copy_another_entry_reads_is_not_resumed() -> Result<()> {
    let h = hub(
        Rules::default(),
        vec![peer("busy", Behaviour::Silent, 1.0, &[on("Album")])],
    )
    .await?;
    let f = lone_fetch(&h);
    let copy = SourceRef {
        user: "busy".into(),
        path: on("Album"),
        size: SIZE as u64,
    };
    let source = super::bare_source(&copy, Some(200)).ok_or_else(|| Error::internal("not audio"))?;
    let path = h.fetcher.cache.copy_file(&copy).await?;
    std::fs::write(&path, [7u8; 1000]).map_err(|e| Error::internal(e.to_string()))?;
    h.fetcher
        .cache
        .record(crate::cache::Entry {
            track: f.track.id.clone(),
            source: copy.clone(),
            path: path.clone(),
            complete: false,
            used_at: 0,
            ranges: Some(crate::ranges::Ranges::front(1000)),
        })
        .await?;
    let _reader = h.fetcher.cache.hold_file(&path);

    let (won, tried) = hedged_ask(&h, &f, &source).await?;
    assert!(matches!(won, super::race::Hedged::Gave));
    assert!(h.asked().is_empty(), "no request went to the peer: {:?}", h.asked());
    assert!(f.now().failed_peers.is_empty(), "no peer failed");
    assert_eq!(tried, [copy], "a busy partial is not asked again by this start");
    assert_eq!(
        std::fs::read(&path).map_err(|e| Error::internal(e.to_string()))?,
        [7u8; 1000],
        "the reader's file is untouched"
    );
    Ok(())
}

/// Saving a named copy (peer, path and size): when that copy can't be had, the save fails. It
/// doesn't ask another peer for a substitute and then reject it.
#[tokio::test]
async fn a_save_whose_named_copy_drops_asks_no_other_peer() -> Result<()> {
    let one = [on("Album")];
    let h = hub(
        Rules::default(),
        vec![
            peer("named", Behaviour::Drops(FAST, 300_000), 9.0, &one),
            peer("other", Behaviour::Sends(FAST), 1.0, &one),
        ],
    )
    .await?;
    h.fetcher.searches.resolve(&track()).await?;
    let named = h
        .fetcher
        .sources
        .ordered(&track(), &h.fetcher.rules.get(), crate::rules::Purpose::Stream)
        .into_iter()
        .find(|r| r.source.user == "named")
        .ok_or_else(|| Error::internal("the named peer's copy is unknown"))?
        .source
        .source_ref();
    let saved = tokio::time::timeout(Duration::from_secs(40), async {
        h.fetcher.complete(track(), named).await.map(|(path, _hold)| path)
    })
    .await;
    assert!(matches!(saved, Ok(Err(_))), "the save fails: {saved:?}");
    assert_eq!(h.asked(), ["named"], "nobody else was asked");
    Ok(())
}

fn playing_copy(h: &Hub, f: &Fetch, user: &str) -> Result<SourceRef> {
    let copy = SourceRef {
        user: user.into(),
        path: on("Album"),
        size: SIZE as u64,
    };
    let source = super::bare_source(&copy, Some(200)).ok_or_else(|| Error::internal("not audio"))?;
    h.fetcher.update(f, |p| p.source = Some(source));
    Ok(copy)
}

/// A copy request names the job that offered it: the playing copy answers only its own job's
/// request, so a stale offer for the same file reads nothing of it (an adopted copy's later
/// reopens carry its own job).
#[tokio::test]
async fn a_copy_request_for_the_playing_source_must_name_the_playing_job() -> Result<()> {
    let h = hub(Rules::default(), vec![]).await?;
    let f = lone_fetch(&h);
    let copy = playing_copy(&h, &f, "peer")?;
    let (id, profile) = (f.track.id.clone(), f.profile.clone());
    assert!(h.fetcher.copy(&id, &profile, &copy, None, Some("job-stale")).is_err());
    assert!(h.fetcher.copy(&id, &profile, &copy, None, Some(&f.job_id)).is_ok());
    assert!(
        h.fetcher.copy(&id, &profile, &copy, None, None).is_ok(),
        "a caller with no offer"
    );
    assert!(!h.fetcher.offer_open(&id, &profile, Some("a"), &copy, "job-stale"));
    Ok(())
}

/// A save finds the player's better copy in the upgrade slot: it runs beside it and leaves the
/// offer where it is.
#[tokio::test]
async fn a_save_does_not_take_the_players_better_copy_slot() -> Result<()> {
    let h = hub(Rules::default(), vec![]).await?;
    let live = lone_fetch(&h);
    let offer = h.fetcher.new_fetch(
        track(),
        crate::rules::Purpose::Stream,
        super::Progress::new(super::Status::Finding),
        super::Want::default(),
        super::Slot::Upgrade,
        &live.profile,
    );
    let key = super::key(&live);
    let save = h.fetcher.start_save(
        track(),
        SourceRef {
            user: "peer".into(),
            path: on("Album"),
            size: SIZE as u64,
        },
    );
    let kept = h
        .fetcher
        .upgrade(&key)
        .ok_or_else(|| Error::internal("the offer is gone"))?;
    assert!(Arc::ptr_eq(&kept, &offer), "the save replaced the player's offer");
    assert!(
        h.fetcher.all().iter().any(|f| Arc::ptr_eq(f, &save)),
        "and the save is still a running job"
    );
    h.fetcher.cancel_fetch(&save);
    Ok(())
}

/// Another entry's opening takes the song's slot while an earlier entry still waits for a byte of
/// a different recording of the same id: that entry's fetch runs on beside, as for the same
/// recording; a finished one an entry still reads is found by its play; forgetting clears it.
#[tokio::test]
async fn an_entry_still_reading_keeps_its_fetch_whatever_recording_displaces_it() -> Result<()> {
    let h = hub(
        Rules::default(),
        vec![peer("p", Behaviour::Silent, 1.0, &[on("Album")])],
    )
    .await?;
    let profile = h.fetcher.rules.get().stream;
    let first = h
        .fetcher
        .stream_entry(
            track(),
            super::Opening {
                play: Some("a".into()),
                ..super::Opening::default()
            },
            &profile,
        )
        .await?;
    first.readers.store(1, std::sync::atomic::Ordering::Relaxed);
    let mut other = track();
    other.duration = Some(305);
    let second = h
        .fetcher
        .stream_entry(
            other,
            super::Opening {
                play: Some("b".into()),
                ..super::Opening::default()
            },
            &profile,
        )
        .await?;
    assert!(!Arc::ptr_eq(&first, &second));
    let key = super::key(&first);
    assert!(
        !first.now().ended(),
        "the first entry's fetch was cancelled: {:?}",
        first.now().status
    );
    let found = h
        .fetcher
        .by_play(&key, "a")
        .ok_or_else(|| Error::internal("entry a lost its fetch"))?;
    assert!(Arc::ptr_eq(&found, &first));
    h.fetcher.forget(&first);
    assert!(
        h.fetcher.by_play(&key, "a").is_none(),
        "forget clears the side list too"
    );
    h.fetcher.cancel_fetch(&second);
    h.fetcher.cancel_fetch(&first);
    Ok(())
}

/// The fetch that takes another's place (a hand-over after the race) carries every entry that
/// played through it: the owner and one that joined keep their own stop, and the last of them
/// ends the successor.
#[tokio::test]
async fn a_hand_over_carries_every_entry_of_the_fetch_it_replaces() -> Result<()> {
    let h = hub(Rules::default(), vec![]).await?;
    let (f, u) = (lone_fetch(&h), lone_fetch(&h));
    let _ = f.play.set("a".into());
    assert!(f.join_play("b"));
    h.fetcher.hand_over(&f, &u, "the race's winner");
    assert_eq!(u.plays(), ["a", "b"], "both entries play through the successor");
    assert!(matches!(u.release_play("a"), super::Release::Left));
    assert!(
        matches!(u.release_play("b"), super::Release::Last),
        "the last one ends it"
    );
    Ok(())
}

/// An entry is in one fetch's membership or the other's, never both and never neither: a
/// hand-over moves every entry and closes the fetch it replaces, and an adoption moves the
/// choosing entry alone, closing the old fetch only with its last entry. A stop looked up before
/// the move still reaches the entry's new fetch.
#[tokio::test]
async fn moving_entries_between_fetches_leaves_each_in_one_and_closes_the_emptied_one() -> Result<()> {
    let h = hub(Rules::default(), vec![]).await?;
    let (f, u) = (lone_fetch(&h), lone_fetch(&h));
    let _ = f.play.set("a".into());
    assert!(f.join_play("b"));
    assert!(u.take_entries(&f, Some("a")), "b still plays the old fetch");
    assert_eq!(u.plays(), ["a"]);
    assert_eq!(f.plays(), ["b"]);
    assert!(!f.closed(), "the old fetch keeps b");
    assert!(
        matches!(f.release_play("a"), super::Release::Absent),
        "a stop of a moved entry on the old fetch finds it absent, to be looked up again"
    );
    assert!(!u.take_entries(&f, Some("b")), "b was the last entry of the old fetch");
    assert!(f.plays().is_empty());
    assert!(f.closed(), "the emptied fetch takes no entry");
    assert!(!f.join_play("c"));
    assert_eq!(u.plays(), ["a", "b"]);

    let (from, to) = (lone_fetch(&h), lone_fetch(&h));
    let _ = from.play.set("x".into());
    assert!(from.join_play("y"));
    h.fetcher.hand_over(&from, &to, "the race's winner");
    assert_eq!(to.plays(), ["x", "y"]);
    assert!(from.plays().is_empty(), "no entry is in both fetches");
    assert!(from.closed());
    Ok(())
}

/// A second Stop of the entry whose stop already ended the transfer is nothing: the fetch is closed
/// and the entry no longer plays through it.
#[tokio::test]
async fn the_last_entrys_stop_happens_once() -> Result<()> {
    let h = hub(Rules::default(), vec![]).await?;
    let f = lone_fetch(&h);
    let _ = f.play.set("a".into());
    assert!(matches!(f.release_play("a"), super::Release::Last));
    assert!(
        matches!(f.release_play("a"), super::Release::Absent),
        "a repeat stops nothing"
    );
    assert!(!f.has_play("a"));
    assert!(
        !f.join_play("a"),
        "and the closed fetch takes no one, the stopped entry included"
    );
    Ok(())
}

/// One entry switching to the better copy takes only itself: the other entry of the song keeps the
/// copy it plays, its own Stop and its own job.
#[tokio::test]
async fn a_switch_moves_only_the_entry_that_made_it() -> Result<()> {
    let h = hub(Rules::default(), vec![]).await?;
    let stream = h.fetcher.rules.get().stream;
    let live = lone_fetch(&h);
    let _ = live.play.set("a".into());
    assert!(live.join_play("b"));
    let better = h.fetcher.new_fetch(
        track(),
        crate::rules::Purpose::Stream,
        super::Progress::new(super::Status::Finding),
        super::Want::default(),
        super::Slot::Upgrade,
        &stream,
    );
    let copy = playing_copy(&h, &better, "better")?;
    let switched = h.fetcher.adopt(
        &track().id,
        &stream,
        &copy,
        false,
        Some("a"),
        Some(better.job_id.as_str()),
    )?;
    assert_eq!(switched.plays(), ["a"], "only the choosing entry follows");
    assert_eq!(live.plays(), ["b"], "the other keeps the copy it plays");
    let still = h
        .fetcher
        .by_play(&(track().id, stream.clone()), "b")
        .ok_or_else(|| Error::internal("entry b lost its fetch"))?;
    assert_eq!(still.job_id, live.job_id, "entry b's controls act on its own job");
    assert!(matches!(still.release_play("b"), super::Release::Last));
    Ok(())
}

/// An accepted Ask answer stays valid for the byte requests that follow it: one that arrives before
/// the copy publishes its source, and one after a fallback moved the fetch to another peer, still
/// name the answered job. A stale job and a different copy are refused.
#[tokio::test]
async fn an_accepted_answer_reopens_before_its_source_and_after_a_fallback() -> Result<()> {
    let h = hub(Rules::default(), vec![]).await?;
    let stream = h.fetcher.rules.get().stream;
    let f = lone_fetch(&h);
    let _ = f.play.set("a".into());
    let asked = SourceRef {
        user: "asked".into(),
        path: on("Album"),
        size: SIZE as u64,
    };
    let _ = f.picked_copy.set(asked.clone());
    let _ = f.answers.set("the-asking-job".into());
    let id = track().id;
    assert!(
        h.fetcher.offer_open(&id, &stream, Some("a"), &asked, "the-asking-job"),
        "before any source publishes"
    );
    playing_copy(&h, &f, "fallback")?;
    assert!(
        h.fetcher.offer_open(&id, &stream, Some("a"), &asked, "the-asking-job"),
        "after a fallback to another peer"
    );
    assert!(!h.fetcher.offer_open(&id, &stream, Some("a"), &asked, "an-earlier-job"));
    let other = SourceRef {
        user: "other".into(),
        ..asked
    };
    assert!(!h.fetcher.offer_open(&id, &stream, Some("a"), &other, "the-asking-job"));
    Ok(())
}

/// A saved Ask pick keeps its job in the queue, but a reload or restart gives the entry a new play: with no
/// running fetch for that play there is no offer to answer, so the pick opens (as on the default branch). While
/// the asking play runs, a stale job is still refused.
#[tokio::test]
async fn an_ask_pick_restored_under_a_new_play_is_not_refused() -> Result<()> {
    let h = hub(Rules::default(), vec![]).await?;
    let stream = h.fetcher.rules.get().stream;
    let f = lone_fetch(&h);
    let _ = f.play.set("a".into());
    let asked = SourceRef {
        user: "asked".into(),
        path: on("Album"),
        size: SIZE as u64,
    };
    let _ = f.picked_copy.set(asked.clone());
    let _ = f.answers.set("the-asking-job".into());
    let id = track().id;
    assert!(
        !h.fetcher
            .offer_closed(&id, &stream, Some("a"), &asked, "the-asking-job")
    );
    assert!(
        h.fetcher
            .offer_closed(&id, &stream, Some("a"), &asked, "an-earlier-job")
    );
    assert!(
        !h.fetcher
            .offer_closed(&id, &stream, Some("restored"), &asked, "the-asking-job"),
        "a new play id after a reload has no offer to answer"
    );
    assert!(!h.fetcher.offer_closed(&id, &stream, None, &asked, "the-asking-job"));
    Ok(())
}

/// A late No from one entry that plays through a shared fetch stops that entry only: the other
/// keeps its transfer and its file, while the recording's refusal still holds for later choices.
#[tokio::test]
async fn a_late_no_from_one_entry_leaves_the_other_entrys_transfer() -> Result<()> {
    let h = hub(Rules::default(), vec![]).await?;
    let f = lone_fetch(&h);
    let _ = f.play.set("a".into());
    assert!(f.join_play("b"));
    let copy = playing_copy(&h, &f, "heard")?;
    h.fetcher
        .refused(&track(), &copy, Some((f.job_id.as_str(), Some("a"))))
        .await?;
    assert_eq!(f.plays(), ["b"], "only the entry that heard it stopped");
    assert!(
        !matches!(f.now().status, super::Status::Cancelled),
        "the other entry's transfer goes on"
    );
    assert!(h.fetcher.live(&(track().id, h.fetcher.rules.get().stream)).is_some());
    Ok(())
}

/// Hedging: a silent first ask and a hedge that finds its copy finished in the cache. The ready copy
/// is the start's own order's next turn: no third ask is made for it again and again, the waiting
/// ask is let go, and nobody is blamed.
#[tokio::test]
async fn a_finished_hedge_copy_ends_the_asking_and_is_left_to_the_start() -> Result<()> {
    let one = [on("Album")];
    let h = hub(
        Rules::default(),
        vec![
            peer("silent", Behaviour::Silent, 1.0, &one),
            peer("ready", Behaviour::Silent, 1.0, &one),
        ],
    )
    .await?;
    h.fetcher.searches.resolve(&track()).await?;
    let f = lone_fetch(&h);
    let [first, second] = ["silent", "ready"].map(|user| SourceRef {
        user: user.into(),
        path: on("Album"),
        size: SIZE as u64,
    });
    let path = h.fake.root.join("finished-hedge.mp3");
    std::fs::write(&path, bytes_of("ready", &on("Album"))).map_err(|e| Error::internal(e.to_string()))?;
    h.fetcher
        .cache
        .record(crate::cache::Entry {
            track: f.track.id.clone(),
            source: second.clone(),
            path,
            complete: true,
            used_at: 0,
            ranges: None,
        })
        .await?;
    h.fetcher.cache.certify(&f.track, &second).await?;
    let source = super::bare_source(&first, Some(200)).ok_or_else(|| Error::internal("not audio"))?;
    let (won, tried) = tokio::time::timeout(Duration::from_secs(20), hedged_ask(&h, &f, &source))
        .await
        .map_err(|_| Error::internal("the hedge never ended: the finished copy kept being asked"))??;
    let super::race::Hedged::Finished(found) = won else {
        return Err(Error::internal("the finished copy is handed back, not lost"));
    };
    assert_eq!(
        found.0.source_ref(),
        second,
        "the finished copy is handed back to the start"
    );
    assert!(tried.contains(&second), "the finished copy is not asked again");
    assert!(f.now().failed_peers.is_empty(), "no peer is blamed");
    Ok(())
}

/// A save that finds the live slot taken (a play installed it after the save chose its place) runs
/// beside it: the player's fetch stays the song's live one.
#[tokio::test]
async fn a_save_never_displaces_the_live_fetch_it_finds() -> Result<()> {
    let h = hub(Rules::default(), vec![]).await?;
    let stream = h.fetcher.rules.get().stream;
    let playing = lone_fetch(&h);
    let save = h.fetcher.new_fetch(
        track(),
        crate::rules::Purpose::Save,
        super::Progress::new(super::Status::Finding),
        super::Want::default(),
        super::Slot::Live,
        &stream,
    );
    let live = h
        .fetcher
        .live(&(track().id, stream))
        .ok_or_else(|| Error::internal("the song has no live fetch"))?;
    assert!(Arc::ptr_eq(&live, &playing), "the playing fetch keeps the live slot");
    assert!(
        h.fetcher
            .side
            .lock()
            .is_ok_and(|s| s.iter().any(|f| Arc::ptr_eq(f, &save))),
        "the save runs beside it"
    );
    Ok(())
}

/// Copies other fetches hold are contention, not asks: more of them than the start's budget of
/// asks are passed over, and the free copy behind them is still reached and asked.
#[tokio::test]
async fn copies_held_elsewhere_do_not_use_up_the_starts_asks() -> Result<()> {
    let rules = Rules {
        first_byte_timeout: 1,
        ..Rules::default()
    };
    let mut peers: Vec<_> = (0..super::MAX_ATTEMPTS + 1)
        .map(|n| {
            peer(
                &format!("held{n}"),
                Behaviour::Silent,
                9.0 - n as f64 * 0.5,
                &[on("Album")],
            )
        })
        .collect();
    peers.push(peer("free", Behaviour::Sends(FAST), 0.5, &[on("Album")]));
    let h = hub(rules, peers).await?;
    let _held: Vec<_> = (0..super::MAX_ATTEMPTS + 1)
        .filter_map(|n| h.fetcher.lanes.claim(&format!("held{n}"), &on("Album")))
        .collect();
    let (_f, at) = first_byte(&h, Duration::from_secs(40)).await?;
    assert!(at.is_some(), "the song started from the free copy");
    assert_eq!(h.asked(), ["free"], "no held peer was asked or charged");
    Ok(())
}

/// The pool's copy of `user`'s file, reported with no length (a peer whose answer has none).
fn without_length(h: &Hub, user: &str) -> Result<()> {
    let mut lengthless = h
        .fetcher
        .sources
        .ordered(&track(), &h.fetcher.rules.get(), crate::rules::Purpose::Stream)
        .into_iter()
        .map(|r| r.source)
        .find(|s| s.user == user)
        .ok_or_else(|| Error::internal("the search found no copy of the peer"))?;
    lengthless.length = None;
    h.fetcher.sources.add(HashMap::from([(track().id, vec![lengthless])]));
    Ok(())
}

/// Captain's rank-last choice, at the hedge: while the copy whose length agrees is still asked, a
/// quicker peer whose copy has no length is not asked beside it, so it cannot win over it.
#[tokio::test]
async fn a_hedge_never_asks_a_lengthless_copy_while_a_confirmed_copy_is_asked() -> Result<()> {
    let one = [on("Album")];
    let h = hub(
        Rules::default(),
        vec![
            peer("agrees", Behaviour::Silent, 9.0, &one),
            peer("quick", Behaviour::Sends(FAST), 1.0, &one),
        ],
    )
    .await?;
    h.fetcher.searches.resolve(&track()).await?;
    without_length(&h, "quick")?;
    let (_f, at) = first_byte(&h, Duration::from_secs(4)).await?;
    assert!(at.is_none(), "the lengthless copy sent first and won");
    assert_eq!(
        h.asked(),
        ["agrees"],
        "no lengthless copy is hedged in beside the agreeing one"
    );
    Ok(())
}

/// A finished copy found by the hedge is served by the full start: the song plays its bytes, the
/// peer that was silent is the only one asked, and no peer is blamed.
#[tokio::test]
async fn a_start_serves_the_finished_copy_a_hedge_found_and_asks_nobody_for_it() -> Result<()> {
    let one = [on("Album")];
    let h = hub_serving(
        Rules::default(),
        vec![
            peer("silent", Behaviour::Silent, 9.0, &one),
            peer("ready", Behaviour::Sends(FAST), 1.0, &one),
        ],
        &[("late", on("Album"))],
    )
    .await?;
    h.fetcher.searches.resolve(&track()).await?;
    let f = h.fetcher.play(track(), None).await?;
    // The copy finishes elsewhere only after the silent peer has been asked.
    while h.asked().is_empty() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let copy = SourceRef {
        user: "ready".into(),
        path: on("Album"),
        size: SIZE as u64,
    };
    let path = h.fake.root.join("finished-for-start.mp3");
    let want = bytes_of("ready", &on("Album"));
    std::fs::write(&path, &want).map_err(|e| Error::internal(e.to_string()))?;
    h.fetcher
        .cache
        .record(crate::cache::Entry {
            track: track().id,
            source: copy.clone(),
            path: path.clone(),
            complete: true,
            used_at: 0,
            ranges: None,
        })
        .await?;
    h.fetcher.cache.certify(&track(), &copy).await?;
    let opened = Instant::now();
    while f.now().source.as_ref().map(|s| s.user.as_str()) != Some("ready")
        && opened.elapsed() < Duration::from_secs(12)
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        f.now().source.map(|s| s.user).as_deref(),
        Some("ready"),
        "the finished copy was never selected"
    );
    // A better-ranked peer listed after selection is servable, so any contact with it would show
    // in `asked`: this pins that nothing reaches for it once the copy is selected. The window
    // between the hedge finding the copy and the player taking it is not staged here.
    let mut late = h
        .fetcher
        .sources
        .ordered(&track(), &h.fetcher.rules.get(), crate::rules::Purpose::Stream)
        .into_iter()
        .map(|r| r.source)
        .find(|s| s.user == "silent")
        .ok_or_else(|| Error::internal("no silent copy"))?;
    late.user = "late".into();
    late.upload_speed = 50_000_000;
    h.fetcher.sources.add(HashMap::from([(track().id, vec![late])]));
    let opened = Instant::now();
    while !f.now().ranges.has(0) && opened.elapsed() < Duration::from_secs(12) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let at = f.now().ranges.has(0).then_some(());
    assert!(at.is_some(), "the finished copy never played");
    assert_eq!(
        h.asked(),
        ["silent"],
        "only the silent peer was asked, never the finished copy's"
    );
    let p = f.now();
    assert_eq!(p.source.map(|s| s.user).as_deref(), Some("ready"));
    assert!(p.failed_peers.is_empty(), "no peer is blamed: {:?}", p.failed_peers);
    assert_eq!(
        p.path.as_deref(),
        Some(path.as_path()),
        "the played file is the finished copy"
    );
    assert_eq!(std::fs::read(&path).map_err(|e| Error::internal(e.to_string()))?, want);
    // What the player receives for a real Range is the finished copy's own bytes.
    use futures_util::StreamExt;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::RANGE,
        axum::http::HeaderValue::from_static("bytes=100-299"),
    );
    let response = crate::stream::serve(f.clone(), &headers, None).await?;
    assert_eq!(response.status(), axum::http::StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response
            .headers()
            .get(axum::http::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
        Some(format!("bytes 100-299/{SIZE}").as_str()),
        "the response says exactly which bytes of the finished copy it carries"
    );
    let mut body = response.into_body().into_data_stream();
    let mut got = Vec::new();
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(10), body.next())
        .await
        .map_err(|_| Error::internal("the Range body never arrived"))?
    {
        got.extend_from_slice(&chunk.map_err(|e| Error::internal(e.to_string()))?);
    }
    assert_eq!(
        got,
        want[100..300],
        "the player got exactly the finished copy's bytes 100-299"
    );
    assert_eq!(h.asked(), ["silent"], "reading the range asked no one else");
    Ok(())
}

/// Two finished copies no listing describes now (a restart) tie on place; a Save takes the one
/// whose accepting listing agreed on the length, whichever the cache listed first.
#[tokio::test]
async fn a_save_takes_the_cached_copy_whose_length_was_confirmed_over_one_without() -> Result<()> {
    // A fresh search may list the lengthless copy while the confirmed one is cached but unlisted.
    for (lengthless_first, lengthless_listed) in [(true, false), (false, false), (true, true), (false, true)] {
        let h = hub(Rules::default(), vec![]).await?;
        let song = track();
        let confirmed = SourceRef {
            user: "confirmed".into(),
            path: on("Album"),
            size: SIZE as u64,
        };
        let unsure = SourceRef {
            user: "unsure".into(),
            path: on("Album"),
            size: SIZE as u64,
        };
        let mut order = [(&unsure, false), (&confirmed, true)];
        if !lengthless_first {
            order.reverse();
        }
        for (n, (source, agrees)) in order.into_iter().enumerate() {
            let path = h.fake.root.join(format!("cached-{n}.mp3"));
            std::fs::write(&path, bytes_of(&source.user, &source.path)).map_err(|e| Error::internal(e.to_string()))?;
            h.fetcher
                .cache
                .record(crate::cache::Entry {
                    track: song.id.clone(),
                    source: source.clone(),
                    path,
                    complete: true,
                    used_at: n as i64,
                    ranges: None,
                })
                .await?;
            let (t, s) = (song.clone(), source.clone());
            h.fetcher
                .cache
                .db()
                .call(move |c| crate::cache::certify_source(c, &t, &s, agrees))
                .await?;
        }
        if lengthless_listed {
            let mut listed = super::bare_source(&unsure, Some(200)).ok_or_else(|| Error::internal("not audio"))?;
            listed.length = None;
            h.fetcher.sources.add(HashMap::from([(song.id.clone(), vec![listed])]));
        }
        let best = h
            .fetcher
            .best_cached(&song, crate::rules::Purpose::Save, &h.fetcher.rules.get())
            .await?
            .map(|e| e.source.user);
        assert_eq!(
            best.as_deref(),
            Some("confirmed"),
            "lengthless cached first: {lengthless_first}, lengthless listed now: {lengthless_listed}"
        );
    }
    Ok(())
}
