use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::memtable::Memtable;
use crate::sstable::SsTable;
use crate::wal::Wal;

const FLUSH_AT: usize = 4 * 1024 * 1024;
// Overwriting the same keys grows the log but not the memtable.
const MAX_LOG_FACTOR: u64 = 4;

pub struct Db {
    dir: PathBuf,
    wal: Wal,
    mem: Memtable,
    // Oldest first.
    tables: Vec<SsTable>,
    next_id: u64,
    flush_at: usize,
}

impl Db {
    pub fn open(dir: &Path) -> io::Result<Self> {
        Self::open_with(dir, FLUSH_AT)
    }

    fn open_with(dir: &Path, flush_at: usize) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let (wal, mem) = Wal::open(&dir.join("wal.log"))?;
        let ids = table_ids(dir)?;
        let tables = ids
            .iter()
            .map(|&id| SsTable::open(&table_path(dir, id)))
            .collect::<io::Result<_>>()?;
        Ok(Self {
            dir: dir.to_path_buf(),
            wal,
            mem,
            tables,
            next_id: ids.last().map_or(1, |id| id + 1),
            flush_at,
        })
    }

    // Every write is synced on its own. TODO: batch writes, fsync dominates here.
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> io::Result<()> {
        self.wal.put(key, value)?;
        self.wal.sync()?;
        self.mem.put(key, value);
        self.flush_if_full()
    }

    pub fn delete(&mut self, key: &[u8]) -> io::Result<()> {
        self.wal.delete(key)?;
        self.wal.sync()?;
        self.mem.delete(key);
        self.flush_if_full()
    }

    fn flush_if_full(&mut self) -> io::Result<()> {
        let max_log = self.flush_at as u64 * MAX_LOG_FACTOR;
        if self.mem.size() < self.flush_at && self.wal.size() < max_log {
            return Ok(());
        }
        self.flush()
    }

    // The log goes last. After a crash in between it is replayed on top of
    // the new table, which gives the same values again.
    fn flush(&mut self) -> io::Result<()> {
        let path = table_path(&self.dir, self.next_id);
        SsTable::write(&path, &self.mem)?;
        self.tables.push(SsTable::open(&path)?);
        self.next_id += 1;
        self.mem = Memtable::new();
        self.wal.clear()
    }

    pub fn get(&self, key: &[u8]) -> io::Result<Option<Vec<u8>>> {
        if let Some(entry) = self.mem.get(key) {
            return Ok(entry.clone());
        }
        for table in self.tables.iter().rev() {
            if let Some(entry) = table.get(key)? {
                return Ok(entry);
            }
        }
        Ok(None)
    }
}

fn table_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:06}.sst"))
}

fn table_ids(dir: &Path) -> io::Result<Vec<u64>> {
    let mut ids = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        let id = name.to_str().and_then(|n| n.strip_suffix(".sst"));
        if let Some(id) = id.and_then(|n| n.parse().ok()) {
            ids.push(id);
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("lsm-kv-db-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn deleted_key_is_gone() {
        let dir = temp_dir("delete");
        let mut db = Db::open(&dir).unwrap();
        db.put(b"k", b"v").unwrap();
        assert_eq!(db.get(b"k").unwrap(), Some(b"v".to_vec()));
        db.delete(b"k").unwrap();
        assert_eq!(db.get(b"k").unwrap(), None);
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn state_survives_reopen() {
        let dir = temp_dir("reopen");
        {
            let mut db = Db::open(&dir).unwrap();
            db.put(b"a", b"1").unwrap();
            db.put(b"b", b"2").unwrap();
        }
        {
            let mut db = Db::open(&dir).unwrap();
            db.put(b"a", b"3").unwrap();
            db.delete(b"b").unwrap();
        }
        let db = Db::open(&dir).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"3".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), None);
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn table_count(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().extension() == Some("sst".as_ref()))
            .count()
    }

    #[test]
    fn full_memtable_moves_to_a_table() {
        let dir = temp_dir("flush");
        let mut db = Db::open_with(&dir, 8).unwrap();
        db.put(b"a", b"123").unwrap();
        assert_eq!(table_count(&dir), 0);
        db.put(b"b", b"456").unwrap();
        assert_eq!(table_count(&dir), 1);
        assert_eq!(fs::metadata(dir.join("wal.log")).unwrap().len(), 0);

        db.put(b"c", b"7").unwrap();
        drop(db);
        let db = Db::open_with(&dir, 8).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"123".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), Some(b"456".to_vec()));
        assert_eq!(db.get(b"c").unwrap(), Some(b"7".to_vec()));
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn overwriting_one_key_does_not_grow_the_log_forever() {
        let dir = temp_dir("overwrite");
        let mut db = Db::open_with(&dir, 100).unwrap();
        for i in 0..100u8 {
            db.put(b"k", &[i]).unwrap();
        }
        assert!(table_count(&dir) > 0);
        assert!(fs::metadata(dir.join("wal.log")).unwrap().len() < 400);
        assert_eq!(db.get(b"k").unwrap(), Some(vec![99]));
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn newest_table_wins() {
        let dir = temp_dir("newest");
        let mut db = Db::open_with(&dir, 1).unwrap();
        db.put(b"a", b"old").unwrap();
        db.put(b"b", b"old").unwrap();
        db.put(b"a", b"new").unwrap();
        db.delete(b"b").unwrap();
        assert_eq!(table_count(&dir), 4);
        assert_eq!(db.get(b"a").unwrap(), Some(b"new".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), None);

        drop(db);
        let mut db = Db::open_with(&dir, 1).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"new".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), None);
        db.put(b"b", b"back").unwrap();
        assert_eq!(table_count(&dir), 5);
        assert_eq!(db.get(b"b").unwrap(), Some(b"back".to_vec()));
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }

    // Crash after the table was written but before the log was cleared.
    #[test]
    fn stale_log_next_to_its_table_is_harmless() {
        let dir = temp_dir("stale-log");
        let log = dir.join("wal.log");
        let mut db = Db::open_with(&dir, 100).unwrap();
        db.put(b"a", b"1").unwrap();
        db.delete(b"b").unwrap();
        let old_log = fs::read(&log).unwrap();
        db.flush().unwrap();
        drop(db);
        fs::write(&log, old_log).unwrap();

        let mut db = Db::open_with(&dir, 100).unwrap();
        db.put(b"a", b"2").unwrap();
        drop(db);
        let db = Db::open_with(&dir, 100).unwrap();
        assert_eq!(table_count(&dir), 1);
        assert_eq!(db.get(b"a").unwrap(), Some(b"2".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), None);
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }
}
