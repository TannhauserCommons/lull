//! Whether Soulseek peers share a song (`Transfers::song_available`), for the availability mark
//! on shelves (Home's picks). A song whose sources are known (streamed, prefetched, searched)
//! answers at once with no search; otherwise answers are remembered in `soulseek_songs` (found
//! for 7 days, not found for 1), and a song not remembered costs one search in the search
//! budget's `Availability` lane, behind playback, preloading and the listener's own searches,
//! one song at a time (docs/context/soulseek.md#albums).

use lull_core::Result;
use lull_core::db::Db;
use lull_core::model::Track;
use rusqlite::{OptionalExtension, params};

use crate::Service;
use crate::albums::{FOUND_FOR_S, fresh};

/// The remembered or searched answer; `None` when Soulseek is offline and nothing is
/// remembered, or the search said nothing (`Searches::song_shared`).
pub async fn available(svc: &Service, track: &Track) -> Result<Option<bool>> {
    if svc.searches.knows(track) {
        return Ok(Some(true));
    }
    if let Some(known) = remembered(&svc.ctx.db, track).await? {
        return Ok(Some(known));
    }
    if !svc.online() {
        return Ok(None);
    }
    let _one = svc.song_checks.lock().await;
    if let Some(known) = remembered(&svc.ctx.db, track).await? {
        return Ok(Some(known));
    }
    if !svc.online() {
        return Ok(None);
    }
    let shared = match svc.searches.song_shared(track).await {
        Ok(shared) => shared,
        Err(e) => {
            tracing::debug!(error = %e, track = %track.id, "checking whether peers share a song");
            None
        }
    };
    if let Some(shared) = shared {
        remember(&svc.ctx.db, track, shared).await?;
    }
    Ok(shared)
}

async fn remembered(db: &Db, track: &Track) -> Result<Option<bool>> {
    let id = track.id.clone();
    let length = lull_core::catalog::recording_length(track);
    let same = lull_core::catalog::same_length_sql("recording_length", "?2");
    let row: Option<(bool, i64)> = db
        .call(move |c| {
            Ok(c.query_row(
                &format!("SELECT available, checked_at FROM soulseek_songs WHERE track_id = ?1 AND {same}"),
                params![id.as_str(), length],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
        })
        .await?;
    Ok(row
        .filter(|(available, at)| fresh(*available, *at, lull_core::now()))
        .map(|(available, _)| available))
}

/// Stores an answer, and drops answers too old to be used again.
async fn remember(db: &Db, track: &Track, available: bool) -> Result<()> {
    let id = track.id.clone();
    let length = lull_core::catalog::recording_length(track);
    db.call(move |c| {
        let now = lull_core::now();
        c.execute(
            "INSERT INTO soulseek_songs (track_id, available, checked_at, recording_length) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(track_id) DO UPDATE SET available = excluded.available, checked_at = excluded.checked_at, recording_length = excluded.recording_length",
            params![id.as_str(), available, now, length],
        )?;
        c.execute("DELETE FROM soulseek_songs WHERE checked_at < ?1", [now - FOUND_FOR_S])?;
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use lull_core::ids::{AlbumId, ArtistId, TrackId};

    fn creep(duration: Option<u32>) -> Track {
        Track {
            id: TrackId("t-creep".into()),
            title: "Creep".into(),
            artist_id: ArtistId("ar-radiohead".into()),
            artist: "Radiohead".into(),
            album_id: AlbumId("al-pablo-honey".into()),
            album: "Pablo Honey".into(),
            year: None,
            no: None,
            disc: None,
            duration,
            tags: Vec::new(),
            saved: false,
            file: None,
        }
    }

    /// An availability answer was given for one length of a song; another length under the same
    /// id (the radio edit) is asked again instead of inheriting it.
    #[tokio::test]
    async fn a_remembered_answer_is_for_the_length_it_was_given_for() -> Result<()> {
        let db = Db::memory()?;
        db.migrate(&crate::MIGRATIONS)?;
        remember(&db, &creep(Some(238)), true).await?;
        assert_eq!(remembered(&db, &creep(Some(238))).await?, Some(true));
        assert_eq!(
            remembered(&db, &creep(Some(241))).await?,
            Some(true),
            "within the slack"
        );
        assert_eq!(remembered(&db, &creep(Some(257))).await?, None);
        assert_eq!(remembered(&db, &creep(None)).await?, None);
        Ok(())
    }
}
