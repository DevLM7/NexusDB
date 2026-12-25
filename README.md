# NexusDB

NexusDB is a standalone Rust relational database with its own page format, heap, B+ tree, transaction manager, and write-ahead log. Use `nexus-engine` as an embedded library or run `nexus` as a database server. The current release candidate covers one local database file and a documented SQL subset.

## Quick start

Build with stable Rust and a platform linker. On Windows, the MSVC toolchain needs Visual Studio Build Tools and a Windows SDK.

```sh
cargo build --release --locked -p nexus
cargo run --release --locked -p nexus -- server start
```

In a second terminal:

```sh
cargo run --release --locked -p nexus -- connect
```

```sql
CREATE TABLE accounts (id BIGINT PRIMARY KEY, owner TEXT NOT NULL, balance INTEGER CHECK (balance >= 0));
INSERT INTO accounts VALUES (1, 'Asha', 100), (2, 'Leena', 50);
CREATE INDEX accounts_owner ON accounts(owner);
BEGIN;
UPDATE accounts SET balance = balance + 25 WHERE id = 2;
COMMIT;
EXPLAIN ANALYZE SELECT * FROM accounts WHERE id = 2;
```

The default listener is `127.0.0.1:7432` and the default file is `.nexus/main.nexus`. Set `NEXUS_DB` to select a different file. `nexus database create analytics.nexus` creates a new standalone database file. A server serves one file at a time.

```sh
docker compose up --build
```

Compose publishes the development listener on host loopback and stores the database in the `nexus-data` volume. Set `NEXUS_PORT` to change the published port. The default Compose profile grants administrative access to local clients. See [security configuration](SECURITY.md) for TLS and tokens.

## Run the verification on Windows

Build the release binary, then run the walkthrough against a temporary local database and port.

```powershell
cargo build --release --locked -p nexus
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\scripts\test-nexus.ps1
```

The walkthrough checks SQL, index selection, rollback, crash recovery, and backup restoration. [Windows verification report](docs/verification-report.md)

## Interfaces

- The native server uses a versioned framed TCP protocol. The CLI supports an interactive SQL shell, JSON and CSV output, and offline storage, index and backup commands. [Native protocol](docs/protocol.md)
- Native clients are available as the async Rust `nexus::Client`, the synchronous Python `nexusdb.Connection`, and the Node.js TypeScript `Connection`. All bind `$1`, `$2`, and subsequent parameters as typed values. [SDK examples](docs/protocol.md#sdk-examples)
- Set `NEXUS_PG_BIND=127.0.0.1:7433` to opt into the PostgreSQL v3.0 simple-query adapter. Its database name is `nexus`. The adapter returns text results and accepts one statement per query message. [PostgreSQL subset](docs/protocol.md#postgresql-adapter)
- `nexus server status` returns live engine counters for commit, rollback, conflict, cache, disk, WAL and checkpoint activity.

## Maintenance

Stop the process that owns a file before running its offline commands. Backups acquire the database lock, checkpoint committed changes, and copy a coherent image to a new file. Restore uses a new destination and verifies the source first.

```sh
nexus storage inspect .nexus/main.nexus
nexus index validate .nexus/main.nexus
nexus backup create .nexus/main.nexus accounts-backup.nexus
nexus backup verify accounts-backup.nexus
nexus backup restore accounts-backup.nexus restored.nexus
nexus benchmark run benchmark.nexus 2000
```

## Status and architecture

| Capability | Status |
| --- | --- |
| Disk heap, free-list allocator, checksums, bounded page cache and disk B+ trees | Implemented and verified |
| SQL CRUD, constraints, joins, aggregates, sorts, unions and simple cost-based index selection | Implemented with the [SQL limits below](#sql-compatibility) |
| Page-versioned snapshots, savepoints, optimistic write conflicts, binary WAL, checkpoints and process recovery | Implemented and verified for the documented failure model |
| Offline backup, restore and index validation | Implemented and verified |
| Native server, CLI and Rust/Python/TypeScript clients | Implemented and verified |
| PostgreSQL v3.0 simple query | Experimental compatibility subset verified with psycopg2/libpq |
| Docker Compose and GitHub Actions | Configured for standalone operation, pending an end-to-end Docker run |
| Raft, clustered deployment, management HTTP API, Studio, Prometheus/OpenTelemetry and cluster chaos lab | Planned |
| Sharding, cross-shard transactions, PITR and advanced indexes | Unsupported |

```mermaid
flowchart TD
    Clients[CLI and SDKs] --> Session[Session and SQL binder]
    PG[PostgreSQL simple query] --> Session
    Embedded[Embedded Rust] --> Session
    Session --> Query[Planner and relational operators]
    Query --> Snapshot[Snapshot and private page writes]
    Snapshot --> Heap[Heap and B+ tree pages]
    Heap --> Cache[Page cache and disk file]
    Snapshot --> WAL[Commit WAL and redo]
    WAL --> Cache
```

[Storage and recovery design](docs/storage.md) · [Measured benchmarks](docs/benchmarks.md) · [Implementation progress](PROGRESS.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [MIT license](LICENSE)

## SQL compatibility

| Area | Supported subset |
| --- | --- |
| Data types | `BOOLEAN`, `SMALLINT`, `INTEGER`, `BIGINT`, finite `REAL` and `DOUBLE PRECISION`, `TEXT`, `VARCHAR`, `BLOB` and `NULL` |
| DDL | `CREATE TABLE`, `DROP TABLE`, `TRUNCATE`, `CREATE [UNIQUE] INDEX`, `DROP INDEX` |
| DML | `INSERT ... VALUES`, batch insert, `INSERT ... SELECT`, `SELECT`, `UPDATE`, `DELETE` |
| Expressions | Comparisons, checked arithmetic, three-valued Boolean logic, `IS NULL`, `BETWEEN`, `IN` lists, `LIKE` with `%` and `_`, `CASE`, positional parameters |
| Queries | Column and table aliases, `DISTINCT`, `ORDER BY` output references, `LIMIT`, `OFFSET`, `GROUP BY`, `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, inner/outer/cross joins, `UNION` and `UNION ALL` |
| Constraints | Primary keys, `UNIQUE`, `NOT NULL`, constant `DEFAULT`, and expression `CHECK` |
| Transactions | `BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `ROLLBACK TO`, `RELEASE SAVEPOINT` |
| Administration | `SHOW TABLES`, `DESCRIBE`, `EXPLAIN`, `EXPLAIN ANALYZE`, `ANALYZE`, `CHECKPOINT` |

Aggregation outputs use a top-level aggregate or an expression present in `GROUP BY`. Nested-loop joins support `ON` and cross products. SQL features outside the table include `ALTER TABLE`, views, foreign keys, UPSERT, `HAVING`, CTEs, subqueries, and window functions. Scalar text comparisons use binary order. An unsupported statement or modifier returns a structured error. The engine limits result and working rows and keeps individual records on one page. [Storage limits](docs/storage.md#limits)
