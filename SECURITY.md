# Security

The local development server listens on `127.0.0.1` and accepts local clients without credentials. The default Compose setup intentionally enables an unauthenticated listener inside its container and publishes it only on host loopback. Keep either development listener on a trusted workstation.

For a network deployment, supply PEM files with `NEXUS_TLS_CERT` and `NEXUS_TLS_KEY`, and configure high-entropy, independently generated credentials through `NEXUS_ADMIN_TOKEN` and `NEXUS_READ_TOKEN`. Each token must have 32–256 bytes. Set `NEXUS_TLS_CA`, `NEXUS_TLS_NAME` as needed, and `NEXUS_TOKEN` on the CLI client. A non-loopback listener requires TLS and a token role unless the explicit development override is enabled. Rustls performs certificate and server-name verification on the native client. Treat environment variables and the files that provide them as secrets.

The read role can execute supported read-only statements and transaction controls. The admin role can also mutate the database and read server metrics. Database files, WAL and backups contain plaintext data and should be restricted with OS permissions. Role tokens represent server-wide roles. Per-user accounts, table grants, an audit log and encryption at rest are pending.

Report vulnerabilities privately to the repository maintainer. Include the version, affected interface, and minimal reproduction using a local test database. Remove credentials and private records from reports.
