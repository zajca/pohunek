"""Minimal hook-only Hermes plugin for isolated Pohunek sandbox sessions."""

from __future__ import annotations

import json
import os
import socket
import time
from datetime import datetime, timedelta, timezone
from typing import Any


_IDENTITY_TTL_SECONDS = 30
_MAX_NATIVE_ID_CHARS = 512
_DEFAULT_TIMEOUT_SECONDS = 0.25
_MAX_TIMEOUT_SECONDS = 1.0
_REQUEST_BYTES = 4096
_RESPONSE_BYTES = 4096


def _deadline() -> float:
    raw = os.environ.get("POHUNEK_HOOK_TIMEOUT_MS", "")
    try:
        ms = int(raw) if raw else int(_DEFAULT_TIMEOUT_SECONDS * 1000)
    except ValueError:
        ms = int(_DEFAULT_TIMEOUT_SECONDS * 1000)
    return max(0.001, min(ms / 1000.0, _MAX_TIMEOUT_SECONDS))


def _start_identity(pid: int) -> int | None:
    try:
        with open("/proc/%d/stat" % pid, encoding="ascii") as handle:
            fields = handle.read().rsplit(")", 1)[1].split()
        return int(fields[19])
    except (OSError, IndexError, ValueError):
        return None


def _local_socket(value: str) -> str | None:
    return value if value.startswith("/") and "\x00" not in value else None


def _monotonic_ns() -> int:
    if hasattr(time, "CLOCK_MONOTONIC"):
        try:
            return time.clock_gettime_ns(time.CLOCK_MONOTONIC)
        except (AttributeError, OSError):
            pass
    return time.monotonic_ns()


def _native_id(args: dict[str, Any] | None, kwargs: dict[str, Any]) -> str | None:
    for source in (args, kwargs):
        if isinstance(source, dict):
            value = source.get("session_id")
            if isinstance(value, str) and 0 < len(value) <= _MAX_NATIVE_ID_CHARS:
                return value
    return None


class _SandboxReporter:
    def __init__(self) -> None:
        env = os.environ
        self._active = env.get("POHUNEK_ENV") == "1"
        self._worker_instance_id = env.get("POHUNEK_WORKER_INSTANCE_ID", "")
        self._worker_socket = _local_socket(env.get("POHUNEK_WORKER_SOCKET_PATH", ""))
        self._pid = os.getpid()
        self._start = _start_identity(self._pid)
        self._seq = 0
        self._deadline = _deadline()

    def _send(self, payload: dict[str, Any]) -> None:
        if not self._active or not self._worker_instance_id or not self._worker_socket:
            return
        encoded = (json.dumps(payload, separators=(",", ":")) + "\n").encode("utf-8")
        if len(encoded) > _REQUEST_BYTES:
            return
        deadline = time.monotonic() + self._deadline
        try:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
                sock.settimeout(self._remaining(deadline))
                sock.connect(self._worker_socket)
                sock.settimeout(self._remaining(deadline))
                sock.sendall(encoded)
                response = bytearray()
                while len(response) < _RESPONSE_BYTES:
                    sock.settimeout(self._remaining(deadline))
                    chunk = sock.recv(_RESPONSE_BYTES - len(response))
                    if not chunk:
                        break
                    response.extend(chunk)
                    if b"\n" in chunk:
                        break
        except (OSError, ValueError):
            return

    @staticmethod
    def _remaining(deadline: float) -> float:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise socket.timeout("report deadline exceeded")
        return remaining

    def _next_seq(self) -> int:
        self._seq = max(self._seq + 1, _monotonic_ns())
        return self._seq

    def _expiry(self) -> str:
        until = datetime.now(timezone.utc) + timedelta(seconds=_IDENTITY_TTL_SECONDS)
        return until.isoformat().replace("+00:00", "Z")

    def identity(self, reference: str | None) -> None:
        if not reference:
            return
        payload: dict[str, Any] = dict(
            type="identity_report",
            runtime_id=self._worker_instance_id,
            provider="hermes",
            pid=self._pid,
            sequence=self._next_seq(),
            expires_at=self._expiry(),
            reference_kind="id",
            native_reference=reference,
        )
        if self._start is not None:
            payload["start_identity"] = self._start
        self._send(payload)

    def release(self) -> None:
        payload: dict[str, Any] = dict(
            type="identity_release",
            runtime_id=self._worker_instance_id,
            provider="hermes",
            pid=self._pid,
            sequence=self._next_seq(),
        )
        if self._start is not None:
            payload["start_identity"] = self._start
        self._send(payload)


def _safe(callback: Any, *args: Any, **kwargs: Any) -> None:
    try:
        callback(*args, **kwargs)
    except Exception:
        return


def register(ctx: Any) -> None:
    """Register only lifecycle hooks; no host CLI tools run inside a guest."""
    if not callable(getattr(ctx, "register_hook", None)):
        return
    reporter = _SandboxReporter()

    def on_session_start(args: dict[str, Any] | None = None, **kwargs: Any) -> None:
        _safe(lambda: reporter.identity(_native_id(args, kwargs)))

    def pre_llm_call(args: dict[str, Any] | None = None, **kwargs: Any) -> None:
        _safe(lambda: reporter.identity(_native_id(args, kwargs)))

    def noop(args: dict[str, Any] | None = None, **kwargs: Any) -> None:
        del args, kwargs

    def on_session_finalize(args: dict[str, Any] | None = None, **kwargs: Any) -> None:
        del args, kwargs
        _safe(reporter.release)

    for name, callback in (
        ("on_session_start", on_session_start),
        ("pre_llm_call", pre_llm_call),
        ("pre_approval_request", noop),
        ("post_approval_response", noop),
        ("post_llm_call", noop),
        ("on_session_end", noop),
        ("on_session_finalize", on_session_finalize),
    ):
        ctx.register_hook(name, callback)
