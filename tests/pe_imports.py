"""pe_imports.py EXE [--no-crt]: print the DLLs a Windows PE file imports, one
per line, lowercased and sorted. With --no-crt, exit 1 when any of them is a
C runtime DLL (vcruntime*, msvcp*, msvcr*, ucrtbase*, api-ms-win-crt-*,
concrt*, vcomp*): a program that needs one does not start on a machine
without the Visual C++ package. Reads the import directory of PE32+ and PE32."""
import struct
import sys

CRT_PREFIXES = ("vcruntime", "msvcp", "msvcr", "ucrtbase", "api-ms-win-crt-", "concrt", "vcomp")


def imports(path):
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
    dirs = opt + (112 if magic == 0x20B else 96)
    rva = struct.unpack_from("<I", d, dirs + 8)[0]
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

    names = []
    if rva:
        o = off(rva)
        while True:
            nm = struct.unpack_from("<I", d, o + 12)[0]
            if not nm:
                break
            a = off(nm)
            names.append(d[a:d.index(b"\0", a)].decode("ascii").lower())
            o += 20
    return sorted(set(names))


def main():
    args = [a for a in sys.argv[1:] if a != "--no-crt"]
    if len(args) != 1:
        raise SystemExit(__doc__)
    names = imports(args[0])
    for n in names:
        print(n)
    if "--no-crt" in sys.argv:
        bad = [n for n in names if n.startswith(CRT_PREFIXES)]
        if bad:
            print("C runtime DLLs imported: " + " ".join(bad), file=sys.stderr)
            sys.exit(1)


main()
