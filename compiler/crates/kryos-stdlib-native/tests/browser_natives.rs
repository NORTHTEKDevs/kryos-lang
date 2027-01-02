// The natives kryos-browser declares itself (1.5.1): ffi_calln, mem_copy,
// net_resolve, tcp_connect_addr, tcp_recv_within, time_steady_millis.
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener};
use std::time::{Duration, Instant};

use kryos_stdlib_native::datetime::kryos_time_steady_millis;
use kryos_stdlib_native::ffi::kryos_ffi_calln;
use kryos_stdlib_native::mem::kryos_mem_copy;
use kryos_stdlib_native::net::{
    kryos_net_resolve, kryos_socket_close, kryos_tcp_connect_addr, kryos_tcp_recv_within,
};

extern "C" fn zero() -> i64 {
    42
}
extern "C" fn one(a: i64) -> i64 {
    a * 10
}
extern "C" fn nine(a: i64, b: i64, c: i64, d: i64, e: i64, f: i64, g: i64, h: i64, i: i64) -> i64 {
    [a, b, c, d, e, f, g, h, i].iter().fold(0, |s, x| s * 3 + x)
}
#[allow(clippy::too_many_arguments)]
extern "C" fn sixteen(
    a: i64, b: i64, c: i64, d: i64, e: i64, f: i64, g: i64, h: i64,
    i: i64, j: i64, k: i64, l: i64, m: i64, n: i64, o: i64, p: i64,
) -> i64 {
    [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p].iter().fold(0, |s, x| s * 3 + x)
}

fn want(n: i64) -> i64 {
    (1..=n).fold(0, |s, x| s * 3 + x)
}

#[test]
fn calln_passes_every_argument_in_order() {
    let args: Vec<i64> = (1..=17).collect();
    let argv = args.as_ptr() as i64;
    unsafe {
        assert_eq!(kryos_ffi_calln(zero as *const () as i64, 0, 0), 42);
        assert_eq!(kryos_ffi_calln(one as *const () as i64, argv, 1), 10);
        assert_eq!(kryos_ffi_calln(nine as *const () as i64, argv, 9), want(9));
        assert_eq!(kryos_ffi_calln(sixteen as *const () as i64, argv, 16), want(16));
    }
}

#[test]
fn calln_refuses_without_calling() {
    let args: Vec<i64> = (1..=17).collect();
    let argv = args.as_ptr() as i64;
    unsafe {
        assert_eq!(kryos_ffi_calln(nine as *const () as i64, argv, 17), 0);
        assert_eq!(kryos_ffi_calln(nine as *const () as i64, argv, -1), 0);
        assert_eq!(kryos_ffi_calln(0, argv, 1), 0);
        assert_eq!(kryos_ffi_calln(one as *const () as i64, 0, 1), 0);
    }
}

#[test]
fn mem_copy_handles_overlap_and_refuses_nothing_to_do() {
    let mut b = *b"abcdefgh";
    let p = b.as_mut_ptr() as i64;
    unsafe {
        assert_eq!(kryos_mem_copy(p + 2, p, 4), 4);
        assert_eq!(&b, b"ababcdgh");
        assert_eq!(kryos_mem_copy(p, p + 2, 4), 4);
        assert_eq!(&b, b"abcdcdgh");
        assert_eq!(kryos_mem_copy(p, p, -5), 0);
        assert_eq!(kryos_mem_copy(0, p, 3), 0);
        assert_eq!(kryos_mem_copy(p, 0, 3), 0);
    }
    assert_eq!(&b, b"abcdcdgh");
}

fn from16(b: &[u8]) -> IpAddr {
    let v6 = Ipv6Addr::from(<[u8; 16]>::try_from(b).unwrap());
    v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4)
}

fn resolve(host: &str, out: &mut [u8], max: i64) -> i64 {
    unsafe { kryos_net_resolve(host.as_ptr() as i64, host.len() as i64, out.as_mut_ptr() as i64, max) }
}

#[test]
fn resolve_localhost_writes_distinct_loopback_addresses() {
    let mut out = [0xaau8; 16 * 9];
    let n = resolve("localhost", &mut out, 8);
    assert!((1..=8).contains(&n), "{n}");
    let found: Vec<IpAddr> = (0..n as usize).map(|i| from16(&out[i * 16..i * 16 + 16])).collect();
    assert!(found.iter().all(|a| a.is_loopback()), "{found:?}");
    assert!(found.windows(2).all(|w| w[0] != w[1]), "{found:?}");
    assert_eq!(out[n as usize * 16], 0xaa, "wrote past the addresses");
    assert_eq!(resolve("localhost", &mut out, 1), 1);
}

#[test]
fn resolve_literals_and_refusals() {
    let mut out = [0u8; 16 * 8];
    assert_eq!(resolve("127.0.0.1", &mut out, 8), 1);
    assert_eq!(from16(&out[..16]), IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(resolve("[::1]", &mut out, 8), 1);
    assert_eq!(from16(&out[..16]), IpAddr::V6(Ipv6Addr::LOCALHOST));
    assert_eq!(resolve("no-such-host.invalid", &mut out, 8), -1);
    assert_eq!(resolve("", &mut out, 8), -1);
    assert_eq!(resolve("a\0b", &mut out, 8), -1);
    assert_eq!(resolve("localhost", &mut out, 0), -1);
    assert_eq!(unsafe { kryos_net_resolve(0, 9, out.as_mut_ptr() as i64, 8) }, -1);
    assert_eq!(unsafe { kryos_net_resolve(b"localhost".as_ptr() as i64, 9, 0, 8) }, -1);
    let long = "a".repeat(254);
    assert_eq!(resolve(&long, &mut out, 8), -1);
}

fn addr16(ip: IpAddr) -> [u8; 16] {
    match ip {
        IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
        IpAddr::V6(v6) => v6.octets(),
    }
}

fn connect(addr: &[u8; 16], port: u16, limit_ms: i64) -> i64 {
    unsafe { kryos_tcp_connect_addr(addr.as_ptr() as i64, i64::from(port), 0, limit_ms) }
}

#[test]
fn connect_and_recv_within_data_deadline_and_end() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let lo = addr16(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let fd = connect(&lo, port, 2000);
    assert!(fd > 0, "connect: {fd}");
    let (mut peer, _) = listener.accept().unwrap();
    let mut buf = [0u8; 64];
    let bp = buf.as_mut_ptr() as i64;

    // Nothing sent yet: the deadline passes.
    let t = Instant::now();
    assert_eq!(unsafe { kryos_tcp_recv_within(fd, bp, 64, 150) }, -2);
    let waited = t.elapsed();
    assert!(waited >= Duration::from_millis(120) && waited < Duration::from_secs(3), "{waited:?}");

    // The socket still works after a timeout.
    peer.write_all(b"hello").unwrap();
    assert_eq!(unsafe { kryos_tcp_recv_within(fd, bp, 64, 2000) }, 5);
    assert_eq!(&buf[..5], b"hello");

    // The other side ended: 0.
    drop(peer);
    assert_eq!(unsafe { kryos_tcp_recv_within(fd, bp, 64, 2000) }, 0);
    assert_eq!(kryos_socket_close(fd), 0);

    // Closed here: -1.
    assert_eq!(unsafe { kryos_tcp_recv_within(fd, bp, 64, 100) }, -1);
}

// A deadline too far away for the clock is no deadline, not a panic across the C ABI.
#[test]
fn recv_within_huge_deadline_waits_for_data() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let lo = addr16(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let fd = connect(&lo, port, 2000);
    assert!(fd > 0, "connect: {fd}");
    let (mut peer, _) = listener.accept().unwrap();
    peer.write_all(b"hi").unwrap();
    let mut buf = [0u8; 8];
    let bp = buf.as_mut_ptr() as i64;
    assert_eq!(unsafe { kryos_tcp_recv_within(fd, bp, 8, i64::MAX) }, 2);
    assert_eq!(kryos_socket_close(fd), 0);
}

#[test]
fn recv_within_refuses_bad_arguments() {
    let mut buf = [0u8; 8];
    let bp = buf.as_mut_ptr() as i64;
    unsafe {
        assert_eq!(kryos_tcp_recv_within(999_999, bp, 8, 10), -1);
        assert_eq!(kryos_tcp_recv_within(1000, 0, 8, 10), -1);
        assert_eq!(kryos_tcp_recv_within(1000, bp, 0, 10), -1);
    }
}

#[test]
fn connect_refusals() {
    // A port nothing listens on: bind then drop to find one.
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let lo = addr16(IpAddr::V4(Ipv4Addr::LOCALHOST));
    // Windows retries a refused loopback connect for about 2 s before it reports it.
    assert_eq!(connect(&lo, port, 8000), -1);
    assert_eq!(connect(&lo, 0, 2000), -1);
    assert_eq!(unsafe { kryos_tcp_connect_addr(lo.as_ptr() as i64, 70000, 0, 2000) }, -1);
    assert_eq!(unsafe { kryos_tcp_connect_addr(0, i64::from(port), 0, 2000) }, -1);
    // A source address is not supported (needs a bind before connect): -3.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let p2 = l.local_addr().unwrap().port();
    let src = lo;
    assert_eq!(
        unsafe { kryos_tcp_connect_addr(lo.as_ptr() as i64, i64::from(p2), src.as_ptr() as i64, 2000) },
        -3
    );
}

#[test]
fn steady_millis_starts_high_and_never_goes_back() {
    let a = kryos_time_steady_millis();
    assert!(a >= 1_000_000_000, "{a}");
    std::thread::sleep(Duration::from_millis(30));
    let b = kryos_time_steady_millis();
    assert!(b >= a + 20, "{a} {b}");
}
