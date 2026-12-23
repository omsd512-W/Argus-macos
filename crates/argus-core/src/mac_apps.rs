//! What macOS tells any program about the applications installed: which open
//! at login, where one is, and who signed it.

use std::{
    ffi::{CString, OsString, c_char, c_int, c_void},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};

pub(crate) type CFTypeRef = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFURLVolumeIsLocalKey: CFTypeRef;
    fn CFURLCopyResourcePropertyForKey(
        url: CFTypeRef,
        key: CFTypeRef,
        value: *mut CFTypeRef,
        error: *mut CFTypeRef,
    ) -> u8;
    fn CFBooleanGetValue(value: CFTypeRef) -> u8;
    fn CFNumberGetValue(number: CFTypeRef, kind: isize, value: *mut c_void) -> u8;
    fn CFRelease(value: CFTypeRef);
    fn CFArrayGetCount(array: CFTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFTypeRef, index: isize) -> CFTypeRef;
    fn CFDictionaryGetValue(dictionary: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        text: *const c_char,
        encoding: u32,
    ) -> CFTypeRef;
    fn CFStringGetCString(string: CFTypeRef, buffer: *mut c_char, size: isize, encoding: u32)
    -> u8;
    fn CFURLCreateFromFileSystemRepresentation(
        allocator: *const c_void,
        path: *const u8,
        length: isize,
        directory: u8,
    ) -> CFTypeRef;
    fn CFURLGetFileSystemRepresentation(
        url: CFTypeRef,
        resolve: u8,
        buffer: *mut u8,
        size: isize,
    ) -> u8;
}

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    static kLSSharedFileListSessionLoginItems: CFTypeRef;

    fn LSSharedFileListCreate(
        allocator: *const c_void,
        kind: CFTypeRef,
        options: CFTypeRef,
    ) -> CFTypeRef;
    fn LSSharedFileListCopySnapshot(list: CFTypeRef, seed: *mut u32) -> CFTypeRef;
    fn LSSharedFileListItemCopyDisplayName(item: CFTypeRef) -> CFTypeRef;
    fn LSSharedFileListItemCopyResolvedURL(
        item: CFTypeRef,
        flags: u32,
        error: *mut CFTypeRef,
    ) -> CFTypeRef;
    fn LSCopyDisplayNameForURL(url: CFTypeRef, name: *mut CFTypeRef) -> c_int;
    fn LSCopyApplicationURLsForBundleIdentifier(
        identifier: CFTypeRef,
        error: *mut CFTypeRef,
    ) -> CFTypeRef;
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecCodeInfoCertificates: CFTypeRef;
    static kSecCodeInfoFlags: CFTypeRef;

    fn SecRequirementCreateWithString(text: CFTypeRef, flags: u32, result: *mut CFTypeRef)
    -> c_int;
    fn SecStaticCodeCreateWithPath(url: CFTypeRef, flags: u32, code: *mut CFTypeRef) -> c_int;
    fn SecStaticCodeCheckValidity(code: CFTypeRef, flags: u32, requirement: CFTypeRef) -> c_int;
    fn SecCodeCopySigningInformation(
        code: CFTypeRef,
        flags: u32,
        information: *mut CFTypeRef,
    ) -> c_int;
    fn SecCertificateCopySubjectSummary(certificate: CFTypeRef) -> CFTypeRef;
}

const UTF8: u32 = 0x0800_0100;
const PATH_MAX: usize = 1024;

/// A retained object, released with its owner.
pub(crate) struct Owned(pub(crate) CFTypeRef);

impl Owned {
    pub(crate) fn new(value: CFTypeRef) -> Option<Self> {
        // Not `then_some`: it would make, and release, one of nothing.
        (!value.is_null()).then(|| Self(value))
    }

    pub(crate) fn string(text: &str) -> Option<Self> {
        let text = CString::new(text).ok()?;
        Self::new(unsafe { CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), UTF8) })
    }

    fn url(path: &Path) -> Option<Self> {
        let bytes = path.as_os_str().as_bytes();
        Self::new(unsafe {
            CFURLCreateFromFileSystemRepresentation(
                std::ptr::null(),
                bytes.as_ptr(),
                isize::try_from(bytes.len()).ok()?,
                0,
            )
        })
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

fn text(string: CFTypeRef) -> Option<String> {
    let mut buffer = [0u8; PATH_MAX];
    let size = buffer.len() as isize;
    let read = !string.is_null()
        && unsafe { CFStringGetCString(string, buffer.as_mut_ptr().cast(), size, UTF8) } != 0;
    let end = buffer.iter().position(|byte| *byte == 0)?;
    (read && end > 0).then(|| String::from_utf8_lossy(&buffer[..end]).into_owned())
}

fn path(url: CFTypeRef) -> Option<PathBuf> {
    let mut buffer = vec![0u8; PATH_MAX];
    let size = buffer.len() as isize;
    if url.is_null()
        || unsafe { CFURLGetFileSystemRepresentation(url, 1, buffer.as_mut_ptr(), size) } == 0
    {
        return None;
    }
    buffer.truncate(buffer.iter().position(|byte| *byte == 0)?);
    Some(PathBuf::from(OsString::from_vec(buffer)))
}

fn entries(array: &Owned) -> impl Iterator<Item = CFTypeRef> {
    (0..unsafe { CFArrayGetCount(array.0) })
        .map(|index| unsafe { CFArrayGetValueAtIndex(array.0, index) })
        .filter(|entry| !entry.is_null())
}

/// What opens when this user logs in, as System Settings lists it: each
/// application's name and place. The interface is deprecated without a
/// successor that tells of other programs' items.
pub(crate) fn login_items() -> Vec<(String, PathBuf)> {
    // Neither asks the user nor mounts a volume to find an item.
    const QUIETLY: u32 = 1 | 2;
    let read = || {
        let list = Owned::new(unsafe {
            LSSharedFileListCreate(
                std::ptr::null(),
                kLSSharedFileListSessionLoginItems,
                std::ptr::null(),
            )
        })?;
        let mut seed = 0;
        let items = Owned::new(unsafe { LSSharedFileListCopySnapshot(list.0, &mut seed) })?;
        let found = entries(&items)
            .filter_map(|item| {
                let url = Owned::new(unsafe {
                    LSSharedFileListItemCopyResolvedURL(item, QUIETLY, std::ptr::null_mut())
                })?;
                let file = path(url.0)?;
                let name = Owned::new(unsafe { LSSharedFileListItemCopyDisplayName(item) })
                    .and_then(|name| text(name.0))
                    .or_else(|| Some(file.file_stem()?.to_string_lossy().into_owned()))?;
                Some((name, file))
            })
            .collect();
        Some(found)
    };
    read().unwrap_or_default()
}

/// Where the application with this bundle identifier is.
pub(crate) fn application(identifier: &str) -> Option<PathBuf> {
    let identifier = Owned::string(identifier)?;
    let found = Owned::new(unsafe {
        LSCopyApplicationURLsForBundleIdentifier(identifier.0, std::ptr::null_mut())
    })?;
    entries(&found).find_map(path)
}

/// A file's name as the Finder shows it, in the system's language.
pub(crate) fn display_name(file: &Path) -> Option<String> {
    let url = Owned::url(file)?;
    let mut name = std::ptr::null();
    if unsafe { LSCopyDisplayNameForURL(url.0, &mut name) } != 0 {
        return None;
    }
    text(Owned::new(name)?.0)
}

/// Who signed a program or an application, by its certificate. The signature
/// itself is not verified here, so this is who it names, no proof. None for
/// those of macOS, which say nothing about who set them up to run.
pub(crate) fn signer(file: &Path) -> Option<String> {
    organization(&certificate(file)?)
}

/// The signer, Apple included.
pub(crate) fn publisher(file: &Path) -> Option<String> {
    let certificate = certificate(file)?;
    // "Software Signing", since macOS 26 "macOS Software Signing".
    if certificate.ends_with("Software Signing") {
        return Some("Apple".to_owned());
    }
    organization(&certificate)
}

/// What an application says of itself in its `Info.plist`.
#[derive(Debug, PartialEq, Eq)]
pub struct Information {
    pub identifier: String,
    pub version: String,
    /// The oldest macOS it opens on.
    pub minimum_system: Option<String>,
}

/// `app` is the application's folder.
pub fn information(app: &Path) -> Option<Information> {
    let file = plist::Value::from_file(app.join("Contents/Info.plist")).ok()?;
    let entries = file.as_dictionary()?;
    let text = |key: &str| Some(entries.get(key)?.as_string()?.to_owned());
    Some(Information {
        identifier: text("CFBundleIdentifier")?,
        version: text("CFBundleShortVersionString")?,
        minimum_system: text("LSMinimumSystemVersion"),
    })
}

/// Whether an application is signed and whole: everything its signature
/// covers is as it was signed. Who signed it is not asked.
pub fn intact(app: &Path) -> bool {
    const ALL_ARCHITECTURES: u32 = 1;
    const NESTED_CODE: u32 = 1 << 3;
    const STRICT: u32 = 1 << 4;
    Owned::url(app)
        .and_then(|url| static_code(&url))
        .is_some_and(|code| {
            let flags = ALL_ARCHITECTURES | NESTED_CODE | STRICT;
            unsafe { SecStaticCodeCheckValidity(code.0, flags, std::ptr::null()) == 0 }
        })
}

/// The name on the certificate a program is signed with.
fn certificate(file: &Path) -> Option<String> {
    let url = Owned::url(file)?;
    let code = static_code(&url)?;
    certificate_name(&code)
}

fn static_code(url: &Owned) -> Option<Owned> {
    let mut code = std::ptr::null();
    if unsafe { SecStaticCodeCreateWithPath(url.0, 0, &mut code) } != 0 {
        return None;
    }
    Owned::new(code)
}

fn signing_info(code: &Owned, flags: u32) -> Option<Owned> {
    let mut information = std::ptr::null();
    if unsafe { SecCodeCopySigningInformation(code.0, flags, &mut information) } != 0 {
        return None;
    }
    Owned::new(information)
}

fn certificate_name(code: &Owned) -> Option<String> {
    const SIGNING_INFORMATION: u32 = 1 << 1;
    let information = signing_info(code, SIGNING_INFORMATION)?;
    let certificates = unsafe { CFDictionaryGetValue(information.0, kSecCodeInfoCertificates) };
    if certificates.is_null() || unsafe { CFArrayGetCount(certificates) } == 0 {
        return None;
    }
    let own = unsafe { CFArrayGetValueAtIndex(certificates, 0) };
    let summary = Owned::new(unsafe { SecCertificateCopySubjectSummary(own) })?;
    text(summary.0)
}

pub(crate) enum CheckedCode {
    AdHoc,
    AppleIssued(Option<String>),
}

/// Verify the executable's contents, not every resource in the application
/// bundle. Require an Apple chain before naming a signer: a signature whose
/// integrity holds can still be self-signed. Use the same static code object
/// for the check and for the certificate, and never request network access.
pub(crate) fn check_executable(file: &Path) -> Result<CheckedCode, c_int> {
    const NOT_VERIFIABLE: c_int = -67060;
    const ALL_ARCHITECTURES: u32 = 1;
    const SKIP_RESOURCES: u32 = 1 << 2;
    const NO_NETWORK: u32 = 1 << 29;
    const AD_HOC: i64 = 0x0002;
    const SINT64: isize = 4;
    let url = Owned::url(file).ok_or(NOT_VERIFIABLE)?;
    let mut local = std::ptr::null();
    if unsafe {
        CFURLCopyResourcePropertyForKey(
            url.0,
            kCFURLVolumeIsLocalKey,
            &mut local,
            std::ptr::null_mut(),
        )
    } == 0
        || !Owned::new(local).is_some_and(|flag| unsafe { CFBooleanGetValue(flag.0) != 0 })
    {
        return Err(NOT_VERIFIABLE);
    }
    let code = static_code(&url).ok_or(NOT_VERIFIABLE)?;
    let info = signing_info(&code, 0);
    let mut flags = 0_i64;
    let ad_hoc = info.is_some_and(|info| unsafe {
        let bits = CFDictionaryGetValue(info.0, kSecCodeInfoFlags);
        !bits.is_null()
            && CFNumberGetValue(bits, SINT64, (&raw mut flags).cast()) != 0
            && flags & AD_HOC != 0
    });
    let requirement = if ad_hoc {
        None
    } else {
        let text = Owned::string("anchor apple generic").ok_or(NOT_VERIFIABLE)?;
        let mut anchor = std::ptr::null();
        if unsafe { SecRequirementCreateWithString(text.0, 0, &mut anchor) } != 0 {
            return Err(NOT_VERIFIABLE);
        }
        Some(Owned::new(anchor).ok_or(NOT_VERIFIABLE)?)
    };
    let status = unsafe {
        SecStaticCodeCheckValidity(
            code.0,
            ALL_ARCHITECTURES | SKIP_RESOURCES | NO_NETWORK,
            requirement.as_ref().map_or(std::ptr::null(), |r| r.0),
        )
    };
    if status != 0 {
        return Err(status);
    }
    if ad_hoc {
        return Ok(CheckedCode::AdHoc);
    }
    Ok(CheckedCode::AppleIssued(certificate_name(&code)))
}

/// `Developer ID Application: Example Ltd (ABCDE12345)` names Example Ltd.
fn organization(certificate: &str) -> Option<String> {
    let (_, name) = certificate.split_once(": ")?;
    let name = match name.rsplit_once(" (") {
        Some((name, team)) if team.ends_with(')') => name,
        _ => name,
    };
    (!name.is_empty()).then(|| name.to_owned())
}

/// The application the Finder shows by `name`, in the system's language, in
/// the folders applications are kept in and those right inside them.
pub fn shown_as(name: &str) -> Option<PathBuf> {
    let applications = |folder: &Path| {
        std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .partition::<Vec<_>, _>(|path| path.extension().is_some_and(|e| e == "app"))
    };
    let home = std::env::var_os("HOME").map(|home| Path::new(&home).join("Applications"));
    let mut folders = vec!["/Applications".into(), "/System/Applications".into()];
    folders.extend(home);
    let mut inside = Vec::new();
    for folder in &folders {
        let (found, others) = applications(folder);
        inside.extend(found);
        inside.extend(others.iter().flat_map(|folder| applications(folder).0));
    }
    let wanted = name.trim().to_lowercase();
    inside.into_iter().find(|path| {
        display_name(path).is_some_and(|shown| {
            let shown = shown.strip_suffix(".app").unwrap_or(&shown);
            shown.to_lowercase() == wanted
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_not_released() {
        assert!(Owned::new(std::ptr::null()).is_none());
    }

    #[test]
    fn a_certificate_names_its_organization() {
        for (certificate, name) in [
            (
                "Developer ID Application: Example (Asia) Ltd (ABCDE12345)",
                Some("Example (Asia) Ltd"),
            ),
            (
                "Apple Development: someone@example.com (X)",
                Some("someone@example.com"),
            ),
            // Apple's own, and the App Store's on the developer's behalf.
            ("macOS Software Signing", None),
            ("Apple Mac OS Application Signing", None),
        ] {
            assert_eq!(organization(certificate).as_deref(), name, "{certificate}");
        }
    }

    #[test]
    fn this_machines_programs_are_found_and_named() {
        assert_eq!(signer(Path::new("/nowhere")), None);
        let finder = application("com.apple.finder").unwrap();
        assert!(finder.ends_with("Finder.app"), "{}", finder.display());
        assert_eq!(application("com.example.argus.none"), None);
        // Whatever there is, it reads without asking for permission.
        for (name, file) in login_items() {
            assert!(!name.is_empty() && file.is_absolute());
        }
    }
}
