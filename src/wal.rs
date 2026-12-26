use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::crc::Crc32;
use crate::memtable::Memtable;

// Record layout: crc32 (u32 le) | len (u32 le) | payload
// payload:       kind (u8) | key len (u32 le) | key | value
// The crc covers len and payload, so a garbled length is caught too.
const PUT: u8 = 1;
const DELETE: u8 = 2;

pub struct Wal {
    out: BufWriter<File>,
    len: u64,
}

impl Wal {
    /// Opens or creates the log and rebuilds the memtable from it.
    pub fn open(path: &Path) -> io::Result<(Self, Memtable)> {
        // Not append mode: on Windows that handle isn't allowed to call set_len.
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;

        let (mem, valid) = replay(&buf);
        if valid < buf.len() {
            // New records written after a torn one would never be replayed.
            file.set_len(valid as u64)?;
            file.sync_all()?;
        }
        file.seek(SeekFrom::Start(valid as u64))?;

        let out = BufWriter::new(file);
        let len = valid as u64;
        Ok((Self { out, len }, mem))
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> io::Result<()> {
        self.append(PUT, key, value)
    }

    pub fn delete(&mut self, key: &[u8]) -> io::Result<()> {
        self.append(DELETE, key, &[])
    }

    fn append(&mut self, kind: u8, key: &[u8], value: &[u8]) -> io::Result<()> {
        let mut payload = Vec::with_capacity(5 + key.len() + value.len());
        payload.push(kind);
        payload.extend_from_slice(&(key.len() as u32).to_le_bytes());
        payload.extend_from_slice(key);
        payload.extend_from_slice(value);

        let len = (payload.len() as u32).to_le_bytes();
        let mut crc = Crc32::new();
        crc.update(&len);
        crc.update(&payload);

        self.out.write_all(&crc.finish().to_le_bytes())?;
        self.out.write_all(&len)?;
        self.out.write_all(&payload)?;
        self.len += 8 + payload.len() as u64;
        Ok(())
    }

    /// Log size in bytes.
    pub fn size(&self) -> u64 {
        self.len
    }

    pub fn sync(&mut self) -> io::Result<()> {
        self.out.flush()?;
        self.out.get_ref().sync_data()
    }

    /// Drops all records. Only safe once they are stored somewhere else.
    pub fn clear(&mut self) -> io::Result<()> {
        self.out.seek(SeekFrom::Start(0))?;
        self.out.get_ref().set_len(0)?;
        self.len = 0;
        self.out.get_ref().sync_all()
    }
}

/// Returns the memtable and the length of the valid prefix. A torn or corrupt
/// record ends the replay: it can only be the tail of a write that never finished.
fn replay(buf: &[u8]) -> (Memtable, usize) {
    let mut mem = Memtable::new();
    let mut pos = 0;
    while let Some((kind, key, value, next)) = read_record(buf, pos) {
        match kind {
            PUT => mem.put(key, value),
            DELETE => mem.delete(key),
            _ => break,
        }
        pos = next;
    }
    (mem, pos)
}

fn read_record(buf: &[u8], pos: usize) -> Option<(u8, &[u8], &[u8], usize)> {
    let header = buf.get(pos..pos + 8)?;
    let crc = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
    let payload = buf.get(pos + 8..pos + 8 + len)?;

    let mut c = Crc32::new();
    c.update(&header[4..8]);
    c.update(payload);
    if c.finish() != crc || payload.len() < 5 {
        return None;
    }

    let key_len = u32::from_le_bytes(payload[1..5].try_into().unwrap()) as usize;
    let key = payload.get(5..5 + key_len)?;
    Some((payload[0], key, &payload[5 + key_len..], pos + 8 + len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_log(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("lsm-kv-{}-{}.log", std::process::id(), name));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn replay_restores_puts_and_deletes() {
        let path = temp_log("replay");
        {
            let (mut wal, _) = Wal::open(&path).unwrap();
            wal.put(b"a", b"1").unwrap();
            wal.put(b"b", b"2").unwrap();
            wal.delete(b"a").unwrap();
            wal.sync().unwrap();
        }
        let (_, mem) = Wal::open(&path).unwrap();
        assert_eq!(mem.get(b"a"), Some(&None));
        assert_eq!(mem.get(b"b"), Some(&Some(b"2".to_vec())));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn torn_tail_is_ignored() {
        let path = temp_log("torn");
        {
            let (mut wal, _) = Wal::open(&path).unwrap();
            wal.put(b"keep", b"yes").unwrap();
            wal.put(b"lost", b"no").unwrap();
            wal.sync().unwrap();
        }
        let len = std::fs::metadata(&path).unwrap().len();
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(len - 3)
            .unwrap();

        let (_, mem) = Wal::open(&path).unwrap();
        assert_eq!(mem.len(), 1);
        assert_eq!(mem.get(b"keep"), Some(&Some(b"yes".to_vec())));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn writes_after_torn_tail_survive() {
        let path = temp_log("torn-append");
        {
            let (mut wal, _) = Wal::open(&path).unwrap();
            wal.put(b"a", b"1").unwrap();
            wal.sync().unwrap();
        }
        let mut log = OpenOptions::new().append(true).open(&path).unwrap();
        log.write_all(&[0xff; 11]).unwrap();
        drop(log);
        {
            let (mut wal, _) = Wal::open(&path).unwrap();
            wal.put(b"b", b"2").unwrap();
            wal.sync().unwrap();
        }
        let (_, mem) = Wal::open(&path).unwrap();
        assert_eq!(mem.len(), 2);
        assert_eq!(mem.get(b"b"), Some(&Some(b"2".to_vec())));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn size_matches_the_file() {
        let path = temp_log("size");
        let (mut wal, _) = Wal::open(&path).unwrap();
        wal.put(b"key", b"value").unwrap();
        wal.delete(b"key").unwrap();
        wal.sync().unwrap();
        let on_disk = std::fs::metadata(&path).unwrap().len();
        assert_eq!(wal.size(), on_disk);
        drop(wal);

        let (mut wal, _) = Wal::open(&path).unwrap();
        assert_eq!(wal.size(), on_disk);
        wal.clear().unwrap();
        assert_eq!(wal.size(), 0);
        drop(wal);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn missing_file_is_empty() {
        let path = temp_log("missing");
        let (_, mem) = Wal::open(&path).unwrap();
        assert!(mem.is_empty());
        std::fs::remove_file(&path).unwrap();
    }
}
