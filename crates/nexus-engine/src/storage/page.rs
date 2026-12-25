use super::{PAGE_OVERHEAD, Page, PageId, u32_at};
use crate::error::{Error, Result, corrupt};
use std::fs::File;
use std::io::{Read, Write};

const MAGIC: &[u8; 8] = b"NEXUSDB\0";
const VERSION: u32 = 1;
const HEADER_BYTES: usize = 36;

pub(super) fn write_header(file: &mut File, size: usize, identity: [u8; 16]) -> Result<()> {
    let mut bytes = vec![0; size];
    bytes[..8].copy_from_slice(MAGIC);
    bytes[8..12].copy_from_slice(&VERSION.to_le_bytes());
    bytes[12..16].copy_from_slice(&(size as u32).to_le_bytes());
    bytes[16..32].copy_from_slice(&identity);
    let checksum = crc32fast::hash(&bytes[..32]);
    bytes[32..36].copy_from_slice(&checksum.to_le_bytes());
    file.write_all(&bytes)?;
    Ok(())
}

pub(super) fn read_header(file: &mut File) -> Result<(usize, [u8; 16])> {
    let mut bytes = [0; HEADER_BYTES];
    file.read_exact(&mut bytes)?;
    if &bytes[..8] != MAGIC || crc32fast::hash(&bytes[..32]) != u32_at(&bytes, 32)? {
        return Err(corrupt("database header magic or checksum"));
    }
    if u32_at(&bytes, 8)? != VERSION {
        return Err(Error::Unsupported("database format version".into()));
    }
    let size = u32_at(&bytes, 12)? as usize;
    if ![4096, 8192, 16384, 32768].contains(&size) {
        return Err(corrupt("invalid page size"));
    }
    Ok((size, bytes[16..32].try_into().unwrap()))
}

pub(super) fn encode(size: usize, id: PageId, page: &Page) -> Result<Vec<u8>> {
    if id == 0 || page.data.len() > size - PAGE_OVERHEAD {
        return Err(Error::Limit("page size"));
    }
    let mut bytes = vec![0; size];
    bytes[4..8].copy_from_slice(&id.to_le_bytes());
    bytes[8] = page.kind;
    bytes[12..16].copy_from_slice(&(page.data.len() as u32).to_le_bytes());
    bytes[16..16 + page.data.len()].copy_from_slice(&page.data);
    let checksum = crc32fast::hash(&bytes[4..]);
    bytes[..4].copy_from_slice(&checksum.to_le_bytes());
    Ok(bytes)
}

pub(super) fn decode(id: PageId, bytes: &[u8]) -> Result<Page> {
    if bytes.len() < PAGE_OVERHEAD
        || crc32fast::hash(&bytes[4..]) != u32_at(bytes, 0)?
        || u32_at(bytes, 4)? != id
        || bytes[8] > super::BRANCH
        || bytes[9..12] != [0; 3]
    {
        return Err(corrupt(format!("page {id} identity or checksum")));
    }
    let len = u32_at(bytes, 12)? as usize;
    let data = bytes
        .get(PAGE_OVERHEAD..)
        .and_then(|tail| tail.get(..len))
        .ok_or_else(|| corrupt(format!("page {id} payload length")))?;
    Ok(Page {
        kind: bytes[8],
        data: data.to_vec(),
    })
}
