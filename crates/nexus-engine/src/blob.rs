use crate::error::{Error, Result, corrupt};
use crate::storage::{BLOB, PageId, Pages, u32_at};

const MAX_BYTES: usize = 2 * 1024 * 1024;

fn chain(pages: &Pages, root: PageId) -> Result<(Vec<PageId>, Vec<u8>)> {
    let mut ids = Vec::new();
    let mut data = Vec::new();
    let mut current = root;
    let limit = MAX_BYTES.div_ceil(pages.capacity - 4);
    while current != 0 {
        if ids.len() >= limit {
            return Err(corrupt("catalog chain exceeds maximum length"));
        }
        let page = pages.read(current)?;
        if page.kind != BLOB {
            return Err(corrupt("invalid catalog page"));
        }
        ids.push(current);
        current = u32_at(&page.data, 0)?;
        if (current != 0 && page.data.len() != pages.capacity)
            || data.len() + page.data.len() - 4 > MAX_BYTES
        {
            return Err(corrupt("invalid catalog page length"));
        }
        data.extend_from_slice(&page.data[4..]);
    }
    Ok((ids, data))
}

pub(crate) fn read(pages: &Pages, root: PageId) -> Result<Vec<u8>> {
    Ok(chain(pages, root)?.1)
}

pub(crate) fn write(pages: &mut Pages, root: PageId, data: &[u8]) -> Result<()> {
    if data.len() > MAX_BYTES {
        return Err(Error::Limit("catalog size"));
    }
    let (mut ids, _) = chain(pages, root)?;
    let chunk_size = pages.capacity - 4;
    let needed = data.len().div_ceil(chunk_size).max(1);
    while ids.len() < needed {
        ids.push(pages.allocate()?);
    }
    for (i, &id) in ids[..needed].iter().enumerate() {
        let next = if i + 1 < needed { ids[i + 1] } else { 0 };
        let mut bytes = next.to_le_bytes().to_vec();
        bytes.extend_from_slice(&data[i * chunk_size..((i + 1) * chunk_size).min(data.len())]);
        pages.put(id, BLOB, bytes)?;
    }
    for &id in &ids[needed..] {
        pages.free(id)?;
    }
    Ok(())
}
