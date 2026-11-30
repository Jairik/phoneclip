//! Interface discovery and selection of an address the phone can reach.

use std::ffi::CStr;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Iface {
    pub name: String,
    pub addr: IpAddr,
    pub up: bool,
    pub loopback: bool,
}

/// List interface addresses via getifaddrs(3).
pub fn interfaces() -> io::Result<Vec<Iface>> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs allocates a list we free below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut out = Vec::new();
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` is a valid node of the list returned above.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: ifa_addr is non-null; the family tells us the concrete type.
        let addr = unsafe {
            match i32::from((*ifa.ifa_addr).sa_family) {
                libc::AF_INET => {
                    let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))
                }
                libc::AF_INET6 => {
                    let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                    IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr))
                }
                _ => continue,
            }
        };
        // SAFETY: ifa_name is a NUL-terminated C string owned by the list.
        let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
            .to_string_lossy()
            .into_owned();
        let flags = ifa.ifa_flags as i32;
        out.push(Iface {
            name,
            addr,
            up: flags & libc::IFF_UP != 0 && flags & libc::IFF_RUNNING != 0,
            loopback: flags & libc::IFF_LOOPBACK != 0,
        });
    }
    // SAFETY: head came from getifaddrs.
    unsafe { libc::freeifaddrs(head) };
    Ok(out)
}

/// Name of the interface carrying the IPv4 default route, from /proc/net/route.
pub fn default_route_iface() -> Option<String> {
    let table = std::fs::read_to_string("/proc/net/route").ok()?;
    parse_default_route(&table)
}

pub fn parse_default_route(table: &str) -> Option<String> {
    table
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            // Iface Destination Gateway Flags RefCnt Use Metric Mask ...
            (f.len() > 7 && f[1] == "00000000" && f[7] == "00000000")
                .then(|| (f[6].parse::<u32>().unwrap_or(u32::MAX), f[0].to_string()))
        })
        .min()
        .map(|(_, name)| name)
}

pub fn is_tailscale(i: &Iface) -> bool {
    if i.name.starts_with("tailscale") {
        return true;
    }
    match i.addr {
        // 100.64.0.0/10 (CGNAT range used by Tailscale)
        IpAddr::V4(a) => a.octets()[0] == 100 && (a.octets()[1] & 0xC0) == 64,
        // fd7a:115c:a1e0::/48 (Tailscale ULA)
        IpAddr::V6(a) => a.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// Container/VM bridges and other interfaces a phone can't reach.
pub fn is_virtual(name: &str) -> bool {
    const PREFIXES: [&str; 12] = [
        "docker", "br-", "veth", "virbr", "vmnet", "vboxnet", "podman", "cni", "flannel", "lxc",
        "lxd", "incus",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

pub fn is_private_v4(a: Ipv4Addr) -> bool {
    a.is_private()
}

#[derive(Debug, Clone, Default)]
pub struct Request {
    /// Explicit bind address (wins over everything).
    pub bind: Option<IpAddr>,
    /// Explicit interface name.
    pub interface: Option<String>,
    pub tailscale_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub bind: IpAddr,
    pub iface: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SelectError {
    NoSuchInterface(String),
    InterfaceHasNoAddress(String),
    NoTailscale,
    NoneSuitable,
}

impl fmt::Display for SelectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SelectError::NoSuchInterface(n) => write!(f, "network interface {n:?} not found"),
            SelectError::InterfaceHasNoAddress(n) => {
                write!(f, "network interface {n:?} is down or has no IPv4 address")
            }
            SelectError::NoTailscale => f.write_str("no Tailscale interface is up"),
            SelectError::NoneSuitable => f.write_str(
                "no suitable network found (need a connected LAN or Tailscale interface; \
                 use --bind or --interface to choose one)",
            ),
        }
    }
}

/// Choose the address to listen on (and advertise in the QR code).
///
/// Auto mode never picks loopback, link-local, container bridges or public
/// addresses. Preference: private IPv4 on the default-route interface, any
/// other private IPv4, then Tailscale.
pub fn select(
    ifaces: &[Iface],
    default_iface: Option<&str>,
    req: &Request,
) -> Result<Selection, SelectError> {
    if let Some(bind) = req.bind {
        let iface = ifaces
            .iter()
            .find(|i| i.addr == bind)
            .map(|i| i.name.clone());
        return Ok(Selection { bind, iface });
    }

    let usable =
        |i: &&Iface| i.up && !i.loopback && matches!(i.addr, IpAddr::V4(a) if !a.is_link_local());

    if let Some(name) = req.interface.as_deref().filter(|n| *n != "auto") {
        if !ifaces.iter().any(|i| i.name == name) {
            return Err(SelectError::NoSuchInterface(name.into()));
        }
        return ifaces
            .iter()
            .filter(usable)
            .find(|i| i.name == name)
            .map(|i| Selection {
                bind: i.addr,
                iface: Some(i.name.clone()),
            })
            .ok_or_else(|| SelectError::InterfaceHasNoAddress(name.into()));
    }

    let candidates = ifaces
        .iter()
        .filter(usable)
        .filter(|i| !is_virtual(&i.name));

    if req.tailscale_only {
        return candidates
            .filter(|i| is_tailscale(i))
            .map(|i| Selection {
                bind: i.addr,
                iface: Some(i.name.clone()),
            })
            .next()
            .ok_or(SelectError::NoTailscale);
    }

    candidates
        .filter_map(|i| {
            let IpAddr::V4(a) = i.addr else { return None };
            let rank = if is_tailscale(i) {
                2
            } else if !is_private_v4(a) {
                return None;
            } else if Some(i.name.as_str()) == default_iface {
                0
            } else {
                1
            };
            Some((rank, i))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, i)| Selection {
            bind: i.addr,
            iface: Some(i.name.clone()),
        })
        .ok_or(SelectError::NoneSuitable)
}

/// Host part for a URL (`[v6]` bracketed).
pub fn url_host(addr: IpAddr) -> String {
    match addr {
        IpAddr::V4(a) => a.to_string(),
        IpAddr::V6(a) => format!("[{a}]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn i(name: &str, addr: &str) -> Iface {
        Iface {
            name: name.into(),
            addr: addr.parse().unwrap(),
            up: true,
            loopback: name == "lo",
        }
    }

    fn sample() -> Vec<Iface> {
        vec![
            i("lo", "127.0.0.1"),
            i("docker0", "172.17.0.1"),
            i("wlan0", "192.168.1.50"),
            i("enp3s0", "10.0.0.5"),
            i("tailscale0", "100.101.102.103"),
            i("wlan0", "fe80::1"),
        ]
    }

    #[test]
    fn prefers_default_route_interface() {
        let s = select(&sample(), Some("enp3s0"), &Request::default()).unwrap();
        assert_eq!(s.bind, "10.0.0.5".parse::<IpAddr>().unwrap());
        let s = select(&sample(), Some("wlan0"), &Request::default()).unwrap();
        assert_eq!(s.iface.as_deref(), Some("wlan0"));
    }

    #[test]
    fn falls_back_to_private_then_tailscale() {
        let s = select(&sample(), None, &Request::default()).unwrap();
        assert!(matches!(s.iface.as_deref(), Some("wlan0" | "enp3s0")));
        let only_ts = vec![i("lo", "127.0.0.1"), i("tailscale0", "100.64.0.9")];
        let s = select(&only_ts, None, &Request::default()).unwrap();
        assert_eq!(s.iface.as_deref(), Some("tailscale0"));
    }

    #[test]
    fn never_picks_loopback_docker_or_public() {
        let ifs = vec![
            i("lo", "127.0.0.1"),
            i("docker0", "172.17.0.1"),
            i("eth0", "8.8.8.8"),
        ];
        assert_eq!(
            select(&ifs, Some("eth0"), &Request::default()),
            Err(SelectError::NoneSuitable)
        );
    }

    #[test]
    fn skips_down_interfaces() {
        let mut ifs = sample();
        for x in ifs.iter_mut().filter(|x| x.name == "enp3s0") {
            x.up = false;
        }
        let s = select(&ifs, Some("enp3s0"), &Request::default()).unwrap();
        assert_eq!(s.iface.as_deref(), Some("wlan0"));
    }

    #[test]
    fn explicit_interface() {
        let req = Request {
            interface: Some("tailscale0".into()),
            ..Default::default()
        };
        assert_eq!(
            select(&sample(), Some("wlan0"), &req)
                .unwrap()
                .iface
                .as_deref(),
            Some("tailscale0")
        );
        let req = Request {
            interface: Some("nope0".into()),
            ..Default::default()
        };
        assert_eq!(
            select(&sample(), None, &req),
            Err(SelectError::NoSuchInterface("nope0".into()))
        );
    }

    #[test]
    fn explicit_bind_wins() {
        let req = Request {
            bind: Some("127.0.0.1".parse().unwrap()),
            interface: Some("wlan0".into()),
            tailscale_only: true,
        };
        assert_eq!(
            select(&sample(), None, &req).unwrap().bind,
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn tailscale_only() {
        let req = Request {
            tailscale_only: true,
            ..Default::default()
        };
        assert_eq!(
            select(&sample(), Some("wlan0"), &req)
                .unwrap()
                .iface
                .as_deref(),
            Some("tailscale0")
        );
        let ifs = vec![i("wlan0", "192.168.1.2")];
        assert_eq!(select(&ifs, None, &req), Err(SelectError::NoTailscale));
    }

    #[test]
    fn default_route_parsing() {
        let t = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
                 wlan0\t0001A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\n\
                 wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\n\
                 enp3s0\t00000000\t01000A0A\t0003\t0\t0\t100\t00000000\n";
        assert_eq!(parse_default_route(t).as_deref(), Some("enp3s0"));
        assert_eq!(parse_default_route("Iface\n"), None);
    }

    #[test]
    fn enumerates_real_interfaces() {
        let ifs = interfaces().unwrap();
        assert!(ifs.iter().any(|i| i.loopback));
    }

    #[test]
    fn url_hosts() {
        assert_eq!(url_host("10.0.0.1".parse().unwrap()), "10.0.0.1");
        assert_eq!(url_host("fd7a::1".parse().unwrap()), "[fd7a::1]");
    }
}
