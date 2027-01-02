"""pe_imports_test.py: tests/pe_imports.py against synthetic PE32+ files.

A delay-loaded DLL is an import too: a C runtime DLL reached only through the
delay-load directory must fail --no-crt, and --no-delay fails on any
delay-load import. Run: python tests/pe_imports_test.py"""
import os
import struct
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
TOOL = os.path.join(HERE, "pe_imports.py")
IMAGE_BASE = 0x140000000
SEC_VA, SEC_RAW, SEC_SIZE = 0x1000, 0x200, 0x400


def make_pe(imports=(), delay=(), delay_va_based=False):
    """A PE32+ with one section holding the import and delay-load tables."""
    sec = bytearray(SEC_SIZE)
    strings = 0x300

    def put_name(name):
        nonlocal strings
        rva = SEC_VA + strings
        raw = name.encode("ascii") + b"\0"
        sec[strings:strings + len(raw)] = raw
        strings += len(raw)
        return rva

    imp_rva = SEC_VA if imports else 0
    for i, n in enumerate(imports):
        struct.pack_into("<IIIII", sec, i * 20, 0, 0, 0, put_name(n), 0)
    dly_off = 0x180
    dly_rva = SEC_VA + dly_off if delay else 0
    for i, n in enumerate(delay):
        rva = put_name(n)
        attrs, name = (0, IMAGE_BASE + rva) if delay_va_based else (1, rva)
        struct.pack_into("<IIIIIIII", sec, dly_off + i * 32, attrs, name & 0xFFFFFFFF, 0, 0, 0, 0, 0, 0)

    optsz = 112 + 16 * 8
    hdr = bytearray(SEC_RAW)
    hdr[0:2] = b"MZ"
    struct.pack_into("<I", hdr, 0x3C, 0x40)
    hdr[0x40:0x44] = b"PE\0\0"
    struct.pack_into("<HHIIIHH", hdr, 0x44, 0x8664, 1, 0, 0, 0, optsz, 0x22)
    opt = 0x58
    struct.pack_into("<H", hdr, opt, 0x20B)
    struct.pack_into("<Q", hdr, opt + 24, IMAGE_BASE)
    dirs = opt + 112
    struct.pack_into("<II", hdr, dirs + 1 * 8, imp_rva, 20 * (len(imports) + 1) if imports else 0)
    struct.pack_into("<II", hdr, dirs + 13 * 8, dly_rva, 32 * (len(delay) + 1) if delay else 0)
    s = opt + optsz
    hdr[s:s + 8] = b".rdata\0\0"
    struct.pack_into("<IIII", hdr, s + 8, SEC_SIZE, SEC_VA, SEC_SIZE, SEC_RAW)
    return bytes(hdr) + bytes(sec)


def run(pe, *flags):
    fd, path = tempfile.mkstemp(suffix=".exe")
    with os.fdopen(fd, "wb") as f:
        f.write(pe)
    try:
        p = subprocess.run([sys.executable, "-I", TOOL, path, *flags], capture_output=True, text=True)
        return p.returncode, p.stdout.split(), p.stderr
    finally:
        os.remove(path)


FAILS = []


def check(cond, what):
    print(("  ok   " if cond else "  FAIL ") + what)
    if not cond:
        FAILS.append(what)


rc, out, _ = run(make_pe(imports=["KERNEL32.dll", "ws2_32.dll"]), "--no-crt", "--no-delay")
check(rc == 0 and out == ["kernel32.dll", "ws2_32.dll"], "plain imports are listed; no CRT, no delay-load: exit 0")

rc, out, err = run(make_pe(imports=["kernel32.dll"], delay=["VCRUNTIME140.dll"]), "--no-crt")
check(rc == 1 and "vcruntime140.dll" in out and "vcruntime140.dll" in err, "a delay-loaded CRT DLL fails --no-crt")

rc, out, err = run(make_pe(imports=["kernel32.dll"], delay=["user32.dll"]), "--no-delay")
check(rc == 1 and "user32.dll" in err, "--no-delay fails on any delay-load import")

rc, out, _ = run(make_pe(imports=["kernel32.dll"], delay=["user32.dll"]))
check(rc == 0 and out == ["kernel32.dll", "user32.dll"], "without flags the delay-loaded DLL is listed")

rc, out, _ = run(make_pe(imports=["kernel32.dll"], delay=["advapi32.dll"], delay_va_based=True))
check(rc == 0 and "advapi32.dll" in out, "an old VA-based delay descriptor (attributes 0) is read too")

rc, out, _ = run(make_pe(imports=["kernel32.dll"], delay=["ucrtbase.dll"]), "--no-delay", "--no-crt")
check(rc == 1, "both flags together still fail")

if FAILS:
    print("pe_imports_test: FAIL (%d)" % len(FAILS))
    sys.exit(1)
print("pe_imports_test: PASS")
