"""pe_imports.py EXE [--no-crt] [--no-delay]: print the DLLs a Windows PE file
imports, one per line, lowercased and sorted: the import directory and the
delay-load import directory of PE32+ and PE32 (a delay-loaded DLL is loaded
at its first call, and the program still needs it). With --no-crt, exit 1
when any of them is a C runtime DLL (vcruntime*, msvcp*, msvcr*, ucrtbase*,
api-ms-win-crt-*, concrt*, vcomp*): a program that needs one does not start
on a machine without the Visual C++ package. With --no-delay, exit 1 when the
delay-load directory names any DLL (Kryos programs have none)."""
import struct
import sys

CRT_PREFIXES = ("vcruntime", "msvcp", "msvcr", "ucrtbase", "api-ms-win-crt-", "concrt", "vcomp")
FLAGS = ("--no-crt", "--no-delay")


def imports(path):
    """(imported DLLs, delay-loaded DLLs), each sorted and lowercased."""
    d = open(path, "rb").read()
    if d[:2] != b"MZ":
        raise SystemExit("%s: not a PE file" % path)
    pe = struct.unpack_from("<I", d, 0x3C)[0]
    if d[pe:pe + 4] != b"PE\0\0":
        raise SystemExit("%s: no PE header" % path)
    nsec = struct.unpack_from("<H", d, pe + 6)[0]
    optsz = struct.unpack_from("<H", d, pe + 20)[0]
    opt = pe + 24
    magic = struct.unpack_from("<H", d, opt)[0]
    pe32plus = magic == 0x20B
    image_base = struct.unpack_from("<Q", d, opt + 24)[0] if pe32plus else struct.unpack_from("<I", d, opt + 28)[0]
    dirs = opt + (112 if pe32plus else 96)
    imp_rva = struct.unpack_from("<I", d, dirs + 1 * 8)[0]
    dly_rva = struct.unpack_from("<I", d, dirs + 13 * 8)[0]
    secs = []
    for i in range(nsec):
        o = opt + optsz + i * 40
        vs, va, rs, ro = struct.unpack_from("<IIII", d, o + 8)
        secs.append((va, max(vs, rs), ro))

    def off(r):
        for va, n, ro in secs:
            if va <= r < va + n:
                return r - va + ro
        raise SystemExit("%s: rva %#x outside every section" % (path, r))

    def name_at(r):
        a = off(r)
        return d[a:d.index(b"\0", a)].decode("ascii").lower()

    names = []
    if imp_rva:
        o = off(imp_rva)
        while True:
            nm = struct.unpack_from("<I", d, o + 12)[0]
            if not nm:
                break
            names.append(name_at(nm))
            o += 20

    delayed = []
    if dly_rva:
        o = off(dly_rva)
        while True:
            attrs, nm = struct.unpack_from("<II", d, o)
            if not nm:
                break
            # Attribute bit 0 set: the fields are RVAs; clear (old linkers):
            # virtual addresses, relative to the image base.
            delayed.append(name_at(nm if attrs & 1 else (nm - image_base) & 0xFFFFFFFF))
            o += 32
    return sorted(set(names)), sorted(set(delayed))


def main():
    args = [a for a in sys.argv[1:] if a not in FLAGS]
    if len(args) != 1:
        raise SystemExit(__doc__)
    names, delayed = imports(args[0])
    every = sorted(set(names) | set(delayed))
    for n in every:
        print(n)
    fail = False
    if "--no-crt" in sys.argv:
        bad = [n for n in every if n.startswith(CRT_PREFIXES)]
        if bad:
            print("C runtime DLLs imported: " + " ".join(bad), file=sys.stderr)
            fail = True
    if "--no-delay" in sys.argv and delayed:
        print("delay-loaded DLLs: " + " ".join(delayed), file=sys.stderr)
        fail = True
    if fail:
        sys.exit(1)


main()
