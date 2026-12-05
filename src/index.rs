//! A hand-written, ordered in-memory index.
//!
//! The assignment forbids leaning on the standard library's map types, so the
//! index is a `Vec` of `(key, value)` pairs that is always kept sorted by key.
//! Lookups use binary search (`O(log n)`), inserts and removals shift the tail
//! of the vector (`O(n)`), and range scans are a pair of binary searches plus a
//! contiguous slice — which makes `RANGE` queries trivial.

/// An ordered associative array keyed by `String`.
///
/// Inserting an existing key replaces its value, giving "last write wins"
/// semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortedIndex<V> {
    entries: Vec<(String, V)>,
}

impl<V> Default for SortedIndex<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> SortedIndex<V> {
    /// Creates an empty index.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Binary-searches for `key`: `Ok(i)` if present at `i`, otherwise
    /// `Err(i)` where `i` is the slot it would be inserted into.
    fn position(&self, key: &str) -> Result<usize, usize> {
        self.entries.binary_search_by(|(k, _)| k.as_str().cmp(key))
    }

    /// Number of stored keys.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the index holds no keys.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns a reference to the value stored under `key`.
    pub fn get(&self, key: &str) -> Option<&V> {
        self.position(key).ok().map(|i| &self.entries[i].1)
    }

    /// Returns a mutable reference to the value stored under `key`.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut V> {
        match self.position(key) {
            Ok(i) => Some(&mut self.entries[i].1),
            Err(_) => None,
        }
    }

    /// Whether `key` is present.
    pub fn contains_key(&self, key: &str) -> bool {
        self.position(key).is_ok()
    }

    /// Inserts or replaces `key`, returning the previous value if any.
    pub fn insert(&mut self, key: String, value: V) -> Option<V> {
        match self.position(&key) {
            Ok(i) => Some(std::mem::replace(&mut self.entries[i].1, value)),
            Err(i) => {
                self.entries.insert(i, (key, value));
                None
            }
        }
    }

    /// Removes `key`, returning its value if it was present.
    pub fn remove(&mut self, key: &str) -> Option<V> {
        match self.position(key) {
            Ok(i) => Some(self.entries.remove(i).1),
            Err(_) => None,
        }
    }

    /// Removes every key.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Iterates over all entries in ascending key order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &V)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Iterates over entries whose keys fall in the inclusive range
    /// `[start, end]`. A `None` bound is unbounded on that side.
    pub fn range(
        &self,
        start: Option<&str>,
        end: Option<&str>,
    ) -> impl Iterator<Item = (&str, &V)> {
        let lo = start.map_or(0, |s| match self.position(s) {
            Ok(i) | Err(i) => i,
        });
        let hi = end.map_or(self.entries.len(), |e| match self.position(e) {
            Ok(i) => i + 1,
            Err(i) => i,
        });
        let slice = if lo < hi { &self.entries[lo..hi] } else { &[] };
        slice.iter().map(|(k, v)| (k.as_str(), v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> SortedIndex<i32> {
        let mut idx = SortedIndex::new();
        for (i, k) in ["d", "b", "e", "a", "c"].iter().enumerate() {
            idx.insert((*k).to_string(), i32::try_from(i).unwrap());
        }
        idx
    }

    #[test]
    fn keeps_keys_sorted() {
        let idx = sample();
        let keys: Vec<&str> = idx.iter().map(|(k, _)| k).collect();
        assert_eq!(keys, vec!["a", "b", "c", "d", "e"]);
    }

    #[test]
    fn last_write_wins() {
        let mut idx = SortedIndex::new();
        assert_eq!(idx.insert("k".into(), 1), None);
        assert_eq!(idx.insert("k".into(), 2), Some(1));
        assert_eq!(idx.get("k"), Some(&2));
        assert_eq!(idx.len(), 1);
    }

    #[test]
    fn remove_and_contains() {
        let mut idx = sample();
        assert!(idx.contains_key("c"));
        assert_eq!(idx.remove("c"), Some(4));
        assert!(!idx.contains_key("c"));
        assert_eq!(idx.remove("c"), None);
        assert_eq!(idx.len(), 4);
    }

    #[test]
    fn get_mut_updates_in_place() {
        let mut idx = sample();
        *idx.get_mut("a").unwrap() = 99;
        assert_eq!(idx.get("a"), Some(&99));
        assert!(idx.get_mut("zzz").is_none());
    }

    #[test]
    fn range_is_inclusive_and_open_ended() {
        let idx = sample();
        let keys = |s, e| {
            idx.range(s, e)
                .map(|(k, _)| k.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(Some("b"), Some("d")), ["b", "c", "d"]);
        assert_eq!(keys(None, Some("c")), ["a", "b", "c"]);
        assert_eq!(keys(Some("d"), None), ["d", "e"]);
        assert_eq!(keys(Some("bb"), Some("cc")), ["c"]);
        assert_eq!(keys(Some("e"), Some("a")), Vec::<String>::new());
        assert_eq!(keys(None, None).len(), 5);
    }

    #[test]
    fn clear_empties() {
        let mut idx = sample();
        idx.clear();
        assert!(idx.is_empty());
    }
}
