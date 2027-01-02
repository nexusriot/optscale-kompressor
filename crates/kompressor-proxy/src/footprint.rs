//! About how much memory the per-conversation tables take, for the
//! Maintenance page: a count of conversations alone reads as if each of them
//! were held whole, and none is.
//!
//! An estimate from the tables' own sizes, not the allocator's figure. What
//! holds message text by design and has a bound of its own, the message memo,
//! is counted apart.

use std::collections::{BTreeMap, HashMap};
use std::mem::size_of;
use std::sync::Mutex;

/// A hash table's own allocation: one control byte a bucket, and an eighth of
/// the buckets kept free.
pub(crate) fn table<K, V>(map: &HashMap<K, V>) -> usize {
    map.capacity() * 8 / 7 * (size_of::<(K, V)>() + 1)
}

/// A B-tree's nodes, taken as two thirds full.
pub(crate) fn tree<K, V>(map: &BTreeMap<K, V>) -> usize {
    map.len() * size_of::<(K, V)>() * 3 / 2
}

pub(crate) fn list<T>(items: &Vec<T>) -> usize {
    items.capacity() * size_of::<T>()
}

pub(crate) fn names(items: &Vec<String>) -> usize {
    list(items) + items.iter().map(String::capacity).sum::<usize>()
}

/// What `measure` makes of a table, or nothing where its lock is poisoned.
pub(crate) fn locked<T>(table: &Mutex<T>, measure: impl FnOnce(&T) -> usize) -> usize {
    table.lock().map_or(0, |held| measure(&held))
}
