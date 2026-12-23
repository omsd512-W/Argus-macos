//! The program file at the path macOS gave for a running process. Nothing
//! here grants access or makes a decision on whether a program may run.

use crate::mac_apps::{CheckedCode, check_executable};
use std::{os::unix::fs::MetadataExt, path::Path};

use super::{Look, Signature, Stamp, State};

pub(super) fn lower_priority() {
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(class: u32, priority: i32) -> i32;
    }
    const QOS_CLASS_BACKGROUND: u32 = 0x09;
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_BACKGROUND, 0) };
}

fn stamp(path: &Path) -> Option<Stamp> {
    let file = std::fs::symlink_metadata(path).ok()?;
    if !file.is_file() || file.mode() & 0o111 == 0 {
        return None;
    }
    let nanos = |sec: i64, nsec| sec.checked_mul(1_000_000_000)?.checked_add(nsec);
    Some(Stamp {
        device: file.dev(),
        inode: file.ino(),
        size: file.size(),
        written: nanos(file.mtime(), file.mtime_nsec())?,
        changed: nanos(file.ctime(), file.ctime_nsec())?,
    })
}

pub(super) fn look(path: &str, held: Option<Stamp>, whole: bool) -> Look {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Look::Unreadable;
    }
    let Some(before) = stamp(path) else {
        return Look::Unreadable;
    };
    if Some(before) == held {
        return Look::Unchanged;
    }
    if !whole {
        return Look::Whole(before.size);
    }
    let result = objc2::rc::autoreleasepool(|_| check_executable(path));
    if stamp(path) != Some(before) {
        return Look::Unreadable;
    }
    let signature = match result {
        Ok(CheckedCode::AdHoc) => Signature::unnamed(State::AdHoc),
        Ok(CheckedCode::AppleIssued(signer)) => Signature {
            state: State::Embedded,
            signer: signer.map(Into::into),
        },
        Err(status) => Signature::unnamed(failure(status)),
    };
    Look::Checked(before, signature)
}

/// Security.framework's CSCommon.h and SecBase.h. A missing intermediate,
/// restricted file or unsupported format must not become an unsigned alert.
fn failure(status: i32) -> State {
    match status {
        -67062 => State::Unsigned,                      // errSecCSUnsigned
        -67061 | -67030 => State::Modified, // errSecCSSignatureFailed / errSecCSInfoPlistFailed
        -67045 => State::Invalid,           // errSecCSSignatureInvalid
        -67818 => State::Expired,           // errSecCertificateExpired
        -66996 | -67843 | -67050 => State::Unconfirmed, // untrusted or no Apple anchor
        _ => State::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SignatureStore;

    #[test]
    fn replacing_an_executable_at_the_same_path_invalidates_the_cache() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("argus-replaced-signature-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("tool");
        let path = file.to_str().unwrap();
        let store = SignatureStore::new(None);
        std::fs::write(&file, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        let unsigned = store.check(path);
        assert_eq!(unsigned.state, State::Unsigned);
        assert!(unsigned.signer.is_none());
        assert!(std::sync::Arc::ptr_eq(&unsigned, &store.check(path)));
        let replacement = dir.join("replacement");
        std::fs::copy("/bin/ls", &replacement).unwrap();
        std::fs::rename(replacement, &file).unwrap();
        let changed = store.check(path);
        assert_eq!(changed.state, State::Embedded);
        assert!(changed.signer.is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn macos_distinguishes_apple_signatures_ad_hoc_and_unreadable_files() {
        let store = SignatureStore::new(None);
        let apple = store.check("/bin/ls");
        assert_eq!(apple.state, State::Embedded);
        assert!(apple.signer.is_some());
        let current = std::env::current_exe().unwrap();
        let ad_hoc = store.check(current.to_str().unwrap());
        assert_eq!(ad_hoc.state, State::AdHoc);
        assert!(ad_hoc.signer.is_none());
        for path in ["/bin", "/bin/argus-missing", "relative"] {
            assert_eq!(store.check(path).state, State::Unknown);
        }
        assert_eq!(failure(-67060), State::Unknown);
        assert_eq!(failure(-67062), State::Unsigned);
        assert_eq!(failure(-67050), State::Unconfirmed);
        assert_eq!(failure(-67061), State::Modified);
    }
}
