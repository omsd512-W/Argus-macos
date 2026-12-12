//! The volumes on each drive.
//!
//! A volume is mounted from a device (`disk3s1s1`) that the registry lists
//! somewhere below the drive it is on, for APFS inside a container that has a
//! disk number of its own. The volumes macOS keeps for itself (`Preboot`,
//! `VM`, the writable half of the startup disk) are mounted as not to be
//! browsed; neither the Finder nor this list shows them.

use std::{
    collections::HashSet,
    ffi::{CStr, c_char, c_int, c_void},
};

use super::{IoObject, c_array, c_string, iterate, property_string, release_object};

/// `struct statfs` of `sys/mount.h`.
#[repr(C)]
struct FileSystem {
    block_size: u32,
    io_size: i32,
    counts: [u64; 5],
    id: [i32; 2],
    owner: u32,
    kind: u32,
    flags: u32,
    subkind: u32,
    kind_name: [u8; 16],
    mounted_on: [u8; 1024],
    mounted_from: [u8; 1024],
    more_flags: u32,
    reserved: [u32; 7],
}

/// `struct attrlist` of `sys/attr.h`.
#[repr(C)]
struct Attributes {
    count: u16,
    reserved: u16,
    common: u32,
    volume: u32,
    directory: u32,
    file: u32,
    fork: u32,
}

/// What `getattrlist` answers with when asked for a name alone.
#[repr(C, align(4))]
struct Name {
    length: u32,
    /// From this field on.
    offset: i32,
    bytes: u32,
    text: [u8; 1024],
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IORegistryEntryCreateIterator(
        entry: IoObject,
        plane: *const c_char,
        options: u32,
        iterator: *mut IoObject,
    ) -> c_int;
}

unsafe extern "C" {
    fn getfsstat(buffer: *mut FileSystem, size: c_int, flags: c_int) -> c_int;
    fn getattrlist(
        path: *const c_char,
        attributes: *const Attributes,
        buffer: *mut c_void,
        size: usize,
        options: u32,
    ) -> c_int;
}

/// A volume the Finder shows.
pub(super) struct Volume {
    /// `disk3s1s1`.
    device: String,
    name: String,
}

/// The volumes now mounted from a device, the startup disk first.
pub(super) fn mounted() -> Vec<Volume> {
    /// `MNT_NOWAIT`: what is known already, asking no file system.
    const KNOWN: c_int = 2;
    /// `MNT_DONTBROWSE`.
    const NOT_BROWSED: u32 = 0x0010_0000;
    let count = unsafe { getfsstat(std::ptr::null_mut(), 0, KNOWN) };
    // One may be mounted in between.
    let room = usize::try_from(count).unwrap_or(0) + 4;
    let mut systems: Vec<FileSystem> = Vec::with_capacity(room);
    let size = room * size_of::<FileSystem>();
    // SAFETY: the kernel fills as many whole entries as fit, and says how many.
    unsafe {
        let filled = getfsstat(systems.as_mut_ptr(), size as c_int, KNOWN);
        systems.set_len(usize::try_from(filled).unwrap_or(0).min(room));
    }
    systems
        .iter()
        .filter(|system| system.flags & NOT_BROWSED == 0)
        .filter_map(|system| {
            let device = c_array(&system.mounted_from)?;
            Some(Volume {
                device: device.strip_prefix("/dev/")?.to_owned(),
                name: name(&system.mounted_on)?,
            })
        })
        .collect()
}

/// The names of those of `volumes` on the drive a block storage driver serves.
pub(super) fn names(driver: IoObject, volumes: &[Volume]) -> Vec<String> {
    if volumes.is_empty() {
        return Vec::new();
    }
    let devices = devices(driver);
    volumes
        .iter()
        .filter(|volume| devices.contains(&volume.device))
        .map(|volume| volume.name.clone())
        .collect()
}

/// Every disk, partition and volume below `driver`, by its device's name.
fn devices(driver: IoObject) -> HashSet<String> {
    const RECURSIVELY: u32 = 1;
    let plane = c_string("IOService");
    let mut iterator: IoObject = 0;
    let status = unsafe {
        IORegistryEntryCreateIterator(driver, plane.as_ptr(), RECURSIVELY, &mut iterator)
    };
    if status != 0 {
        return HashSet::new();
    }
    iterate(iterator)
        .into_iter()
        .filter_map(|entry| {
            let device = property_string(entry, "BSD Name");
            release_object(entry);
            device
        })
        .collect()
}

/// The name of the volume mounted at `path`, as its file system has it: the
/// folder's is another where two volumes share a name.
fn name(path: &[u8]) -> Option<String> {
    let path = CStr::from_bytes_until_nul(path).ok()?;
    let wanted = Attributes {
        count: 5,
        reserved: 0,
        common: 0,
        // `ATTR_VOL_INFO | ATTR_VOL_NAME`.
        volume: 0x8000_0000 | 0x2000,
        directory: 0,
        file: 0,
        fork: 0,
    };
    let mut answer = Name {
        length: 0,
        offset: 0,
        bytes: 0,
        text: [0; 1024],
    };
    let status = unsafe {
        getattrlist(
            path.as_ptr(),
            &wanted,
            (&raw mut answer).cast(),
            size_of::<Name>(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    let start = usize::try_from(answer.offset)
        .ok()?
        .checked_sub(std::mem::offset_of!(Name, text) - std::mem::offset_of!(Name, offset))?;
    c_array(answer.text.get(start..)?).filter(|name| !name.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structs_match_the_sdk_layouts() {
        assert_eq!(size_of::<FileSystem>(), 2168);
        assert_eq!(std::mem::offset_of!(FileSystem, flags), 64);
        assert_eq!(std::mem::offset_of!(FileSystem, mounted_on), 88);
        assert_eq!(std::mem::offset_of!(FileSystem, mounted_from), 1112);
        assert_eq!(size_of::<Attributes>(), 24);
    }

    #[test]
    fn the_startup_disk_is_on_one_drive_and_the_systems_volumes_on_none() {
        let volumes = mounted();
        let started = volumes.first().expect("no startup disk");
        assert_eq!(Some(&started.name), name(b"/\0").as_ref());
        for hidden in ["Preboot", "VM", "Update", "Recovery"] {
            assert!(volumes.iter().all(|volume| volume.name != hidden));
        }
        let drivers = super::super::services("IOBlockStorageDriver");
        let on = drivers
            .iter()
            .filter(|driver| names(**driver, &volumes).contains(&started.name))
            .count();
        drivers.into_iter().for_each(release_object);
        assert_eq!(on, 1);
    }

    #[test]
    fn what_is_not_there_has_no_name() {
        assert_eq!(name(b"/argus/no/such/volume\0"), None);
        assert_eq!(name(b"no end"), None);
    }
}
