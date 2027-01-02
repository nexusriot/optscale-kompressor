//! Whether a conversation's background waits come back: what
//! `proxy.cache_keep_warm_background_prior` decides on.

use std::collections::HashMap;
use std::time::Instant;

use super::timer::KeepWarm;

/// How a conversation's background waits have ended: `back`, the client's
/// next request came before the wait's pings ran out, or within one interval
/// of the last (when the next would have been due), so its cache was still
/// alive; `gone`, it came later. One interval rather than the provider's five
/// minutes, so the score depends on the schedule alone; the interval is the
/// shorter, so a wait scored `back` was always one the pings bridged.
///
/// The rule (`proxy.cache_keep_warm_background_prior`): a background wait is
/// not pinged when at least [`Prior::MIN_SCORED`] earlier ones have been
/// scored and the Laplace-smoothed share that came back,
/// `(back + 1) / (back + gone + 2)`, is below [`Prior::THRESHOLD`], a third.
/// So two waits that did not come back, and none that did, hold the third
/// back (1/4); one that came back beside them does not (2/5); a conversation
/// with nothing scored yet — its first background wait among them — is
/// pinged as it always was. The smoothing is what keeps one observation from
/// deciding: a single wait that did not come back leaves the share at 1/3,
/// not 0, and [`Prior::MIN_SCORED`] says so outright.
///
/// A wait is scored at the conversation's next request, so one whose client
/// never returns is never scored — and needs no score, since nothing in that
/// conversation is armed again. A wait held back is still scored, against the
/// cache its pings would have kept, so a conversation whose waits start
/// coming back is pinged again. Only waits that may be dead ends count, as
/// only they are held back: a wake due at a known time brings the client back
/// when it fires.
///
/// Replayed over 20 days of interactive Claude Code traffic it held nothing
/// back (`scripts/harbor/keepwarm-replay.py`): no conversation had a second
/// background wait after one that did not come back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Prior {
    pub(super) back: u32,
    pub(super) gone: u32,
}

impl Prior {
    /// Waits scored before the share decides anything.
    pub(super) const MIN_SCORED: u32 = 2;
    /// The share of waits that came back, as a fraction, below which the
    /// next is held back.
    pub(super) const THRESHOLD: (u64, u64) = (1, 3);

    /// Whether the next background wait goes unpinged.
    pub(super) fn holds_back(self) -> bool {
        let scored = u64::from(self.back) + u64::from(self.gone);
        let (num, den) = Self::THRESHOLD;
        scored >= u64::from(Self::MIN_SCORED)
            && (u64::from(self.back) + 1) * den < (scored + 2) * num
    }

    fn score(&mut self, came_back: bool) {
        if came_back {
            self.back = self.back.saturating_add(1);
        } else {
            self.gone = self.gone.saturating_add(1);
        }
    }
}

/// Every conversation's [`Prior`], with the wait each still has to score.
///
/// At most [`crate::prefixcache::REMEMBER`] conversations, the prefix
/// tracker's own bound: a conversation it has forgotten is a new one to the
/// proxy, and here too, the least recently armed going first.
#[derive(Default)]
pub(super) struct Priors {
    conversations: HashMap<u64, PriorEntry>,
    clock: u64,
}

struct PriorEntry {
    prior: Prior,
    /// The background wait to score at the conversation's next request.
    pending: Option<Pending>,
    touched: u64,
}

#[derive(Clone, Copy)]
struct Pending {
    /// When the wait outlasts its schedule: [`Schedule::covers_until`](super::timer::Schedule::covers_until).
    until: Instant,
    /// Messages in the request that waited, which the next must reach to be
    /// this conversation coming back: see [`KeepWarm::cancel`].
    messages: usize,
}

impl KeepWarm {
    /// Score the background wait `conversation` has pending, if a request
    /// with `messages` messages arriving at `now` is that conversation coming
    /// back (as in [`Self::cancel`]).
    pub(super) fn score_pending(&self, conversation: u64, messages: Option<usize>, now: Instant) {
        let Ok(mut priors) = self.priors.lock() else {
            return;
        };
        if let Some(entry) = priors.conversations.get_mut(&conversation)
            && let Some(pending) = entry.pending
            && messages.is_none_or(|messages| messages >= pending.messages)
        {
            entry.prior.score(now <= pending.until);
            entry.pending = None;
        }
    }

    /// Whether a background wait in `conversation`, after a request of
    /// `messages` messages, is to be pinged under
    /// `proxy.cache_keep_warm_background_prior`; see [`Prior`]. Pinged or
    /// not, the wait is recorded, to be scored at the conversation's next
    /// request against `until`, [`Schedule::covers_until`](super::timer::Schedule::covers_until).
    pub(crate) fn background_wait(
        &self,
        conversation: u64,
        messages: usize,
        until: Instant,
    ) -> bool {
        let Ok(mut priors) = self.priors.lock() else {
            return true;
        };
        priors.clock += 1;
        let touched = priors.clock;
        if !priors.conversations.contains_key(&conversation)
            && priors.conversations.len() >= crate::prefixcache::REMEMBER
            && let Some(oldest) = priors
                .conversations
                .iter()
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(conversation, _)| *conversation)
        {
            priors.conversations.remove(&oldest);
        }
        let entry = priors
            .conversations
            .entry(conversation)
            .or_insert(PriorEntry {
                prior: Prior::default(),
                pending: None,
                touched,
            });
        entry.touched = touched;
        entry.pending = Some(Pending { until, messages });
        !entry.prior.holds_back()
    }

    /// What `conversation`'s background waits have scored.
    #[cfg(test)]
    pub(super) fn background_prior(&self, conversation: u64) -> Option<(u32, u32)> {
        let priors = self.priors.lock().ok()?;
        priors
            .conversations
            .get(&conversation)
            .map(|entry| (entry.prior.back, entry.prior.gone))
    }

    /// How many conversations have a background prior.
    #[cfg(test)]
    pub(super) fn priors_held(&self) -> usize {
        self.priors
            .lock()
            .map(|priors| priors.conversations.len())
            .unwrap_or(0)
    }
}

#[cfg(test)]
#[path = "prior_tests.rs"]
mod tests;
