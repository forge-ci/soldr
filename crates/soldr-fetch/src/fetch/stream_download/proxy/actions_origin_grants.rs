use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Weak};
use std::time::Instant;

use super::async_fill::AsyncArchive;

#[derive(Clone)]
pub struct Grant {
    pub archive: Arc<AsyncArchive>,
    pub signed_url: String,
    pub etag: String,
    pub transfer: Arc<super::response_mode::ResponseMode>,
    pub(super) lookup: Option<super::peer::Lookup>,
    expires: Instant,
}

pub struct Grants {
    jobs: HashMap<(String, String), Grant>,
    active: HashMap<String, (u64, Weak<AsyncArchive>)>,
    bytes_limit: u64,
    grants_limit: usize,
}

impl Grants {
    pub fn new(bytes_limit: u64, grants_limit: usize) -> Self {
        Self {
            jobs: HashMap::new(),
            active: HashMap::new(),
            bytes_limit,
            grants_limit,
        }
    }

    /// Remove expired grants and return them so the caller can drop any staged
    /// temp files outside the `PENDING` mutex critical section.
    pub fn drain_expired(&mut self, now: Instant) -> Vec<Grant> {
        let expired: Vec<_> = self
            .jobs
            .iter()
            .filter(|(_, grant)| grant.expires <= now)
            .map(|(key, _)| key.clone())
            .collect();
        expired
            .into_iter()
            .filter_map(|key| self.jobs.remove(&key))
            .collect()
    }

    pub fn register(
        &mut self,
        job: &str,
        generation: &str,
        size: u64,
        (signed_url, etag): (String, String),
        expires: Instant,
        lookup: Option<super::peer::Lookup>,
    ) -> io::Result<Option<Grant>> {
        let now = Instant::now();
        let id = (job.to_owned(), generation.to_owned());
        if expires <= now || (self.jobs.len() >= self.grants_limit && !self.jobs.contains_key(&id))
        {
            return Err(io::Error::other("archive grant unavailable"));
        }

        self.active
            .retain(|_, (_, archive)| archive.strong_count() > 0);
        let archive = if let Some(archive) = self
            .active
            .get(generation)
            .and_then(|(_, archive)| archive.upgrade())
        {
            if archive.size() != size {
                return Err(io::Error::other("archive generation size changed"));
            }
            archive
        } else {
            let reserved: u64 = self
                .active
                .values()
                .map(|(size, _)| size.saturating_mul(2))
                .sum();
            if size.saturating_mul(2) > self.bytes_limit.saturating_sub(reserved) {
                return Err(io::Error::other("archive staging budget exhausted"));
            }
            let archive = Arc::new(AsyncArchive::new(size)?);
            self.active
                .insert(generation.to_owned(), (size, Arc::downgrade(&archive)));
            archive
        };
        let transfer = self
            .jobs
            .get(&id)
            .map(|grant| Arc::clone(&grant.transfer))
            .unwrap_or_default();
        let replaced = self.jobs.insert(
            id,
            Grant {
                archive,
                signed_url,
                etag,
                transfer,
                lookup,
                expires,
            },
        );
        Ok(replaced)
    }

    pub fn get(&self, job: &str, generation: &str, now: Instant) -> Option<&Grant> {
        self.jobs
            .get(&(job.to_owned(), generation.to_owned()))
            .filter(|grant| grant.expires > now)
    }

    /// Remove all grants owned by `job` and return them so the caller can drop
    /// any staged temp files outside the `PENDING` mutex critical section.
    pub fn revoke(&mut self, job: &str) -> Vec<Grant> {
        let owned: Vec<_> = self
            .jobs
            .keys()
            .filter(|(owner, _)| owner == job)
            .cloned()
            .collect();
        owned
            .into_iter()
            .filter_map(|key| self.jobs.remove(&key))
            .collect()
    }
}
