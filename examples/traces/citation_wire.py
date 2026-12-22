"""Reference client for trace_cite. Use one trusted scoped MCP connection."""

import base64
import json
import os
import subprocess
from io import BytesIO


KINDS = "call result command command_completion mcp_completion model start tool_interruption".split()
STATES = ["unknown", "ok", "error"]
LINKED = 32  # must match trace_store::LINKED


_encode = json.JSONEncoder(separators=(",", ":"), ensure_ascii=False).encode


def encode(value):
    return _encode(value).encode()


def uint(n):
    if type(n) is not int or not 0 <= n < 2**64:
        raise ValueError("Expected an unsigned integer")
    return bytes([128 | (n & 127)]) + uint(n >> 7) if n >= 128 else bytes([n])


def check_ids(ids, anchor):
    if (not isinstance(ids, list) or not 1 <= len(ids) <= 512
            or any(type(i) is not int or not 0 < i < 2**63 for i in ids)
            or ids != sorted(set(ids)) or anchor not in ids):
        raise ValueError("Expected the ordered IDs of all observations")


def _header(q):
    """Validate the outer request before projecting its anchor onto the wire."""
    if (not isinstance(q, dict) or set(q) != {"snapshot", "scope", "run", "ids", "anchor", "budget"}
            or not isinstance(q["scope"], str) or not q["scope"]
            or not isinstance(q["snapshot"], str)):
        raise ValueError("Expected a scoped investigation")
    for key in ("run", "anchor"):
        if type(q[key]) is not int or not 0 < q[key] < 2**63:
            raise ValueError("Invalid identifier")
    pin = bytes.fromhex(q["snapshot"])
    if len(pin) != 32 or pin.hex() != q["snapshot"]:
        raise ValueError("Use a lowercase SHA-256 snapshot")
    check_ids(q["ids"], q["anchor"])
    if type(q["budget"]) is not int or not 1024 <= q["budget"] <= 16384:
        raise ValueError("Invalid transfer budget")
    return pin + uint(q["run"]) + uint(q["anchor"]) + uint(q["budget"] - 1024)


def _b64(raw):
    return base64.urlsafe_b64encode(raw).rstrip(b"=").decode()


def arguments(q):
    return {"v1": _b64(_header(q) + q["scope"].encode())}


def _frame(body):
    if len(body) > 16382:
        raise ValueError("Oversized frame")
    return len(body).to_bytes(2, "big") + body


def pack_request(q):
    header = _header(q)
    scope = q["scope"].encode()
    return _frame(header + _frame(scope) + b"".join(map(uint, q["ids"])))


def _body(frame):
    if (type(frame) is not bytes or not 2 <= len(frame) <= 16384
            or int.from_bytes(frame[:2], "big") != len(frame) - 2):
        raise ValueError("Invalid frame length")
    return frame[2:]


def unpack_request(outer):
    raw = _body(outer)
    stream = BytesIO(raw)
    pin = stream.read(32)
    run, anchor, extra = number(stream), number(stream), number(stream)
    scope = stream.read(int.from_bytes(stream.read(2), "big")).decode()
    ids = []
    while stream.tell() < len(raw):
        ids.append(number(stream))
    check_ids(ids, anchor)
    if not scope or not 0 < run < 2**63 or extra > 15360:
        raise ValueError("Invalid packed request")
    return dict(snapshot=pin.hex(), scope=scope, run=run, ids=ids,
                anchor=anchor, budget=1024 + extra)


def number(stream):
    n = 0
    for shift in range(0, 64, 7):
        byte, = stream.read(1)
        n |= (byte & 127) << shift
        if byte < 128:
            if (shift and not byte) or n >= 2**64:
                break
            return n
    raise ValueError("Invalid integer")


def observations(stream, ident, linked):
    group = []
    while True:
        tag, = stream.read(1)
        code = tag & 63
        kind, status = divmod(code & (LINKED - 1), 3)
        if kind >= len(KINDS):
            raise ValueError("Unknown observation")
        if code & LINKED:
            linked.append(ident)
        exit_code = None
        if tag & 64:
            n = number(stream)
            exit_code = (n >> 1) ^ -(n & 1)
        group.append([ident, KINDS[kind], STATES[status], exit_code])
        ident += 1
        if tag & 128:
            return group


def unpack(text):
    """Decode all observations, including siblings outside the selected chain."""
    return _records(_raw(text))


def _raw(text):
    raw = base64.b64decode(text + "=" * (-len(text) % 4), altchars=b"-_", validate=True)
    if _b64(raw) != text:
        raise ValueError("Invalid base64url")
    return raw


def _records(raw):
    stream = BytesIO(raw)
    header, = stream.read(1)
    if not header & 8 or header & 128 or header & 3 == 3:
        raise ValueError("Invalid record header")
    members, linked = [], []
    line = offset = ident = 0
    while stream.tell() < len(raw):
        if len(members) >= 4:
            raise ValueError("Too many records")
        if header & (8 << len(members)):
            a, b, c = number(stream), number(stream), number(stream)
            if a < max(line, 1) or b < offset or c < max(ident, 1):
                raise ValueError("Invalid record order")
            line, offset, ident = a, b, c
        size = number(stream)
        digest = stream.read(32)
        if not size or len(digest) != 32:
            raise ValueError("Invalid record range")
        group = observations(stream, ident, linked)
        ident += len(group)
        members.append([line, offset, size, digest.hex(), group])
        line += 1
        offset += size
    if header >> (3 + len(members)):
        raise ValueError("Missing record")
    return dict(harness=["codex", "claude-code"][(header >> 2) & 1],
                parent_status=STATES[header & 3], coverage="complete", recovery="unknown",
                linked_ids=linked, members=members, omitted=[],
                source_bytes=sum(m[2] for m in members))


def unique(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("Duplicate field")
    return obj


_decode = json.JSONDecoder(object_pairs_hook=unique).decode


def _citations(q, packet):
    rows = [[i, kind, line, off, n, digest]
            for line, off, n, digest, events in packet["members"]
            for i, kind, _, _ in events]
    if [r[0] for r in rows] != q["ids"] or q["anchor"] not in packet["linked_ids"]:
        raise ValueError("Unexpected citation membership")
    return encode(dict(scope=q["scope"], snapshot=q["snapshot"], run=q["run"], citations=rows))


def _decode_body(body):
    end = 2 + int.from_bytes(body[:2], "big")
    q = unpack_request(body[:end])
    packet = _records(body[end:])
    return q, _citations(q, packet), packet


def decode_delivery(delivery):
    _, citations, packet = _decode_body(_body(delivery))
    return citations, packet


def _envelope(raw):
    return encode({"v3": _b64(raw)})


def _payload(document):
    if type(document) is not bytes or len(document) > 16384:
        raise ValueError("Expected bounded JSON bytes")
    obj = _decode(document.decode())
    if not isinstance(obj, dict) or not isinstance(obj.get("v3"), str):
        raise ValueError("Expected a v3 envelope")
    raw = _raw(obj["v3"])
    if document != _envelope(raw):
        raise ValueError("Expected one compact v3 envelope")
    return raw


def encode_envelope(request):
    """Encode a pinned request in the standard snapshot/scope/run/ids/anchor/budget order."""
    return _envelope(_body(pack_request(request)))


def decode_envelope(delivery):
    """Restore named request bytes, citation bytes and evidence without a local store."""
    q, citations, packet = _decode_body(_payload(delivery))
    return encode(q), citations, packet


def _canonical(outer):
    if type(outer) is not bytes or len(outer) > 16384:
        raise ValueError("Expected bounded JSON bytes")
    q = _decode(outer.decode())
    params = dict(name="trace_cite", arguments=arguments(q))
    if outer != encode(q) or len(outer) >= q["budget"]:
        raise ValueError("Use compact JSON within the transfer budget")
    return q, params


def _reply_bound(q, request_id, modern):
    # One header, at most four records (four u64 coordinates plus SHA-256),
    # and a tag plus an optional signed exit code per observation.
    count = len(q["ids"])
    raw = 1 + min(4, count) * (4 * 10 + 32) + count * 11
    result = dict(content=[], structuredContent={"v1": ""})
    if modern:
        result["resultType"] = "complete"
    reply = encode(dict(jsonrpc="2.0", id=request_id, result=result))
    largest = 2**63 - 1
    kind = max(KINDS, key=len)
    rows = [[i, kind, largest, largest, largest, "0"*64] for i in q["ids"]]
    final = encode(dict(scope=q["scope"], snapshot=q["snapshot"], run=q["run"], citations=rows))
    return len(reply) + 1 + (raw * 8 + 5) // 6 + len(final)


def _direct(outer, q, store, db, scope):
    # The native CLI consumes the original request and emits the final JSON.
    # A separate forwarding hop would require an additional debit.
    cmd = [store, "cite", "--db", db, "--scope", scope, "--exact-ids"]
    cost = sum(len(os.fsencode(arg)) + 1 for arg in cmd) + len(outer)
    if cost + 512 > q["budget"]:
        raise ValueError("Insufficient space for local error response")
    proc = subprocess.run(cmd, input=outer, capture_output=True, check=False)
    spent = cost + len(proc.stdout) + len(proc.stderr)
    if spent > q["budget"]:
        raise ValueError("Transfer budget exceeded")
    if proc.returncode or proc.stderr or not proc.stdout.endswith(b"\n"):
        raise ValueError(f"Local citation refused after {spent} bytes")
    final = proc.stdout[:-1]
    doc = _decode(final.decode())
    for key in ("scope", "snapshot", "run"):
        if encode(doc[key]) != encode(q[key]):
            raise ValueError("Mismatched local citation identity")
    if encode([row[0] for row in doc["citations"]]) != encode(q["ids"]):
        raise ValueError("Unexpected citation membership")
    return final, "direct", spent


class Client:
    """Own an initialized, dedicated binary stdio connection. One call at a time."""

    def __init__(self, stdin, stdout, last_id, meta=None):
        self.stdin, self.stdout = stdin, stdout
        self.last_id = last_id
        self.meta = meta

    def _frame(self, params):
        return encode(dict(jsonrpc="2.0", id=self.last_id + 1, method="tools/call", params=params)) + b"\n"

    def _exchange(self, params, remaining):
        frame = self._frame(params)
        self.last_id += 1
        request_id = self.last_id
        if len(frame) >= remaining:
            raise ValueError("Transfer budget exceeded")
        if self.stdin.write(frame) != len(frame):
            raise OSError("Short MCP write")
        self.stdin.flush()
        line = self.stdout.readline(remaining - len(frame))
        size = len(frame) + len(line)
        if not line.endswith(b"\n") or size >= remaining:
            raise ValueError("Incomplete or over-budget response")
        msg = _decode(line.decode())
        if (msg.get("jsonrpc") != "2.0" or type(msg.get("id")) is not int
                or msg["id"] != request_id):
            raise ValueError("Mismatched RPC response")
        return msg, size

    def cite(self, outer, *, attempts=1):
        """Retry only busy errors. Never accept detached response data or byte estimates."""
        q, params = _canonical(outer)
        raw, spent = self._call(params, len(outer), q["budget"], attempts)
        packet = _records(raw)
        final = _citations(q, packet)
        if spent + len(final) > q["budget"]:
            raise ValueError("Transfer budget exceeded")
        return final, packet, spent + len(final)

    def cite_or_direct(self, outer, *, store, db, scope):
        """Choose one trusted route before I/O. Return JSON, route and charged bytes."""
        q, params = _canonical(outer)
        if q["scope"] != scope:
            raise ValueError("Wrong configured scope")
        if self.meta is not None:
            params["_meta"] = self.meta
        bound = _reply_bound(q, self.last_id + 1, self.meta is not None)
        if len(outer) + len(self._frame(params)) + max(512, bound) > q["budget"]:
            return _direct(outer, q, store, db, scope)
        final, _, spent = self.cite(outer)
        return final, "mcp", spent

    def cite_packed(self, outer, *, attempts=1):
        q = unpack_request(outer)
        params = dict(name="trace_cite", arguments={"v2": _b64(outer[2:])})
        raw, spent = self._call(params, len(outer), q["budget"], attempts)
        delivery = _frame(outer + raw)
        if spent + len(delivery) > q["budget"]:
            raise ValueError("Transfer budget exceeded")
        return delivery, spent + len(delivery)

    def cite_envelope(self, outer):
        """One standalone MCP call. Charge compact JSON at both client boundaries."""
        request = _frame(_payload(outer))
        q = unpack_request(request)
        params = dict(name="trace_cite", arguments=_decode(outer.decode()))
        if self.meta is not None:
            params["_meta"] = self.meta
        # Reserve a bounded error reply before sending on the dedicated connection.
        if len(outer) + len(self._frame(params)) + 512 > q["budget"]:
            raise ValueError("Insufficient transfer budget for a refusal")
        raw, spent = self._call(params, len(outer), q["budget"], 1)
        delivery = _envelope(request + raw)
        total = spent + len(delivery)
        if total > q["budget"]:
            raise ValueError("Transfer budget exceeded")
        _citations(q, _records(raw))
        return delivery, total

    def _call(self, params, spent, budget, attempts):
        if self.meta is not None:
            params["_meta"] = self.meta
        for attempt in range(attempts):
            msg, size = self._exchange(params, budget - spent)
            spent += size
            if "error" in msg:
                if (attempt + 1 < attempts and msg["error"].get("code") == -32603
                        and msg["error"].get("message", "").startswith("Trace reader busy")):
                    continue
                raise ValueError(msg["error"])
            result = msg["result"]
            if result.get("isError") or result.get("content") != []:
                raise ValueError("Citation request failed")
            content = result["structuredContent"]
            if content.keys() != params["arguments"].keys():
                raise ValueError("Unexpected citation version")
            return _raw(next(iter(content.values()))), spent
        raise ValueError("Expected at least one attempt")
