import asyncio
import ctypes
import os
import sys
from types import SimpleNamespace
from unittest.mock import Mock

import psutil
import pytest

from agent.modules import processes
from common.protocol import ProtocolError


async def test_kill_checks_creation_time():
    process = await asyncio.create_subprocess_exec(
        sys.executable, "-c", "import time; time.sleep(60)"
    )
    try:
        created = psutil.Process(process.pid).create_time()
        with pytest.raises(ProtocolError, match="reused"):
            processes.kill({"pid": process.pid, "created": created - 10})
        result = await asyncio.to_thread(processes.kill, {"pid": process.pid, "created": created})
        assert result["ok"]
        await process.wait()
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()


@pytest.mark.parametrize(
    "args",
    [
        {"pid": 0, "created": 0},
        {"pid": True},
        {"pid": 12345},
        {"pid": 12345, "created": 0, "force": "false"},
    ],
)
def test_invalid_kill(args: dict):
    with pytest.raises(ProtocolError):
        processes.kill(args)


def test_application_filter_runs_before_limit_and_keeps_exact_identity(monkeypatch):
    monkeypatch.setattr(os, "getpid", lambda: 400)
    monkeypatch.setattr(os, "getppid", lambda: 401)
    rows = [
        {"pid": 10, "name": "service.exe"},
        {"pid": 200, "name": "application.exe"},
        {"pid": 300, "name": "application.exe"},
        {"pid": os.getpid(), "name": "agent.exe"},
        {"pid": os.getppid(), "name": "parent.exe"},
    ]
    rows = [
        SimpleNamespace(
            info=dict(row, username="fixture", memory_info=None, cpu_percent=0, create_time=123.75)
        )
        for row in rows
    ]
    monkeypatch.setattr(processes.psutil, "process_iter", lambda attrs: iter(rows))
    lookup = Mock(return_value={200, 300, os.getpid(), os.getppid()})
    monkeypatch.setattr(processes, "application_pids", lookup)
    listing = processes.processes({"applications_only": True, "sort": "pid", "limit": 1})
    assert listing["applications_only"] is True
    assert [
        (row["pid"], row["created"], row["is_application"]) for row in listing["processes"]
    ] == [(200, 123.75, True)]
    lookup.assert_called_once_with()
    lookup.reset_mock()
    listing = processes.processes({"sort": "pid", "limit": 1})
    assert listing["processes"][0]["pid"] == 10
    assert listing["applications_only"] is False
    lookup.assert_not_called()


@pytest.mark.parametrize("value", ["true", 1, None, []])
def test_application_filter_requires_boolean(value):
    with pytest.raises(ProtocolError, match="applications_only"):
        processes.processes({"applications_only": value})


def test_application_filter_groups_children_under_the_visible_application_root(monkeypatch):
    rows = [
        {
            "pid": pid,
            "name": "chrome.exe",
            "ppid": parent,
            "exe": r"C:\Program Files\Chrome\chrome.exe",
            "create_time": created,
        }
        for pid, parent, created in (
            (100, 1, 120.0),
            (101, 100, 121.0),
            (102, 101, 122.0),
        )
    ]
    infos = [
        SimpleNamespace(info=dict(row, username="fixture", memory_info=None, cpu_percent=0))
        for row in rows
    ]
    monkeypatch.setattr(processes.psutil, "process_iter", lambda attrs: iter(infos))
    monkeypatch.setattr(processes, "application_pids", Mock(return_value={101, 102}))
    listing = processes.processes({"applications_only": True, "sort": "pid", "limit": 500})
    assert [
        (row["pid"], row["name"], row["created"], row["is_application"])
        for row in listing["processes"]
    ] == [(100, "chrome.exe", 120.0, True)]


def test_application_filter_does_not_return_all_processes_on_unsupported_platform(monkeypatch):
    monkeypatch.setattr(processes.sys, "platform", "linux")
    with pytest.raises(ProtocolError, match="Windows"):
        processes.processes({"applications_only": True})


@pytest.mark.skipif(sys.platform != "win32", reason="Win32 window enumeration")
def test_application_pids_exclude_non_application_windows(monkeypatch):
    user32 = Mock()
    user32.GetShellWindow.return_value = 1
    user32.IsWindowVisible.side_effect = lambda handle: handle != 2
    user32.GetWindowTextLengthW.side_effect = lambda handle: 0 if handle == 3 else 20
    user32.GetWindowLongW.side_effect = lambda handle, index: {4: 0x80, 6: 0x40000}.get(handle, 0)
    user32.GetWindow.side_effect = lambda handle, kind: 1 if handle in {5, 6} else None

    def pid_for(handle, pointer):
        ctypes.cast(pointer, ctypes.POINTER(ctypes.c_ulong)).contents.value = 100 + handle
        return 1

    def cloaked(handle, attribute, pointer, size):
        ctypes.cast(pointer, ctypes.POINTER(ctypes.c_ulong)).contents.value = int(handle == 7)
        return 0

    def enumerate_windows(callback, context):
        for handle in range(1, 10):
            assert callback(handle, context) == 1
        return 1

    user32.GetWindowThreadProcessId.side_effect = pid_for
    user32.EnumWindows.side_effect = enumerate_windows
    monkeypatch.setattr(
        processes.ctypes,
        "windll",
        SimpleNamespace(
            user32=user32, dwmapi=SimpleNamespace(DwmGetWindowAttribute=Mock(side_effect=cloaked))
        ),
    )
    assert processes.application_pids() == {106, 108, 109}
    user32.EnumWindows.side_effect = None
    user32.EnumWindows.return_value = 0
    with pytest.raises(ProtocolError, match="could not be listed"):
        processes.application_pids()
