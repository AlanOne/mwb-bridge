//! Picking a wired path to Windows over Wi-Fi.
//!
//! `windows-pc.local` resolves over mDNS to one IPv6 link-local address per
//! interface that can see Windows (plus routed IPv4/IPv6 ones), and a TCP
//! connection stays on whichever interface it started on. Live-found
//! 2026-11-09: with an ethernet cable plugged in, the bridge sat on Wi-Fi
//! (`fe80::…%en0`, 50 ms average / 135 ms worst round trip, input arriving
//! in bursts) while the same Windows box answered over the cable in under
//! 1 ms. So addresses are tried wired-first, and a connection that ended up
//! on Wi-Fi moves over once a wired path appears.

use std::ffi::CStr;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

/// How long one candidate address gets to answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// How long the next address waits for the one started before it, which
/// goes on trying: a stale address holds the others up no longer than this. A
/// PC that's there answers well within it, even over Wi-Fi, so it rarely
/// sees more than one connection.
const HEAD_START: Duration = Duration::from_millis(300);

/// How long Wi-Fi waits for a wired address that hasn't failed yet: long
/// enough for a second try at reaching it (TCP repeats a lost first packet
/// after a second), since the connection then stays where it is.
const WIRED_HEAD_START: Duration = Duration::from_millis(1500);

/// `_IOWR('i', 173, struct ifreq)` on macOS; not exported by libc. The same
/// query `ifconfig -v` prints as "type: Wi-Fi". (The media type is no use
/// here: Apple's Wi-Fi reports itself as Ethernet media.)
const SIOCGIFFUNCTIONALTYPE: libc::c_ulong = 0xc020_69ad;
const IFRTYPE_FUNCTIONAL_WIFI_INFRA: u32 = 3;
const IFRTYPE_FUNCTIONAL_WIFI_AWDL: u32 = 4;

#[repr(C)]
struct IfReqFunctionalType {
    ifr_name: [libc::c_char; libc::IFNAMSIZ],
    ifr_functional_type: u32,
    _pad: [u8; 12],
}

/// Whether `ifname` is a Wi-Fi interface, whatever enN number it has.
pub fn is_wifi(ifname: &str) -> bool {
    let mut req: IfReqFunctionalType = unsafe { std::mem::zeroed() };
    for (dst, src) in req.ifr_name.iter_mut().zip(ifname.bytes().take(libc::IFNAMSIZ - 1)) {
        *dst = src as libc::c_char;
    }
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return false;
        }
        let ok = libc::ioctl(fd, SIOCGIFFUNCTIONALTYPE, &mut req) == 0;
        libc::close(fd);
        ok && matches!(req.ifr_functional_type, IFRTYPE_FUNCTIONAL_WIFI_INFRA | IFRTYPE_FUNCTIONAL_WIFI_AWDL)
    }
}

fn index_to_name(index: u32) -> Option<String> {
    let mut buf = [0 as libc::c_char; libc::IFNAMSIZ];
    let p = unsafe { libc::if_indextoname(index, buf.as_mut_ptr()) };
    (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
}

/// The interface that owns local address `ip`.
fn owner_of(ip: IpAddr) -> Option<String> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return None;
    }
    let mut found = None;
    let mut cur = head;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_addr.is_null() {
            continue;
        }
        let addr = unsafe {
            match (*ifa.ifa_addr).sa_family as libc::c_int {
                libc::AF_INET => {
                    let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    IpAddr::from(u32::from_be(sin.sin_addr.s_addr).to_be_bytes())
                }
                libc::AF_INET6 => {
                    let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                    IpAddr::from(sin6.sin6_addr.s6_addr)
                }
                _ => continue,
            }
        };
        if addr == ip {
            found = Some(unsafe { CStr::from_ptr(ifa.ifa_name) }.to_string_lossy().into_owned());
            break;
        }
    }
    unsafe { libc::freeifaddrs(head) };
    found
}

/// The interface a socket bound to local address `local` goes out on.
pub fn interface_of_local(local: SocketAddr) -> Option<String> {
    match local {
        SocketAddr::V6(v6) if v6.scope_id() != 0 => index_to_name(v6.scope_id()),
        _ => owner_of(local.ip()),
    }
}

/// The interface traffic to `peer` would leave on. A link-local address
/// names it in its scope; anything else is asked of the routing table with
/// an unsent UDP "connect".
pub fn interface_to(peer: SocketAddr) -> Option<String> {
    if let SocketAddr::V6(v6) = peer
        && v6.scope_id() != 0
    {
        return index_to_name(v6.scope_id());
    }
    let bind: SocketAddr = if peer.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }.parse().unwrap();
    let probe = UdpSocket::bind(bind).ok()?;
    probe.connect(peer).ok()?;
    interface_of_local(probe.local_addr().ok()?)
}

/// `host:port` resolved and ordered wired-first (resolver order otherwise
/// kept), each with the interface it would use.
pub fn ranked_candidates(target: &str) -> io::Result<Vec<(SocketAddr, Option<String>)>> {
    let mut seen = Vec::new();
    for addr in target.to_socket_addrs()? {
        if !seen.iter().any(|(a, _)| *a == addr) {
            seen.push((addr, interface_to(addr)));
        }
    }
    seen.sort_by_key(|(_, iface)| iface.as_deref().is_none_or(is_wifi));
    Ok(seen)
}

/// The addresses that worked last, by target and whether over Wi-Fi: tried
/// first next time.
static WORKED: Mutex<Vec<(String, bool, SocketAddr)>> = Mutex::new(Vec::new());

/// What was logged about the last attempt on each target that failed, so a
/// PC that's off doesn't fill the log with the same lines every few seconds.
static LAST_FAILURES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn log_failure(target: &str, why: &str) {
    let failure = (target.to_string(), why.to_string());
    let mut last = LAST_FAILURES.lock().unwrap();
    if !last.contains(&failure) {
        println!("{} Couldn't connect to {target}: {why}. (Not logged again until this changes.)", crate::timestamp());
        last.retain(|(t, _)| t != target);
        last.push(failure);
    }
}

/// Connects to `target`, trying wired paths before Wi-Fi.
pub fn connect_preferring_wired(target: &str) -> io::Result<TcpStream> {
    let mut candidates = ranked_candidates(target).inspect_err(|e| log_failure(target, &e.to_string()))?;
    let over_wifi = |iface: &Option<String>| iface.as_deref().is_none_or(is_wifi);
    candidates.sort_by_cached_key(|(addr, iface)| {
        let wifi = over_wifi(iface);
        (wifi, !WORKED.lock().unwrap().contains(&(target.to_string(), wifi, *addr)))
    });
    let addrs = candidates.iter().map(|(addr, iface)| (*addr, over_wifi(iface))).collect();
    match first_to_connect(addrs, HEAD_START, WIRED_HEAD_START, |addr| TcpStream::connect_timeout(addr, CONNECT_TIMEOUT)) {
        Ok((addr, stream, failed)) => {
            let iface = candidates.into_iter().find(|(a, _)| *a == addr).and_then(|(_, i)| i);
            let wifi = over_wifi(&iface);
            {
                let mut worked = WORKED.lock().unwrap();
                worked.retain(|(t, w, _)| t != target || *w != wifi);
                worked.push((target.to_string(), wifi, addr));
            }
            LAST_FAILURES.lock().unwrap().retain(|(t, _)| t != target);
            let via = stream.local_addr().ok().and_then(interface_of_local).or(iface);
            let via = via.map(|i| format!("{i}{}", if is_wifi(&i) { " (Wi-Fi)" } else { "" }));
            let first = if failed.is_empty() { String::new() } else { format!(" First tried {}.", describe(failed)) };
            println!("{} Connected to {addr} via {}.{first}", crate::timestamp(), via.as_deref().unwrap_or("unknown interface"));
            Ok(stream)
        }
        Err(mut failed) => {
            let last = failed.pop();
            let error = last.as_ref().map_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no addresses"), |(_, e)| io::Error::new(e.kind(), e.to_string()));
            failed.extend(last);
            log_failure(target, &if failed.is_empty() { "it has no addresses".to_string() } else { describe(failed) });
            Err(error)
        }
    }
}

type Failed = Vec<(SocketAddr, io::Error)>;

/// Sorted, so the same failures read the same whatever order they came in.
fn describe(mut failed: Failed) -> String {
    failed.sort_by_key(|(addr, _)| *addr);
    failed.iter().map(|(addr, e)| format!("{addr}: {e}")).collect::<Vec<_>>().join(", ")
}

/// Runs `connect` on each address (with whether it's over Wi-Fi, those
/// last) and gives the first that connects, with how others failed before
/// it; or, if none does, how each of them failed. The next one starts once
/// the one started last has failed or had its `head_start`, except that the
/// first over Wi-Fi waits until every wired one has failed or for
/// `wired_head_start`.
fn first_to_connect<T: Send + 'static>(
    addrs: Vec<(SocketAddr, bool)>,
    head_start: Duration,
    wired_head_start: Duration,
    connect: impl Fn(&SocketAddr) -> io::Result<T> + Send + Clone + 'static,
) -> Result<(SocketAddr, T, Failed), Failed> {
    let (tx, rx) = mpsc::channel();
    let mut waiting = addrs.into_iter().peekable();
    let mut trying: Vec<SocketAddr> = Vec::new();
    let mut failed = Failed::new();
    // The one started last, when, and whether over Wi-Fi.
    let mut last: Option<(SocketAddr, Instant, bool)> = None;
    loop {
        // How long until the next one's turn; none once all have started.
        let wait = waiting.peek().map(|(_, wifi)| match last {
            _ if trying.is_empty() => Duration::ZERO,
            Some((_, at, false)) if *wifi => wired_head_start.saturating_sub(at.elapsed()),
            Some((addr, at, _)) if trying.contains(&addr) => head_start.saturating_sub(at.elapsed()),
            _ => Duration::ZERO,
        });
        if wait == Some(Duration::ZERO)
            && let Some((addr, wifi)) = waiting.next()
        {
            let (tx, connect) = (tx.clone(), connect.clone());
            // One that connects too late finds nobody listening, and is
            // closed.
            std::thread::spawn(move || {
                let _ = tx.send((addr, connect(&addr)));
            });
            trying.push(addr);
            last = Some((addr, Instant::now(), wifi));
            continue;
        }
        if trying.is_empty() {
            return Err(failed);
        }
        // `tx` is alive, so without an answer this only times out.
        let answer = match wait {
            Some(wait) => rx.recv_timeout(wait).ok(),
            None => rx.recv().ok(),
        };
        match answer {
            Some((addr, Ok(connected))) => return Ok((addr, connected, failed)),
            Some((addr, Err(e))) => {
                trying.retain(|a| *a != addr);
                failed.push((addr, e));
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_is_not_wifi() {
        assert!(!is_wifi("lo0"));
    }

    fn addr(n: u8) -> SocketAddr {
        SocketAddr::from(([10, 0, 0, n], 1))
    }

    /// 1 answers at once, 2 refuses at once, 4 answers after 150 ms, 3
    /// fails after 600.
    fn fake(addr: &SocketAddr) -> io::Result<u8> {
        match addr.ip().to_string().as_str() {
            "10.0.0.1" => Ok(1),
            "10.0.0.2" => Err(io::ErrorKind::ConnectionRefused.into()),
            "10.0.0.4" => {
                std::thread::sleep(Duration::from_millis(150));
                Ok(4)
            }
            _ => {
                std::thread::sleep(Duration::from_millis(600));
                Err(io::ErrorKind::TimedOut.into())
            }
        }
    }

    /// With head starts of 50 and 300 ms: the winner, or how they failed.
    fn race(addrs: &[(u8, bool)]) -> Result<SocketAddr, Vec<(SocketAddr, io::ErrorKind)>> {
        let addrs = addrs.iter().map(|(n, wifi)| (addr(*n), *wifi)).collect();
        first_to_connect(addrs, Duration::from_millis(50), Duration::from_millis(300), fake)
            .map(|(addr, ..)| addr)
            .map_err(|failed| failed.iter().map(|(a, e)| (*a, e.kind())).collect())
    }

    #[test]
    fn a_dead_address_only_costs_its_head_start() {
        let started = Instant::now();
        assert_eq!(race(&[(3, false), (2, false), (1, false)]), Ok(addr(1)));
        assert!(started.elapsed() >= Duration::from_millis(50) && started.elapsed() < Duration::from_millis(500));
        // Nor does it hold up Wi-Fi for longer than a wired one may take.
        assert_eq!(race(&[(3, false), (1, true)]), Ok(addr(1)));
    }

    #[test]
    fn a_wired_address_that_is_slow_beats_wifi() {
        assert_eq!(race(&[(4, false), (1, true)]), Ok(addr(4)));
        // Another wired one failing meanwhile doesn't let Wi-Fi in early.
        assert_eq!(race(&[(2, false), (4, false), (1, true)]), Ok(addr(4)));
    }

    #[test]
    fn wifi_starts_at_once_when_every_wired_address_failed() {
        let started = Instant::now();
        assert_eq!(race(&[(2, false), (1, true)]), Ok(addr(1)));
        assert!(started.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn every_address_failing_says_how_each_did() {
        assert_eq!(race(&[(3, false), (2, false)]), Err(vec![(addr(2), io::ErrorKind::ConnectionRefused), (addr(3), io::ErrorKind::TimedOut)]));
        assert_eq!(race(&[]), Err(Vec::new()));
    }
}
