//! Puts an update in the place of the running application on macOS.
//!
//! The update is the application as a ZIP archive, whose signature `updater`
//! has checked. It is unpacked on the volume Argus is on, in a folder the
//! system makes for replacing a file, and looked over there. Then it and the
//! running application change places in one step of the file system: there is
//! a whole application in that place at any time, and the one before can be
//! put back until the new one has opened.
//!
//! Nothing here takes more rights than the user's. Where those do not do, the
//! user puts the update in place, as at the first installation.

use argus_core::mac_apps;
use std::ffi::{CString, c_char, c_int};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{fs, io};

/// Why the update did not take Argus's place, which it left as it was.
#[derive(Debug)]
pub(crate) enum Refused {
    /// Argus may not be replaced where it is: in a folder of another account,
    /// on a disk image, or where the system runs a downloaded application
    /// from until the user has moved it.
    Place,
    /// The update opens only on this version of macOS or a later one.
    System(String),
    /// It is not the application its version says. For the log only.
    Contents(&'static str),
    Io(io::Error),
}

impl From<io::Error> for Refused {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl Refused {
    /// Of a failure at the place itself.
    fn at_place(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::PermissionDenied
            | io::ErrorKind::ReadOnlyFilesystem
            | io::ErrorKind::CrossesDevices => Self::Place,
            _ => Self::Io(error),
        }
    }
}

/// The application this program runs from. None for a bare program, which
/// no update replaces.
pub(crate) fn running() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    crate::restart::application(&exe).map(Path::to_owned)
}

/// A folder of this update's own, removed with it.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            argus_core::diagnostics::file_failure("update folder cleanup", &self.0, &error);
        }
    }
}

/// An update that has taken the application's place. What was there before is
/// kept until this is dropped.
pub(crate) struct Replaced {
    app: PathBuf,
    before: PathBuf,
    _folder: Folder,
}

impl Replaced {
    /// Puts back what was there before.
    pub(crate) fn undo(self) -> io::Result<()> {
        swap(&self.before, &self.app)
    }
}

/// Puts the application of `version` in `archive` in the place of `app`.
pub(crate) fn replace(app: &Path, archive: &[u8], version: &str) -> Result<Replaced, Refused> {
    // The system's own copy of an application that was downloaded and not
    // moved since: what the user opened lies elsewhere.
    if app.iter().any(|part| part == "AppTranslocation") {
        return Err(Refused::Place);
    }
    let folder = Folder(replacement_folder(app).map_err(Refused::at_place)?);
    let file = folder.0.join("update.zip");
    fs::write(&file, archive)?;
    let unpacked = folder.0.join("unpacked");
    unpack(&file, &unpacked)?;
    let new = only_application(&unpacked)?;
    check(app, &new, version)?;
    swap(&new, app).map_err(Refused::at_place)?;
    Ok(Replaced {
        app: app.to_owned(),
        before: new,
        _folder: folder,
    })
}

/// A new folder on the volume of `app`, for what is to replace it.
fn replacement_folder(app: &Path) -> io::Result<PathBuf> {
    use objc2::{
        class, msg_send,
        rc::{Retained, autoreleasepool},
        runtime::{AnyObject, NSObject},
    };
    use objc2_foundation::NSString;
    const ITEM_REPLACEMENT: usize = 99;
    const USER_DOMAIN: usize = 1;
    let path = app.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    let found = autoreleasepool(|_| unsafe {
        let url: Retained<NSObject> =
            msg_send![class!(NSURL), fileURLWithPath: &*NSString::from_str(path)];
        let manager: Retained<NSObject> = msg_send![class!(NSFileManager), defaultManager];
        let mut error: *mut AnyObject = std::ptr::null_mut();
        let folder: Option<Retained<NSObject>> = msg_send![
            &*manager,
            URLForDirectory: ITEM_REPLACEMENT,
            inDomain: USER_DOMAIN,
            appropriateForURL: &*url,
            create: true,
            error: &raw mut error
        ];
        match folder {
            Some(folder) => {
                let path: Option<Retained<NSString>> = msg_send![&*folder, path];
                Ok(path.map(|path| PathBuf::from(path.to_string())))
            }
            None if error.is_null() => Err(0),
            None => Err(msg_send![error, code]),
        }
    });
    match found {
        Ok(Some(folder)) => Ok(folder),
        // NSFileWriteNoPermissionError and NSFileWriteVolumeReadOnlyError
        Err(513 | 642) => Err(io::ErrorKind::PermissionDenied.into()),
        Ok(None) => Err(io::ErrorKind::NotFound.into()),
        Err(code) => Err(io::Error::other(format!("NSError={code}"))),
    }
}

fn unpack(archive: &Path, folder: &Path) -> Result<(), Refused> {
    let status = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(archive)
        .arg(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(Refused::Contents("the archive does not unpack"))
    }
}

/// The application that is all there is in `folder`.
fn only_application(folder: &Path) -> Result<PathBuf, Refused> {
    let mut found = fs::read_dir(folder)?.collect::<io::Result<Vec<_>>>()?;
    match (found.pop(), found.is_empty()) {
        (Some(entry), true)
            if entry.file_type()?.is_dir()
                && entry.path().extension().is_some_and(|e| e == "app") =>
        {
            Ok(entry.path())
        }
        _ => Err(Refused::Contents("the archive is not one application")),
    }
}

/// Whether `new` is the next version of `app` and opens on this system.
fn check(app: &Path, new: &Path, version: &str) -> Result<(), Refused> {
    let (Some(old), Some(new_one)) = (mac_apps::information(app), mac_apps::information(new))
    else {
        return Err(Refused::Contents("an application says nothing of itself"));
    };
    if new_one.identifier != old.identifier {
        return Err(Refused::Contents("another application"));
    }
    // An application's version has no part for a prerelease.
    if Some(new_one.version.as_str()) != version.split(['-', '+']).next() {
        return Err(Refused::Contents("another version"));
    }
    if let Some(needed) = new_one.minimum_system
        && crate::diagnostics::windows_version()
            .and_then(|system| system.strip_prefix("macOS "))
            .is_some_and(|system| older(system, &needed))
    {
        return Err(Refused::System(needed));
    }
    // One that is not would not open.
    if !mac_apps::intact(new) {
        return Err(Refused::Contents("not signed, or not as it was signed"));
    }
    Ok(())
}

/// Whether version `a` of macOS is older than `b`; `13` is `13.0`.
fn older(a: &str, b: &str) -> bool {
    let parts = |version: &str| {
        let mut parts = version.split('.').map(|part| part.parse().unwrap_or(0));
        [(); 3].map(|()| parts.next().unwrap_or(0u32))
    };
    parts(a) < parts(b)
}

/// Has `a` and `b`, on one volume, change places.
fn swap(a: &Path, b: &Path) -> io::Result<()> {
    const RENAME_SWAP: u32 = 2;
    unsafe extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: u32) -> c_int;
    }
    let path = |path: &Path| CString::new(path.as_os_str().as_bytes());
    let (a, b) = (path(a)?, path(b)?);
    // SAFETY: both are paths that end in a null and outlive the call.
    if unsafe { renamex_np(a.as_ptr(), b.as_ptr(), RENAME_SWAP) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDENTIFIER: &str = "com.example.argus.update-test";

    /// An application of `version`, signed ad hoc, that says it needs macOS
    /// `system`.
    fn application(folder: &Path, identifier: &str, version: &str, system: &str) -> PathBuf {
        let app = folder.join("Example.app");
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        fs::copy("/usr/bin/true", app.join("Contents/MacOS/example")).unwrap();
        fs::write(
            app.join("Contents/Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>{identifier}</string>
<key>CFBundleExecutable</key><string>example</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>{version}</string>
<key>LSMinimumSystemVersion</key><string>{system}</string>
</dict></plist>"#
            ),
        )
        .unwrap();
        run("/usr/bin/codesign", &["--force", "--sign", "-"], &[&app]);
        app
    }

    fn run(program: &str, options: &[&str], paths: &[&Path]) {
        let output = Command::new(program)
            .args(options)
            .args(paths)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    /// `app` as a release has it.
    fn archived(app: &Path) -> Vec<u8> {
        let file = app.with_extension("zip");
        run(
            "/usr/bin/ditto",
            &["-c", "-k", "--keepParent"],
            &[app, &file],
        );
        fs::read(file).unwrap()
    }

    fn version(app: &Path) -> String {
        mac_apps::information(app).unwrap().version
    }

    /// An installed application of 1.0.0 and the folder for updates to it.
    fn installed() -> (tempfile::TempDir, PathBuf) {
        let folder = tempfile::tempdir().unwrap();
        let app = application(&folder.path().join("old"), IDENTIFIER, "1.0.0", "13.0");
        (folder, app)
    }

    #[test]
    fn an_update_takes_the_place_and_can_be_undone() {
        let (folder, app) = installed();
        let new = application(&folder.path().join("new"), IDENTIFIER, "1.1.0", "13.0");
        let archive = archived(&new);
        let replaced = replace(&app, &archive, "1.1.0").unwrap();
        assert_eq!(version(&app), "1.1.0");
        assert!(mac_apps::intact(&app));
        let kept = replaced.before.clone();
        assert_eq!(version(&kept), "1.0.0");
        replaced.undo().unwrap();
        assert_eq!(version(&app), "1.0.0");
        assert!(!kept.exists());

        let replaced = replace(&app, &archive, "1.1.0").unwrap();
        let kept = replaced.before.clone();
        drop(replaced);
        assert_eq!(version(&app), "1.1.0");
        assert!(!kept.exists());
    }

    #[test]
    fn what_is_not_the_next_version_leaves_the_application_alone() {
        let (folder, app) = installed();
        let refused = |name: &str, identifier: &str, at: &str, system: &str, wanted: &str| {
            let new = application(&folder.path().join(name), identifier, at, system);
            replace(&app, &archived(&new), wanted).err().unwrap()
        };
        for (name, identifier, at, wanted) in [
            ("other", "com.example.other", "1.1.0", "1.1.0"),
            ("version", IDENTIFIER, "1.1.0", "1.2.0"),
        ] {
            let reason = refused(name, identifier, at, "13.0", wanted);
            assert!(matches!(reason, Refused::Contents(_)), "{name}: {reason:?}");
        }
        let reason = refused("system", IDENTIFIER, "1.1.0", "999.1", "1.1.0");
        assert!(matches!(reason, Refused::System(needed) if needed == "999.1"));

        let changed = application(&folder.path().join("changed"), IDENTIFIER, "1.1.0", "13.0");
        fs::write(changed.join("Contents/more"), b"x").unwrap();
        let reason = replace(&app, &archived(&changed), "1.1.0").err().unwrap();
        assert!(matches!(reason, Refused::Contents(_)), "{reason:?}");

        let reason = replace(&app, b"not an archive", "1.1.0").err().unwrap();
        assert!(matches!(reason, Refused::Contents(_)), "{reason:?}");
        assert_eq!(version(&app), "1.0.0");
        assert!(mac_apps::intact(&app));
    }

    #[test]
    fn a_place_the_user_may_not_change_is_told_as_such() {
        use std::os::unix::fs::PermissionsExt;
        let (folder, app) = installed();
        let new = application(&folder.path().join("new"), IDENTIFIER, "1.1.0", "13.0");
        let archive = archived(&new);
        let place = app.parent().unwrap();
        fs::set_permissions(place, fs::Permissions::from_mode(0o555)).unwrap();
        let reason = replace(&app, &archive, "1.1.0").err();
        fs::set_permissions(place, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(reason, Some(Refused::Place)), "{reason:?}");
        assert_eq!(version(&app), "1.0.0");

        let translocated = Path::new("/private/var/folders/x/AppTranslocation/1/d/Argus.app");
        let reason = replace(translocated, &archive, "1.1.0").err();
        assert!(matches!(reason, Some(Refused::Place)), "{reason:?}");
    }

    #[test]
    fn versions_of_macos_compare_by_their_numbers() {
        assert!(older("13.6.1", "14"));
        assert!(older("14.9", "14.10"));
        assert!(!older("14.0", "14"));
        assert!(!older("27.2", "13.0"));
    }
}
