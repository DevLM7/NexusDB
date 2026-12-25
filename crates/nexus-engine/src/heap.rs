use crate::error::{Error, Result, corrupt};
use crate::storage::{HEAP, PageId, Pages, SLOTS, u16_at, u32_at};

const HEADER: usize = 8;
const SLOT: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RowId {
    pub page: PageId,
    pub slot: u16,
}

impl RowId {
    pub fn key(self) -> [u8; 6] {
        let mut key = [0; 6];
        key[..4].copy_from_slice(&self.page.to_be_bytes());
        key[4..].copy_from_slice(&self.slot.to_be_bytes());
        key
    }

    pub fn from_key(bytes: &[u8]) -> Result<Self> {
        let key = bytes
            .get(bytes.len().saturating_sub(6)..)
            .filter(|key| key.len() == 6)
            .ok_or_else(|| corrupt("missing index record ID"))?;
        Ok(Self {
            page: u32::from_be_bytes(key[..4].try_into().unwrap()),
            slot: u16::from_be_bytes(key[4..].try_into().unwrap()),
        })
    }
}

struct Slots {
    next: PageId,
    records: Vec<Option<Vec<u8>>>,
}

impl Slots {
    fn empty() -> Self {
        Self {
            next: 0,
            records: Vec::new(),
        }
    }

    fn read(pages: &Pages, id: PageId) -> Result<Self> {
        let page = pages.read(id)?;
        let data = &page.data;
        if page.kind != SLOTS || data.len() < HEADER {
            return Err(corrupt("invalid slotted page"));
        }
        let next = u32_at(data, 0)?;
        let count = usize::from(u16_at(data, 4)?);
        let live = usize::from(u16_at(data, 6)?);
        let mut offset = HEADER + count * SLOT;
        if offset > data.len() {
            return Err(corrupt("slot directory exceeds payload"));
        }
        let mut records = Vec::with_capacity(count);
        let mut actual = 0;
        for slot in 0..count {
            let pos = HEADER + slot * SLOT;
            let start = usize::from(u16_at(data, pos)?);
            let len = usize::from(u16_at(data, pos + 2)?);
            if start == 0 && len == 0 {
                records.push(None);
                continue;
            }
            if len == 0 || start != offset || start + len > data.len() {
                return Err(corrupt("invalid record slot offset or length"));
            }
            records.push(Some(data[start..start + len].to_vec()));
            offset += len;
            actual += 1;
        }
        if actual != live || offset != data.len() {
            return Err(corrupt("slot page accounting mismatch"));
        }
        Ok(Self { next, records })
    }

    fn size(&self) -> usize {
        HEADER
            + self.records.len() * SLOT
            + self.records.iter().flatten().map(Vec::len).sum::<usize>()
    }

    fn write(&self, pages: &mut Pages, id: PageId) -> Result<()> {
        let mut bytes = vec![0; HEADER + self.records.len() * SLOT];
        bytes[..4].copy_from_slice(&self.next.to_le_bytes());
        bytes[4..6].copy_from_slice(&(self.records.len() as u16).to_le_bytes());
        bytes[6..8].copy_from_slice(&(self.records.iter().flatten().count() as u16).to_le_bytes());
        for (slot, value) in self.records.iter().enumerate() {
            if let Some(value) = value {
                let pos = HEADER + slot * SLOT;
                let offset = bytes.len() as u16;
                bytes[pos..pos + 2].copy_from_slice(&offset.to_le_bytes());
                bytes[pos + 2..pos + 4].copy_from_slice(&(value.len() as u16).to_le_bytes());
                bytes.extend_from_slice(value);
            }
        }
        pages.put(id, SLOTS, bytes)
    }
}

struct Directory {
    first: PageId,
    last: PageId,
    hint: PageId,
}

impl Directory {
    fn read(pages: &Pages, root: PageId) -> Result<Self> {
        let page = pages.read(root)?;
        if page.kind != HEAP || page.data.len() != 12 {
            return Err(corrupt("invalid heap directory"));
        }
        let directory = Self {
            first: u32_at(&page.data, 0)?,
            last: u32_at(&page.data, 4)?,
            hint: u32_at(&page.data, 8)?,
        };
        if (directory.first == 0) != (directory.last == 0)
            || (directory.first == 0 && directory.hint != 0)
        {
            return Err(corrupt("invalid heap directory pointers"));
        }
        Ok(directory)
    }

    fn write(&self, pages: &mut Pages, root: PageId) -> Result<()> {
        let bytes = [self.first, self.last, self.hint]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        pages.put(root, HEAP, bytes)
    }
}

pub(crate) fn create(pages: &mut Pages) -> Result<PageId> {
    let root = pages.allocate()?;
    Directory {
        first: 0,
        last: 0,
        hint: 0,
    }
    .write(pages, root)?;
    Ok(root)
}

pub(crate) fn insert(pages: &mut Pages, root: PageId, record: Vec<u8>) -> Result<RowId> {
    if record.is_empty() || record.len() + HEADER + SLOT > pages.capacity {
        return Err(Error::Limit("record must fit on a single heap page"));
    }
    let mut directory = Directory::read(pages, root)?;
    let mut tail = None;
    for id in [directory.hint, directory.last] {
        if id == 0 || (id == directory.last && tail.is_some()) {
            continue;
        }
        let mut slots = Slots::read(pages, id)?;
        let vacant = slots.records.iter().position(Option::is_none);
        if slots.size() + record.len() + vacant.map_or(SLOT, |_| 0) <= pages.capacity {
            let slot = vacant.unwrap_or(slots.records.len());
            if vacant.is_some() {
                slots.records[slot] = Some(record);
            } else {
                slots.records.push(Some(record));
            }
            slots.write(pages, id)?;
            return Ok(RowId {
                page: id,
                slot: slot as u16,
            });
        }
        if id == directory.last {
            tail = Some(slots);
        }
    }
    let id = pages.allocate()?;
    if let Some(mut tail) = tail {
        if tail.next != 0 {
            return Err(corrupt("heap tail already has a successor"));
        }
        tail.next = id;
        tail.write(pages, directory.last)?;
    } else {
        directory.first = id;
    }
    directory.last = id;
    directory.hint = 0;
    directory.write(pages, root)?;
    Slots {
        next: 0,
        records: vec![Some(record)],
    }
    .write(pages, id)?;
    Ok(RowId { page: id, slot: 0 })
}

pub(crate) fn get(pages: &Pages, id: RowId) -> Result<Vec<u8>> {
    Slots::read(pages, id.page)?
        .records
        .get_mut(usize::from(id.slot))
        .and_then(Option::take)
        .ok_or_else(|| corrupt("index references an absent heap record"))
}

pub(crate) fn delete(pages: &mut Pages, root: PageId, id: RowId) -> Result<()> {
    let mut slots = Slots::read(pages, id.page)?;
    if slots
        .records
        .get_mut(usize::from(id.slot))
        .and_then(Option::take)
        .is_none()
    {
        return Err(corrupt("cannot delete absent heap record"));
    }
    while slots.records.last().is_some_and(Option::is_none) {
        slots.records.pop();
    }
    slots.write(pages, id.page)?;
    let mut directory = Directory::read(pages, root)?;
    if directory.hint != id.page {
        directory.hint = id.page;
        directory.write(pages, root)?;
    }
    Ok(())
}

pub(crate) struct Scan<'a> {
    pages: &'a Pages,
    current: PageId,
    next: PageId,
    budget: PageId,
    records: std::iter::Enumerate<std::vec::IntoIter<Option<Vec<u8>>>>,
}

pub(crate) fn scan(pages: &Pages, root: PageId) -> Result<Scan<'_>> {
    Ok(Scan {
        pages,
        current: 0,
        next: Directory::read(pages, root)?.first,
        budget: pages.high_water()?,
        records: Slots::empty().records.into_iter().enumerate(),
    })
}

impl Iterator for Scan<'_> {
    type Item = Result<(RowId, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((slot, value)) = self
                .records
                .find_map(|(slot, value)| value.map(|value| (slot, value)))
            {
                return Some(Ok((
                    RowId {
                        page: self.current,
                        slot: slot as u16,
                    },
                    value,
                )));
            }
            if self.next == 0 {
                return None;
            }
            if self.budget == 0 {
                self.next = 0;
                return Some(Err(corrupt("cyclic heap chain")));
            }
            self.budget -= 1;
            self.current = self.next;
            self.next = 0;
            match Slots::read(self.pages, self.current) {
                Ok(slots) => {
                    self.next = slots.next;
                    self.records = slots.records.into_iter().enumerate();
                }
                Err(error) => return Some(Err(error)),
            }
        }
    }
}

pub(crate) fn truncate(pages: &mut Pages, root: PageId) -> Result<()> {
    let mut id = Directory::read(pages, root)?.first;
    while id != 0 {
        let next = Slots::read(pages, id)?.next;
        pages.free(id)?;
        id = next;
    }
    Directory {
        first: 0,
        last: 0,
        hint: 0,
    }
    .write(pages, root)
}
