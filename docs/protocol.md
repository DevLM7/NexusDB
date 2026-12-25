# Client protocols

## Native frames

Each message begins with a four-byte big-endian unsigned length, followed by that many bytes of UTF-8 JSON. Requests are limited to 1 MiB and replies to 24 MiB. The first request is `{"op":"hello","version":1,"token":null}`. Set the token to a configured role token over TLS. The server returns `{"status":"ready","version":1}` or a structured error.

Send sequential requests on one connection. A query uses `{"op":"query","sql":"SELECT $1","params":[{"Integer":"42"}]}`. `{"op":"status"}` returns counters for an administrator. Queries keep transaction state until commit, rollback or disconnect. An abandoned transaction rolls back. A reply has `status` set to `ok` with a `response` containing command, columns, rows and affected count, or `error` with `code` and `message`. `status` replies carry `metrics`.

Values encode as `"Null"`, `{"Boolean":true}`, `{"Integer":"-42"}`, `{"Real":1.25}`, `{"Text":"hello"}`, or `{"Blob":[0,255]}`. The signed 64-bit decimal string preserves integer fidelity in JavaScript. The native server has a 10-second handshake/write timeout and a 60-second read timeout. Clients close the connection after a transport error and leave write retries to the caller.

## SDK examples

In Rust, depend on the `nexus` workspace crate:

```rust
use nexus::{Client, Value};
use std::time::Duration;

let mut client = Client::connect("127.0.0.1:7432", None, None, Duration::from_secs(10)).await?;
let result = client.execute("SELECT $1", &[Value::Integer(42)]).await?;
assert_eq!(result.rows, vec![vec![Value::Integer(42)]]);
```

In Python, add `sdk/python` to your module path:

```python
from nexusdb import Connection

with Connection() as client:
    print(client.execute("SELECT $1", (42,))["rows"])
```

For Node.js, run `npm ci && npm run build` in `sdk/javascript`:

```js
import { Connection } from './sdk/javascript/dist/client.js';

const client = await Connection.connect();
try {
  console.log((await client.execute('SELECT $1', [42n])).rows);
} finally {
  client.close();
}
```

Pass `ca_file` in Python or `ca` in Node.js when using TLS and `token` for authentication. Python `int`, JavaScript `bigint`, and Rust `Value::Integer` bind as exact SQL integers. JavaScript `number` binds as a SQL real.

## PostgreSQL adapter

`NEXUS_PG_BIND=127.0.0.1:7433` enables a separate PostgreSQL v3.0 listener. On the development listener, a simple client can use `psql -X -h 127.0.0.1 -p 7433 -U nexus -d nexus -c 'SELECT 42'`. With TLS and role tokens configured, require certificate verification and supply the role token as the PostgreSQL password. The `user` startup field is a compatibility field. Authorization derives from the token.

The adapter supports startup, TLS negotiation, authentication, a single SQL statement per simple query, row descriptions and text data rows, command completion, error and transaction status messages, and connection termination. All returned columns use PostgreSQL's text type OID. The adapter rejects extended queries, binary results, COPY, cancellation and startup SQL options. The underlying session retains its own statement rollback behavior inside an explicit transaction. Tests exercise real v3.0 frames and simple queries through psycopg2 2.9.12/libpq, including certificate-verified TLS. [PostgreSQL protocol message formats](https://www.postgresql.org/docs/18/protocol-message-formats.html)
