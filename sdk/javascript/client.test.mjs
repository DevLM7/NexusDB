import { test } from 'node:test';
import assert from 'node:assert/strict';
import { Connection, DatabaseError } from './dist/client.js';

test('token requires TLS', async () => {
  await assert.rejects(Connection.connect({ token: 'local-test' }), /requires TLS/);
});

test('end-to-end transaction and exact bigint values', { skip: !process.env.NEXUS_SDK_PORT }, async () => {
  const client = await Connection.connect({ port: Number(process.env.NEXUS_SDK_PORT) });
  try {
    await client.execute('CREATE TABLE js_sdk (id BIGINT PRIMARY KEY, payload BLOB)');
    await client.execute('BEGIN');
    const id = 9223372036854775807n;
    const blob = Uint8Array.of(0, 255);
    await client.execute('INSERT INTO js_sdk VALUES ($1, $2)', [id, blob]);
    await client.execute('COMMIT');
    const response = await client.execute('SELECT * FROM js_sdk WHERE id = $1', [id]);
    assert.deepEqual(response.rows, [[id, blob]]);
    await assert.rejects(client.execute('INSERT INTO js_sdk VALUES ($1, $2)', [id, blob]),
      error => error instanceof DatabaseError && error.code === '23000');
    assert.ok((await client.status()).commits > 0);
    await client.execute('DROP TABLE js_sdk');
  } finally {
    client.close();
  }
});
