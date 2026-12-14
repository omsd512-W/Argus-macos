//! What the tunnels of VPNs and proxies are called. The interface list knows
//! them as `utun4` only. A VPN set up with the system is one of its network
//! services, which has a name and says which interface it is connected
//! through; any other goes by the program that holds the tunnel open.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::{Duration, Instant},
};

use super::{
    CFArrayRef, CFDictionaryRef, CFTypeRef, adapters::virtual_interface, applications::bundle,
    c_array, dictionary, ioreport::Owned, processes::system_program, string, sysctl_bytes,
};
use crate::mac_proc::process_path;

/// How long what was read holds. The system gives an interface's number to
/// the next tunnel once its own is closed, and a VPN's service may tell its
/// interface only after that is up.
const REREAD: Duration = Duration::from_secs(5);

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCDynamicStoreCopyMultiple(
        store: CFTypeRef,
        keys: CFArrayRef,
        patterns: CFArrayRef,
    ) -> CFDictionaryRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDictionaryGetCount(dictionary: CFDictionaryRef) -> isize;
    fn CFDictionaryGetKeysAndValues(
        dictionary: CFDictionaryRef,
        keys: *mut CFTypeRef,
        values: *mut CFTypeRef,
    );
}

/// The names by interface.
#[derive(Default)]
pub(super) struct Tunnels {
    named: HashMap<String, String>,
    /// Those asked about since the names were read, named or not.
    asked: HashSet<String>,
    read: Option<Instant>,
}

impl Tunnels {
    /// What `interface` is called, with the interface itself: a program may
    /// have several. None where neither a service nor a program names it.
    pub fn name(&mut self, interface: &str, now: Instant) -> Option<String> {
        self.name_by(interface, now, names)
    }

    fn name_by(
        &mut self,
        interface: &str,
        now: Instant,
        names: impl FnOnce() -> HashMap<String, String>,
    ) -> Option<String> {
        let held = self
            .read
            .is_some_and(|read| now.saturating_duration_since(read) < REREAD);
        // Read once for all those asked about at the same moment.
        if self.read != Some(now) && !(held && self.asked.contains(interface)) {
            self.named = names();
            self.asked.clear();
            self.read = Some(now);
        }
        self.asked.insert(interface.to_owned());
        let name = self.named.get(interface)?;
        Some(format!("{name} ({interface})"))
    }
}

fn names() -> HashMap<String, String> {
    let mut names: HashMap<_, _> = holders()
        .into_iter()
        .filter_map(|(interface, pid)| Some((interface, program_name(&process_path(pid)?)?)))
        .collect();
    names.extend(service_names(&network_services()));
    names
}

/// What a program is called: the application it is in or the file itself.
/// None for the system's own, which hold its VPNs' tunnels and those of
/// iCloud: they do not tell one from another.
fn program_name(path: &str) -> Option<String> {
    if system_program(path) {
        return None;
    }
    let name = match bundle(path) {
        Some(application) => Path::new(application).file_stem(),
        None => Path::new(path).file_name(),
    };
    Some(name?.to_string_lossy().into_owned()).filter(|name| !name.is_empty())
}

// ---------------------------------------------------------------------------
// Network services

/// An entry of the system's network state.
struct Entry {
    key: String,
    /// The interface a connected service goes through.
    interface: Option<String>,
    /// What System Settings calls the service.
    name: Option<String>,
}

/// The services as they are set up and, while connected, their addresses.
fn network_services() -> Vec<Entry> {
    let read = || {
        let set_up = Owned::string("Setup:/Network/Service/[^/]+")?;
        let connected = Owned::string("State:/Network/Service/[^/]+/IPv[46]")?;
        let patterns = Owned::array(&[&set_up, &connected])?;
        // Without a store of its own the call opens one for the thread.
        let found = Owned::new(unsafe {
            SCDynamicStoreCopyMultiple(std::ptr::null(), std::ptr::null(), patterns.0)
        })?;
        let count = usize::try_from(unsafe { CFDictionaryGetCount(found.0) }).ok()?;
        let mut keys = vec![std::ptr::null(); count];
        let mut values = keys.clone();
        unsafe {
            CFDictionaryGetKeysAndValues(found.0, keys.as_mut_ptr(), values.as_mut_ptr());
        }
        // Owned by the dictionary, released with it.
        let text = |value, name| string(dictionary(value, name)?);
        let entries = keys.into_iter().zip(values).filter_map(|(key, value)| {
            Some(Entry {
                key: string(key)?,
                interface: text(value, "InterfaceName"),
                name: text(value, "UserDefinedName"),
            })
        });
        Some(entries.collect())
    };
    read().unwrap_or_default()
}

/// The services' names by the tunnel each is connected through.
fn service_names(entries: &[Entry]) -> HashMap<String, String> {
    let set_up: HashMap<_, _> = entries
        .iter()
        .filter_map(|entry| {
            let service = entry.key.strip_prefix("Setup:/Network/Service/")?;
            let name = entry.name.as_deref()?.trim();
            (!name.is_empty()).then_some((service, name))
        })
        .collect();
    entries
        .iter()
        .filter_map(|entry| {
            let (service, _) = entry
                .key
                .strip_prefix("State:/Network/Service/")?
                .split_once('/')?;
            let interface = entry.interface.as_ref()?;
            let name = set_up.get(service)?;
            virtual_interface(interface).then(|| (interface.clone(), (*name).to_owned()))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Who holds a tunnel

/// The process at the other end of each tunnel. It is a socket of the
/// kernel's, whose list, unlike that of the network's sockets, has those of
/// every account. Without a certificate the kernel gives a program its list
/// only if the system or a shell started it and its signature's identifier
/// has a dot: Argus has it, a test or a build that is no application an empty
/// one.
fn holders() -> Vec<(String, u32)> {
    sysctl_bytes("net.systm.kctl.pcblist").map_or_else(Vec::new, |list| tunnel_holders(&list))
}

/// Reads `struct xkctlpcb` and the `struct xsocket_n` that follows it, of
/// XNU's `kern_control_private.h` and `socketvar.h`, from a list of records
/// that each start with their length and kind.
fn tunnel_holders(list: &[u8]) -> Vec<(String, u32)> {
    const CONTROL: u32 = 0x80;
    const SOCKET: u32 = 0x1;
    const UNIT: usize = 16;
    const NAME: std::ops::Range<usize> = 32..128;
    const LAST_PID: usize = 68;

    let word = |record: &[u8], at: usize| {
        let bytes = record.get(at..at + 4)?;
        Some(u32::from_ne_bytes(bytes.try_into().ok()?))
    };
    let mut holders = Vec::new();
    let mut interface = None;
    let mut rest = list;
    while let (Some(length), Some(kind)) = (word(rest, 0), word(rest, 4)) {
        let length = length as usize;
        let Some(record) = rest.get(..length).filter(|_| length >= 8) else {
            break;
        };
        match kind {
            CONTROL => {
                let prefix = match record.get(NAME).and_then(c_array).as_deref() {
                    Some("com.apple.net.utun_control") => Some("utun"),
                    Some("com.apple.net.ipsec_control") => Some("ipsec"),
                    _ => None,
                };
                // The kernel counts them from one, the interfaces from zero.
                let number = word(record, UNIT).and_then(|unit| unit.checked_sub(1));
                interface = prefix
                    .zip(number)
                    .map(|(prefix, number)| format!("{prefix}{number}"));
            }
            SOCKET => {
                let pid = word(record, LAST_PID).filter(|pid| *pid > 0);
                holders.extend(interface.take().zip(pid));
            }
            _ => {}
        }
        rest = rest.get(length.next_multiple_of(8)..).unwrap_or_default();
    }
    holders
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(key: &str, interface: Option<&str>, name: Option<&str>) -> Entry {
        Entry {
            key: key.into(),
            interface: interface.map(str::to_owned),
            name: name.map(str::to_owned),
        }
    }

    #[test]
    fn a_vpns_service_names_the_tunnel_it_is_connected_through() {
        // As the system lists a VPN app's service next to the Wi-Fi's.
        let names = service_names(&[
            entry("Setup:/Network/Service/D62172FE", None, Some("Wi-Fi")),
            entry("State:/Network/Service/D62172FE/IPv4", Some("en1"), None),
            entry("Setup:/Network/Service/1C35F5E4", None, Some("Tailscale")),
            entry("State:/Network/Service/1C35F5E4/IPv4", Some("utun4"), None),
            entry("State:/Network/Service/1C35F5E4/IPv6", Some("utun4"), None),
            // Not connected, without a name, and not set up at all.
            entry("Setup:/Network/Service/7A01B2C3", None, Some("Office")),
            entry("Setup:/Network/Service/90DDE1F2", None, Some(" ")),
            entry("State:/Network/Service/90DDE1F2/IPv4", Some("utun5"), None),
            entry("State:/Network/Service/Example/IPv4", Some("utun6"), None),
        ]);
        assert_eq!(names, HashMap::from([("utun4".into(), "Tailscale".into())]));
    }

    #[test]
    fn a_program_goes_by_its_application_and_the_systems_by_none() {
        for (path, name) in [
            ("/usr/local/bin/tailscaled", Some("tailscaled")),
            (
                "/Library/Application Support/example/cores/example-core",
                Some("example-core"),
            ),
            (
                "/Applications/Example VPN.app/Contents/Resources/Tunnel.app/Contents/MacOS/t",
                Some("Example VPN"),
            ),
            ("/usr/libexec/nehelper", None),
            (
                "/System/Library/PrivateFrameworks/IDS.framework/identityservicesd.app/Contents/MacOS/identityservicesd",
                None,
            ),
        ] {
            assert_eq!(program_name(path).as_deref(), name, "{path}");
        }
    }

    /// A record as the kernel lists it: its length and kind, then `fields`.
    fn record(kind: u32, length: usize, fields: &[(usize, &[u8])]) -> Vec<u8> {
        let mut record = vec![0; length.next_multiple_of(8)];
        record[..4].copy_from_slice(&(length as u32).to_ne_bytes());
        record[4..8].copy_from_slice(&kind.to_ne_bytes());
        for (at, bytes) in fields {
            record[*at..at + bytes.len()].copy_from_slice(bytes);
        }
        record
    }

    #[test]
    fn a_tunnels_holder_is_read_from_the_kernels_sockets() {
        let control = |name: &str, unit: u32| {
            record(
                0x80,
                128,
                &[(16, &unit.to_ne_bytes()), (32, name.as_bytes())],
            )
        };
        let socket = |pid: u32| record(0x1, 104, &[(68, &pid.to_ne_bytes())]);
        let list = [
            record(0, 24, &[]),
            control("com.apple.flow-divert", 1),
            socket(200),
            control("com.apple.net.utun_control", 1025),
            socket(1043),
            record(0x2, 36, &[]),
            control("com.apple.net.ipsec_control", 1),
            socket(300),
            // Not connected yet, and one nobody has used.
            control("com.apple.net.utun_control", 0),
            socket(400),
            control("com.apple.net.utun_control", 8),
            socket(0),
            record(0, 24, &[]),
        ]
        .concat();
        let holders = [("utun1024".to_owned(), 1043), ("ipsec0".to_owned(), 300)];
        assert_eq!(tunnel_holders(&list), holders);

        // What the list ends in the middle of, or makes no sense, ends it.
        assert_eq!(tunnel_holders(&list[..list.len() - 7]).len(), 2);
        assert_eq!(tunnel_holders(&[]), []);
        assert_eq!(tunnel_holders(&[0; 64]), []);
    }

    #[test]
    fn the_names_are_read_again_for_a_new_tunnel_and_in_time() {
        let mut tunnels = Tunnels::default();
        let start = Instant::now();
        let first = || HashMap::from([("utun4".to_owned(), "Tailscale".to_owned())]);
        let second = || HashMap::from([("utun4".to_owned(), "Example".to_owned())]);
        let none = || -> HashMap<String, String> { panic!("nothing to read for") };
        let named = |name: &str| Some(format!("{name} (utun4)"));

        assert_eq!(tunnels.name_by("utun4", start, first), named("Tailscale"));
        // Another one at the same moment, named or not, is in what was read.
        assert_eq!(tunnels.name_by("utun5", start, none), None);
        let soon = start + REREAD / 2;
        assert_eq!(tunnels.name_by("utun4", soon, none), named("Tailscale"));
        assert_eq!(tunnels.name_by("utun5", soon, none), None);

        assert_eq!(tunnels.name_by("utun6", soon, second), None);
        assert_eq!(tunnels.name_by("utun4", soon, none), named("Example"));
        let later = soon + REREAD;
        assert_eq!(tunnels.name_by("utun4", later, first), named("Tailscale"));
    }
}
