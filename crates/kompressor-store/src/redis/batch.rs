//! A request's fragments in one pipeline rather than a round trip each.

use kompressor_engine::refs::RefId;

use super::{BATCH_SIZE, Command, FIELDS, RedisRefStore, Reply, Timing, UPSERT};
use crate::types::{Group, StoreError, Tenant};

fn read_timing(key: &str) -> Command {
    let mut command = redis_cmd!["HMGET", key];
    command.extend(FIELDS.iter().map(|f| f.as_bytes().to_vec()));
    command
}

impl RedisRefStore {
    pub(super) fn timings(&self, keys: &[String]) -> Result<Vec<Option<Timing>>, StoreError> {
        let commands: Vec<Command> = keys.iter().map(|key| read_timing(key)).collect();
        Ok(self
            .checked(&commands)?
            .into_iter()
            .map(Timing::from_reply)
            .collect())
    }

    /// Upsert every group, returning each fragment's `created_at` in order.
    pub(super) fn write_groups(
        &self,
        tenant: &Tenant,
        groups: &[Group<'_>],
    ) -> Result<Vec<u64>, StoreError> {
        let now = self.options.clock.now();
        let all: Vec<_> = groups
            .iter()
            .flat_map(|(meta, refs)| refs.iter().map(move |(id, text)| (*meta, id, text)))
            .collect();
        let mut created = Vec::with_capacity(all.len());
        for batch in all.chunks(BATCH_SIZE) {
            let commands: Vec<Command> = batch
                .iter()
                .map(|(meta, id, fragment)| {
                    redis_cmd![
                        "EVAL",
                        UPSERT,
                        "1",
                        self.key(tenant, id),
                        now.to_string(),
                        meta.ttl_seconds.to_string(),
                        meta.max_lifetime_seconds.to_string(),
                        fragment,
                        meta.kind.as_str(),
                        if meta.request_id.is_some() { "1" } else { "0" },
                        meta.request_id.as_deref().unwrap_or("")
                    ]
                })
                .collect();
            for reply in self.checked(&commands)? {
                created.push(
                    reply
                        .bulk_string()
                        .and_then(|s| s.parse::<u64>().ok())
                        .ok_or_else(|| {
                            StoreError::Redis("invalid upsert creation timestamp".into())
                        })?,
                );
            }
        }
        Ok(created)
    }

    /// The first of `refs` without a live entry of its length. Asks for the
    /// length, never the fragment: this runs over everything a request elided.
    pub(super) fn first_missing(
        &self,
        tenant: &Tenant,
        refs: &[(RefId, u64)],
    ) -> Result<Option<RefId>, StoreError> {
        let now = self.options.clock.now();
        for batch in refs.chunks(BATCH_SIZE) {
            let commands: Vec<Command> = batch
                .iter()
                .flat_map(|(id, _)| {
                    let key = self.key(tenant, id);
                    [read_timing(&key), redis_cmd!["HSTRLEN", key, "fragment"]]
                })
                .collect();
            let mut replies = self.checked(&commands)?.into_iter();
            for (id, bytes) in batch {
                let timing = replies.next().and_then(Timing::from_reply);
                let length = replies.next().as_ref().and_then(Reply::int);
                if timing.is_none_or(|t| t.expired(now)) || length != i64::try_from(*bytes).ok() {
                    return Ok(Some(*id));
                }
            }
        }
        Ok(None)
    }

    /// The live fragments among `ids`, in their order.
    pub(super) fn fragments(
        &self,
        tenant: &Tenant,
        ids: &[RefId],
    ) -> Result<Vec<Option<String>>, StoreError> {
        let now = self.options.clock.now();
        let mut found = Vec::with_capacity(ids.len());
        for batch in ids.chunks(BATCH_SIZE) {
            let commands: Vec<Command> = batch
                .iter()
                .flat_map(|id| {
                    let key = self.key(tenant, id);
                    [read_timing(&key), redis_cmd!["HMGET", key, "fragment"]]
                })
                .collect();
            let mut replies = self.checked(&commands)?.into_iter();
            for _ in batch {
                let live = replies
                    .next()
                    .and_then(Timing::from_reply)
                    .is_some_and(|t| !t.expired(now));
                let fragment = replies.next().and_then(|reply| match reply {
                    Reply::Array(Some(values)) => match values.into_iter().next()? {
                        Reply::Bulk(Some(text)) => String::from_utf8(text).ok(),
                        _ => None,
                    },
                    _ => None,
                });
                found.push(fragment.filter(|_| live));
            }
        }
        Ok(found)
    }
}
