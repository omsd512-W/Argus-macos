//! What the system calls its network adapters ("Wi-Fi", "Ethernet"), as
//! System Settings lists them; the interface list knows them as `en0` only.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use super::{CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef, CFStringRef, CFTypeRef};
use super::{release, string};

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
}

impl Adapters {
    /// What `interface` is called and is; a tunnel and whatever else the
    /// system does not name go by the interface.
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
        self.known.get(interface).cloned().unwrap_or(Adapter {
            name: interface.to_owned(),
            kind: if tunnel { "virtual" } else { "other" },
        })
    }
}

/// The interfaces the system makes for itself and for VPNs.
fn virtual_interface(name: &str) -> bool {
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
            adapters.get("utun4", now),
            Adapter {
                name: "utun4".into(),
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
    fn each_named_adapter_has_a_name_of_its_own() {
        for (interface, adapter) in read() {
            assert!(!interface.is_empty() && !adapter.name.is_empty());
        }
    }
}
