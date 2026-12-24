use std::fs;
use std::io;
use std::path::Path;

use crate::memtable::Memtable;
use crate::wal::Wal;

pub struct Db {
    wal: Wal,
    mem: Memtable,
}

impl Db {
    pub fn open(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let (wal, mem) = Wal::open(&dir.join("wal.log"))?;
        Ok(Self { wal, mem })
    }

    // Every write is synced on its own. TODO: batch writes, fsync dominates here.
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> io::Result<()> {
        self.wal.put(key, value)?;
        self.wal.sync()?;
        self.mem.put(key, value);
        Ok(())
    }

    pub fn delete(&mut self, key: &[u8]) -> io::Result<()> {
        self.wal.delete(key)?;
        self.wal.sync()?;
        self.mem.delete(key);
        Ok(())
    }

    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.mem.get(key)?.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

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
        assert_eq!(db.get(b"k"), Some(&b"v"[..]));
        db.delete(b"k").unwrap();
        assert_eq!(db.get(b"k"), None);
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
        assert_eq!(db.get(b"a"), Some(&b"3"[..]));
        assert_eq!(db.get(b"b"), None);
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }
}
