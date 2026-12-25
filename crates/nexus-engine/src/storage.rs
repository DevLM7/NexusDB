mod page;
mod wal;

use crate::error::{Error, Result, corrupt};
use page::{decode, encode, read_header, write_header};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use wal::Wal;

#[cfg(test)]
fn crash_point(stage: &str) {
    if std::env::var("NEXUS_TEST_CRASH_STAGE").as_deref() == Ok(stage) {
        std::process::exit(24);
    }
}

pub(crate) type PageId = u32;
pub(crate) const SUPER: PageId = 1;
pub(crate) const CATALOG: PageId = 2;
pub(crate) const PAGE_OVERHEAD: usize = 16;
pub(crate) const FREE: u8 = 0;
pub(crate) const META: u8 = 1;
pub(crate) const BLOB: u8 = 2;
pub(crate) const HEAP: u8 = 3;
pub(crate) const SLOTS: u8 = 4;
pub(crate) const LEAF: u8 = 5;
pub(crate) const BRANCH: u8 = 6;

#[derive(Clone, Debug)]
pub struct Options {
    pub page_size: usize,
    pub cache_pages: usize,
    pub checkpoint_bytes: u64,
    pub max_transaction_pages: usize,
    pub max_result_rows: usize,
    pub max_work_rows: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            page_size: 8192,
            cache_pages: 512,
            checkpoint_bytes: 32 * 1024 * 1024,
            max_transaction_pages: 2048,
            max_result_rows: 10_000,
            max_work_rows: 25_000,
        }
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Metrics {
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub page_reads: u64,
    pub page_writes: u64,
    pub wal_bytes: u64,
    pub commits: u64,
    pub rollbacks: u64,
    pub conflicts: u64,
    pub checkpoints: u64,
    pub active_snapshots: u64,
}

#[derive(Debug, serde::Serialize)]
pub struct PageInfo {
    pub id: u32,
    pub kind: &'static str,
    pub payload_bytes: usize,
    pub records: Option<u16>,
    pub unused_bytes: usize,
}

#[derive(Debug)]
pub(crate) struct Page {
    pub kind: u8,
    pub data: Vec<u8>,
}

#[derive(Clone)]
pub struct Database {
    state: Arc<Mutex<State>>,
    options: Arc<Options>,
}

struct State {
    file: File,
    wal: Wal,
    size: usize,
    version: u64,
    failed: bool,
    cache_limit: usize,
    tick: u64,
    cache: HashMap<PageId, (u64, Arc<Page>)>,
    lru: BTreeSet<(u64, PageId)>,
    snapshots: BTreeMap<u64, usize>,
    history: HashMap<PageId, Vec<(u64, Arc<Page>)>>,
    metrics: Metrics,
}

#[derive(Clone, Copy)]
struct Meta {
    next: PageId,
    free: PageId,
    version: u64,
}

impl Meta {
    fn read(page: &Page) -> Result<Self> {
        if page.kind != META || page.data.len() != 16 {
            return Err(corrupt("invalid allocator metadata"));
        }
        let next = u32_at(&page.data, 0)?;
        let free = u32_at(&page.data, 4)?;
        if next <= CATALOG || (free != 0 && (free <= CATALOG || free >= next)) {
            return Err(corrupt("invalid allocator bounds"));
        }
        Ok(Self {
            next,
            free,
            version: u64::from_le_bytes(page.data[8..16].try_into().unwrap()),
        })
    }

    fn data(self) -> Vec<u8> {
        [
            self.next.to_le_bytes().as_slice(),
            &self.free.to_le_bytes(),
            &self.version.to_le_bytes(),
        ]
        .concat()
    }
}

pub(crate) fn u16_at(data: &[u8], offset: usize) -> Result<u16> {
    data.get(offset..offset + 2)
        .map(|bytes| u16::from_le_bytes(bytes.try_into().unwrap()))
        .ok_or_else(|| corrupt("truncated 16-bit field"))
}

pub(crate) fn u32_at(data: &[u8], offset: usize) -> Result<u32> {
    data.get(offset..offset + 4)
        .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
        .ok_or_else(|| corrupt("truncated 32-bit field"))
}

fn sidecar(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".wal");
    name.into()
}

impl Database {
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        let path = path.as_ref();
        if ![4096, 8192, 16384, 32768].contains(&options.page_size)
            || options.max_transaction_pages == 0
            || options.max_result_rows == 0
            || options.max_work_rows == 0
            || options.checkpoint_bytes == 0
        {
            return Err(Error::Invalid("invalid database options".into()));
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => Error::Locked,
            std::fs::TryLockError::Error(error) => Error::Io(error),
        })?;
        let new_file = file.metadata()?.len() == 0;
        let (size, identity) = if new_file {
            let mut identity = [0; 16];
            getrandom::getrandom(&mut identity)
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            (options.page_size, identity)
        } else {
            read_header(&mut file)?
        };
        let mut wal = Wal::open(&sidecar(path), identity)?;
        if new_file {
            write_header(&mut file, size, identity)?;
            let meta = Meta {
                next: CATALOG + 1,
                free: 0,
                version: 0,
            };
            write_page(
                &mut file,
                size,
                SUPER,
                &encode(
                    size,
                    SUPER,
                    &Page {
                        kind: META,
                        data: meta.data(),
                    },
                )?,
            )?;
            write_page(
                &mut file,
                size,
                CATALOG,
                &encode(
                    size,
                    CATALOG,
                    &Page {
                        kind: BLOB,
                        data: vec![0; 4],
                    },
                )?,
            )?;
            file.sync_all()?;
            sync_parent(path)?;
        }
        wal.recover(&mut file, size)?;
        let mut bytes = vec![0; size];
        file.seek(SeekFrom::Start(size as u64))?;
        file.read_exact(&mut bytes)?;
        let meta = Meta::read(&decode(SUPER, &bytes)?)?;
        if file.metadata()?.len() != u64::from(meta.next) * size as u64 {
            return Err(corrupt("database length does not match allocator metadata"));
        }
        let state = State {
            file,
            wal,
            size,
            version: meta.version,
            failed: false,
            cache_limit: options.cache_pages,
            tick: 0,
            cache: HashMap::new(),
            lru: BTreeSet::new(),
            snapshots: BTreeMap::new(),
            history: HashMap::new(),
            metrics: Metrics::default(),
        };
        Ok(Self {
            state: Arc::new(Mutex::new(state)),
            options: Arc::new(options),
        })
    }

    fn state(&self) -> Result<MutexGuard<'_, State>> {
        let state = self.state.lock().map_err(|_| Error::Unavailable)?;
        if state.failed {
            Err(Error::Unavailable)
        } else {
            Ok(state)
        }
    }

    pub(crate) fn options(&self) -> &Options {
        &self.options
    }

    pub fn page_size(&self) -> Result<usize> {
        Ok(self.state()?.size)
    }

    pub fn metrics(&self) -> Result<Metrics> {
        Ok(self.state()?.metrics.clone())
    }

    pub fn checkpoint(&self) -> Result<()> {
        self.state()?.checkpoint()
    }

    pub fn backup(&self, destination: impl AsRef<Path>) -> Result<()> {
        let destination = destination.as_ref();
        if sidecar(destination).try_exists()? {
            return Err(Error::Exists("backup destination WAL".into()));
        }
        let mut state = self.state()?;
        state.checkpoint()?;
        let mut backup = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(destination)?;
        state.file.seek(SeekFrom::Start(0))?;
        std::io::copy(&mut state.file, &mut backup)?;
        backup.sync_all()?;
        sync_parent(destination)
    }

    pub fn inspect(&self) -> Result<Vec<PageInfo>> {
        let mut state = self.state()?;
        let next = Meta::read(state.read(SUPER)?.as_ref())?.next;
        if next as usize > self.options.max_work_rows {
            return Err(Error::Limit("pages in inspection"));
        }
        (1..next)
            .map(|id| {
                let page = state.read(id)?;
                let (kind, records) = match page.kind {
                    FREE => ("free", None),
                    META => ("allocator", None),
                    BLOB => ("catalog", None),
                    HEAP => ("heap directory", None),
                    SLOTS => ("heap records", Some(u16_at(&page.data, 6)?)),
                    LEAF => ("index leaf", Some(u16_at(&page.data, 0)?)),
                    BRANCH => ("index branch", Some(u16_at(&page.data, 0)?)),
                    _ => return Err(corrupt("unknown page kind")),
                };
                Ok(PageInfo {
                    id,
                    kind,
                    payload_bytes: page.data.len(),
                    records,
                    unused_bytes: state.size - PAGE_OVERHEAD - page.data.len(),
                })
            })
            .collect()
    }

    pub(crate) fn begin_pages(&self) -> Result<Pages> {
        let mut state = self.state()?;
        if state.metrics.active_snapshots >= 128 {
            return Err(Error::Limit("active snapshots"));
        }
        let version = state.version;
        *state.snapshots.entry(version).or_default() += 1;
        state.metrics.active_snapshots += 1;
        Ok(Pages {
            db: self.clone(),
            version,
            capacity: state.size - PAGE_OVERHEAD,
            dirty: BTreeMap::new(),
            committed: false,
            stats: Cell::new([0; 3]),
        })
    }
}

fn sync_parent(_path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(
        _path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?
    .sync_all()?;
    Ok(())
}

fn write_page(file: &mut File, size: usize, id: PageId, bytes: &[u8]) -> Result<()> {
    file.seek(SeekFrom::Start(u64::from(id) * size as u64))?;
    file.write_all(bytes)?;
    Ok(())
}

impl State {
    fn read(&mut self, id: PageId) -> Result<Arc<Page>> {
        if id == 0 {
            return Err(corrupt("page zero is reserved"));
        }
        self.tick += 1;
        if let Some((stamp, page)) = self.cache.get_mut(&id) {
            self.metrics.cache_hits += 1;
            self.lru.remove(&(*stamp, id));
            self.lru.insert((self.tick, id));
            *stamp = self.tick;
            return Ok(page.clone());
        }
        self.metrics.cache_misses += 1;
        self.metrics.page_reads += 1;
        let mut bytes = vec![0; self.size];
        self.file
            .seek(SeekFrom::Start(u64::from(id) * self.size as u64))?;
        self.file.read_exact(&mut bytes)?;
        let page = Arc::new(decode(id, &bytes)?);
        if self.cache.len() == self.cache_limit
            && let Some(&(stamp, evicted)) = self
                .lru
                .iter()
                .find(|(_, id)| Arc::strong_count(&self.cache[id].1) == 1)
        {
            self.lru.remove(&(stamp, evicted));
            self.cache.remove(&evicted);
        }
        if self.cache.len() < self.cache_limit {
            self.lru.insert((self.tick, id));
            self.cache.insert(id, (self.tick, page.clone()));
        }
        Ok(page)
    }

    fn checkpoint(&mut self) -> Result<()> {
        let result = self.file.sync_all().map_err(Error::from).and_then(|()| {
            #[cfg(test)]
            crash_point("checkpoint-data-synced");
            self.wal.reset()
        });
        if result.is_err() {
            self.failed = true;
        }
        result?;
        self.metrics.checkpoints += 1;
        Ok(())
    }

    fn finish_snapshot(&mut self, version: u64, committed: bool) {
        if let Some(count) = self.snapshots.get_mut(&version) {
            *count -= 1;
            if *count == 0 {
                self.snapshots.remove(&version);
            }
        }
        self.metrics.active_snapshots -= 1;
        self.metrics.rollbacks += u64::from(!committed);
        if let Some((&oldest, _)) = self.snapshots.first_key_value() {
            self.history.retain(|_, versions| {
                versions.drain(..versions.partition_point(|(end, _)| *end <= oldest));
                !versions.is_empty()
            });
        } else {
            self.history.clear();
        }
    }
}

pub(crate) type Dirty = BTreeMap<PageId, Arc<Page>>;

pub(crate) struct Pages {
    db: Database,
    version: u64,
    pub capacity: usize,
    pub dirty: Dirty,
    committed: bool,
    stats: Cell<[u64; 3]>,
}

impl Pages {
    pub fn read(&self, id: PageId) -> Result<Arc<Page>> {
        if let Some(page) = self.dirty.get(&id) {
            return Ok(page.clone());
        }
        let mut state = self.db.state()?;
        if let Some(versions) = state.history.get(&id)
            && let Some((_, page)) =
                versions.get(versions.partition_point(|(end, _)| *end <= self.version))
        {
            return Ok(page.clone());
        }
        let before = [
            state.metrics.page_reads,
            state.metrics.cache_hits,
            state.metrics.cache_misses,
        ];
        let page = state.read(id)?;
        let [reads, hits, misses] = self.stats.get();
        self.stats.set([
            reads + state.metrics.page_reads - before[0],
            hits + state.metrics.cache_hits - before[1],
            misses + state.metrics.cache_misses - before[2],
        ]);
        Ok(page)
    }

    pub fn read_stats(&self) -> [u64; 3] {
        self.stats.get()
    }

    pub fn high_water(&self) -> Result<PageId> {
        Ok(Meta::read(self.read(SUPER)?.as_ref())?.next)
    }

    pub fn put(&mut self, id: PageId, kind: u8, data: Vec<u8>) -> Result<()> {
        if data.len() > self.capacity {
            return Err(Error::Limit("bytes in a page record"));
        }
        let limit = self
            .db
            .options
            .max_transaction_pages
            .min(wal::MAX_BODY / (self.capacity + PAGE_OVERHEAD + 4) - 1);
        if self.dirty.len() >= limit && !self.dirty.contains_key(&id) {
            return Err(Error::Limit("dirty pages in one transaction"));
        }
        self.dirty.insert(id, Arc::new(Page { kind, data }));
        Ok(())
    }

    pub fn allocate(&mut self) -> Result<PageId> {
        let mut meta = Meta::read(self.read(SUPER)?.as_ref())?;
        let id = if meta.free == 0 {
            let id = meta.next;
            meta.next = meta.next.checked_add(1).ok_or(Error::Limit("page IDs"))?;
            id
        } else {
            let id = meta.free;
            let page = self.read(id)?;
            if page.kind != FREE || page.data.len() != 4 {
                return Err(corrupt("invalid free-list page"));
            }
            meta.free = u32_at(&page.data, 0)?;
            if meta.free == id
                || (meta.free != 0 && (meta.free <= CATALOG || meta.free >= meta.next))
            {
                return Err(corrupt("invalid free-list link"));
            }
            id
        };
        self.put(SUPER, META, meta.data())?;
        self.put(id, FREE, vec![0; 4])?;
        Ok(id)
    }

    pub fn free(&mut self, id: PageId) -> Result<()> {
        let mut meta = Meta::read(self.read(SUPER)?.as_ref())?;
        if id <= CATALOG || id >= meta.next || self.read(id)?.kind == FREE {
            return Err(corrupt("cannot free page"));
        }
        self.put(id, FREE, meta.free.to_le_bytes().to_vec())?;
        meta.free = id;
        self.put(SUPER, META, meta.data())
    }

    pub fn commit(mut self) -> Result<()> {
        if self.dirty.is_empty() {
            self.committed = true;
            return Ok(());
        }
        let mut meta = Meta::read(self.read(SUPER)?.as_ref())?;
        meta.version = self
            .version
            .checked_add(1)
            .ok_or(Error::Limit("transaction IDs"))?;
        self.put(SUPER, META, meta.data())?;
        let mut state = self.db.state()?;
        if state.version != self.version {
            state.metrics.conflicts += 1;
            return Err(Error::Conflict);
        }
        let size = state.size;
        let images: Vec<_> = self
            .dirty
            .iter()
            .map(|(&id, page)| Ok((id, encode(size, id, page)?)))
            .collect::<Result<_>>()?;
        if state.wal.len() >= self.db.options.checkpoint_bytes {
            state.checkpoint()?;
        }
        let mut old = Vec::new();
        if state.metrics.active_snapshots > 1 {
            let old_next = Meta::read(state.read(SUPER)?.as_ref())?.next;
            let retained: usize = state.history.values().map(Vec::len).sum();
            if retained.saturating_add(images.len())
                > self.db.options.max_transaction_pages.saturating_mul(4)
            {
                return Err(Error::Limit("page versions retained by active snapshots"));
            }
            for &(id, _) in &images {
                if id < old_next {
                    old.push((id, state.read(id)?));
                }
            }
        }
        let result: Result<()> = (|| {
            state.metrics.wal_bytes += state.wal.append(meta.version, &images)?;
            #[cfg(test)]
            crash_point("wal-synced");
            for (id, image) in &images {
                write_page(&mut state.file, size, *id, image)?;
                #[cfg(test)]
                if *id == SUPER {
                    crash_point("partial-data-flush");
                }
                state.metrics.page_writes += 1;
                if let Some((stamp, _)) = state.cache.remove(id) {
                    state.lru.remove(&(stamp, *id));
                }
            }
            Ok(())
        })();
        if result.is_err() {
            state.failed = true;
        }
        result?;
        for (id, page) in old {
            state
                .history
                .entry(id)
                .or_default()
                .push((meta.version, page));
        }
        state.version = meta.version;
        state.metrics.commits += 1;
        self.committed = true;
        Ok(())
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        if let Ok(mut state) = self.db.state.lock() {
            state.finish_snapshot(self.version, self.committed);
        }
    }
}
