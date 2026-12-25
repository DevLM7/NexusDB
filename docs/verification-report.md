# NexusDB verification report

**Result:** The standalone Windows build passed all checks that ran. Docker deployment remains unverified on this host. Cluster features remain outside the current build.

**Run:** 25 December 2026 on Windows x86-64, using an Intel Core i5-1135G7 with four cores and eight logical processors. The engine source corresponds to the initial standalone build. The run used Rust 1.100.1, Python 3.11.5, Node.js 22.14.0, and the local PowerShell walkthrough. Network checks used isolated loopback listeners and fresh database files.

## Results

| Area | Result | Evidence |
| --- | --- | --- |
| Build and source checks | Passed | Formatting, Clippy with warnings treated as errors, the locked release build, and all 12 Cargo test entries completed. Cargo's count includes the crash-test child helper. |
| SQL and query planning | Passed | CRUD, typed parameter binding, all five supported join types and aggregate functions, NULL handling, `DISTINCT`, sorting, pagination, `CASE`, `UNION`, and `UNION ALL`. `EXPLAIN ANALYZE` reported the intended secondary index and one actual row. The Python differential suite matched SQLite on its selected queries. |
| Constraints and SQL errors | Passed | Checked `NOT NULL`, unique and primary keys, `CHECK`, the default value, integer and text size limits, arithmetic overflow, division by zero, and a structured unsupported-statement error. |
| Transactions and concurrency | Passed | Commit, full and statement rollback, savepoints, snapshot visibility, rollback on client disconnect, and concurrent writer conflict. A second session could not see an uncommitted row. The file lock rejected a second process opening the active database. |
| Storage and indexes | Passed | Page reuse, checksummed storage, bounded record decoding, and randomized B+ tree operations checked against an ordered reference model. Offline index validation reported two keys in each index in the walkthrough. |
| WAL and restart recovery | Passed | The walkthrough abruptly stopped its test server and read both committed rows after restart. Fault-injection tests covered exit after WAL sync, partial page flushing, and interrupted checkpointing. Tests also covered a short WAL tail and replay over a damaged page. |
| Backup and restore | Passed | Created a backup, verified six pages and two indexes, restored to a new file, and read both expected balances from the restored server. |
| CLI, protocols, and SDKs | Passed | Interactive and one-shot CLI queries, JSON and CSV output, live metrics, Rust native integration, three Python SDK tests, and two TypeScript/Node SDK tests. The PostgreSQL v3.0 simple-query path passed through psycopg2 2.9.9 with libpq 16. |
| TLS and role enforcement | Passed | Certificate-verified connections worked through the Rust CLI, Python and Node SDKs, and PostgreSQL adapter. An invalid token, a hostname mismatch, and reader attempts to run administrator operations were rejected. |
| Locked dependencies | Passed | OSV returned no advisories for the 63 Rust and three npm package versions queried on the run date. [OSV vulnerability database](https://osv.dev/) |
| Deployment configuration | Static checks passed | Compose and GitHub Actions YAML parsed. Compose included loopback publishing, the named data volume, and a health check. Docker and Podman were unavailable, and this checkout had no Git remote for a hosted CI run. |

The CLI walkthrough returned **Asha `100` and Leena `75`** after rollback and commit, after restart, and after restoration. The intentional constraint failure returned SQLSTATE `23000`.

## Performance measurements

Each run used an embedded release build, a fresh database, one client, 64-byte payloads, an 8 KiB page size, a 512-page cache, and 100 records per durable insert transaction. Range queries returned up to 32 rows. Rates and latencies are observations from one run per dataset.

| Dataset | Workload | Rate | P50 | P99 |
| --- | --- | ---: | ---: | ---: |
| 2,000 records | Durable insert batches | 219.6 transactions/s (~21,962 rows/s) | 4.489 ms | 5.925 ms |
| 2,000 records | Random primary-key lookups | 65,371 lookups/s | 12.9 µs | 36.2 µs |
| 2,000 records | Primary-key range queries | 3,966 queries/s | 238.3 µs | 513.9 µs |
| 10,000 records | Durable insert batches | 215.7 transactions/s (~21,568 rows/s) | 4.213 ms | 7.720 ms |
| 10,000 records | Random primary-key lookups | 34,970 lookups/s | 25.5 µs | 72.2 µs |
| 10,000 records | Primary-key range queries | 3,862 queries/s | 254.6 µs | 352.3 µs |

The 10,000-record database occupied 12,558,336 bytes and recorded 17,583,248 WAL bytes. Benchmark latency excludes TCP and TLS. The run leaves power-loss behavior, sustained concurrent throughput, and million-row performance unmeasured.

## Scope limits

- Docker Compose startup and Linux execution remain unverified in this run.
- PostgreSQL evidence covers v3.0 simple queries. Extended queries and binary results are outside the adapter's supported subset.
- Raft replication, failover, sharding, point-in-time recovery, Studio, and metrics exporters remain outside the implemented scope. The README lists the current SQL subset and feature status. [NexusDB README](../README.md)
- The TLS checks targeted role enforcement and certificate validation. The dependency check covered published OSV advisories for the lockfile versions.

## Reproduce the main checks

From the repository root in PowerShell, using a Rust installation with `rustfmt` and Clippy:

```powershell
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked
cargo build --release --locked -p nexus
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\scripts\test-nexus.ps1
$bench = ".nexus/bench-$([guid]::NewGuid().ToString('N')).nexus"
.\target\release\nexus.exe benchmark run $bench 10000
```

The commands above reproduce the main checks. Verification summary and benchmark measurements are included here.
