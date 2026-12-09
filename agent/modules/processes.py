import ctypes
import os
import sys

import psutil

from common.protocol import ProtocolError


def application_pids() -> set[int]:
    if sys.platform != "win32":
        raise ProtocolError("Open application listing requires an interactive Windows desktop")
    user32 = ctypes.windll.user32
    dwm = ctypes.windll.dwmapi
    callback_type = ctypes.WINFUNCTYPE(ctypes.c_int, ctypes.c_void_p, ctypes.c_ssize_t)
    user32.EnumWindows.argtypes = [callback_type, ctypes.c_ssize_t]
    user32.EnumWindows.restype = ctypes.c_int
    user32.IsWindowVisible.argtypes = [ctypes.c_void_p]
    user32.GetWindowTextLengthW.argtypes = [ctypes.c_void_p]
    user32.GetWindowLongW.argtypes = [ctypes.c_void_p, ctypes.c_int]
    user32.GetWindow.argtypes = [ctypes.c_void_p, ctypes.c_uint]
    user32.GetWindow.restype = ctypes.c_void_p
    user32.GetShellWindow.restype = ctypes.c_void_p
    user32.GetWindowThreadProcessId.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_ulong)]
    dwm.DwmGetWindowAttribute.argtypes = [
        ctypes.c_void_p,
        ctypes.c_ulong,
        ctypes.c_void_p,
        ctypes.c_ulong,
    ]
    dwm.DwmGetWindowAttribute.restype = ctypes.c_long
    shell = user32.GetShellWindow()
    pids: set[int] = set()

    def collect(handle: int, context: int) -> int:
        if (
            handle == shell
            or not user32.IsWindowVisible(handle)
            or user32.GetWindowTextLengthW(handle) <= 0
        ):
            return 1
        style = user32.GetWindowLongW(handle, -20)
        if style & 0x80 or (user32.GetWindow(handle, 4) and not style & 0x40000):
            return 1
        cloaked = ctypes.c_ulong()
        if (
            dwm.DwmGetWindowAttribute(handle, 14, ctypes.byref(cloaked), ctypes.sizeof(cloaked))
            == 0
            and cloaked.value
        ):
            return 1
        pid = ctypes.c_ulong()
        user32.GetWindowThreadProcessId(handle, ctypes.byref(pid))
        if pid.value > 4:
            pids.add(pid.value)
        return 1

    if not user32.EnumWindows(callback_type(collect), 0):
        raise ProtocolError("Open application windows could not be listed")
    return pids


def _same_application(current: dict, parent: dict) -> bool:
    current_path, parent_path = current.get("exe"), parent.get("exe")
    if current_path and parent_path:
        return os.path.normcase(current_path) == os.path.normcase(parent_path)
    return (current.get("name") or "").casefold() == (parent.get("name") or "").casefold()


def _application_root(pid: int, by_pid: dict[int, dict], excluded: set[int]) -> int:
    visited = set()
    while pid not in visited:
        visited.add(pid)
        current = by_pid.get(pid)
        parent = current.get("ppid") if current else None
        if (
            not current
            or not isinstance(parent, int)
            or parent <= 4
            or parent in excluded
            or parent not in by_pid
            or not _same_application(current, by_pid[parent])
        ):
            break
        pid = parent
    return pid


def _process_row(info: dict, application: bool = False) -> dict:
    return {
        "pid": info["pid"],
        "name": info["name"],
        "user": info["username"],
        "ram": info["memory_info"].rss if info["memory_info"] else 0,
        "cpu": info["cpu_percent"],
        "created": info["create_time"],
        **({"is_application": True} if application else {}),
    }


def processes(args: dict) -> dict:
    sort = args.get("sort", "ram")
    limit = args.get("limit", 100)
    applications_only = args.get("applications_only", False)
    if not isinstance(applications_only, bool):
        raise ProtocolError("applications_only must be a boolean")
    if (
        sort not in {"ram", "cpu", "pid"}
        or isinstance(limit, bool)
        or not isinstance(limit, int)
        or not 1 <= limit <= 500
    ):
        raise ProtocolError("Invalid process sort or limit")
    excluded = {os.getpid(), os.getppid()}
    pids = application_pids() if applications_only else None
    if pids is not None:
        pids.difference_update(excluded)
    rows = []
    by_pid: dict[int, dict] = {}
    for process in psutil.process_iter(
        [
            "pid",
            "name",
            "username",
            "memory_info",
            "cpu_percent",
            "create_time",
            "ppid",
            "exe",
        ]
    ):
        try:
            info = process.info
            pid = info["pid"]
            if applications_only and isinstance(pid, int):
                by_pid[pid] = info
            if pids is not None and pid not in pids:
                continue
            if not applications_only:
                rows.append(_process_row(info))
        except psutil.Error:
            continue
    if pids is not None:
        grouped: dict[int, dict] = {}
        for pid in pids:
            selected = by_pid.get(pid)
            if selected is None:
                continue
            root = _application_root(pid, by_pid, excluded)
            root_info = by_pid.get(root)
            if root_info is None or not isinstance(root_info.get("create_time"), int | float):
                root, root_info = pid, selected
            if not isinstance(root_info.get("create_time"), int | float):
                continue
            grouped[root] = root_info
        rows = [_process_row(info, application=True) for info in grouped.values()]
    rows.sort(key=lambda row: row[sort] or 0, reverse=sort != "pid")
    return {"ok": True, "processes": rows[:limit], "applications_only": applications_only}


def kill(args: dict) -> dict:
    pid, created = args.get("pid"), args.get("created")
    if not isinstance(args.get("force", False), bool):
        raise ProtocolError("force must be a boolean")
    if (
        isinstance(pid, bool)
        or not isinstance(pid, int)
        or pid <= 1
        or pid in {os.getpid(), os.getppid()}
    ):
        raise ProtocolError("Invalid or protected PID")
    if not isinstance(created, int | float):
        raise ProtocolError("Process creation time from ps is required to prevent PID reuse")
    process = psutil.Process(pid)
    if abs(process.create_time() - created) > 0.01:
        raise ProtocolError("PID has been reused")
    process.terminate()
    try:
        process.wait(timeout=3)
    except psutil.TimeoutExpired:
        if not args.get("force", False):
            raise ProtocolError("Process still running; explicit force is required") from None
        process.kill()
        process.wait(timeout=3)
    return {"ok": True, "pid": pid}
