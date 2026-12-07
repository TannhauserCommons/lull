//! A paged browse kept between requests: every page that arrived is saved before the next is
//! asked for, so a scan cut off by a failure or a bound resumes at the page it kept, and a scan
//! started again after its rows went stale keeps showing the last complete one meanwhile.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use lull_core::{Error, Result};
use serde::{Deserialize, Serialize};

use super::cache::DAY;

/// A completed scan is read again after this long.
const STALE_AFTER: i64 = 7 * DAY;

/// One page of a browse, already turned into rows: `raw` counts what the provider sent, kept
/// or not, because its offsets count those.
pub struct Page<T> {
    pub offset: usize,
    pub raw: usize,
    pub count: usize,
    pub items: Vec<T>,
}

/// A row that names itself, so a row seen on two pages (or in the last complete scan and the
/// running one) is one row.
pub trait Identified {
    fn identity(&self) -> Option<&str>;
}

/// What a browse has found so far.
pub struct Scan<T> {
    pub rows: Vec<T>,
    pub complete: bool,
    /// Why the last page failed, while the scan waits to be tried again.
    pub problem: Option<String>,
}

impl<T> Scan<T> {
    /// The scan of an artist with nothing to browse by.
    pub fn empty() -> Self {
        Self {
            rows: Vec::new(),
            complete: true,
            problem: None,
        }
    }
}

/// What one more page changed.
pub struct Step {
    pub changed: bool,
    pub complete: bool,
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint<T> {
    /// The last complete scan.
    published: Vec<T>,
    /// The scan under way.
    current: Vec<T>,
    offset: usize,
    scanning: bool,
    completed_at: i64,
    #[serde(default)]
    problem: Option<String>,
}

impl<T> Default for Checkpoint<T> {
    fn default() -> Self {
        Self {
            published: Vec::new(),
            current: Vec::new(),
            offset: 0,
            scanning: true,
            completed_at: 0,
            problem: None,
        }
    }
}

impl<T: Clone + Identified> Checkpoint<T> {
    /// Whether no page is left to read: the scan finished, and recently enough.
    pub fn complete(&self) -> bool {
        !self.scanning && lull_core::now() - self.completed_at < STALE_AFTER
    }

    /// The offset of the next page to ask for; a stale complete scan starts over.
    pub fn next_offset(&mut self) -> usize {
        if !self.scanning && !self.complete() {
            self.restart();
        }
        self.offset
    }

    pub fn scan(&self) -> Scan<T> {
        Scan {
            rows: self.rows(),
            complete: self.complete(),
            problem: self.problem.clone(),
        }
    }

    pub fn failed(&mut self, problem: String) {
        self.problem = Some(problem);
    }

    pub fn recovered(&mut self) {
        self.problem = None;
    }

    /// Every row known so far: the last complete scan's, then the new ones of this scan.
    pub fn rows(&self) -> Vec<T> {
        let mut rows = self.published.clone();
        for row in &self.current {
            if row.identity().is_none() || !rows.iter().any(|old| old.identity() == row.identity()) {
                rows.push(row.clone());
            }
        }
        rows
    }

    /// Keeps `page` and moves on. A page that does not follow the saved offset, or ends short
    /// of a count that shrank since the scan began (a release merged or deleted meanwhile),
    /// starts the scan over from its first page, keeping the last complete scan. The same
    /// answer from the first page is the provider's fault.
    pub fn accept(&mut self, page: Page<T>) -> Result<()> {
        let next = self.offset.saturating_add(page.raw);
        let follows = page.offset == self.offset && self.offset <= page.count;
        let advances = page.raw > 0 || next >= page.count;
        if !follows || !advances {
            if self.offset == 0 {
                return Err(Error::upstream(
                    super::musicbrainz::SERVICE,
                    "a page does not follow the one before it",
                ));
            }
            self.restart();
            return Ok(());
        }
        self.current.extend(page.items);
        self.offset = next;
        if next >= page.count {
            self.published = std::mem::take(&mut self.current);
            self.scanning = false;
            self.completed_at = lull_core::now();
        }
        Ok(())
    }

    fn restart(&mut self) {
        self.scanning = true;
        self.offset = 0;
        self.current.clear();
    }
}

/// Names that one task at a time may hold: the scan of an artist belongs to whoever took its
/// name, so a page read again meanwhile does not start a second one.
#[derive(Clone, Default)]
pub struct Claims(Arc<Mutex<HashSet<String>>>);

pub struct Claim {
    claims: Claims,
    name: String,
}

impl Claims {
    /// The claim on `name`, or `None` while another is held.
    pub fn take(&self, name: &str) -> Option<Claim> {
        let free = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_owned());
        free.then(|| Claim {
            claims: self.clone(),
            name: name.to_owned(),
        })
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.claims
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.name);
    }
}

#[cfg(test)]
mod tests {
    use super::Claims;

    #[test]
    fn an_artist_being_scanned_cannot_be_claimed_again_until_its_scan_ends() {
        // A page read again during a scan must not start another: the scan loop and the page's
        // re-reads once fed each other.
        let claims = Claims::default();
        let held = claims.take("410c9baf-5469-44f6-9852-826524b80c61");
        assert!(held.is_some());
        assert!(claims.take("410c9baf-5469-44f6-9852-826524b80c61").is_none());
        assert!(claims.take("another-artist").is_some());
        drop(held);
        assert!(claims.take("410c9baf-5469-44f6-9852-826524b80c61").is_some());
    }
}
