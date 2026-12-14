"""Windows x64 allocation metadata only; does not read guest memory bytes."""
import argparse
import ctypes as c
from ctypes import wintypes as wt
import json
from collections import defaultdict
from pathlib import Path


class MemoryInfo(c.Structure):
    _fields_ = [
        ("base", c.c_void_p), ("allocation_base", c.c_void_p),
        ("allocation_protect", wt.DWORD), ("partition", wt.WORD),
        ("size", c.c_size_t), ("state", wt.DWORD),
        ("protect", wt.DWORD), ("kind", wt.DWORD),
    ]


def inspect(pid):
    if c.sizeof(c.c_void_p) != 8 or c.sizeof(MemoryInfo) != 48:
        raise RuntimeError("requires 64-bit Windows Python")
    kernel = c.WinDLL("kernel32", use_last_error=True)
    kernel.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
    kernel.OpenProcess.restype = wt.HANDLE
    kernel.VirtualQueryEx.argtypes = [wt.HANDLE, c.c_void_p, c.POINTER(MemoryInfo), c.c_size_t]
    kernel.VirtualQueryEx.restype = c.c_size_t
    kernel.CloseHandle.argtypes = [wt.HANDLE]
    process = kernel.OpenProcess(0x0400, False, pid)
    if not process:
        raise c.WinError(c.get_last_error())
    totals = defaultdict(int)
    allocations = defaultdict(lambda: {"commit": 0, "reserve": 0, "regions": 0, "types": {}})
    address = 0
    try:
        while address < (1 << 47):
            info = MemoryInfo()
            result = kernel.VirtualQueryEx(process, address, c.byref(info), c.sizeof(info))
            if not result:
                if c.get_last_error() == 87:  # end of user address range
                    break
                raise c.WinError(c.get_last_error())
            next_address = (info.base or 0) + info.size
            if next_address <= address:
                raise RuntimeError("invalid allocation range")
            address = next_address
            if info.state not in (0x1000, 0x2000):
                continue
            state = "commit" if info.state == 0x1000 else "reserve"
            kind = {0x20000: "private", 0x40000: "mapped", 0x1000000: "image"}.get(info.kind, "other")
            totals[f"{state}_{kind}"] += info.size
            group = allocations[info.allocation_base or info.base or 0]
            group[state] += info.size
            group["regions"] += 1
            group["types"][kind] = group["types"].get(kind, 0) + info.size
    finally:
        kernel.CloseHandle(process)
    largest = sorted(allocations.items(), key=lambda pair: pair[1]["commit"], reverse=True)[:20]
    return {"pid": pid, "bytes": dict(totals), "allocation_count": len(allocations),
            "largest": [{"allocation_base": hex(base), **group} for base, group in largest]}


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("pid", type=int)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    result = json.dumps(inspect(args.pid), indent=2)
    if args.output:
        args.output.write_text(result, encoding="utf-8")
    print(result)
