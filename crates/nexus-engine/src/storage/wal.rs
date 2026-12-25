use super::{PageId, SUPER, page::decode, u32_at, write_page};
use crate::error::{Result, corrupt};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

const MAGIC: &[u8; 8] = b"NXWAL\x01\0\0";
const HEADER: u64 = 28;
const RECORD: &[u8; 4] = b"NXTX";
const COMMIT: &[u8; 4] = b"DONE";
pub(super) const MAX_BODY: usize = 64 * 1024 * 1024;

pub(super) struct Wal {
    file: File,
    len: u64,
}

impl Wal {
    pub fn open(path: &Path, identity: [u8; 16]) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let len = file.metadata()?.len();
        let mut header = [0; HEADER as usize];
        header[..8].copy_from_slice(MAGIC);
        header[8..24].copy_from_slice(&identity);
        let checksum = crc32fast::hash(&header[..24]);
        header[24..].copy_from_slice(&checksum.to_le_bytes());
        if len == 0 {
            file.write_all(&header)?;
            file.sync_all()?;
            super::sync_parent(path)?;
        } else {
            let mut actual = [0; HEADER as usize];
            file.read_exact(&mut actual)?;
            if actual != header {
                return Err(corrupt("WAL header does not match database"));
            }
        }
        Ok(Self {
            file,
            len: len.max(HEADER),
        })
    }

    pub fn len(&self) -> u64 {
        self.len - HEADER
    }

    pub fn reset(&mut self) -> Result<()> {
        self.file.set_len(HEADER)?;
        self.file.sync_all()?;
        self.len = HEADER;
        Ok(())
    }

    pub fn append(&mut self, version: u64, images: &[(PageId, Vec<u8>)]) -> Result<u64> {
        let mut hasher = crc32fast::Hasher::new();
        let mut prefix = Vec::with_capacity(12);
        prefix.extend_from_slice(&version.to_le_bytes());
        prefix.extend_from_slice(&(images.len() as u32).to_le_bytes());
        hasher.update(&prefix);
        let mut len = prefix.len() + COMMIT.len();
        for (id, page) in images {
            len += 4 + page.len();
            hasher.update(&id.to_le_bytes());
            hasher.update(page);
        }
        hasher.update(COMMIT);
        if len > MAX_BODY {
            return Err(crate::Error::Limit("WAL transaction size"));
        }
        self.file.seek(SeekFrom::Start(self.len))?;
        self.file.write_all(RECORD)?;
        self.file.write_all(&(len as u32).to_le_bytes())?;
        self.file.write_all(&hasher.finalize().to_le_bytes())?;
        self.file.write_all(&prefix)?;
        for (id, page) in images {
            self.file.write_all(&id.to_le_bytes())?;
            self.file.write_all(page)?;
        }
        self.file.write_all(COMMIT)?;
        self.file.sync_all()?;
        let written = 12 + len as u64;
        self.len += written;
        Ok(written)
    }

    pub fn recover(&mut self, database: &mut File, size: usize) -> Result<()> {
        if self.len == HEADER {
            return Ok(());
        }
        self.file.seek(SeekFrom::Start(HEADER))?;
        let mut offset = HEADER;
        let mut last_version: Option<u64> = None;
        let entry_bytes = size + 4;
        while self.len - offset >= 12 {
            let mut header = [0; 12];
            self.file.read_exact(&mut header)?;
            let len = u32_at(&header, 4)? as usize;
            if &header[..4] != RECORD
                || !(16 + entry_bytes..=MAX_BODY).contains(&len)
                || !(len - 16).is_multiple_of(entry_bytes)
            {
                return Err(corrupt(format!("invalid WAL frame at {offset}")));
            }
            if self.len - offset - 12 < len as u64 {
                break;
            }
            let mut body = vec![0; len];
            self.file.read_exact(&mut body)?;
            if crc32fast::hash(&body) != u32_at(&header, 8)? || &body[len - 4..] != COMMIT {
                return Err(corrupt(format!(
                    "invalid WAL frame checksum or commit at {offset}"
                )));
            }
            let version = u64::from_le_bytes(body[..8].try_into().unwrap());
            if version == 0
                || last_version.is_some_and(|last| last.checked_add(1) != Some(version))
                || u32_at(&body, 8)? as usize != (len - 16) / entry_bytes
            {
                return Err(corrupt("invalid WAL transaction sequence or page count"));
            }
            let entries = &body[12..len - 4];
            let mut previous = 0;
            let mut high_water = 0;
            for entry in entries.chunks_exact(entry_bytes) {
                let id = u32_at(entry, 0)?;
                if id <= previous || (previous == 0 && id != SUPER) {
                    return Err(corrupt("invalid WAL page ordering"));
                }
                let page = decode(id, &entry[4..])?;
                if id == SUPER {
                    let meta = super::Meta::read(&page)?;
                    if meta.version != version {
                        return Err(corrupt("WAL version differs from metadata"));
                    }
                    high_water = meta.next;
                }
                if id >= high_water {
                    return Err(corrupt("WAL page outside file bounds"));
                }
                previous = id;
            }
            for entry in entries.chunks_exact(entry_bytes) {
                write_page(database, size, u32_at(entry, 0)?, &entry[4..])?;
            }
            last_version = Some(version);
            offset += 12 + len as u64;
        }
        database.sync_all()?;
        self.reset()
    }
}
