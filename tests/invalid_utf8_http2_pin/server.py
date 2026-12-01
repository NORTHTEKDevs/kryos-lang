# one-shot server: argv[1] = status/body/header case; prints its port, serves ONE request, exits
import socket, sys
kind = sys.argv[1]
s = socket.socket(); s.bind(("127.0.0.1", 0)); s.listen(1)
print(s.getsockname()[1], flush=True)
s.settimeout(60)
c, _ = s.accept()
c.settimeout(10)
try:
    d = b""
    while b"\r\n\r\n" not in d:
        x = c.recv(4096)
        if not x: break
        d += x
    # drain a small POST body
    try:
        c.settimeout(0.3)
        c.recv(4096)
    except Exception:
        pass
except Exception:
    pass
body, hdr = b"caf\xc3\xa9", b""
if kind == "bad_body": body = b"caf\xc3"
elif kind == "good_header": hdr = b"X-Raw: caf\xc3\xa9\r\n"
elif kind == "bad_header": hdr = b"X-Raw: caf\xe9\r\n"
c.sendall(b"HTTP/1.1 200\r\nContent-Length: %d\r\n%sConnection: close\r\n\r\n" % (len(body), hdr) + body)
c.close()
