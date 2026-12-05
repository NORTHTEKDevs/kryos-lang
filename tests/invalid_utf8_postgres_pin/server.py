# optional argv[2] = hex of the column NAME (default "a"); argv[3] = "err" answers Parse with an ErrorResponse,
# "null" sends SQL NULL; argv[4] = the column type OID (default 25, text).
# one-shot fake postgres wire server: argv[1] = hex of the TEXT column bytes; prints its port, serves ONE
# connection (startup, then simple or extended queries), exits. Result: one TEXT column "a" (oid 25), one row.
import socket, struct, sys
val = bytes.fromhex(sys.argv[1])
name = bytes.fromhex(sys.argv[2]) if len(sys.argv) > 2 else b"a"
err = len(sys.argv) > 3 and sys.argv[3] == "err"
oid = int(sys.argv[4]) if len(sys.argv) > 4 else 25  # column type OID; the value hex is its BINARY encoding
null = len(sys.argv) > 3 and sys.argv[3] == "null"  # the one row holds SQL NULL
s = socket.socket(); s.bind(("127.0.0.1", 0)); s.listen(1)
print(s.getsockname()[1], flush=True)
s.settimeout(60)
c, _ = s.accept()
c.settimeout(20)

def rd(n):
    b = b""
    while len(b) < n:
        x = c.recv(n - len(b))
        if not x:
            raise EOFError
        b += x
    return b

def msg(t, body=b""):
    return t + struct.pack(">I", len(body) + 4) + body

def ps(k, v):
    return msg(b"S", k + b"\0" + v + b"\0")

RD = msg(b"T", struct.pack(">H", 1) + name + b"\0" + struct.pack(">IhIhih", 0, 0, oid, -1, -1, 0))
DR = msg(b"D", struct.pack(">H", 1) + (struct.pack(">i", -1) if null else struct.pack(">i", len(val)) + val))
RQ = msg(b"Z", b"I")
try:
    n = struct.unpack(">I", rd(4))[0]
    body = rd(n - 4)
    if struct.unpack(">I", body[:4])[0] == 80877103:  # SSLRequest
        c.sendall(b"N")
        n = struct.unpack(">I", rd(4))[0]
        rd(n - 4)
    c.sendall(msg(b"R", struct.pack(">I", 0)) + ps(b"server_encoding", b"SQL_ASCII") + ps(b"client_encoding", b"SQL_ASCII")
              + msg(b"K", struct.pack(">II", 1, 2)) + RQ)
    while True:
        t = rd(1)
        n = struct.unpack(">I", rd(4))[0]
        rd(n - 4)
        if t == b"X":
            break
        elif t == b"Q":
            c.sendall(RD + DR + msg(b"C", b"SELECT 1\0") + RQ)
        elif t == b"P":
            if err:
                c.sendall(msg(b"E", b"SERROR\0C42601\0Msyntax error\0\0"))
            else:
                c.sendall(msg(b"1"))
        elif t == b"D":
            c.sendall(msg(b"t", struct.pack(">H", 0)) + RD)
        elif t == b"B":
            c.sendall(msg(b"2"))
        elif t == b"E":
            c.sendall(DR + msg(b"C", b"SELECT 1\0"))
        elif t == b"S":
            c.sendall(RQ)
except Exception:
    pass
c.close()
