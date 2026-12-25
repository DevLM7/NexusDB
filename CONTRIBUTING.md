# Contributing

Keep the embedded engine independent of the server. Changes to storage, transactions or SQL should include coverage of the expected failure path. Use real database files for persistence and recovery tests.

```sh
cargo fmt --all --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked
```

Use a fresh benchmark file and record the host, build profile, commit mode and data size when reporting performance. When changing the native protocol or the supported SQL subset, update the corresponding compatibility notes and test the SDKs against a real server.
