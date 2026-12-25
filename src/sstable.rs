use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::crc::Crc32;
use crate::memtable::{Entry, Memtable};

// File layout, integers little endian:
//   records: crc32 (u32) | kind (u8) | key len (u32) | key | value
//   index:   key len (u32) | key | record offset (u64) | record len (u32)
//   footer:  index offset (u64) | index crc32 (u32) | magic
// Records and index are sorted by key.
const PUT: u8 = 1;
const DELETE: u8 = 2;
const MAGIC: &[u8; 4] = b"SST1";
const FOOTER_LEN: usize = 16;

struct IndexEntry {
    key: Vec<u8>,
    offset: u64,
    len: u32,
}

pub struct SsTable {
    file: File,
    // Holds every key. TODO: one entry per block once tables get bigger.
    index: Vec<IndexEntry>,
}

impl SsTable {
    /// Writes to a temporary file first, so `path` never holds half a table.
    pub fn write(path: &Path, mem: &Memtable) -> io::Result<()> {
        let tmp = path.with_extension("tmp");
        let mut out = BufWriter::new(File::create(&tmp)?);
        let mut index = Vec::new();
        let mut offset = 0u64;

        for (key, entry) in mem.iter() {
            let (kind, value) = match entry {
                Some(v) => (PUT, v.as_slice()),
                None => (DELETE, &[][..]),
            };
            let mut body = Vec::with_capacity(5 + key.len() + value.len());
            body.push(kind);
            body.extend_from_slice(&(key.len() as u32).to_le_bytes());
            body.extend_from_slice(key);
            body.extend_from_slice(value);
            out.write_all(&crc32(&body).to_le_bytes())?;
            out.write_all(&body)?;

            let len = 4 + body.len() as u32;
            index.extend_from_slice(&(key.len() as u32).to_le_bytes());
            index.extend_from_slice(key);
            index.extend_from_slice(&offset.to_le_bytes());
            index.extend_from_slice(&len.to_le_bytes());
            offset += len as u64;
        }

        out.write_all(&index)?;
        out.write_all(&offset.to_le_bytes())?;
        out.write_all(&crc32(&index).to_le_bytes())?;
        out.write_all(MAGIC)?;
        out.flush()?;
        out.get_ref().sync_all()?;
        drop(out);
        fs::rename(&tmp, path)?;
        sync_parent(path)
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        let index_end = size
            .checked_sub(FOOTER_LEN as u64)
            .ok_or_else(|| corrupt("table too short"))?;

        let mut footer = [0; FOOTER_LEN];
        file.seek(SeekFrom::Start(index_end))?;
        file.read_exact(&mut footer)?;
        let index_start = u64::from_le_bytes(footer[0..8].try_into().unwrap());
        let crc = u32::from_le_bytes(footer[8..12].try_into().unwrap());
        if &footer[12..] != MAGIC || index_start > index_end {
            return Err(corrupt("bad table footer"));
        }

        let mut buf = vec![0; (index_end - index_start) as usize];
        file.seek(SeekFrom::Start(index_start))?;
        file.read_exact(&mut buf)?;
        if crc32(&buf) != crc {
            return Err(corrupt("bad table index"));
        }
        let index = parse_index(&buf).ok_or_else(|| corrupt("bad table index"))?;
        Ok(Self { file, index })
    }

    /// Same meaning as `Memtable::get`: `Some(None)` is a deleted key.
    pub fn get(&self, key: &[u8]) -> io::Result<Option<Entry>> {
        let Ok(i) = self.index.binary_search_by(|e| e.key.as_slice().cmp(key)) else {
            return Ok(None);
        };
        let IndexEntry { offset, len, .. } = self.index[i];
        let mut record = vec![0; len as usize];
        let mut file = &self.file;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut record)?;

        let value_start = 9 + key.len();
        if record.len() < value_start || crc32(&record[4..]).to_le_bytes() != record[..4] {
            return Err(corrupt("bad table record"));
        }
        match record[4] {
            PUT => Ok(Some(Some(record.split_off(value_start)))),
            DELETE => Ok(Some(None)),
            _ => Err(corrupt("unknown record kind")),
        }
    }
}

// The rename itself is only durable once the directory is synced.
#[cfg(unix)]
fn sync_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => File::open(dir)?.sync_all(),
        _ => File::open(".")?.sync_all(),
    }
}

// std can't open directories on Windows, so this relies on the NTFS journal.
#[cfg(not(unix))]
fn sync_parent(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn parse_index(mut buf: &[u8]) -> Option<Vec<IndexEntry>> {
    let mut index = Vec::new();
    while !buf.is_empty() {
        let (key_len, rest) = buf.split_first_chunk()?;
        let (key, rest) = rest.split_at_checked(u32::from_le_bytes(*key_len) as usize)?;
        let (offset, rest) = rest.split_first_chunk()?;
        let (len, rest) = rest.split_first_chunk()?;
        index.push(IndexEntry {
            key: key.to_vec(),
            offset: u64::from_le_bytes(*offset),
            len: u32::from_le_bytes(*len),
        });
        buf = rest;
    }
    Some(index)
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = Crc32::new();
    c.update(data);
    c.finish()
}

fn corrupt(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_table(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("lsm-kv-{}-{}.sst", std::process::id(), name));
        let _ = fs::remove_file(&p);
        p
    }

    fn sample() -> Memtable {
        let mut mem = Memtable::new();
        mem.put(b"apple", b"red");
        mem.put(b"empty", b"");
        mem.put(b"plum", b"blue");
        mem.delete(b"kiwi");
        mem
    }

    #[test]
    fn finds_what_was_written() {
        let path = temp_table("roundtrip");
        SsTable::write(&path, &sample()).unwrap();
        let table = SsTable::open(&path).unwrap();
        assert_eq!(table.get(b"apple").unwrap(), Some(Some(b"red".to_vec())));
        assert_eq!(table.get(b"plum").unwrap(), Some(Some(b"blue".to_vec())));
        assert_eq!(table.get(b"banana").unwrap(), None);
        drop(table);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn tombstone_differs_from_empty_value() {
        let path = temp_table("tombstone");
        SsTable::write(&path, &sample()).unwrap();
        let table = SsTable::open(&path).unwrap();
        assert_eq!(table.get(b"kiwi").unwrap(), Some(None));
        assert_eq!(table.get(b"empty").unwrap(), Some(Some(Vec::new())));
        drop(table);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn flipped_byte_in_record_is_an_error() {
        let path = temp_table("flipped");
        SsTable::write(&path, &sample()).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        let pos = bytes.windows(3).position(|w| w == b"red").unwrap();
        bytes[pos] ^= 1;
        fs::write(&path, &bytes).unwrap();

        let table = SsTable::open(&path).unwrap();
        let err = table.get(b"apple").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(table.get(b"plum").is_ok());
        drop(table);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn truncated_table_does_not_open() {
        let path = temp_table("truncated");
        SsTable::write(&path, &sample()).unwrap();
        let bytes = fs::read(&path).unwrap();
        for len in [0, 5, bytes.len() - 1] {
            fs::write(&path, &bytes[..len]).unwrap();
            let err = SsTable::open(&path).err().unwrap();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
        fs::remove_file(&path).unwrap();
    }
}
