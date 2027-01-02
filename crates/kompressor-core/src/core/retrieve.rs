//! Reading fragments back, and keeping the ones still named.

use kompressor_engine::messages::CompressStats;
use kompressor_engine::refs::RefId;
use kompressor_engine::types::Kind;
use kompressor_engine::{EngineOptions, RefCollector};
use kompressor_stats::events::{Event, Surface};
use kompressor_store::types::{Group, Lookup, PutMeta, Tenant};

use super::{AppCore, RequestInfo, now_ms};
use crate::auth::Identity;
use crate::retrieve::{RetrieveRange, Retrieved, slice};

impl AppCore {
    /// Fetch an elided fragment back.
    /// Read a fragment without it counting as use.
    ///
    /// [`retrieve`](Self::retrieve) is the model asking: it touches the
    /// retention clock, files a `retrieval_events` row and feeds the
    /// keep-inline machinery. This is the proxy looking at its own stored
    /// bytes to make a decision about them, which is none of those things —
    /// counting it would inflate the retrieval rate with reads nobody
    /// requested and keep fragments alive because the proxy glanced at them.
    ///
    /// `None` for a miss, an expiry, a store error, or a fragment that is not
    /// UTF-8.
    pub fn peek(&self, identity: &Identity, id: &RefId) -> Option<String> {
        let tenant = Tenant::new(identity.tenant.as_str().to_string());
        match self.refs.get(&tenant, id, false) {
            Ok(Lookup::Hit(record)) => Some(record.fragment),
            _ => None,
        }
    }

    /// [`peek`](Self::peek) for several fragments in one read, in their order.
    pub fn peek_many(&self, identity: &Identity, ids: &[RefId]) -> Vec<Option<String>> {
        self.refs
            .peek_many(&identity.tenant, ids)
            .unwrap_or_else(|_| vec![None; ids.len()])
    }

    pub fn retrieve(
        &self,
        identity: &Identity,
        handle: &str,
        range: Option<&RetrieveRange>,
        request: &RequestInfo<'_>,
        surface: Surface,
    ) -> Retrieved {
        // A typed surface either deserialized the range exactly or refused
        // the call; there is no salvage on those paths to report.
        let status = range.map(|_| crate::retrieve::RangeParse::Exact);
        self.retrieve_as(identity, handle, range, status, request, surface)
    }

    /// [`AppCore::retrieve`], saying how the range was read, so the retrieval
    /// event can tell a failed narrowing from a whole fragment asked for.
    /// `status` is `None` when the caller sent no range at all.
    pub fn retrieve_as(
        &self,
        identity: &Identity,
        handle: &str,
        range: Option<&RetrieveRange>,
        status: Option<crate::retrieve::RangeParse>,
        request: &RequestInfo<'_>,
        surface: Surface,
    ) -> Retrieved {
        let status = status.map(crate::retrieve::RangeParse::as_str);
        let time_ms = now_ms();
        let Some(id) = kompressor_engine::RefId::parse(handle) else {
            // A malformed handle is not a store miss, but the caller learns the
            // same thing either way and nothing is gained by telling it which.
            self.record_retrieval(
                identity,
                handle,
                &Retrieved::miss(),
                request,
                surface,
                time_ms,
                status,
            );
            return Retrieved::miss();
        };

        let result = self.read(identity, &id, range, true);

        self.record_retrieval(identity, handle, &result, request, surface, time_ms, status);
        result
    }

    /// File a retrieval whose answer was already read by [`AppCore::preview`]
    /// and accepted by the budget. Records exactly the result that was built
    /// and delivered, so a store that expires or evicts between the two steps
    /// cannot make a delivered fragment read as a miss, and an expired one,
    /// which `preview` deletes as it reads, is filed once as expired. A hit
    /// also refreshes its retention; that refresh is best-effort.
    pub fn file_retrieval(
        &self,
        identity: &Identity,
        handle: &str,
        result: &Retrieved,
        request: &RequestInfo<'_>,
        surface: Surface,
        range_status: Option<crate::retrieve::RangeParse>,
    ) {
        let time_ms = now_ms();
        if result.found
            && let Some(id) = kompressor_engine::RefId::parse(handle)
        {
            // The fragment was read already; only its clock is wanted here.
            let _ = self.refs.touch_many(&identity.tenant, &[id]);
        }
        let status = range_status.map(crate::retrieve::RangeParse::as_str);
        self.record_retrieval(identity, handle, result, request, surface, time_ms, status);
    }

    /// [`AppCore::retrieve_as`] without its side effects: the fragment is read
    /// without refreshing its retention and nothing is filed. Used to measure a
    /// candidate answer before the budget decides whether it is delivered; the
    /// result is then filed with [`AppCore::file_retrieval`], not read again.
    pub fn preview(
        &self,
        identity: &Identity,
        handle: &str,
        range: Option<&RetrieveRange>,
    ) -> Retrieved {
        let Some(id) = kompressor_engine::RefId::parse(handle) else {
            return Retrieved::miss();
        };
        self.read(identity, &id, range, false)
    }

    /// The store's answer for `id`, sliced to `range`. `touch` says whether a
    /// hit restarts its idle window: [`AppCore::retrieve_as`] does, and
    /// [`AppCore::preview`] does not. A store error is logged and read as a
    /// miss, so a locked or corrupt store shows up in the logs rather than as
    /// ordinary misses.
    fn read(
        &self,
        identity: &Identity,
        id: &RefId,
        range: Option<&RetrieveRange>,
        touch: bool,
    ) -> Retrieved {
        match self.refs.get(&identity.tenant, id, touch) {
            Ok(Lookup::Hit(record)) => slice(
                &record.fragment,
                range,
                self.config.retrieve.max_retrieve_chars,
            ),
            Ok(Lookup::Expired { .. }) => Retrieved::expired(),
            Ok(Lookup::Miss) => Retrieved::miss(),
            Err(error) => {
                // Retrieval is fail-open: a store that cannot answer costs the
                // model its fragment, never the request.
                tracing::warn!(%error, "ref store read failed; reporting a miss");
                Retrieved::miss()
            }
        }
    }

    /// Retain and verify fragments before publishing their handles.
    ///
    /// Returns false when any fragment cannot be retained or verified. Callers
    /// must then discard the handle-bearing output and return the original.
    pub fn retain_fragments(
        &self,
        identity: &Identity,
        refs: &RefCollector,
        request_id: &str,
        options: &EngineOptions,
    ) -> bool {
        if refs.is_empty() {
            return true;
        }
        let base = PutMeta::new(Kind::Text)
            .with_ttl(options.ref_ttl_seconds)
            // Saturating, as `with_ttl` already is. `validate()` accepts any
            // positive TTL, including one a per-request patch supplies, so the
            // product overflows on a large one: a debug build panics inside
            // compression, and a release build wraps to zero and advertises a
            // handle that is already dead.
            .with_max_lifetime(
                options
                    .ref_ttl_seconds
                    .saturating_mul(options.ref_max_lifetime_multiplier as u64),
            )
            .with_request_id(request_id.to_string());
        // One group per kind: the store records a kind per `PutMeta`, and a
        // request's fragments come out of payloads of different types. One
        // write for all of them, and one check.
        let mut by_kind: Vec<(PutMeta, Vec<_>)> = Vec::new();
        for pair in refs.pairs() {
            let kind = refs.kind_of(&pair.0);
            match by_kind.iter_mut().find(|(meta, _)| meta.kind == kind) {
                Some((_, group)) => group.push(pair),
                None => by_kind.push((
                    PutMeta {
                        kind,
                        ..base.clone()
                    },
                    vec![pair],
                )),
            }
        }
        let groups: Vec<Group<'_>> = by_kind
            .iter()
            .map(|(meta, group)| (meta, group.clone()))
            .collect();
        if let Err(error) = self.refs.put_groups(&identity.tenant, &groups) {
            tracing::warn!(%error, "could not retain elided fragments");
            return false;
        }
        // A store can accept a batch and immediately evict part of it to obey
        // its byte cap. Never ship a handle that already misses at this point.
        //
        // Length, not content. The handle *is* a hash of the fragment, so a hit
        // under it is that fragment by construction; what a byte cap can do
        // that content addressing cannot rule out is drop or truncate the row.
        // Comparing the bytes as well would mean an equality pass over every
        // fragment on every request — up to `max_ref_bytes` each, now a
        // mebibyte — for a difference the id already excludes.
        let sizes: Vec<_> = refs
            .pairs()
            .iter()
            .map(|(id, fragment)| (*id, fragment.len() as u64))
            .collect();
        match self.refs.first_unretained(&identity.tenant, &sizes) {
            Ok(None) => {}
            Ok(Some(id)) => {
                tracing::warn!(handle = %id, "newly emitted fragment is not retrievable");
                return false;
            }
            Err(error) => {
                tracing::warn!(%error, "could not verify newly emitted fragments");
                return false;
            }
        }
        self.record_elisions(identity, refs, request_id);
        true
    }

    /// File the handles about to be shipped, with their kind and size: the
    /// denominator of a fetch probability, which `retrieval_events` alone
    /// cannot give (it holds only the handles that were asked for). The
    /// writer keeps the first request to ship each handle.
    fn record_elisions(&self, identity: &Identity, refs: &RefCollector, request_id: &str) {
        if !self.stats.is_enabled() {
            return;
        }
        let elided = refs
            .pairs()
            .iter()
            .map(|(id, fragment)| kompressor_stats::events::Elided {
                reference: id.to_string(),
                kind: refs.kind_of(id).as_str().to_string(),
                bytes: fragment.len() as u64,
            })
            .collect();
        self.stats
            .send(Event::Elisions(kompressor_stats::events::ElisionsEvent {
                time_ms: now_ms(),
                tenant: identity.tenant.as_str().to_string(),
                request_id: request_id.to_string(),
                refs: elided,
            }));
    }

    /// Push out the retention window of handles sitting in content we declined
    /// to recompress.
    ///
    /// A handle cannot be *created* in protected content, because protection
    /// short-circuits compression. It drifts there: a tool result compressed on
    /// an early turn keeps its marker verbatim, and later the frozen prefix
    /// grows past it or the model quotes the marker into its own turn. In the
    /// re-compression alone refreshed retention, the fragment would be on a
    /// fixed clock from that moment and the marker would outlive it — leaving
    /// the model invited to ask for something already gone.
    pub(super) fn refresh_protected(&self, identity: &Identity, stats: &CompressStats) {
        if stats.protected_refs.is_empty() {
            return;
        }
        match self
            .refs
            .touch_many(&identity.tenant, &stats.protected_refs)
        {
            Ok(touched) => tracing::debug!(touched, "refreshed handles found in protected content"),
            Err(error) => tracing::warn!(%error, "could not refresh protected handles"),
        }
    }
}
