//! The languages chosen in macOS's System Settings, most preferred first.

use std::ffi::{c_char, c_void};

type CFTypeRef = *const c_void;

const UTF8: u32 = 0x0800_0100;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFLocaleCopyPreferredLanguages() -> CFTypeRef;
    fn CFArrayGetCount(array: CFTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFTypeRef, index: isize) -> CFTypeRef;
    fn CFStringGetCString(string: CFTypeRef, buffer: *mut c_char, size: isize, encoding: u32)
    -> u8;
    fn CFRelease(value: CFTypeRef);
}

/// BCP 47 tags such as `zh-Hans-US`, empty when the list cannot be read.
pub(crate) fn preferred_languages() -> Vec<String> {
    let array = unsafe { CFLocaleCopyPreferredLanguages() };
    if array.is_null() {
        return Vec::new();
    }
    let count = unsafe { CFArrayGetCount(array) };
    let languages = (0..count)
        .filter_map(|index| {
            let mut buffer = [0u8; 128];
            let read = unsafe {
                CFStringGetCString(
                    CFArrayGetValueAtIndex(array, index),
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as isize,
                    UTF8,
                )
            };
            let end = buffer.iter().position(|byte| *byte == 0)?;
            (read != 0 && end > 0).then(|| String::from_utf8_lossy(&buffer[..end]).into_owned())
        })
        .collect();
    unsafe { CFRelease(array) };
    languages
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_system_names_at_least_one_language() {
        let languages = super::preferred_languages();
        assert!(!languages.is_empty());
        assert!(languages.iter().all(|tag| !tag.is_empty()));
    }
}
