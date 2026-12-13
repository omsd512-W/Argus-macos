//! What a process has open and mapped on macOS, as `libproc` reports it:
//! shared by the search for what uses a file and by process inspection.
//!
//! The kernel answers only for processes of the same account, as it does to
//! `lsof` without root. Naming a file on a share that no longer answers can
//! wait forever: whoever asks does it on a thread it can leave behind.

use std::{
    collections::HashMap,
    ffi::{c_int, c_void},
    path::PathBuf,
};

const PROC_PIDLISTFDS: c_int = 1;
const PROC_PIDVNODEPATHINFO: c_int = 9;
/// The next region backed by a file, from an address on
/// (`PROC_PIDREGIONPATHINFO2`, in the kernel's headers but not the SDK's).
const PROC_PIDREGIONPATHINFO2: c_int = 22;
const PROC_PIDFDVNODEPATHINFO: c_int = 2;
pub(crate) const PROX_FDTYPE_VNODE: u32 = 1;

/// `struct proc_fdinfo`: a descriptor and what kind of thing it stands for
/// (`PROX_FDTYPE_*`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Descriptor {
    pub number: i32,
    pub kind: u32,
}

/// `struct proc_fileinfo`: how a descriptor was opened.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Opened {
    /// `FREAD` and `FWRITE` among others.
    pub flags: u32,
    status: u32,
    offset: i64,
    kind: i32,
    guard: u32,
}

/// `struct vnode_info_path`: the file's attributes, of which the device, the
/// mode and the inode, and its path.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Vnode {
    pub device: u32,
    pub mode: u16,
    links: u16,
    pub inode: u64,
    attributes: [u8; 136],
    path: [u8; 1024],
}

/// `struct vnode_fdinfowithpath`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct OpenVnode {
    pub opened: Opened,
    pub vnode: Vnode,
}

/// `struct proc_regionwithpathinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct MappedRegion {
    region: [u64; 10],
    address: u64,
    size: u64,
    vnode: Vnode,
}

/// A file mapped into a process's memory, all its parts together.
pub(crate) struct MappedFile {
    /// Where its first part is.
    pub address: u64,
    pub size: u64,
    pub vnode: Vnode,
}

unsafe extern "C" {
    fn proc_pidinfo(
        pid: c_int,
        flavor: c_int,
        arg: u64,
        buffer: *mut c_void,
        buffersize: c_int,
    ) -> c_int;
    fn proc_pidfdinfo(
        pid: c_int,
        fd: c_int,
        flavor: c_int,
        buffer: *mut c_void,
        buffersize: c_int,
    ) -> c_int;
}

impl Vnode {
    pub fn path(&self) -> Option<PathBuf> {
        let end = self.path.iter().position(|&byte| byte == 0)?;
        let path = std::str::from_utf8(&self.path[..end]).ok()?;
        (!path.is_empty()).then(|| path.into())
    }
}

/// The descriptors `pid` has open; none where the process is another
/// account's or has ended.
pub(crate) fn descriptors(pid: u32) -> Option<Vec<Descriptor>> {
    list(pid, PROC_PIDLISTFDS)
}

/// The file or folder behind a descriptor; none where it stands for
/// something else or has been closed since.
pub(crate) fn open_vnode(pid: u32, descriptor: Descriptor) -> Option<OpenVnode> {
    if descriptor.kind != PROX_FDTYPE_VNODE {
        return None;
    }
    descriptor_info(pid, descriptor, PROC_PIDFDVNODEPATHINFO)
}

/// The folder `pid` works in and the one it has for its root.
pub(crate) fn folders(pid: u32) -> Vec<Vnode> {
    // `struct proc_vnodepathinfo`.
    process_info::<[Vnode; 2]>(pid, PROC_PIDVNODEPATHINFO, 0)
        .map(Vec::from)
        .unwrap_or_default()
}

/// The files mapped into `pid`'s memory by address, its program and
/// libraries among them.
pub(crate) fn mapped_files(pid: u32) -> Vec<MappedFile> {
    let mut files: Vec<MappedFile> = Vec::new();
    // A library maps its parts one after another: each file once.
    let mut known = HashMap::new();
    let mut address = 0;
    while let Some(region) = process_info::<MappedRegion>(pid, PROC_PIDREGIONPATHINFO2, address) {
        let next = region.address.saturating_add(region.size);
        if next <= address {
            break;
        }
        address = next;
        let index = *known
            .entry((region.vnode.device, region.vnode.inode))
            .or_insert(files.len());
        match files.get_mut(index) {
            Some(file) => file.size += region.size,
            None => files.push(MappedFile {
                address: region.address,
                size: region.size,
                vnode: region.vnode,
            }),
        }
    }
    files
}

/// What `flavor` lists of `pid`, which may be nothing; none where the kernel
/// refuses, or the process has ended.
pub(crate) fn list<T: Copy + Default>(pid: u32, flavor: c_int) -> Option<Vec<T>> {
    unsafe extern "C" {
        fn __error() -> *mut c_int;
    }
    let pid = c_int::try_from(pid).ok()?;
    // No bytes are both an empty list and a failure: only the latter sets
    // `errno`.
    let ask = |buffer: *mut c_void, size: usize| unsafe {
        *__error() = 0;
        proc_pidinfo(pid, flavor, 0, buffer, size as c_int)
    };
    let size = size_of::<T>();
    let mut room = match ask(std::ptr::null_mut(), 0) {
        needed if needed > 0 => needed as usize / size,
        // Some flavors do not tell how much they have.
        _ => 64,
    };
    loop {
        // Room for those added in between; a full buffer may lack some.
        room += 32;
        let mut found = vec![T::default(); room];
        let filled = ask(found.as_mut_ptr().cast(), room * size);
        if filled <= 0 {
            let failed = std::io::Error::last_os_error().raw_os_error() != Some(0);
            return (!failed).then(Vec::new);
        }
        let count = filled as usize / size;
        if count < room || room >= 1 << 20 {
            found.truncate(count);
            return Some(found);
        }
        room *= 2;
    }
}

/// A whole `T`, a struct of plain numbers, as `flavor` fills it for `pid`.
pub(crate) fn process_info<T: Copy>(pid: u32, flavor: c_int, arg: u64) -> Option<T> {
    let pid = c_int::try_from(pid).ok()?;
    answer(|buffer, size| unsafe { proc_pidinfo(pid, flavor, arg, buffer, size) })
}

/// The same for what one of its descriptors stands for.
pub(crate) fn descriptor_info<T: Copy>(
    pid: u32,
    descriptor: Descriptor,
    flavor: c_int,
) -> Option<T> {
    let pid = c_int::try_from(pid).ok()?;
    answer(|buffer, size| unsafe { proc_pidfdinfo(pid, descriptor.number, flavor, buffer, size) })
}

/// A whole `T` from a call that fills one and returns its size.
fn answer<T: Copy>(call: impl FnOnce(*mut c_void, c_int) -> c_int) -> Option<T> {
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let size = size_of::<T>() as c_int;
    let filled = call(value.as_mut_ptr().cast(), size);
    // Every field of the structs read here is a plain number.
    (filled == size).then(|| unsafe { value.assume_init() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_structs_match_the_sdk_layouts() {
        assert_eq!(size_of::<Descriptor>(), 8);
        assert_eq!(size_of::<Opened>(), 24);
        assert_eq!(size_of::<Vnode>(), 1176);
        assert_eq!(size_of::<OpenVnode>(), 1200);
        assert_eq!(size_of::<MappedRegion>(), 1272);
        assert_eq!(std::mem::offset_of!(MappedRegion, address), 80);
        assert_eq!(std::mem::offset_of!(MappedRegion, vnode), 96);
    }

    #[test]
    fn each_mapped_file_is_listed_once_and_the_program_is_one_of_them() {
        let files = mapped_files(std::process::id());
        let program = std::env::current_exe().unwrap().canonicalize().unwrap();
        let paths: Vec<_> = files.iter().filter_map(|file| file.vnode.path()).collect();
        assert_eq!(paths.iter().filter(|path| **path == program).count(), 1);
        assert!(files.is_sorted_by_key(|file| file.address));
        assert!(files.iter().all(|file| file.size > 0));
    }
}
