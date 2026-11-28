"""Async gRPC transport to ``rewind cluster serve`` (HTTP/2 over Unix socket or TCP)."""

from __future__ import annotations

import asyncio
import json
import os
from typing import Any, Awaitable, Callable, Optional, Tuple, TypeVar

import grpc
import grpc.aio

from ._proto import cluster_pb2, cluster_pb2_grpc
from .types import ClusterError

T = TypeVar("T")

_MAX_GRPC_MESSAGE_BYTES = 64 * 1024 * 1024
_CHANNEL_OPTIONS = [
    ("grpc.max_receive_message_length", _MAX_GRPC_MESSAGE_BYTES),
    ("grpc.max_send_message_length", _MAX_GRPC_MESSAGE_BYTES),
]


class TunnelReader:
    """Async byte stream reading guest -> host bytes from a gRPC ``Tunnel`` bidi call.

    Implements the same core interface as :class:`asyncio.StreamReader`
    (``read``, ``readexactly``, ``readline``, ``readuntil``, ``at_eof``) with
    zero local TCP sockets required.
    """

    def __init__(self, call: grpc.aio.StreamStreamCall) -> None:
        self._call = call
        self._buf = bytearray()
        self._eof = False

    def at_eof(self) -> bool:
        return self._eof and not self._buf

    async def _fill(self) -> bool:
        if self._eof:
            return False
        while True:
            try:
                chunk = await self._call.read()
            except grpc.aio.AioRpcError as err:
                self._eof = True
                if err.code() in (grpc.StatusCode.CANCELLED, grpc.StatusCode.OK):
                    return False
                raise ClusterError(err.details() or str(err)) from err
            if chunk is grpc.aio.EOF:
                self._eof = True
                return False
            if chunk.data:
                self._buf.extend(chunk.data)
                if chunk.eof:
                    self._eof = True
                return True
            if chunk.eof:
                self._eof = True
                return False

    async def read(self, n: int = -1) -> bytes:
        if n == 0:
            return b""
        if n < 0:
            while await self._fill():
                pass
            data = bytes(self._buf)
            self._buf.clear()
            return data
        if not self._buf and not self._eof:
            await self._fill()
        take = min(n, len(self._buf))
        data = bytes(self._buf[:take])
        del self._buf[:take]
        return data

    async def readexactly(self, n: int) -> bytes:
        if n < 0:
            raise ValueError("readexactly size cannot be negative")
        while len(self._buf) < n:
            if not await self._fill():
                partial = bytes(self._buf)
                self._buf.clear()
                raise asyncio.IncompleteReadError(partial, n)
        data = bytes(self._buf[:n])
        del self._buf[:n]
        return data

    async def readuntil(self, separator: bytes = b"\n") -> bytes:
        if not separator:
            raise ValueError("separator must be non-empty")
        while True:
            idx = self._buf.find(separator)
            if idx != -1:
                end = idx + len(separator)
                data = bytes(self._buf[:end])
                del self._buf[:end]
                return data
            if not await self._fill():
                partial = bytes(self._buf)
                self._buf.clear()
                raise asyncio.IncompleteReadError(partial, None)

    async def readline(self) -> bytes:
        while True:
            idx = self._buf.find(b"\n")
            if idx != -1:
                end = idx + 1
                data = bytes(self._buf[:end])
                del self._buf[:end]
                return data
            if not await self._fill():
                data = bytes(self._buf)
                self._buf.clear()
                return data


class TunnelWriter:
    """Async byte stream writing host -> guest bytes onto a gRPC ``Tunnel`` bidi call.

    Implements the same core interface as :class:`asyncio.StreamWriter`
    (``write``, ``writelines``, ``drain``, ``write_eof``, ``close``,
    ``wait_closed``) with zero local TCP sockets required.
    """

    def __init__(
        self,
        call: grpc.aio.StreamStreamCall,
        queue: "asyncio.Queue[Optional[cluster_pb2.TunnelChunk]]",
    ) -> None:
        self._call = call
        self._queue = queue
        self._pending = bytearray()
        self._eof_sent = False
        self._closing = False

    def is_closing(self) -> bool:
        return self._closing

    def can_write_eof(self) -> bool:
        return True

    def write(self, data: bytes) -> None:
        if self._closing or self._eof_sent:
            raise RuntimeError("cannot write to closing TunnelWriter")
        if data:
            self._pending.extend(data)

    def writelines(self, lines: Any) -> None:
        for line in lines:
            self.write(line)

    async def drain(self) -> None:
        if self._pending:
            payload = bytes(self._pending)
            self._pending.clear()
            await self._queue.put(cluster_pb2.TunnelChunk(data=payload))

    def write_eof(self) -> None:
        if not self._eof_sent:
            self._eof_sent = True
            if self._pending:
                payload = bytes(self._pending)
                self._pending.clear()
                self._queue.put_nowait(cluster_pb2.TunnelChunk(data=payload))
            self._queue.put_nowait(cluster_pb2.TunnelChunk(eof=True))
            self._queue.put_nowait(None)

    async def _flush_eof(self) -> None:
        await self.drain()
        if not self._eof_sent:
            self._eof_sent = True
            await self._queue.put(cluster_pb2.TunnelChunk(eof=True))
            await self._queue.put(None)

    def close(self) -> None:
        self._closing = True
        self.write_eof()

    async def wait_closed(self) -> None:
        self.close()
        await asyncio.sleep(0)
        try:
            self._call.cancel()
        except Exception:
            pass


class AsyncGrpcClient:
    """Manages an async gRPC connection to ``rewind cluster serve``."""

    def __init__(
        self,
        *,
        rewind_bin: str,
        target: Optional[str] = None,
        socket_path: Optional[str] = None,
        clock: Optional[str] = None,
        cpu: Optional[str] = None,
    ) -> None:
        self._rewind_bin = rewind_bin
        if target:
            self._target: Optional[str] = target
        elif socket_path:
            self._target = (
                socket_path
                if socket_path.startswith("unix:")
                else f"unix://{os.path.abspath(socket_path)}"
            )
        else:
            self._target = None
        self._clock = clock
        self._cpu = cpu
        self._proc: Optional[asyncio.subprocess.Process] = None
        self._channel: Optional[grpc.aio.Channel] = None
        self._stub: Optional[cluster_pb2_grpc.ClusterServiceStub] = None
        self._connect_lock: Optional[asyncio.Lock] = None
        self.endpoint: Optional[str] = self._target

    @property
    def connected(self) -> bool:
        return self._stub is not None

    async def connect(self) -> cluster_pb2_grpc.ClusterServiceStub:
        if self._stub is not None:
            return self._stub
        if self._connect_lock is None:
            self._connect_lock = asyncio.Lock()
        async with self._connect_lock:
            if self._stub is not None:
                return self._stub
            endpoint = self._target
            if endpoint is None:
                cmd = [
                    self._rewind_bin,
                    "cluster",
                    "serve",
                    "--exit-on-stdin-eof",
                ]
                if self._clock:
                    cmd.extend(["--clock", self._clock])
                if self._cpu:
                    cmd.extend(["--cpu", self._cpu])
                self._proc = await asyncio.create_subprocess_exec(
                    *cmd,
                    stdin=asyncio.subprocess.PIPE,
                    stdout=asyncio.subprocess.PIPE,
                    stderr=None,
                )
                assert self._proc.stdout is not None
                raw = await self._proc.stdout.readline()
                if not raw:
                    rc = await self._proc.wait()
                    raise ClusterError(
                        f"rewind cluster serve exited before ready (code {rc})"
                    )
                ready = json.loads(raw.decode("utf-8"))
                endpoint = str(ready["endpoint"])
            self.endpoint = endpoint
            options = list(_CHANNEL_OPTIONS)
            if endpoint.startswith("unix:"):
                options.append(("grpc.default_authority", "localhost"))
            self._channel = grpc.aio.insecure_channel(endpoint, options=options)
            self._stub = cluster_pb2_grpc.ClusterServiceStub(self._channel)
            return self._stub

    async def invoke(
        self, fn: Callable[[cluster_pb2_grpc.ClusterServiceStub], Awaitable[T]]
    ) -> T:
        stub = await self.connect()
        try:
            return await fn(stub)
        except grpc.aio.AioRpcError as err:
            raise ClusterError(err.details() or str(err)) from err

    async def open_tunnel(
        self, inspection_id: int, node: str, guest_port: int
    ) -> Tuple[TunnelReader, TunnelWriter]:
        """Opens a zero-port bidirectional gRPC ``Tunnel`` stream to ``node:guest_port``."""
        stub = await self.connect()
        queue: asyncio.Queue[Optional[cluster_pb2.TunnelChunk]] = asyncio.Queue()
        queue.put_nowait(
            cluster_pb2.TunnelChunk(
                open=cluster_pb2.TunnelOpen(
                    inspection_id=int(inspection_id),
                    node=str(node),
                    guest_port=int(guest_port),
                )
            )
        )

        async def _req_iter() -> Any:
            while True:
                item = await queue.get()
                if item is None:
                    break
                yield item

        call = stub.Tunnel(_req_iter())
        return TunnelReader(call), TunnelWriter(call, queue)

    async def close(self) -> None:
        try:
            if self._stub is not None and self._proc is not None:
                try:
                    await asyncio.wait_for(
                        self._stub.Shutdown(cluster_pb2.ShutdownRequest()),
                        timeout=3.0,
                    )
                except Exception:
                    pass
        finally:
            if self._channel is not None:
                try:
                    await self._channel.close()
                except Exception:
                    pass
                self._channel = None
            self._stub = None
            if self._proc is not None:
                if self._proc.stdin is not None:
                    try:
                        self._proc.stdin.close()
                    except Exception:
                        pass
                try:
                    await asyncio.wait_for(self._proc.wait(), timeout=10.0)
                except asyncio.TimeoutError:
                    self._proc.kill()
                    await self._proc.wait()
                self._proc = None
