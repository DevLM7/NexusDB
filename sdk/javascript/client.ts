import { createConnection, type Socket } from 'node:net';
import { connect as tlsConnect } from 'node:tls';
import { once } from 'node:events';

export type SQLValue = null | boolean | bigint | number | string | Uint8Array;
type WireValue = 'Null' | { Boolean: boolean } | { Integer: string } | { Real: number }
  | { Text: string } | { Blob: number[] };

export interface QueryResult {
  command: string;
  columns: string[];
  rows: SQLValue[][];
  affected: number;
}

export interface ConnectOptions {
  host?: string;
  port?: number;
  token?: string;
  ca?: string | Buffer;
  serverName?: string;
  timeoutMs?: number;
}

type Reply = { status: 'ready'; version: number }
  | { status: 'ok'; response: Omit<QueryResult, 'rows'> & { rows: WireValue[][] } }
  | { status: 'status'; metrics: Record<string, number> }
  | { status: 'error'; code: string; message: string };

export class DatabaseError extends Error {
  constructor(readonly code: string, message: string) {
    super(message);
    this.name = 'DatabaseError';
  }
}

function encode(value: SQLValue): WireValue {
  if (value === null) return 'Null';
  if (typeof value === 'boolean') return { Boolean: value };
  if (typeof value === 'bigint') {
    if (value < -(2n ** 63n) || value >= 2n ** 63n) throw new RangeError('SQL integer is outside the signed 64-bit range');
    return { Integer: value.toString() };
  }
  if (typeof value === 'number' && Number.isFinite(value)) return { Real: value };
  if (typeof value === 'string') return { Text: value };
  if (value instanceof Uint8Array) return { Blob: Array.from(value) };
  throw new TypeError('unsupported SQL parameter type');
}

function decode(value: WireValue): SQLValue {
  if (value === 'Null') return null;
  if ('Integer' in value) return BigInt(value.Integer);
  if ('Boolean' in value) return value.Boolean;
  if ('Text' in value) return value.Text;
  if ('Real' in value) return value.Real;
  if ('Blob' in value) return Uint8Array.from(value.Blob);
  throw new Error('unknown NexusDB value type');
}

export class Connection {
  readonly #chunks: AsyncIterator<Buffer>;
  #remaining = Buffer.alloc(0);
  #busy = false;

  private constructor(readonly socket: Socket, readonly timeoutMs: number) {
    this.#chunks = socket[Symbol.asyncIterator]();
  }

  static async connect(options: ConnectOptions = {}): Promise<Connection> {
    const { host = '127.0.0.1', port = 7432, token, ca, serverName, timeoutMs = 10_000 } = options;
    if (token !== undefined && ca === undefined) throw new Error('a token requires TLS');
    if (!Number.isFinite(timeoutMs) || timeoutMs <= 0) throw new Error('timeoutMs must be positive');
    const socket = ca === undefined ? createConnection({ host, port })
      : tlsConnect({ host, port, ca, ...(serverName ? { servername: serverName } : {}) });
    const timer = setTimeout(() => socket.destroy(new Error('connection timed out')), timeoutMs);
    try {
      await once(socket, ca === undefined ? 'connect' : 'secureConnect');
      socket.setNoDelay(true);
      const client = new Connection(socket, timeoutMs);
      const reply = await client.#request({ op: 'hello', version: 1, token: token ?? null });
      if (reply.status !== 'ready' || reply.version !== 1) throw new Error('unexpected NexusDB server greeting');
      return client;
    } catch (error) {
      socket.destroy();
      throw error;
    } finally {
      clearTimeout(timer);
    }
  }

  close(): void { this.socket.destroy(); }

  async execute(sql: string, parameters: SQLValue[] = []): Promise<QueryResult> {
    const reply = await this.#request({ op: 'query', sql, params: parameters.map(encode) });
    if (reply.status !== 'ok') throw new Error('unexpected NexusDB query response');
    return { ...reply.response, rows: reply.response.rows.map(row => row.map(decode)) };
  }

  async status(): Promise<Record<string, number>> {
    const reply = await this.#request({ op: 'status' });
    if (reply.status !== 'status') throw new Error('unexpected NexusDB status response');
    return reply.metrics;
  }

  async #read(length: number): Promise<Buffer> {
    const result = Buffer.allocUnsafe(length);
    let offset = 0;
    while (offset < length) {
      if (this.#remaining.length === 0) {
        const chunk = await this.#chunks.next();
        if (chunk.done) throw new Error('server closed the connection');
        this.#remaining = chunk.value;
      }
      const bytes = Math.min(length - offset, this.#remaining.length);
      this.#remaining.copy(result, offset, 0, bytes);
      this.#remaining = this.#remaining.subarray(bytes);
      offset += bytes;
    }
    return result;
  }

  async #request(request: object): Promise<Reply> {
    if (this.#busy) throw new Error('another request is active on this connection');
    if (this.socket.destroyed) throw new Error('connection is closed');
    const payload = Buffer.from(JSON.stringify(request));
    if (payload.length > 1024 * 1024) throw new RangeError('request exceeds the NexusDB frame limit');
    const prefix = Buffer.alloc(4);
    prefix.writeUInt32BE(payload.length);
    this.#busy = true;
    const timer = setTimeout(() => this.socket.destroy(new Error('request timed out; writes may have committed')), this.timeoutMs);
    try {
      this.socket.write(Buffer.concat([prefix, payload]));
      const length = (await this.#read(4)).readUInt32BE();
      if (length === 0 || length > 24 * 1024 * 1024) throw new Error('invalid NexusDB frame length');
      const reply = JSON.parse((await this.#read(length)).toString('utf8')) as Reply;
      if (reply.status === 'error') throw new DatabaseError(reply.code, reply.message);
      return reply;
    } catch (error) {
      if (!(error instanceof DatabaseError)) this.close();
      throw error;
    } finally {
      clearTimeout(timer);
      this.#busy = false;
    }
  }
}
