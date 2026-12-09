import io
import os
import sys
from contextlib import nullcontext

import anyio
import pytest

from client import mcp_server
from desktop import mcp_entry, stdio, terminal_entry


def test_mcp_transport_cannot_close_original_stdio(monkeypatch):
    previous = (sys.stdin, sys.stdout)
    input_read, input_write = os.pipe()
    output_read, output_write = os.pipe()
    original_in = os.fdopen(input_read, "r", encoding="utf-8")
    original_out = os.fdopen(output_write, "w", encoding="utf-8")

    def server():
        sys.stdin.buffer.close()
        sys.stdout.buffer.close()

    monkeypatch.setattr(sys, "stdin", original_in)
    monkeypatch.setattr(sys, "stdout", original_out)
    monkeypatch.setattr(sys, "argv", ["KintlerMCP"])
    monkeypatch.setattr(mcp_entry, "serve", server)
    try:
        mcp_entry.main()
        assert sys.stdin is original_in and not original_in.closed
        assert sys.stdout is original_out and not original_out.closed
        original_out.write("RESTORED\n")
        original_out.flush()
        assert b"RESTORED" in os.read(output_read, 100)
    finally:
        sys.stdin, sys.stdout = previous
        original_in.close()
        original_out.close()
        os.close(input_write)
        os.close(output_read)


async def test_safe_stdio_wrappers_and_serve_handle_broken_pipes(monkeypatch):
    class BrokenStream(io.StringIO):
        def readline(self, size: int | None = -1) -> str:
            raise BrokenPipeError("stdin pipe closed")

        def write(self, s: str) -> int:
            raise BrokenPipeError("stdout pipe closed")

        def flush(self) -> None:
            raise OSError(22, "Invalid argument")

    safe_in = mcp_server._SafeStdin(BrokenStream())
    safe_out = mcp_server._SafeStdout(BrokenStream())
    assert await safe_in.readline() == ""
    with pytest.raises(anyio.ClosedResourceError):
        await safe_out.write("{}\n")
    with pytest.raises(anyio.ClosedResourceError):
        await safe_out.flush()

    async def failing_run():
        raise ExceptionGroup("unhandled errors in a TaskGroup", [BrokenPipeError("broken")])

    monkeypatch.setattr(mcp_server, "_run_stdio", failing_run)
    await anyio.to_thread.run_sync(mcp_server.serve_stdio)


def test_restored_stdio_tolerates_missing_stderr_and_close_errors(monkeypatch):
    previous = (sys.stdin, sys.stdout, sys.stderr)
    in_r, in_w = os.pipe()
    out_r, out_w = os.pipe()
    in_stream = os.fdopen(in_r, "r", encoding="utf-8")
    out_stream = os.fdopen(out_w, "w", encoding="utf-8")
    monkeypatch.setattr(out_stream, "close", lambda: (_ for _ in ()).throw(BrokenPipeError()))

    def fake_windows_stream(kind: int, read: bool):
        if kind == -10:
            return in_stream
        if kind == -11:
            return out_stream
        raise RuntimeError("No stderr handle")

    monkeypatch.setattr(stdio, "windows_stream", fake_windows_stream)
    monkeypatch.setattr(sys, "stdin", None)
    monkeypatch.setattr(sys, "stdout", None)
    monkeypatch.setattr(sys, "stderr", None)
    try:
        with stdio.restored_stdio():
            assert sys.stdin is in_stream
            assert sys.stdout is out_stream
            assert sys.stderr is not None
            sys.stderr.write("diagnostic\n")
        assert sys.stdin is None and sys.stdout is None and sys.stderr is None
    finally:
        sys.stdin, sys.stdout, sys.stderr = previous
        if not in_stream.closed:
            in_stream.close()
        os.close(in_w)
        os.close(out_r)
        os.close(out_w)


def test_terminal_entry_mcp_catches_errors_without_unhandled_exception(monkeypatch, capsys):
    monkeypatch.setattr(stdio, "restored_stdio", lambda: nullcontext())
    monkeypatch.setattr(
        mcp_entry,
        "main",
        lambda: (_ for _ in ()).throw(
            ExceptionGroup("unhandled errors in a TaskGroup", [RuntimeError("boom")])
        ),
    )
    monkeypatch.setattr(sys, "argv", ["KintlerController.exe", "--mcp"])
    with pytest.raises(SystemExit) as error:
        terminal_entry.main()
    assert error.value.code == 1
    captured = capsys.readouterr()
    assert captured.out == ""
    assert "Kintler MCP error" in captured.err

    monkeypatch.setattr(
        mcp_entry,
        "main",
        lambda: (_ for _ in ()).throw(KeyboardInterrupt()),
    )
    monkeypatch.setattr(sys, "argv", ["KintlerController.exe", "--mcp"])
    with pytest.raises(SystemExit) as interrupted:
        terminal_entry.main()
    assert interrupted.value.code == 0
