//! What a program tells of itself on macOS: its application's name, version
//! and icon, and who signed it.
//!
//! A program has an icon only by the bundle it is in. The helpers of an
//! application are bundles of their own without one, so the nearest bundle
//! around the program that has an icon gives it; a program outside of any
//! (`/usr/libexec/logd`) has none.

use std::{
    ffi::c_void,
    path::{Path, PathBuf},
};

use objc2::{
    Encoding, RefEncode, class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{AnyObject, NSObject},
};
use plist::{Dictionary, Value};

use crate::mac_apps::{self, CFTypeRef, Owned};

type CGContextRef = *mut c_void;

/// `CGRect`, its origin and size side by side.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Rect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

/// `CGImage`, seen through pointers only.
#[repr(C)]
struct Picture([u8; 0]);

// SAFETY: the names and fields are those of CoreGraphics' types.
unsafe impl RefEncode for Rect {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct(
        "CGRect",
        &[
            Encoding::Struct("CGPoint", &[Encoding::Double, Encoding::Double]),
            Encoding::Struct("CGSize", &[Encoding::Double, Encoding::Double]),
        ],
    ));
}

unsafe impl RefEncode for Picture {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGImage", &[]));
}

// `NSWorkspace` and `NSImage`.
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGColorSpaceCreateWithName(name: CFTypeRef) -> CFTypeRef;
    static kCGColorSpaceSRGB: CFTypeRef;
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits: usize,
        row: usize,
        space: CFTypeRef,
        info: u32,
    ) -> CGContextRef;
    fn CGContextSetInterpolationQuality(context: CGContextRef, quality: i32);
    fn CGContextDrawImage(context: CGContextRef, rect: Rect, image: CFTypeRef);
    fn CGBitmapContextCreateImage(context: CGContextRef) -> CFTypeRef;
}

#[link(name = "ImageIO", kind = "framework")]
unsafe extern "C" {
    fn CGImageDestinationCreateWithData(
        data: CFTypeRef,
        kind: CFTypeRef,
        count: usize,
        options: CFTypeRef,
    ) -> CFTypeRef;
    fn CGImageDestinationAddImage(destination: CFTypeRef, image: CFTypeRef, properties: CFTypeRef);
    fn CGImageDestinationFinalize(destination: CFTypeRef) -> u8;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataCreateMutable(allocator: *const c_void, capacity: isize) -> *mut c_void;
    fn CFDataGetLength(data: CFTypeRef) -> isize;
    fn CFDataGetBytePtr(data: CFTypeRef) -> *const u8;
}

/// Pixels of an icon's side: it is shown at up to half that many points.
const ICON: usize = 64;

/// What is known of a program.
#[derive(Debug, Default)]
pub(crate) struct Program {
    /// The application's name, where the file's says less.
    pub(crate) name: Option<String>,
    pub(crate) publisher: Option<String>,
    pub(crate) version: Option<String>,
    /// As a PNG.
    pub(crate) icon: Option<Vec<u8>>,
}

/// Reads an executable, or an application given by its folder.
pub(crate) fn read(path: &str) -> Program {
    let path = Path::new(path);
    let bundles = bundles(path);
    let own = bundles.first().filter(|bundle| bundle.runs(path));
    Program {
        name: own.and_then(|bundle| bundle.name(path)),
        publisher: mac_apps::publisher(path),
        version: own.and_then(|bundle| bundle.text("CFBundleShortVersionString")),
        icon: bundles
            .iter()
            .find(|bundle| bundle.has_icon())
            .and_then(|bundle| icon(&bundle.folder)),
    }
}

/// Whether the process is an application the Dock shows while it runs, rather
/// than one of the menu bar or without an interface. An application can change
/// what it is, so it is asked anew each time; any thread may.
pub(crate) fn in_dock(pid: u32) -> bool {
    /// `NSApplicationActivationPolicyRegular`.
    const REGULAR: isize = 0;
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    autoreleasepool(|_| {
        let application: Option<Retained<NSObject>> = unsafe {
            msg_send![
                class!(NSRunningApplication),
                runningApplicationWithProcessIdentifier: pid
            ]
        };
        application.is_some_and(|application| {
            let policy: isize = unsafe { msg_send![&*application, activationPolicy] };
            policy == REGULAR
        })
    })
}

struct Bundle {
    folder: PathBuf,
    information: Dictionary,
}

/// The bundles a path is in, or is, from the inside out.
fn bundles(path: &Path) -> Vec<Bundle> {
    path.ancestors()
        .filter(|folder| {
            folder.extension().is_some_and(|extension| {
                ["app", "appex", "xpc", "bundle"]
                    .iter()
                    .any(|known| extension.eq_ignore_ascii_case(known))
            })
        })
        .filter_map(Bundle::read)
        .collect()
}

impl Bundle {
    fn read(folder: &Path) -> Option<Self> {
        // An iPhone application has it right in its folder.
        let information = ["Contents/Info.plist", "Info.plist"]
            .iter()
            .find_map(|file| Value::from_file(folder.join(file)).ok())?
            .into_dictionary()?;
        Some(Self {
            folder: folder.to_owned(),
            information,
        })
    }

    fn text(&self, key: &str) -> Option<String> {
        let text = self.information.get(key)?.as_string()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }

    /// Whether the bundle is there to run this program, rather than having
    /// it along.
    fn runs(&self, path: &Path) -> bool {
        path == self.folder
            || path.file_name().and_then(|name| name.to_str())
                == self
                    .information
                    .get("CFBundleExecutable")
                    .and_then(Value::as_string)
    }

    /// The application's name as the Finder shows it, in the system's
    /// language, where that says more than the program's file does. What an
    /// extension calls itself ("Image", "Test") does not stand alone.
    fn name(&self, path: &Path) -> Option<String> {
        if !self.folder.extension()?.eq_ignore_ascii_case("app") {
            return None;
        }
        let name = mac_apps::display_name(&self.folder)?;
        // With all file name extensions shown, it has one too.
        let name = name.strip_suffix(".app").unwrap_or(&name);
        (Some(name) != path.file_name()?.to_str()).then(|| name.to_owned())
    }

    fn has_icon(&self) -> bool {
        ["CFBundleIconFile", "CFBundleIconName"]
            .iter()
            .any(|key| self.text(key).is_some())
            || self.information.contains_key("CFBundleIcons")
            // One the user gave it in the Finder.
            || self.folder.join("Icon\r").exists()
    }
}

/// The icon the Finder shows for a file.
fn icon(file: &Path) -> Option<Vec<u8>> {
    let path = Owned::string(file.to_str()?)?;
    autoreleasepool(|_| {
        let workspace: Retained<NSObject> =
            unsafe { msg_send![class!(NSWorkspace), sharedWorkspace] };
        // A `CFString` is an `NSString`.
        let path = path.0.cast::<AnyObject>();
        let image: Option<Retained<NSObject>> =
            unsafe { msg_send![&*workspace, iconForFile: path] };
        let side = ICON as f64;
        let mut rect = Rect {
            width: side,
            height: side,
            ..Rect::default()
        };
        let nothing: *const AnyObject = std::ptr::null();
        let picture: *mut Picture = unsafe {
            msg_send![
                &*image?,
                CGImageForProposedRect: &raw mut rect,
                context: nothing,
                hints: nothing
            ]
        };
        (!picture.is_null()).then(|| png(picture.cast())).flatten()
    })
}

/// A picture scaled to an icon's size, as a PNG.
fn png(picture: CFTypeRef) -> Option<Vec<u8>> {
    const PREMULTIPLIED_LAST: u32 = 1;
    const HIGH: i32 = 3;
    let space = Owned::new(unsafe { CGColorSpaceCreateWithName(kCGColorSpaceSRGB) })?;
    let context = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            ICON,
            ICON,
            8,
            ICON * 4,
            space.0,
            PREMULTIPLIED_LAST,
        )
    };
    let context = Owned::new(context)?;
    let all = Rect {
        width: ICON as f64,
        height: ICON as f64,
        ..Rect::default()
    };
    unsafe {
        CGContextSetInterpolationQuality(context.0.cast_mut(), HIGH);
        CGContextDrawImage(context.0.cast_mut(), all, picture);
    }
    let scaled = Owned::new(unsafe { CGBitmapContextCreateImage(context.0.cast_mut()) })?;
    let data = Owned::new(unsafe { CFDataCreateMutable(std::ptr::null(), 0) })?;
    let kind = Owned::string("public.png")?;
    let destination = Owned::new(unsafe {
        CGImageDestinationCreateWithData(data.0, kind.0, 1, std::ptr::null())
    })?;
    unsafe {
        CGImageDestinationAddImage(destination.0, scaled.0, std::ptr::null());
        if CGImageDestinationFinalize(destination.0) == 0 {
            return None;
        }
        let length = usize::try_from(CFDataGetLength(data.0)).ok()?;
        let bytes = CFDataGetBytePtr(data.0);
        (length > 0 && !bytes.is_null()).then(|| std::slice::from_raw_parts(bytes, length).to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FINDER: &str = "/System/Library/CoreServices/Finder.app";

    #[test]
    fn an_application_gives_its_version_publisher_and_icon() {
        let finder = read(&format!("{FINDER}/Contents/MacOS/Finder"));
        assert_eq!(finder.publisher.as_deref(), Some("Apple"));
        assert!(finder.version.is_some());
        // Its name, unless it is the program's own ("Finder" in English).
        assert_ne!(finder.name.as_deref(), Some("Finder"));
        let icon = finder.icon.unwrap();
        assert!(icon.starts_with(b"\x89PNG"), "{} bytes", icon.len());
        assert_eq!(&icon[16..24], [0, 0, 0, 64, 0, 0, 0, 64]);
        // The application itself has the same one.
        assert_eq!(read(FINDER).icon.as_deref(), Some(icon.as_slice()));
    }

    #[test]
    fn only_applications_the_dock_shows_are_in_it() {
        let processes = crate::mac_proc::process_lineage();
        let pid = |name: &str| processes.iter().find(|p| p.name == name).map(|p| p.pid);
        // Without a desktop session, as on a build server, none runs.
        if let Some(finder) = pid("Finder") {
            assert!(in_dock(finder));
            assert!(!in_dock(pid("Dock").unwrap()));
        }
        assert!(!in_dock(std::process::id()));
        assert!(!in_dock(1) && !in_dock(u32::MAX));
    }

    #[test]
    fn a_program_outside_of_any_bundle_has_only_a_publisher() {
        let logd = read("/usr/libexec/logd");
        assert_eq!(logd.publisher.as_deref(), Some("Apple"));
        assert_eq!((logd.name, logd.version, logd.icon), (None, None, None));
        let nowhere = read("/nowhere/A.app/Contents/MacOS/a");
        assert_eq!((nowhere.publisher, nowhere.icon), (None, None));
    }

    #[test]
    fn a_helper_takes_the_icon_of_the_application_around_it() {
        let root = std::env::temp_dir().join(format!("argus-programs-{}", std::process::id()));
        let outer = root.join("Example.app");
        let inner = outer.join("Contents/Frameworks/Example Helper.app");
        let write = |bundle: &Path, keys: &str| {
            std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
            let text = format!("<plist version=\"1.0\"><dict>{keys}</dict></plist>");
            std::fs::write(bundle.join("Contents/Info.plist"), text).unwrap();
        };
        write(
            &outer,
            "<key>CFBundleExecutable</key><string>example</string>
             <key>CFBundleIconFile</key><string>AppIcon</string>
             <key>CFBundleShortVersionString</key><string>1.2</string>",
        );
        write(
            &inner,
            "<key>CFBundleExecutable</key><string>Example Helper</string>
             <key>CFBundleIconFile</key><string></string>",
        );
        let helper = bundles(&inner.join("Contents/MacOS/Example Helper"));
        assert_eq!(helper.len(), 2);
        assert!(helper[0].runs(&inner.join("Contents/MacOS/Example Helper")));
        assert!(!helper[0].has_icon() && helper[1].has_icon());
        // A program the application has along is not the application.
        let along = outer.join("Contents/MacOS/service");
        assert!(!bundles(&along)[0].runs(&along));
        let own = outer.join("Contents/MacOS/example");
        let own = read(own.to_str().unwrap());
        assert_eq!(own.version.as_deref(), Some("1.2"));
        assert_eq!(own.name.as_deref(), Some("Example"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
