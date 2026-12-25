# Storage and recovery

## File layout

The version-1 database begins with a page-sized header. Its first 36 bytes contain an eight-byte magic value, four-byte format version, four-byte page size, 16-byte random database identity, and CRC32 over the first 32 bytes. Integers are little-endian except for ordered index keys. The file records its page size at creation and accepts 4, 8, 16, or 32 KiB pages. The default is 8 KiB.

Page `n` begins at `n × page_size`. Each page carries CRC32, page ID, page kind, three reserved bytes, and payload length. The CRC covers the entire page after the checksum, including unused space. Page 1 stores the next allocation ID, free-list head, and committed generation. Page 2 anchors the catalog. Catalog continuation pages store a next pointer and a chunk of a Postcard-encoded catalog. The catalog holds table and index roots, columns, constraints and statistics. Allocation and free-list changes commit with the data that uses them.

Each table has a heap directory with pointers to the first and last record pages and a reusable space hint. A slotted page begins with a next-page pointer, slot count, and live-record count. The slot directory records 16-bit offsets and lengths. A tombstone has a zero offset and length. Deletion compacts records while preserving live slot numbers. A record starts with a 16-bit column count, followed by tagged fields. Integers and reals use eight bytes, booleans use one byte, and text/blob fields use a 16-bit length followed by the bytes. The decoder checks offsets, field sizes, UTF-8 and the schema on access. `TRUNCATE` and `DROP TABLE` return record pages to the allocator.

## Index and query execution

Indexes are page-backed B+ trees with leaf links, ordered composite keys and a stable root page per index. Non-root nodes have at least eight entries or children. Inserts split full nodes, and deletes merge or redistribute siblings. Leaves encode each indexed value in order and append the physical page and slot ID. The row ID makes duplicates distinct internally. A unique index searches the logical key prefix before insertion and leaves rows with a `NULL` key component eligible for ordinary SQL unique semantics. Offline validation checks occupancy, separators, depth, leaf links, and index entries against the heap.

The binder resolves columns, validates supported expressions and binds parameters without interpolation. The planner compares sequential scans with B+ tree equality and range scans, including ranges after an equality prefix on a composite index. `ANALYZE` records row counts, live heap page counts, distinct counts, null counts and value bounds. Estimates can be stale until the next `ANALYZE`. `EXPLAIN ANALYZE` executes the read query and shows elapsed time, output row count, physical page reads and cache counters for that query. Joins use nested loops and aggregation groups by ordered keys. Sort, distinct and aggregate operators work in memory.

## Transactions and buffer pool

A transaction reads its starting page generation plus its own changes. Committed readers can run alongside a writer's uncommitted work. When other snapshots are active, commit retains their previous page images in memory. When the oldest reader finishes, obsolete images are reclaimed. An optimistic writer commits only if the database generation still matches its starting generation. This conservative rule rejects concurrent writes even on disjoint rows. Retry a rejected transaction from the start. Savepoints and statement failures restore the private page set. A file lock gives one process exclusive ownership of the database.

The buffer pool caches committed page images with LRU eviction. A page handed to a reader is reference-counted. The cache skips eviction of referenced frames and can bypass insertion under pressure. Uncommitted dirty pages live in a private transaction map. After a durable WAL commit, pages are written through to the data file and stale cache entries are invalidated. The pager mutex serializes physical I/O and commit publication.

## WAL and checkpoints

Every write transaction records its generation and all dirty after-images in one checksummed binary WAL frame with a commit marker. The sidecar starts with the data file identity. The engine syncs the WAL before writing any data page for that transaction and acknowledges success after the page writes. Since uncommitted pages never enter the data file, recovery only needs redo. Startup replays complete frames, discards a short final frame and rejects structurally complete frames with an invalid checksum or sequence. Replay can restart after interruption. Data pages are synced before the WAL is reset to its header. Checkpoints occur on request, on server shutdown, or before a later write once the configured WAL threshold is crossed.

Process-crash tests cover staged uncommitted data, the gap after WAL sync, partial data-page flushing, a checkpoint interrupted after data sync, and a short WAL tail. Durability depends on the local filesystem and storage honoring sync. Physical media loss, external modification, and multiprocess or cloud-sync coordination are outside this failure model. Store live data on a local disk outside synchronization folders for deployment.

## Limits

- Rows fit on one slotted page and index entries fit in 224 encoded bytes, including the six-byte row ID. Large text or blob values may fit in the heap and still exceed an index key limit.
- By default the pager caches 512 frames. Write transactions have an upper limit of 2,048 dirty pages and a 64 MiB WAL frame cap. Active snapshots, retained dirty versions, catalog size and savepoints are bounded.
- The default query caps are 25,000 units of row work, 10,000 result rows, 32 MiB of accumulated working rows and 8 MiB of result values. Results that exceed a limit return an error. Use indexed predicates or a smaller result limit for large tables.
- The WAL is a checkpoint-reset sidecar. Archive/PITR, online backup, query spill, persistent row-level locks, automatic heap compaction and low-level cancellation remain future work.
