//! Which messages are not compressed, whatever is in them.

use super::super::read::read_key;
use super::super::{Message, PrefixCache, RETRIEVE_TOOL, RequestOptions};
use crate::options::EngineOptions;

/// Why a message was not compressed.
pub(super) fn protection_for(
    index: usize,
    message: &Message,
    opts: &EngineOptions,
    req: &RequestOptions,
) -> Option<String> {
    if index < req.effective_frozen() {
        return Some("frozen".to_string());
    }
    // Went out whole when a request ran out of time, and is cached that way.
    if !req.left_whole.is_empty() && req.left_whole.contains(&read_key(index, message)) {
        return Some("left_whole".to_string());
    }
    // An operator's own flag, which no cache state changes.
    if message.meta.protected {
        return Some("flagged".to_string());
    }
    // A cache breakpoint on the message is load-bearing for exactly the reason
    // one on a block is — its bytes are in a cache key — and stops being so
    // for exactly the same reason. `cache_control` protects at three levels:
    // the frozen count (`effective_frozen`), this flag, and `TextSlot`. All
    // three had to learn the same distinction, and lifting any two of them
    // changed nothing measurable, because the third still held.
    if message.meta.cache_control && req.prefix_cache == PrefixCache::Warm {
        return Some("flagged".to_string());
    }
    if opts.is_protected_role(&message.role) {
        // The model's own analysis and plan turns are the agent's working
        // memory: clipping them makes it re-investigate every turn, which costs
        // far more than compression saves. System and developer turns carry the
        // instructions.
        return Some(format!("role:{}", message.role.trim().to_ascii_lowercase()));
    }
    // What a retrieve call handed back is the original the model asked for by
    // name. Compressing it again would elide the very bytes it fetched, under a
    // new handle, and invite the same fetch on the next turn.
    if message
        .meta
        .tool_name
        .as_deref()
        .is_some_and(|name| name.ends_with(RETRIEVE_TOOL))
    {
        return Some("retrieve_result".to_string());
    }
    // A short failure is the message the agent is about to act on, so no size
    // gate below gets to decide it is worth compressing.
    if message.meta.tool_error
        && opts.protect_tool_error_chars > 0
        && message.content.text_len() <= opts.protect_tool_error_chars
    {
        return Some("tool_error".to_string());
    }
    None
}
