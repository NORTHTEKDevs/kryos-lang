// Generalization probe (1.5.1) of the natives kryos-browser declares: boundary,
// data-shape, concurrent, network-failure, heavy-tail and adversarial inputs,
// each executed against the real native. Every input prints one PROBE line.
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener};
use std::time::{Duration, Instant};

use kryos_stdlib_native::datetime::kryos_time_steady_millis;
use kryos_stdlib_native::ffi::kryos_ffi_calln;
use kryos_stdlib_native::mem::kryos_mem_copy;
use kryos_stdlib_native::net::{
    kryos_net_resolve, kryos_socket_close, kryos_tcp_connect_addr, kryos_tcp_recv_within,
};

fn probe(what: &str, ok: bool, got: impl std::fmt::Debug) {
    println!("PROBE {} {what}: {got:?}", if ok { "pass" } else { "FAIL" });
    assert!(ok, "{what}: {got:?}");
}

extern "C" fn zero() -> i64 {
    42
}
extern "C" fn two(a: i64, b: i64) -> i64 {
    a - b
}

#[test]
fn probe_calln() {
    let args = [7i64, 3, 0, 0];
    let argv = args.as_ptr() as i64;
    let f0 = zero as *const () as i64;
    let f2 = two as *const () as i64;
    for argc in [-1, 17, i64::MIN, i64::MAX, 1 << 32] {
        let r = unsafe { kryos_ffi_calln(f2, argv, argc) };
        probe(&format!("calln argc {argc} refused"), r == 0, r);
    }
    let r = unsafe { kryos_ffi_calln(f0, 0, 0) };
    probe("calln argv 0 with argc 0 calls", r == 42, r);
    let r = unsafe { kryos_ffi_calln(f2, argv, 2) };
    probe("calln argument order a - b", r == 4, r);
    let r = unsafe { kryos_ffi_calln(0, 0, 0) };
    probe("calln null function", r == 0, r);
}

#[test]
fn probe_mem_copy() {
    let mut b: Vec<u8> = (0..=255).collect();
    let p = b.as_mut_ptr() as i64;
    for n in [0, -1, i64::MIN] {
        let r = unsafe { kryos_mem_copy(p, p + 1, n) };
        probe(&format!("mem_copy n {n} untouched"), r == 0 && b[0] == 0, r);
    }
    let r = unsafe { kryos_mem_copy(p, p, 256) };
    probe("mem_copy onto itself", r == 256 && b.iter().enumerate().all(|(i, v)| *v as usize == i), r);
    unsafe { kryos_mem_copy(p + 1, p, 255) };
    probe("mem_copy overlap forward by one", b[1] == 0 && b[255] == 254, (b[1], b[255]));
    unsafe { kryos_mem_copy(p, p + 1, 255) };
    probe("mem_copy overlap back by one", b[0] == 0 && b[254] == 254, (b[0], b[254]));
    let src = vec![0x5au8; 1 << 20];
    let mut dst = vec![0u8; 1 << 20];
    let r = unsafe { kryos_mem_copy(dst.as_mut_ptr() as i64, src.as_ptr() as i64, 1 << 20) };
    probe("mem_copy 1 MiB", r == 1 << 20 && dst == src, r);
}

fn resolve_into(host: &[u8], out: &mut [u8], max: i64) -> i64 {
    unsafe { kryos_net_resolve(host.as_ptr() as i64, host.len() as i64, out.as_mut_ptr() as i64, max) }
}

#[test]
fn probe_resolve() {
    let mut out = vec![0xaau8; 16 * 64 + 16];
    for (host, len) in [(&b"localhost"[..], 0i64), (b"localhost", -1), (b"localhost", 254), (b"localhost", i64::MAX), (b"localhost", i64::MIN)] {
        let r = unsafe { kryos_net_resolve(host.as_ptr() as i64, len, out.as_mut_ptr() as i64, 8) };
        probe(&format!("resolve host_len {len} refused before reading"), r == -1, r);
    }
    for max in [0, -1, i64::MIN] {
        probe(&format!("resolve max {max} refused"), resolve_into(b"localhost", &mut out, max) == -1, max);
    }
    let n = resolve_into(b"localhost", &mut out, i64::MAX);
    probe("resolve max i64::MAX writes only what it found", (1..=64).contains(&n) && out[n as usize * 16] == 0xaa, n);
    let bad: [&[u8]; 9] = [
        b"\xff\xfe", b"a\0", b"[::1", b"1.2.3.4.5", b"localhost; rm -rf /", b"..", b"%", b"a b", "\u{fc}n\u{ef}code.invalid".as_bytes(),
    ];
    for host in bad {
        let r = resolve_into(host, &mut out, 8);
        probe(&format!("resolve {:?} refused", String::from_utf8_lossy(host)), r == -1, r);
    }
    for (host, want) in [("0.0.0.0", IpAddr::V4(Ipv4Addr::UNSPECIFIED)), ("::ffff:127.0.0.1", IpAddr::V4(Ipv4Addr::LOCALHOST)), ("[::1]", IpAddr::V6(Ipv6Addr::LOCALHOST))] {
        out.fill(0);
        let r = resolve_into(host.as_bytes(), &mut out, 8);
        let v6 = Ipv6Addr::from(<[u8; 16]>::try_from(&out[..16]).unwrap());
        let got = v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4);
        probe(&format!("resolve literal {host}"), r == 1 && got == want, (r, got));
    }
    let long = "a".repeat(253);
    probe("resolve 253-byte name: -1, no crash", resolve_into(long.as_bytes(), &mut out, 8) == -1, 253);
}

fn v4(ip: Ipv4Addr) -> [u8; 16] {
    ip.to_ipv6_mapped().octets()
}

#[test]
fn probe_connect() {
    let lo = v4(Ipv4Addr::LOCALHOST);
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = i64::from(l.local_addr().unwrap().port());
    for p in [-1, 65536, i64::MAX, i64::MIN] {
        let r = unsafe { kryos_tcp_connect_addr(lo.as_ptr() as i64, p, 0, 500) };
        probe(&format!("connect port {p} refused"), r == -1, r);
    }
    let r = unsafe { kryos_tcp_connect_addr(0, port, 0, 500) };
    probe("connect address 0", r == -1, r);
    let r = unsafe { kryos_tcp_connect_addr(lo.as_ptr() as i64, port, 1, 500) };
    probe("connect with a source address -3", r == -3, r);
    let r = unsafe { kryos_tcp_connect_addr(lo.as_ptr() as i64, port, 0, -5) };
    probe("connect negative limit uses the system limit", r > 0, r);
    if r > 0 {
        kryos_socket_close(r);
    }
    drop(l);
    let t = Instant::now();
    // Windows retries a refused loopback SYN for about 2 s before it reports
    // the refusal, so the limit must be longer than that to see -1 there.
    let r = unsafe { kryos_tcp_connect_addr(lo.as_ptr() as i64, port, 0, 6000) };
    probe("connect closed port -1 within the limit", r == -1 && t.elapsed() < Duration::from_secs(6), (r, t.elapsed()));
    let t = Instant::now();
    let r = unsafe { kryos_tcp_connect_addr(lo.as_ptr() as i64, port, 0, 300) };
    probe("connect closed port, short limit: -1 or -2, on time", (r == -1 || r == -2) && t.elapsed() < Duration::from_secs(2), (r, t.elapsed()));
    let l6 = TcpListener::bind("[::1]:0");
    if let Ok(l6) = l6 {
        let p6 = i64::from(l6.local_addr().unwrap().port());
        let a = Ipv6Addr::LOCALHOST.octets();
        let r = unsafe { kryos_tcp_connect_addr(a.as_ptr() as i64, p6, 0, 2000) };
        probe("connect IPv6 loopback", r > 0, r);
        if r > 0 {
            kryos_socket_close(r);
        }
    } else {
        println!("PROBE gap connect IPv6 loopback: no IPv6 loopback here");
    }
}

#[test]
fn probe_recv_within() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = i64::from(l.local_addr().unwrap().port());
    let lo = v4(Ipv4Addr::LOCALHOST);
    let fd = unsafe { kryos_tcp_connect_addr(lo.as_ptr() as i64, port, 0, 2000) };
    assert!(fd > 0);
    let (mut peer, _) = l.accept().unwrap();
    let mut buf = vec![0u8; 1 << 16];
    let bp = buf.as_mut_ptr() as i64;
    for f in [0, -1, i64::MAX, i64::MIN] {
        let r = unsafe { kryos_tcp_recv_within(f, bp, 8, 10) };
        probe(&format!("recv fd {f} refused"), r == -1, r);
    }
    for len in [0, -1, i64::MIN] {
        let r = unsafe { kryos_tcp_recv_within(fd, bp, len, 10) };
        probe(&format!("recv len {len} refused"), r == -1, r);
    }
    let t = Instant::now();
    let r = unsafe { kryos_tcp_recv_within(fd, bp, 8, 1) };
    probe("recv 1 ms with nothing sent: -2", r == -2 && t.elapsed() < Duration::from_secs(2), (r, t.elapsed()));
    peer.write_all(b"abc").unwrap();
    let r = unsafe { kryos_tcp_recv_within(fd, bp, 8, -5) };
    probe("recv negative ms with data reads it", r == 3, r);
    peer.write_all(b"xyz").unwrap();
    let mut got = Vec::new();
    while got.len() < 3 {
        let r = unsafe { kryos_tcp_recv_within(fd, bp, 1, 2000) };
        if r != 1 {
            break;
        }
        got.push(buf[0]);
    }
    probe("recv one byte at a time", got == b"xyz", String::from_utf8_lossy(&got).to_string());
    let big = vec![7u8; 4 << 20];
    let sender = std::thread::spawn(move || peer.write_all(&big).map(|_| peer));
    let mut total = 0i64;
    while total < 4 << 20 {
        let r = unsafe { kryos_tcp_recv_within(fd, bp, 1 << 16, 5000) };
        if r <= 0 {
            break;
        }
        total += r;
    }
    let peer = sender.join().unwrap().unwrap();
    probe("recv 4 MiB in partial reads", total == 4 << 20, total);
    // Two readers, one message: one gets it, the other times out, nobody crashes.
    let fdc = fd;
    let h = std::thread::spawn(move || {
        let mut b2 = [0u8; 8];
        unsafe { kryos_tcp_recv_within(fdc, b2.as_mut_ptr() as i64, 8, 800) }
    });
    let mut peer = peer;
    std::thread::sleep(Duration::from_millis(100));
    peer.write_all(b"q").unwrap();
    let mine = unsafe { kryos_tcp_recv_within(fd, bp, 8, 800) };
    let theirs = h.join().unwrap();
    let mut rs = [mine, theirs];
    rs.sort();
    probe("two readers, one byte: one 1 and one -2", rs == [-2, 1], rs);
    drop(peer);
    let r = unsafe { kryos_tcp_recv_within(fd, bp, 8, 2000) };
    probe("recv after the peer closed: 0", r == 0, r);
    kryos_socket_close(fd);
    let r = unsafe { kryos_tcp_recv_within(fd, bp, 8, 10) };
    probe("recv on a closed handle: -1", r == -1, r);
}

#[test]
fn probe_steady() {
    let mut last = kryos_time_steady_millis();
    let mut ok = last >= 1_000_000_000;
    for _ in 0..10_000 {
        let t = kryos_time_steady_millis();
        ok &= t >= last;
        last = t;
    }
    probe("steady 10000 calls never go back", ok, last);
    let hs: Vec<_> = (0..8).map(|_| std::thread::spawn(|| kryos_time_steady_millis())).collect();
    let all: Vec<i64> = hs.into_iter().map(|h| h.join().unwrap()).collect();
    probe("steady from 8 threads all after start", all.iter().all(|t| *t >= 1_000_000_000), all);
}
