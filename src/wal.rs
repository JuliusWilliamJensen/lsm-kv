use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;

use crate::memtable::Memtable;

// Record layout: crc32 (u32 le) | len (u32 le) | payload
// payload:       kind (u8) | key len (u32 le) | key | value
// The crc covers len and payload, so a garbled length is caught too.
const PUT: u8 = 1;
const DELETE: u8 = 2;

pub struct Wal {
    out: BufWriter<File>,
}

impl Wal {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            out: BufWriter::new(file),
        })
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
        self.out.write_all(&payload)
    }

    pub fn sync(&mut self) -> io::Result<()> {
        self.out.flush()?;
        self.out.get_ref().sync_data()
    }
}

/// Rebuilds a memtable from the log. A torn or corrupt record ends the
/// replay: it can only be the tail of a write that never finished.
pub fn replay(path: &Path) -> io::Result<Memtable> {
    let mut buf = Vec::new();
    match File::open(path) {
        Ok(mut f) => f.read_to_end(&mut buf)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };

    let mut mem = Memtable::new();
    let mut pos = 0;
    while let Some((kind, key, value, next)) = read_record(&buf, pos) {
        match kind {
            PUT => mem.put(key, value),
            DELETE => mem.delete(key),
            _ => break,
        }
        pos = next;
    }
    Ok(mem)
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

// Plain bitwise CRC-32 (IEEE). Slow, but not worth a dependency yet.
struct Crc32(u32);

impl Crc32 {
    fn new() -> Self {
        Self(!0)
    }

    fn update(&mut self, data: &[u8]) {
        for &b in data {
            self.0 ^= b as u32;
            for _ in 0..8 {
                let mask = (self.0 & 1).wrapping_neg();
                self.0 = (self.0 >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
    }

    fn finish(&self) -> u32 {
        !self.0
    }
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
    fn crc_check_value() {
        let mut c = Crc32::new();
        c.update(b"123456789");
        assert_eq!(c.finish(), 0xCBF4_3926);
    }

    #[test]
    fn replay_restores_puts_and_deletes() {
        let path = temp_log("replay");
        {
            let mut wal = Wal::open(&path).unwrap();
            wal.put(b"a", b"1").unwrap();
            wal.put(b"b", b"2").unwrap();
            wal.delete(b"a").unwrap();
            wal.sync().unwrap();
        }
        let mem = replay(&path).unwrap();
        assert_eq!(mem.get(b"a"), Some(&None));
        assert_eq!(mem.get(b"b"), Some(&Some(b"2".to_vec())));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn torn_tail_is_ignored() {
        let path = temp_log("torn");
        {
            let mut wal = Wal::open(&path).unwrap();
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

        let mem = replay(&path).unwrap();
        assert_eq!(mem.len(), 1);
        assert_eq!(mem.get(b"keep"), Some(&Some(b"yes".to_vec())));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn missing_file_is_empty() {
        let mem = replay(&temp_log("missing")).unwrap();
        assert!(mem.is_empty());
    }
}
