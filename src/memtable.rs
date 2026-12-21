use std::collections::BTreeMap;

// None marks a deletion. The tombstone has to survive until compaction,
// otherwise an older value in an SSTable would show up again.
pub type Entry = Option<Vec<u8>>;

#[derive(Default)]
pub struct Memtable {
    map: BTreeMap<Vec<u8>, Entry>,
    size: usize,
}

impl Memtable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) {
        self.insert(key, Some(value.to_vec()));
    }

    pub fn delete(&mut self, key: &[u8]) {
        self.insert(key, None);
    }

    fn insert(&mut self, key: &[u8], entry: Entry) {
        let new_len = entry.as_ref().map_or(0, |v| v.len());
        match self.map.insert(key.to_vec(), entry) {
            Some(old) => {
                let old_len = old.map_or(0, |v| v.len());
                self.size = self.size + new_len - old_len;
            }
            None => self.size += key.len() + new_len,
        }
    }

    /// `None` if the key is unknown here, `Some(None)` if it was deleted.
    pub fn get(&self, key: &[u8]) -> Option<&Entry> {
        self.map.get(key)
    }

    /// Approximate payload size in bytes, used to decide when to flush.
    pub fn size(&self) -> usize {
        self.size
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&[u8], &Entry)> {
        self.map.iter().map(|(k, v)| (k.as_slice(), v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_get_overwrite() {
        let mut m = Memtable::new();
        m.put(b"a", b"1");
        m.put(b"a", b"22");
        assert_eq!(m.get(b"a"), Some(&Some(b"22".to_vec())));
        assert_eq!(m.get(b"b"), None);
        assert_eq!(m.size(), 3);
    }

    #[test]
    fn delete_leaves_tombstone() {
        let mut m = Memtable::new();
        m.put(b"k", b"value");
        m.delete(b"k");
        assert_eq!(m.get(b"k"), Some(&None));
        assert_eq!(m.len(), 1);
        assert_eq!(m.size(), 1);
    }

    #[test]
    fn iter_is_sorted() {
        let mut m = Memtable::new();
        for k in [b"c", b"a", b"b"] {
            m.put(k, b"x");
        }
        let keys: Vec<_> = m.iter().map(|(k, _)| k.to_vec()).collect();
        assert_eq!(keys, vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]);
    }
}
