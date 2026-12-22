//! What the overviews share in reading many rows. The TypeScript aggregates in
//! SQL, so that Cloudflare D1 returns few rows; here the database is in the
//! same process, and adding rows up as they are read takes a fraction of the
//! time.

use std::collections::HashMap;

use super::bucket::{OverviewBucket, OverviewBucketId};
use crate::ctx::Ctx;

/// The distinct values of a column, each under a small number.
#[derive(Default)]
pub(super) struct Column {
    names: Vec<String>,
    index: HashMap<String, usize>,
    last: usize,
}

impl Column {
    /// The number of `value`. Rows next to each other often agree, which is
    /// tried first.
    pub fn id(&mut self, value: &str) -> usize {
        if self.names.get(self.last).is_some_and(|name| name == value) {
            return self.last;
        }
        self.last = match self.index.get(value) {
            Some(at) => *at,
            None => {
                self.names.push(value.to_owned());
                self.index.insert(value.to_owned(), self.names.len() - 1);
                self.names.len() - 1
            }
        };
        self.last
    }

    pub fn name(&self, id: usize) -> &str {
        &self.names[id]
    }
}

/// One fact per number of a [`Column`], worked out when first asked for.
pub(super) struct PerId<T>(Vec<Option<T>>);

impl<T> Default for PerId<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T: Clone> PerId<T> {
    pub fn get(&mut self, id: usize, make: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        if self.0.len() <= id {
            self.0.resize(id + 1, None);
        }
        let slot = &mut self.0[id];
        if slot.is_none() {
            *slot = Some(make()?);
        }
        Ok(slot.clone().expect("just filled"))
    }
}

/// Whose each API key is, deleted ones included.
pub(super) fn key_owners(ctx: &Ctx<'_>) -> anyhow::Result<HashMap<String, i64>> {
    let owners = ctx.all("SELECT id, user_id FROM api_keys", [], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    Ok(owners.into_iter().collect())
}

/// Whether a filter lets a value through: an empty one lets every value.
pub(super) fn passes<T: PartialEq<V>, V: ?Sized>(filter: &[T], value: &V) -> bool {
    filter.is_empty() || filter.iter().any(|allowed| allowed == value)
}

/// The bucket an hour belongs to; the hours of `hourly` buckets are on their own.
pub(super) fn bucket_of_hour(
    bucket: &OverviewBucket,
    hourly: &[OverviewBucketId],
    hour: &str,
) -> anyhow::Result<OverviewBucketId> {
    let id = bucket.id(hour)?;
    Ok(if hourly.contains(&id) {
        OverviewBucketId::Key(hour.to_owned())
    } else {
        id
    })
}

/// The hours seen in a bucket.
#[derive(Clone, Copy)]
pub(super) struct Hours {
    pub first: usize,
    pub last: usize,
}

impl Hours {
    pub fn add(this: &mut Option<Self>, hours: &Column, hour: usize) {
        match this {
            None => {
                *this = Some(Self {
                    first: hour,
                    last: hour,
                })
            }
            Some(seen) => {
                if hour != seen.first && hours.name(hour) < hours.name(seen.first) {
                    seen.first = hour;
                }
                if hour != seen.last && hours.name(hour) > hours.name(seen.last) {
                    seen.last = hour;
                }
            }
        }
    }
}
