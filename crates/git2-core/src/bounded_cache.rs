//! A tiny insertion-ordered cache with independent entry-count and byte bounds.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

/// Per-entry heap accounting is approximate but deterministic: callers add the bytes they own.
pub(crate) struct BoundedCache<K, V> {
    entries: HashMap<K, (V, usize)>,
    order: VecDeque<K>,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl<K: Eq + Hash + Clone, V> BoundedCache<K, V> {
    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|(value, _)| value)
    }

    pub(crate) fn insert(&mut self, key: K, value: V, value_bytes: usize) {
        if let Some((_, previous)) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(previous);
            self.order.retain(|existing| existing != &key);
        }
        self.bytes = self.bytes.saturating_add(value_bytes);
        self.entries.insert(key.clone(), (value, value_bytes));
        self.order.push_back(key);
        while self.entries.len() > self.max_entries || self.bytes > self.max_bytes {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, bytes)) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(bytes);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::BoundedCache;

    #[test]
    fn entry_count_bound_evicts_oldest() {
        let mut cache = BoundedCache::new(2, usize::MAX);
        cache.insert(1_u8, 10_u8, 1);
        cache.insert(2, 20, 1);
        cache.insert(3, 30, 1);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&1), None);
        assert_eq!(cache.get(&2), Some(&20));
        assert_eq!(cache.get(&3), Some(&30));
        assert_eq!(cache.bytes(), 2);
    }

    #[test]
    fn byte_bound_evicts_oldest_and_never_exceeds() {
        let mut cache = BoundedCache::new(usize::MAX, 10);
        cache.insert(1_u8, b"aaaa".to_vec(), 4);
        cache.insert(2, b"bbbb".to_vec(), 4);
        cache.insert(3, b"cccc".to_vec(), 4);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&1), None);
        assert_eq!(cache.get(&2), Some(&b"bbbb".to_vec()));
        assert_eq!(cache.get(&3), Some(&b"cccc".to_vec()));
        assert_eq!(cache.bytes(), 8);
        assert!(cache.bytes() <= 10);
    }

    #[test]
    fn replacing_a_key_updates_its_slot_without_double_counting() {
        let mut cache = BoundedCache::new(2, 20);
        cache.insert(1_u8, b"old".to_vec(), 3);
        cache.insert(2, b"two".to_vec(), 3);
        cache.insert(1, b"replacement".to_vec(), 11);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&1), Some(&b"replacement".to_vec()));
        assert_eq!(cache.get(&2), Some(&b"two".to_vec()));
        assert_eq!(cache.bytes(), 14);
    }
}
