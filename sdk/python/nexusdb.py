"""Synchronous NexusDB native protocol client with typed SQL parameters."""

import json
import math
import socket
import ssl
import struct
import threading


class DatabaseError(Exception):
    def __init__(self, code, message):
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message


def _encode(value):
    if value is None:
        return "Null"
    if isinstance(value, bool):
        return {"Boolean": value}
    if isinstance(value, int):
        if not -(2**63) <= value < 2**63:
            raise ValueError("integer is outside the signed 64-bit range")
        return {"Integer": str(value)}
    if isinstance(value, float) and math.isfinite(value):
        return {"Real": value}
    if isinstance(value, str):
        return {"Text": value}
    if isinstance(value, bytes):
        return {"Blob": list(value)}
    raise TypeError("unsupported SQL parameter type")


def _decode(value):
    if value == "Null":
        return None
    (kind, payload), = value.items()
    if kind == "Integer":
        return int(payload)
    if kind == "Blob":
        return bytes(payload)
    if kind in ("Boolean", "Text", "Real"):
        return payload
    raise ValueError("unknown NexusDB value type")


class Connection:
    def __init__(self, host="127.0.0.1", port=7432, *, timeout=10, token=None,
                 ca_file=None, server_name=None):
        if token is not None and ca_file is None:
            raise ValueError("a token requires TLS")
        self._lock = threading.Lock()
        self._socket = socket.create_connection((host, port), timeout)
        try:
            if ca_file is not None:
                context = ssl.create_default_context(cafile=ca_file)
                self._socket = context.wrap_socket(self._socket, server_hostname=server_name or host)
            reply = self._request({"op": "hello", "version": 1, "token": token})
            if reply != {"status": "ready", "version": 1}:
                raise ValueError("unexpected NexusDB server greeting")
        except BaseException:
            self.close()
            raise

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()

    def close(self):
        self._socket.close()

    def _read_exact(self, count):
        data = bytearray(count)
        remaining = memoryview(data)
        while remaining:
            count = self._socket.recv_into(remaining)
            if not count:
                raise ConnectionError("server closed the connection")
            remaining = remaining[count:]
        return data

    def _request(self, request):
        payload = json.dumps(request, ensure_ascii=False, allow_nan=False).encode("utf-8")
        if not 0 < len(payload) <= 1024 * 1024:
            raise ValueError("request exceeds the NexusDB frame limit")
        with self._lock:
            try:
                self._socket.sendall(struct.pack(">I", len(payload)) + payload)
                (length,) = struct.unpack(">I", self._read_exact(4))
                if not 0 < length <= 24 * 1024 * 1024:
                    raise ValueError("invalid NexusDB frame length")
                reply = json.loads(self._read_exact(length))
            except (OSError, ValueError):
                self.close()
                raise
        if reply["status"] == "error":
            raise DatabaseError(reply["code"], reply["message"])
        return reply

    def execute(self, sql, parameters=()):
        reply = self._request({"op": "query", "sql": sql, "params": [_encode(value) for value in parameters]})
        if reply["status"] != "ok":
            raise ValueError("unexpected NexusDB query response")
        result = reply["response"]
        result["rows"] = [[_decode(value) for value in row] for row in result["rows"]]
        return result

    def status(self):
        reply = self._request({"op": "status"})
        if reply["status"] != "status":
            raise ValueError("unexpected NexusDB status response")
        return reply["metrics"]
