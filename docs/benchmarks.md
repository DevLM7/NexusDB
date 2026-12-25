# Standalone benchmark

Measured on 14 December 2026 with a Windows x86-64 release build, Rust 1.100.1, and an Intel Core i5-1135G7 with four cores and eight logical processors. The benchmark used one embedded session, a fresh temporary database, 2,000 records with 64-byte payloads, an 8 KiB page size, a 512-page cache, and workload seed 12697. WAL sync was enabled for every committed transaction. Each insertion transaction contained 100 records.

| Workload | Operations | Rate per second | P50 | P95 | P99 | Max |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Durable insert transactions | 20 | 135.9 transactions | 7.189 ms | 9.855 ms | 10.059 ms | 10.059 ms |
| Random primary-key lookups | 2,000 | 24,644 lookups | 30.7 µs | 70.9 µs | 97.8 µs | 175.9 µs |
| Primary-key range queries, up to 32 rows each | 118 | 1,804 queries | 479.0 µs | 1,003.4 µs | 1,045.3 µs | 1,098.4 µs |

Batched inserts processed about 13,600 records/s. The final data file occupied 2,531,328 bytes. Engine counters reported 3,483,888 WAL bytes, 426 physical page reads and 425 page writes. Lookup and range checks validated the returned records or counts. The timings cover the embedded SQL execution path and its transaction commits. The run did not measure network overhead, single-row write throughput, sustained concurrency or million-row behavior.

```sh
cargo run --release --locked -p nexus -- benchmark run benchmark-fresh.nexus 2000
```

Choose a new path for each run. The command emits raw timings and engine counters as JSON. The file remains available for inspection.
