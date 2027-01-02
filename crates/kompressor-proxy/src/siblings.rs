//! Conversations that start together with the same opening
//! (`proxy.sibling_gate`).
//!
//! The provider lets a cache entry be read only once the response that writes
//! it has begun. A client that starts several agents at once sends the same
//! tools and instructions several times within a second, and every one of them
//! writes the opening: over 14 days 108 of 112 such starts missed it, for $21.
//! Held until the first one's response begins, the rest read it.
//!
//! ```text
//! on a conversation's first request, with an opening worth caching:
//!   the opening was answered within its lifetime -> send
//!   another request is writing it                -> wait for that one, at most
//!                                                   `sibling_gate_max_wait`
//!   otherwise                                    -> send, and be waited for
//! ```
//!
//! The request waited for holds a `Lead`, which lets everybody go when its
//! response headers arrive, when it fails, and when it is dropped, so a client
//! that hangs up strands nobody. They go together, and none of them is waited
//! for in turn.
//!
//! `observe`, the default, holds nothing. It files what a request would have
//! waited, beside what it wrote, which is what the setting has to be judged by.
//!
//! Nothing here touches the request. The table is in memory, keyed by a hash
//! under a key drawn at start: the caller's credential goes into it, because
//! the provider's caches are apart by organization, and cannot be read back.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http::HeaderMap;
use kompressor_stats::context::PrefixObservation;
use serde_json::Value;
use tokio::sync::watch;

/// The smallest opening worth a wait, in tokens: the most any model asks for
/// before it caches a prefix.
const LEAST_TOKENS: u64 = 4_096;
/// JSON bytes per token, for that alone.
const BYTES_PER_TOKEN: u64 = 4;
/// Openings remembered at once. One past it goes ungated.
const REMEMBER: usize = 1_024;

/// The cacheable part of a request in front of its messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Opening {
    hash: u64,
    tokens: u32,
    lifetime: Duration,
}

impl Opening {
    /// The opening `body` asks the provider to cache: `tools` and `system` up
    /// to the last breakpoint in them. `None` for one too small to matter, for
    /// a body with no breakpoint there, whose opening is not an entry of its
    /// own, and for a conversation already under way.
    pub(crate) fn of(body: &Value) -> Option<Opening> {
        let array = |key: &str| {
            body.get(key)
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice)
        };
        let under_way = array("messages")
            .iter()
            .any(|message| message.get("role").and_then(Value::as_str) == Some("assistant"));
        if under_way {
            return None;
        }
        let blocks: Vec<&Value> = array("tools")
            .iter()
            .filter(|tool| !crate::drift::is_deferred(tool))
            .chain(array("system"))
            .collect();
        let end = blocks
            .iter()
            .rposition(|block| block.get("cache_control").is_some_and(Value::is_object))?;
        let one_hour = blocks[end]
            .pointer("/cache_control/ttl")
            .and_then(Value::as_str)
            == Some("1h");
        let mut hash = std::hash::DefaultHasher::new();
        let mut bytes = 0;
        for block in &blocks[..=end] {
            // The client's billing line differs on every request, and the
            // provider reads past it. Markers are left out by `message_hash`.
            if !crate::drift::is_billing_block(block) {
                crate::drift::message_hash(block).hash(&mut hash);
                bytes += crate::drift::size_of(block);
            }
        }
        // A five-minute entry does not serve a request asking for an hour.
        one_hour.hash(&mut hash);
        let tokens = bytes / BYTES_PER_TOKEN;
        (tokens >= LEAST_TOKENS).then(|| Opening {
            hash: hash.finish(),
            tokens: u32::try_from(tokens).unwrap_or(u32::MAX),
            lifetime: Duration::from_secs(if one_hour { 3_600 } else { 300 }),
        })
    }
}

/// Whose cache an opening is in.
pub(crate) struct Scope<'a> {
    pub(crate) tenant: &'a str,
    /// The upstream's name and where it is.
    pub(crate) upstream: (&'a str, &'a str),
    pub(crate) model: &'a str,
    pub(crate) headers: &'a HeaderMap,
}

/// What is known of one opening.
enum Seen {
    /// A request is writing it. The channel closes when that one's response
    /// has begun, or it is gone.
    Writing(watch::Receiver<Option<Instant>>),
    /// It was answered, and is in the cache until then.
    Warm(Instant),
}

/// The openings under way, and what the gate came to.
#[derive(Default)]
pub struct Siblings {
    seen: Mutex<HashMap<u64, Seen>>,
    key: RandomState,
    held: AtomicU64,
    timed_out: AtomicU64,
    waited_ms: AtomicU64,
}

/// Where a request stands among its siblings.
pub(crate) enum Place {
    /// The one the others wait for.
    First(Lead),
    /// One that would find the opening still being written.
    Behind(Behind),
}

/// Held by the request writing an opening. Dropping it lets the others go.
pub(crate) struct Lead {
    siblings: Arc<Siblings>,
    key: u64,
    lifetime: Duration,
    /// The opening is in the cache: the provider has begun a good answer.
    answered: bool,
    release: watch::Sender<Option<Instant>>,
}

impl Lead {
    /// The provider's response headers have arrived.
    pub(crate) fn answered(mut self, success: bool) {
        self.answered = success;
    }
}

impl Drop for Lead {
    fn drop(&mut self) {
        let now = Instant::now();
        if let Ok(mut seen) = self.siblings.seen.lock() {
            if self.answered {
                seen.insert(self.key, Seen::Warm(now + self.lifetime));
            } else {
                seen.remove(&self.key);
            }
        }
        self.release.send_replace(Some(now));
    }
}

/// A request whose opening another one is writing.
#[derive(Clone)]
pub(crate) struct Behind {
    arrived: Instant,
    opening: u32,
    released: watch::Receiver<Option<Instant>>,
    /// It was held, rather than only counted.
    held: bool,
}

impl Behind {
    /// Wait for the opening to be readable, at most `longest`.
    pub(crate) async fn hold(&mut self, siblings: &Siblings, longest: Duration) {
        self.held = true;
        siblings.held.fetch_add(1, Ordering::Relaxed);
        // An error is a sender that is gone, which is a release.
        let released = self.released.wait_for(Option::is_some);
        if tokio::time::timeout(longest, released).await.is_err() {
            siblings.timed_out.fetch_add(1, Ordering::Relaxed);
        }
        let waited = u64::try_from(self.arrived.elapsed().as_millis()).unwrap_or(u64::MAX);
        siblings.waited_ms.fetch_add(waited, Ordering::Relaxed);
    }

    /// Put on the request's row that it had a sibling ahead of it, and for how
    /// long. Called once the answer is in, by when the other's has begun too.
    pub(crate) fn file(&self, seen: &mut PrefixObservation) {
        seen.sibling = Some(if self.held { "held" } else { "would_hold" }.to_string());
        seen.sibling_opening = self.opening;
        seen.sibling_wait_ms = (*self.released.borrow()).map(|at| {
            let wait = at.saturating_duration_since(self.arrived).as_millis();
            u32::try_from(wait).unwrap_or(u32::MAX)
        });
    }
}

impl Siblings {
    /// Where a conversation's first request stands: `None` when there is
    /// nobody to wait for and nobody will wait for it.
    pub(crate) fn enter(self: &Arc<Self>, scope: &Scope<'_>, opening: Opening) -> Option<Place> {
        let key = self.key_of(scope, opening);
        let now = Instant::now();
        let mut seen = self.seen.lock().ok()?;
        match seen.get(&key) {
            Some(Seen::Writing(released)) => {
                return Some(Place::Behind(Behind {
                    arrived: now,
                    opening: opening.tokens,
                    released: released.clone(),
                    held: false,
                }));
            }
            Some(Seen::Warm(until)) if *until > now => return None,
            _ => {}
        }
        if seen.len() >= REMEMBER {
            seen.retain(|_, one| !matches!(one, Seen::Warm(until) if *until <= now));
            if seen.len() >= REMEMBER {
                return None;
            }
        }
        let (release, released) = watch::channel(None);
        seen.insert(key, Seen::Writing(released));
        Some(Place::First(Lead {
            siblings: self.clone(),
            key,
            lifetime: opening.lifetime,
            answered: false,
            release,
        }))
    }

    fn key_of(&self, scope: &Scope<'_>, opening: Opening) -> u64 {
        let mut key = self.key.build_hasher();
        scope.tenant.hash(&mut key);
        scope.upstream.hash(&mut key);
        scope.model.hash(&mut key);
        for name in ["authorization", "x-api-key"] {
            for value in scope.headers.get_all(name) {
                value.as_bytes().hash(&mut key);
            }
            name.hash(&mut key);
        }
        crate::drift::beta_fingerprint(scope.headers).hash(&mut key);
        opening.hash.hash(&mut key);
        key.finish()
    }

    /// Requests held, those of them that waited the whole time allowed, and
    /// the milliseconds waited in all.
    pub fn counts(&self) -> (u64, u64, u64) {
        (
            self.held.load(Ordering::Relaxed),
            self.timed_out.load(Ordering::Relaxed),
            self.waited_ms.load(Ordering::Relaxed),
        )
    }
}

#[cfg(test)]
#[path = "siblings_tests.rs"]
mod tests;
