//! Finds Android TVs on the LAN for "Install the app on a TV over Wi-Fi", so nobody has to
//! read the TV's IP address off a settings screen. Runs on its own thread while the install
//! dialog is open and keeps a list the window shows as buttons:
//! - TCP port 5555 on every address of this computer's IPv4 subnets (/24 at most): a TV that
//!   answers there has network ADB on ("USB debugging" on most Android TV 9/10 and many boxes)
//!   and can be installed on right away;
//! - mDNS names: `_androidtvremote2._tcp` (Android TV Remote service, on almost every Android
//!   TV / Google TV), `_googlecast._tcp` (Chromecast built-in), `_adb-tls-connect._tcp`
//!   (Android 11+ Wireless debugging). These find the TV before debugging is turned on.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const ADB_PORT: u16 = 5555;
const SERVICES: [&str; 3] = ["_androidtvremote2._tcp.local.", "_googlecast._tcp.local.", "_adb-tls-connect._tcp.local."];
const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
/// Parallel connects of one sweep.
const WORKERS: usize = 64;
/// A new sweep this often while the dialog is open (debugging may have just been turned on).
const SWEEP_EVERY: Duration = Duration::from_secs(6);
/// Larger subnets (company / school networks) are scanned only around this computer.
const MAX_HOSTS: u32 = 255;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundTv {
    pub ip: Ipv4Addr,
    /// Friendly name from mDNS, when one was found.
    pub name: Option<String>,
    /// Port 5555 answered: installing works without anything more on the TV.
    pub adb: bool,
}

pub struct Finder {
    found: Arc<Mutex<BTreeMap<Ipv4Addr, FoundTv>>>,
    quit: Arc<AtomicBool>,
}

impl Finder {
    pub fn start() -> Self {
        let found = Arc::new(Mutex::new(BTreeMap::new()));
        let quit = Arc::new(AtomicBool::new(false));
        {
            let (found, quit) = (found.clone(), quit.clone());
            spawn("tv-finder-mdns", move || browse(&found, &quit));
        }
        {
            let (found, quit) = (found.clone(), quit.clone());
            spawn("tv-finder-adb", move || {
                while !quit.load(Ordering::Relaxed) {
                    let t0 = Instant::now();
                    sweep(&found, &quit);
                    while t0.elapsed() < SWEEP_EVERY && !quit.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            });
        }
        Self { found, quit }
    }

    /// TVs ready to install on first, then by name / address.
    pub fn tvs(&self) -> Vec<FoundTv> {
        let mut v: Vec<FoundTv> = self.found.lock().unwrap().values().cloned().collect();
        v.sort_by(|a, b| b.adb.cmp(&a.adb).then(a.name.is_none().cmp(&b.name.is_none())).then(a.ip.cmp(&b.ip)));
        v
    }
}

impl Drop for Finder {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(f) {
        log::warn!("{name}: {e}");
    }
}

fn browse(found: &Mutex<BTreeMap<Ipv4Addr, FoundTv>>, quit: &AtomicBool) {
    let mdns = match mdns_sd::ServiceDaemon::new() {
        Ok(m) => m,
        Err(e) => return log::warn!("TV finder mDNS: {e}"),
    };
    let receivers: Vec<_> = SERVICES.iter().filter_map(|s| mdns.browse(s).map_err(|e| log::warn!("mDNS browse {s}: {e}")).ok()).collect();
    while !quit.load(Ordering::Relaxed) {
        let mut idle = true;
        for rx in &receivers {
            while let Ok(event) = rx.try_recv() {
                idle = false;
                if let mdns_sd::ServiceEvent::ServiceResolved(info) = event {
                    let name = info.get_property_val_str("fn").map(str::to_string).filter(|s| !s.is_empty()).unwrap_or_else(|| instance_name(&info.fullname));
                    for ip in info.get_addresses_v4() {
                        let mut f = found.lock().unwrap();
                        let e = f.entry(ip).or_insert(FoundTv { ip, name: None, adb: false });
                        // The Cast friendly name ("Phòng 12") beats the remote service's model name.
                        if e.name.is_none() || info.fullname.contains("_googlecast.") {
                            e.name = Some(name.clone());
                        }
                    }
                }
            }
        }
        if idle {
            std::thread::sleep(Duration::from_millis(150));
        }
    }
    for s in SERVICES {
        let _ = mdns.stop_browse(s);
    }
    let _ = mdns.shutdown();
}

/// "BRAVIA 4K VH2._androidtvremote2._tcp.local." -> "BRAVIA 4K VH2"; Chromecast instance
/// names ("Google-TV-3f2a…") lose their hex id.
pub fn instance_name(fullname: &str) -> String {
    let instance = fullname.split("._").next().unwrap_or(fullname);
    match instance.rsplit_once('-') {
        Some((head, tail)) if tail.len() >= 16 && tail.bytes().all(|b| b.is_ascii_hexdigit()) => head.replace('-', " "),
        _ => instance.to_string(),
    }
}

/// One pass over port 5555 of every neighbour; marks or clears `adb`.
fn sweep(found: &Mutex<BTreeMap<Ipv4Addr, FoundTv>>, quit: &AtomicBool) {
    let targets: Vec<Ipv4Addr> = local_subnets().into_iter().flat_map(|(me, mask)| hosts(me, mask)).collect();
    if targets.is_empty() {
        return;
    }
    let next = Mutex::new(targets.iter());
    let open = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..WORKERS.min(targets.len()) {
            s.spawn(|| loop {
                if quit.load(Ordering::Relaxed) {
                    return;
                }
                let Some(&ip) = next.lock().unwrap().next() else { return };
                if TcpStream::connect_timeout(&SocketAddr::new(IpAddr::V4(ip), ADB_PORT), CONNECT_TIMEOUT).is_ok() {
                    open.lock().unwrap().push(ip);
                }
            });
        }
    });
    if quit.load(Ordering::Relaxed) {
        return;
    }
    let open = open.into_inner().unwrap();
    let mut f = found.lock().unwrap();
    for e in f.values_mut() {
        e.adb = open.contains(&e.ip);
    }
    for ip in open {
        f.entry(ip).or_insert(FoundTv { ip, name: None, adb: true });
    }
}

/// This computer's private IPv4 addresses with their netmasks (no loopback, link-local, VPN
/// point-to-point /32).
fn local_subnets() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let Ok(ifaces) = if_addrs::get_if_addrs() else { return Vec::new() };
    let mut out = Vec::new();
    for i in ifaces {
        if let if_addrs::IfAddr::V4(v4) = i.addr {
            if v4.ip.is_private() && !v4.ip.is_loopback() && u32::from(v4.netmask).count_zeros() >= 2 && !out.iter().any(|(ip, _)| *ip == v4.ip) {
                out.push((v4.ip, v4.netmask));
            }
        }
    }
    out
}

/// The other addresses of `me`'s subnet; at most the /24 around `me` on larger networks.
pub fn hosts(me: Ipv4Addr, mask: Ipv4Addr) -> Vec<Ipv4Addr> {
    let mut mask = u32::from(mask);
    if !mask > MAX_HOSTS {
        mask = 0xFFFF_FF00;
    }
    let me32 = u32::from(me);
    let net = me32 & mask;
    let broadcast = net | !mask;
    (net + 1..broadcast).filter(|&a| a != me32).map(Ipv4Addr::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subnet_hosts() {
        let h = hosts("192.168.1.20".parse().unwrap(), "255.255.255.0".parse().unwrap());
        assert_eq!(h.len(), 253);
        assert_eq!(h[0], Ipv4Addr::new(192, 168, 1, 1));
        assert_eq!(*h.last().unwrap(), Ipv4Addr::new(192, 168, 1, 254));
        assert!(!h.contains(&Ipv4Addr::new(192, 168, 1, 20)));
        // A /16 school network: only the /24 around this computer.
        let h = hosts("10.5.7.9".parse().unwrap(), "255.255.0.0".parse().unwrap());
        assert_eq!(h.len(), 253);
        assert_eq!(h[0], Ipv4Addr::new(10, 5, 7, 1));
        let h = hosts("172.16.0.5".parse().unwrap(), "255.255.255.248".parse().unwrap());
        assert_eq!(h, ["172.16.0.1", "172.16.0.2", "172.16.0.3", "172.16.0.4", "172.16.0.6"].map(|s| s.parse::<Ipv4Addr>().unwrap()));
    }

    #[test]
    fn names() {
        assert_eq!(instance_name("BRAVIA 4K VH2._androidtvremote2._tcp.local."), "BRAVIA 4K VH2");
        assert_eq!(instance_name("Google-TV-3f2a9c0d1e2b3a4c5d6e7f8091a2b3c4._googlecast._tcp.local."), "Google TV");
        assert_eq!(instance_name("Phong-12._googlecast._tcp.local."), "Phong-12");
    }
}
