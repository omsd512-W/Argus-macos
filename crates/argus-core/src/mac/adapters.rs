//! What the system calls its network adapters ("Wi-Fi", "Ethernet"), as
//! System Settings lists them; the interface list knows them as `en0` only.

use std::{
    collections::HashMap,
    ffi::{c_char, c_int, c_ulong},
    os::{fd::AsRawFd, unix::net::UnixDatagram},
    time::{Duration, Instant},
};

use super::{
    CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef, CFStringRef, CFTypeRef,
    IORegistryEntryGetParentEntry, IoObject, property_number, property_string, release,
    release_object, services, string, tunnels::Tunnels,
};

/// How often the names are asked for while an interface has none, so that one
/// the system never names is not asked about with every sample.
const RETRY: Duration = Duration::from_secs(30);

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCNetworkInterfaceCopyAll() -> CFArrayRef;
    fn SCNetworkInterfaceGetBSDName(interface: CFTypeRef) -> CFStringRef;
    fn SCNetworkInterfaceGetInterfaceType(interface: CFTypeRef) -> CFStringRef;
    fn SCNetworkInterfaceGetLocalizedDisplayName(interface: CFTypeRef) -> CFStringRef;
}

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

/// `SIOCGIFMEDIA`, which asks an interface about its link.
const GET_MEDIA: c_ulong = 0xC02C_6938;
/// Of `MediaRequest::status`: it can tell, and something is at the other end.
const MEDIA_VALID: c_int = 1;
const MEDIA_ACTIVE: c_int = 2;

/// `struct ifmediareq`.
#[repr(C, packed(4))]
struct MediaRequest {
    name: [c_char; 16],
    current: c_int,
    mask: c_int,
    status: c_int,
    active: c_int,
    count: c_int,
    list: *mut c_int,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Adapter {
    /// In the system's language.
    pub name: String,
    /// As `NicInfo::kind`.
    pub kind: &'static str,
}

/// The names by interface, read again when one appears that has none.
#[derive(Default)]
pub(super) struct Adapters {
    known: HashMap<String, Adapter>,
    read: Option<Instant>,
    tunnels: Tunnels,
    /// What interfaces are asked about their link through.
    socket: Option<UnixDatagram>,
}

impl Adapters {
    /// What `interface` is called and is; what nothing names goes by the
    /// interface.
    pub fn get(&mut self, interface: &str, now: Instant) -> Adapter {
        let tunnel = virtual_interface(interface);
        if !tunnel
            && !self.known.contains_key(interface)
            && self
                .read
                .is_none_or(|read| now.saturating_duration_since(read) >= RETRY)
        {
            self.known = read();
            self.read = Some(now);
        }
        if let Some(known) = self.known.get(interface) {
            return known.clone();
        }
        let name = tunnel.then(|| self.tunnels.name(interface, now)).flatten();
        Adapter {
            name: name.unwrap_or_else(|| interface.to_owned()),
            kind: if tunnel { "virtual" } else { "other" },
        }
    }

    /// Whether nothing is at the other end of `interface`. Not so for one
    /// that cannot tell, as a tunnel.
    pub fn unplugged(&mut self, interface: &str) -> bool {
        if self.socket.is_none() {
            self.socket = UnixDatagram::unbound().ok();
        }
        let status = self
            .socket
            .as_ref()
            .and_then(|socket| media_status(socket, interface))
            .unwrap_or(0);
        status & (MEDIA_VALID | MEDIA_ACTIVE) == MEDIA_VALID
    }
}

fn media_status(socket: &UnixDatagram, interface: &str) -> Option<c_int> {
    let mut request = MediaRequest {
        name: [0; 16],
        current: 0,
        mask: 0,
        status: 0,
        active: 0,
        count: 0,
        list: std::ptr::null_mut(),
    };
    // The last byte ends the name.
    if interface.len() >= request.name.len() {
        return None;
    }
    for (index, byte) in interface.bytes().enumerate() {
        request.name[index] = byte as c_char;
    }
    let done = unsafe { ioctl(socket.as_raw_fd(), GET_MEDIA, &raw mut request) } == 0;
    done.then_some(request.status)
}

/// How fast `interface` is, in bits a second. The interface list gives its
/// speed in 32 bits: a faster one is as fast as they can tell, and its driver
/// knows better.
pub(super) fn speed(interface: &str, listed: u32) -> u64 {
    if listed < u32::MAX {
        return u64::from(listed);
    }
    driver_speed(interface).unwrap_or(u64::from(listed))
}

fn driver_speed(interface: &str) -> Option<u64> {
    let mut speed = None;
    for entry in services("IONetworkInterface") {
        if speed.is_none() && property_string(entry, "BSD Name").as_deref() == Some(interface) {
            let mut driver: IoObject = 0;
            let plane = c"IOService".as_ptr();
            if unsafe { IORegistryEntryGetParentEntry(entry, plane, &mut driver) } == 0 {
                speed = property_number(driver, "IOLinkSpeed")
                    .and_then(|speed| u64::try_from(speed).ok())
                    .filter(|speed| *speed > 0);
                release_object(driver);
            }
        }
        release_object(entry);
    }
    speed
}

/// The interfaces the system makes for itself and for VPNs.
pub(super) fn virtual_interface(name: &str) -> bool {
    [
        "utun", "bridge", "gif", "stf", "awdl", "llw", "p2p", "ipsec", "ppp", "feth",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}

fn read() -> HashMap<String, Adapter> {
    let all = unsafe { SCNetworkInterfaceCopyAll() };
    if all.is_null() {
        return HashMap::new();
    }
    let adapters = (0..unsafe { CFArrayGetCount(all) })
        .filter_map(|index| {
            let interface = unsafe { CFArrayGetValueAtIndex(all, index) };
            // Owned by the list, released with it.
            let (bsd, kind, name) = unsafe {
                (
                    string(SCNetworkInterfaceGetBSDName(interface))?,
                    string(SCNetworkInterfaceGetInterfaceType(interface)),
                    string(SCNetworkInterfaceGetLocalizedDisplayName(interface)),
                )
            };
            let adapter = Adapter {
                name: name
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| bsd.clone()),
                kind: kind.as_deref().map_or("other", adapter_kind),
            };
            Some((bsd, adapter))
        })
        .collect();
    release(all);
    adapters
}

/// `kSCNetworkInterfaceType*`.
fn adapter_kind(kind: &str) -> &'static str {
    match kind {
        "Ethernet" => "ethernet",
        "IEEE80211" => "wifi",
        "Bond" | "Bridge" | "VLAN" | "IPSec" | "L2TP" | "PPP" | "6to4" => "virtual",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_systems_types_are_the_kinds_the_interface_names() {
        assert_eq!(adapter_kind("Ethernet"), "ethernet");
        assert_eq!(adapter_kind("IEEE80211"), "wifi");
        assert_eq!(adapter_kind("VLAN"), "virtual");
        assert_eq!(adapter_kind("Bluetooth"), "other");
    }

    #[test]
    fn what_the_system_does_not_name_goes_by_its_interface() {
        let mut adapters = Adapters::default();
        let now = Instant::now();
        assert_eq!(
            adapters.get("utun98765", now),
            Adapter {
                name: "utun98765".into(),
                kind: "virtual",
            }
        );
        // A tunnel is none of the system's adapters: they are not read for it.
        assert_eq!(adapters.read, None);
        assert_eq!(adapters.get("en987", now).name, "en987");
        assert_eq!(adapters.read, Some(now));
        adapters.get("en987", now + RETRY / 2);
        assert_eq!(adapters.read, Some(now));
        adapters.get("en987", now + RETRY);
        assert_eq!(adapters.read, Some(now + RETRY));
    }

    #[test]
    fn an_interface_tells_whether_it_is_plugged_in() {
        assert_eq!(std::mem::size_of::<MediaRequest>(), 44);
        let socket = UnixDatagram::unbound().unwrap();
        let mut adapters = Adapters::default();
        // The loopback has no link to ask about.
        for unknown in ["lo0", "en987", "a name longer than one can be"] {
            assert_eq!(media_status(&socket, unknown), None);
            assert!(!adapters.unplugged(unknown));
        }
        // An address the network gave is of something plugged in.
        for interface in super::super::interfaces().unwrap() {
            if interface.name.starts_with("en") && !interface.ipv4.is_empty() {
                assert!(!adapters.unplugged(&interface.name), "{}", interface.name);
            }
        }
    }

    #[test]
    fn a_speed_beyond_32_bits_is_the_drivers() {
        assert_eq!(speed("en987", 1_000_000_000), 1_000_000_000);
        assert_eq!(speed("en987", u32::MAX), u64::from(u32::MAX));
        for interface in super::super::interfaces().unwrap() {
            if interface.data.is_some_and(|data| data.baudrate == u32::MAX) {
                assert!(speed(&interface.name, u32::MAX) > u64::from(u32::MAX));
            }
        }
    }

    #[test]
    fn each_named_adapter_has_a_name_of_its_own() {
        for (interface, adapter) in read() {
            assert!(!interface.is_empty() && !adapter.name.is_empty());
        }
    }
}
