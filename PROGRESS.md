# Implementation progress

The standalone vertical slice is in place. `nexus-engine` owns the format, pager, before-image version retention, redo WAL, heap, B+ tree and relational engine. `nexus` owns native TCP, TLS, token authorization, CLI tools and the opt-in PostgreSQL simple-query listener. Language SDKs live in `sdk/`.

The on-disk recovery model is private uncommitted pages, durable WAL commit frames, write-through data pages and checkpoint-based WAL reset. The SQL transaction policy uses a fixed snapshot with database-generation write conflicts. Preserve these guarantees when changing either subsystem.

Windows verification passed for formatting, strict Clippy, 12 Rust tests, both native SDKs, SQLite differential queries, authenticated TLS, and psycopg2 simple queries. The locked Cargo and npm dependency scan returned no OSV advisories. The Compose YAML and Rust base image tag were checked. Docker was unavailable on the verification host. See [the release benchmark](docs/benchmarks.md) for reproducible timings.

The next engineering milestone is a deterministic committed-write representation and durable Raft state-machine integration. Validate a single three-node group with quorum loss, leader failure and follower catch-up before exposing cluster administration. Candidate standalone work includes foreign keys, finer write conflicts, more SQL operators, streaming memory management and external client compatibility checks. The Studio, monitoring stack and advanced distributed features are pending.
