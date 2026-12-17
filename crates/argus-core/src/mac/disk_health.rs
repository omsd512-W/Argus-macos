//! What a drive says of itself: its temperature while sampling, and its
//! identity and SMART health log for the details page.
//!
//! macOS gives any account the log of NVMe drives, through a plug-in of
//! IOKit's: an object of function pointers, found by the identifiers its
//! headers name (`IONVMeSMARTInterfaceExternal.h`). Drives on USB are asked
//! nothing; the system has no such plug-in for them.

use std::{
    ffi::{c_int, c_void},
    time::{SystemTime, UNIX_EPOCH},
};

use super::{
    CFTypeRef, IOObjectConformsTo, IORegistryEntryGetParentEntry, IoObject, boolean, c_string,
    dictionary, dictionary_of, drives, property_boolean, property_number, release, release_object,
    string, volumes,
};
use crate::hardware::disk_details::{
    DiskDetails, DiskIdentity, DiskQuery, DiskQueryState, DiskQueryStatus, ExternalLink,
    nvme_health, nvme_identify,
};

#[repr(C)]
#[derive(Clone, Copy)]
struct Uuid([u8; 16]);

const SMART_PLUG_IN: Uuid = Uuid(0xAA0FA6F9_C2D6_457F_B10B_59A13253292F_u128.to_be_bytes());
const PLUG_IN_INTERFACE: Uuid = Uuid(0xC244E858_109C_11D4_91D4_0050E4C6426F_u128.to_be_bytes());
const SMART_INTERFACE: Uuid = Uuid(0xCCD1DB19_FD9A_4DAF_BF95_12454B230AB6_u128.to_be_bytes());

/// What both objects' tables begin with, as COM has it.
#[repr(C)]
struct Unknown {
    reserved: *mut c_void,
    query_interface:
        unsafe extern "C" fn(this: *mut c_void, interface: Uuid, object: *mut *mut c_void) -> c_int,
    add_ref: unsafe extern "C" fn(this: *mut c_void) -> u32,
    release: unsafe extern "C" fn(this: *mut c_void) -> u32,
}

#[repr(C)]
struct SmartInterface {
    unknown: Unknown,
    version: u16,
    revision: u16,
    read_log: unsafe extern "C" fn(this: *mut c_void, log: *mut [u8; LOG]) -> c_int,
    identify:
        unsafe extern "C" fn(this: *mut c_void, data: *mut [u8; IDENTITY], namespace: u32) -> c_int,
}

/// The sizes the NVMe standard gives the health log and the controller's
/// identity.
const LOG: usize = 512;
const IDENTITY: usize = 4096;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOCreatePlugInInterfaceForService(
        service: IoObject,
        plug_in: CFTypeRef,
        interface: CFTypeRef,
        object: *mut *mut *mut Unknown,
        score: *mut i32,
    ) -> c_int;
    fn IODestroyPlugInInterface(object: *mut *mut Unknown) -> c_int;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFUUIDCreateFromUUIDBytes(allocator: *const c_void, bytes: Uuid) -> CFTypeRef;
}

/// An NVMe drive that answers questions about its health.
pub(super) struct Smart {
    plug_in: *mut *mut Unknown,
    interface: *mut *mut SmartInterface,
}

impl Smart {
    /// Opens the drive a block storage driver serves; none for one of
    /// another kind.
    pub(super) fn open(driver: IoObject) -> Option<Self> {
        let device = Device::of(driver)?;
        if !property_boolean(device.0, "NVMe SMART Capable").unwrap_or(false) {
            return None;
        }
        let mut plug_in: *mut *mut Unknown = std::ptr::null_mut();
        let mut score = 0;
        // SAFETY: the identifiers are released again, and the object is
        // written only when the call succeeds.
        let opened = unsafe {
            let kind = CFUUIDCreateFromUUIDBytes(std::ptr::null(), SMART_PLUG_IN);
            let interface = CFUUIDCreateFromUUIDBytes(std::ptr::null(), PLUG_IN_INTERFACE);
            let status = IOCreatePlugInInterfaceForService(
                device.0,
                kind,
                interface,
                &mut plug_in,
                &mut score,
            );
            release(kind);
            release(interface);
            status == 0 && !plug_in.is_null()
        };
        if !opened {
            return None;
        }
        let mut interface: *mut c_void = std::ptr::null_mut();
        // SAFETY: the plug-in is live, and its table begins with `Unknown`.
        let status = unsafe {
            ((**plug_in).query_interface)(plug_in.cast(), SMART_INTERFACE, &mut interface)
        };
        if status != 0 || interface.is_null() {
            unsafe { IODestroyPlugInInterface(plug_in) };
            return None;
        }
        Some(Self {
            plug_in,
            interface: interface.cast(),
        })
    }

    fn log(&self) -> Option<[u8; LOG]> {
        let mut log = [0; LOG];
        // SAFETY: the interface lives as long as `self`, and the buffer has
        // the size the standard gives the log.
        let status = unsafe { ((**self.interface).read_log)(self.interface.cast(), &raw mut log) };
        (status == 0).then_some(log)
    }

    fn identity(&self) -> Option<Box<[u8; IDENTITY]>> {
        const CONTROLLER: u32 = 0;
        let mut data = Box::new([0; IDENTITY]);
        // SAFETY: as for the log.
        let status = unsafe {
            ((**self.interface).identify)(self.interface.cast(), &raw mut *data, CONTROLLER)
        };
        (status == 0).then_some(data)
    }

    pub(super) fn celsius(&self) -> Option<f32> {
        nvme_health(&self.log()?, None)?.temperature.celsius
    }

    /// From how hot on the drive itself warns.
    pub(super) fn warning_celsius(&self) -> Option<f32> {
        nvme_identify(self.identity()?.as_slice())?.warning_temperature_celsius
    }
}

impl Drop for Smart {
    fn drop(&mut self) {
        // SAFETY: both are live and not used again.
        unsafe {
            ((**self.interface).unknown.release)(self.interface.cast());
            IODestroyPlugInInterface(self.plug_in);
        }
    }
}

/// An owned reference to an ancestor of the block storage driver.
struct Device(IoObject);

impl Device {
    fn of(driver: IoObject) -> Option<Self> {
        let plane = c_string("IOService");
        let mut device: IoObject = 0;
        let status = unsafe { IORegistryEntryGetParentEntry(driver, plane.as_ptr(), &mut device) };
        (status == 0).then_some(Self(device))
    }

    fn block_size(&self, name: &str) -> Option<u32> {
        u32::try_from(property_number(self.0, name)?).ok()
    }

    fn conforms_to(&self, class: &str) -> bool {
        // SAFETY: this reference owns the service throughout the call.
        unsafe { IOObjectConformsTo(self.0, c_string(class).as_ptr()) != 0 }
    }

    /// Walk only as far as this device's own USB node or PCI endpoint.
    /// A faster upstream hub, dock or host controller describes a different
    /// link. Neither the USB specification version nor PCI tunnel capability
    /// is evidence of the negotiated connection.
    fn external_link(&self, usb_disk: bool) -> Option<ExternalLink> {
        let mut ancestor = Self::of(self.0)?;
        loop {
            if ancestor.conforms_to("IOUSBHostDevice") {
                return usb_bps(
                    property_number(ancestor.0, "UsbLinkSpeed"),
                    property_number(ancestor.0, "USBSpeed"),
                )
                .map(ExternalLink::UsbBps);
            }
            if ancestor.conforms_to("IOPCIDevice") {
                return (!usb_disk
                    && (property_boolean(ancestor.0, "IOPCITunnelled") == Some(true)
                        || property_number(ancestor.0, "Thunderbolt Entry ID")
                            .is_some_and(|v| v > 0)))
                .then_some(ExternalLink::ThunderboltOrUsb4);
            }
            ancestor = Self::of(ancestor.0)?;
        }
    }
}

/// IOUSBHostFamilyDefinitions.h: kUSBHostPropertyLinkSpeed is bits/s;
/// kUSBHostMatchingPropertySpeed is a tIOUSBHostConnectionSpeed, not the
/// legacy USBDeviceSpeed enum. Prefer the actual rate, never a port limit.
fn usb_bps(link: Option<i64>, speed: Option<i64>) -> Option<u64> {
    match link {
        Some(rate) if rate > 0 => Some(rate as u64),
        _ => match speed? {
            1 => Some(12_000_000),
            2 => Some(1_500_000),
            3 => Some(480_000_000),
            4 => Some(5_000_000_000),
            5 => Some(10_000_000_000),
            6 => Some(20_000_000_000),
            _ => None,
        },
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        release_object(self.0);
    }
}

/// Everything known of the drive the samples list at `index`, read afresh.
pub fn query(index: u32) -> DiskDetails {
    let mut details = DiskDetails {
        index,
        queried_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64),
        ..DiskDetails::default()
    };
    let disks = drives();
    let mut report = |query, state| {
        details.queries.push(DiskQueryStatus {
            query,
            state,
            win32_error: None,
        });
    };
    let Some((driver, drive)) = disks.get(index as usize) else {
        report(DiskQuery::Open, DiskQueryState::Unavailable);
        disks.iter().for_each(|(driver, _)| release_object(*driver));
        return details;
    };
    let smart = Smart::open(*driver);
    let identity = smart
        .as_ref()
        .and_then(|smart| nvme_identify(smart.identity()?.as_slice()));
    let health = smart.as_ref().and_then(|smart| {
        let version = identity.as_ref().and_then(|identity| identity.version);
        nvme_health(&smart.log()?, version)
    });
    report(
        DiskQuery::NvmeHealth,
        match (&smart, &health) {
            (_, Some(_)) => DiskQueryState::Ready,
            (Some(_), None) => DiskQueryState::Unavailable,
            (None, _) => DiskQueryState::Unsupported,
        },
    );
    details.identity = Some(DiskIdentity {
        model: Some(drive.model.clone()),
        bus: drive.bus.to_owned(),
        removable: drive.removable,
        ..DiskIdentity::default()
    });
    details.capacity_bytes = Some(drive.size);
    details.volumes = volumes::Names::default().on_drive(*driver, &volumes::mounted(), true);
    details.solid_state = drive.ssd;
    details.nvme_identity = identity;
    details.nvme_health = health;
    if let Some(device) = Device::of(*driver) {
        if !drive.built_in {
            details.external_link = device.external_link(drive.bus == "usb");
        }
        details.logical_sector_bytes = device.block_size("Logical Block Size");
        details.physical_sector_bytes = device.block_size("Physical Block Size");
        if let Some(features) = dictionary_of(device.0, "IOStorageFeatures") {
            details.trim_enabled =
                Some(dictionary(features, "Unmap").and_then(boolean) == Some(true));
            release(features);
        }
        if let Some(known) = dictionary_of(device.0, "Device Characteristics")
            && let Some(identity) = &mut details.identity
        {
            let text = |name| {
                let text = dictionary(known, name).and_then(string)?;
                let text = text.trim();
                (!text.is_empty()).then(|| text.to_owned())
            };
            identity.serial_number = text("Serial Number");
            identity.firmware_revision = text("Product Revision Level");
            release(known);
        }
    }
    disks.iter().for_each(|(driver, _)| release_object(*driver));
    details
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_link_is_negotiated_and_unknown_speeds_stay_absent() {
        assert_eq!(usb_bps(Some(480_000_000), Some(5)), Some(480_000_000));
        for (speed, bps) in [
            (1, 12_000_000),
            (2, 1_500_000),
            (3, 480_000_000),
            (4, 5_000_000_000),
            (5, 10_000_000_000),
            (6, 20_000_000_000),
        ] {
            assert_eq!(usb_bps(None, Some(speed)), Some(bps));
        }
        assert_eq!(usb_bps(None, None), None);
        assert_eq!(usb_bps(Some(-1), Some(0)), None);
        assert_eq!(usb_bps(Some(0), Some(7)), None);
    }

    /// On a virtual machine no drive answers; the Mac's own one always does.
    #[test]
    fn the_first_drive_tells_its_health() {
        let details = query(0);
        let identity = details.identity.as_ref().unwrap();
        assert!(details.capacity_bytes.unwrap() > 1_000_000_000);
        if identity.bus != "nvme" {
            return;
        }
        let health = details.nvme_health.as_ref().unwrap();
        let celsius = health.temperature.celsius.unwrap();
        assert!((10. ..90.).contains(&celsius), "{celsius} °C");
        assert!(health.power_cycles.0 > 0 && health.host_written_bytes.unwrap().0 > 0);
        assert!(details.logical_sector_bytes.unwrap().is_power_of_two());
        println!(
            "{celsius:.0} °C, {} % used, {:?}; warns from {:?}",
            health.percentage_used,
            health.host_written_bytes,
            details
                .nvme_identity
                .as_ref()
                .and_then(|identity| identity.warning_temperature_celsius)
        );
    }

    #[test]
    fn a_drive_that_is_not_there_says_so() {
        let details = query(4000);
        assert!(details.identity.is_none() && details.nvme_health.is_none());
        let [status] = details.queries.as_slice() else {
            panic!("{:?}", details.queries);
        };
        assert_eq!(
            (status.query, status.state),
            (DiskQuery::Open, DiskQueryState::Unavailable)
        );
    }
}
