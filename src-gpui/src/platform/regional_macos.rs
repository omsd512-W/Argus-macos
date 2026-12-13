//! macOS regional number and date-time formatting provider, registered with
//! `argus_view_logic::regional`: the formats chosen in System Settings under
//! Language & Region, as the Finder shows them.
use std::ffi::{c_int, c_void};
use std::sync::Mutex;

use argus_view_logic::regional::{NumberFormat, RegionalFormatProvider};

type CFTypeRef = *const c_void;

const UTF8: u32 = 0x0800_0100;
const SINT64: c_int = 4;
/// `kCFNumberFormatterDecimalStyle`.
const DECIMAL: isize = 1;
/// `kCFDateFormatterShortStyle` and `kCFDateFormatterMediumStyle`, which has
/// the seconds.
const SHORT: isize = 1;
const MEDIUM: isize = 2;
/// From 1970, which Unix time counts from, to 2001.
const EPOCH_2001: f64 = 978_307_200.;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFLocaleDecimalSeparator: CFTypeRef;
    static kCFLocaleGroupingSeparator: CFTypeRef;
    static kCFNumberFormatterGroupingSize: CFTypeRef;
    static kCFNumberFormatterSecondaryGroupingSize: CFTypeRef;
    static kCFDateFormatterTimeZone: CFTypeRef;

    fn CFRelease(value: CFTypeRef);
    fn CFStringCreateWithCString(
        allocator: CFTypeRef,
        text: *const std::ffi::c_char,
        encoding: u32,
    ) -> CFTypeRef;
    fn CFStringGetCString(string: CFTypeRef, buffer: *mut u8, size: isize, encoding: u32) -> u8;
    fn CFLocaleCopyCurrent() -> CFTypeRef;
    fn CFLocaleCreate(allocator: CFTypeRef, identifier: CFTypeRef) -> CFTypeRef;
    fn CFLocaleGetIdentifier(locale: CFTypeRef) -> CFTypeRef;
    fn CFLocaleGetValue(locale: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn CFNumberCreate(allocator: CFTypeRef, kind: c_int, value: *const c_void) -> CFTypeRef;
    fn CFNumberGetValue(number: CFTypeRef, kind: c_int, value: *mut c_void) -> u8;
    fn CFNumberFormatterCreate(allocator: CFTypeRef, locale: CFTypeRef, style: isize) -> CFTypeRef;
    fn CFNumberFormatterCopyProperty(formatter: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn CFNumberFormatterCreateStringWithNumber(
        allocator: CFTypeRef,
        formatter: CFTypeRef,
        number: CFTypeRef,
    ) -> CFTypeRef;
    fn CFDateFormatterCreate(
        allocator: CFTypeRef,
        locale: CFTypeRef,
        date: isize,
        time: isize,
    ) -> CFTypeRef;
    fn CFDateFormatterSetProperty(formatter: CFTypeRef, key: CFTypeRef, value: CFTypeRef);
    fn CFDateFormatterCreateStringWithAbsoluteTime(
        allocator: CFTypeRef,
        formatter: CFTypeRef,
        at: f64,
    ) -> CFTypeRef;
    fn CFTimeZoneCreateWithTimeIntervalFromGMT(allocator: CFTypeRef, seconds: f64) -> CFTypeRef;
}

/// A retained CoreFoundation object, released with its owner.
struct Owned(CFTypeRef);

// SAFETY: reference counts are atomic, and the one formatter that is shared is
// used under a lock.
unsafe impl Send for Owned {}

impl Owned {
    fn new(value: CFTypeRef) -> Option<Self> {
        if value.is_null() {
            return None;
        }
        Some(Self(value))
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

fn text(string: CFTypeRef) -> Option<String> {
    if string.is_null() {
        return None;
    }
    let mut buffer = [0u8; 256];
    let read =
        unsafe { CFStringGetCString(string, buffer.as_mut_ptr(), buffer.len() as isize, UTF8) };
    let end = buffer.iter().position(|byte| *byte == 0)?;
    (read != 0).then(|| String::from_utf8_lossy(&buffer[..end]).into_owned())
}

/// A locale by its name, such as `de_CH`.
fn named(identifier: &str) -> Option<Owned> {
    let identifier = std::ffi::CString::new(identifier).ok()?;
    let identifier = Owned::new(unsafe {
        CFStringCreateWithCString(std::ptr::null(), identifier.as_ptr(), UTF8)
    })?;
    Owned::new(unsafe { CFLocaleCreate(std::ptr::null(), identifier.0) })
}

/// The user's locale. Figures are put together here with the digits 0 to 9, so
/// one that writes others is taken with these and the separators that go with
/// them.
fn chosen() -> Option<Owned> {
    let locale = Owned::new(unsafe { CFLocaleCopyCurrent() })?;
    if plain_digits(&locale) {
        return Some(locale);
    }
    let identifier = text(unsafe { CFLocaleGetIdentifier(locale.0) })?;
    named(&with_plain_digits(&identifier))
}

fn with_plain_digits(identifier: &str) -> String {
    let separator = if identifier.contains('@') { ';' } else { '@' };
    format!("{identifier}{separator}numbers=latn")
}

fn plain_digits(locale: &Owned) -> bool {
    let formatted = || {
        let null = std::ptr::null();
        let number = Owned::new(unsafe { CFNumberCreate(null, SINT64, (&raw const ONE).cast()) })?;
        let formatter = Owned::new(unsafe { CFNumberFormatterCreate(null, locale.0, DECIMAL) })?;
        let string = Owned::new(unsafe {
            CFNumberFormatterCreateStringWithNumber(null, formatter.0, number.0)
        })?;
        text(string.0)
    };
    static ONE: i64 = 1;
    formatted().is_none_or(|one| one == "1")
}

fn number_format(locale: &Owned) -> NumberFormat {
    let fallback = NumberFormat::default();
    let value = |key: CFTypeRef| text(unsafe { CFLocaleGetValue(locale.0, key) });
    let formatter =
        Owned::new(unsafe { CFNumberFormatterCreate(std::ptr::null(), locale.0, DECIMAL) });
    let size = |key: CFTypeRef| {
        let property =
            Owned::new(unsafe { CFNumberFormatterCopyProperty(formatter.as_ref()?.0, key) })?;
        let mut size = 0i64;
        let read = unsafe { CFNumberGetValue(property.0, SINT64, (&raw mut size).cast()) };
        usize::try_from(size)
            .ok()
            .filter(|size| read != 0 && *size > 0)
    };
    let (first, second) = unsafe {
        (
            size(kCFNumberFormatterGroupingSize),
            size(kCFNumberFormatterSecondaryGroupingSize),
        )
    };
    let (decimal, separator) = unsafe {
        (
            value(kCFLocaleDecimalSeparator),
            value(kCFLocaleGroupingSeparator),
        )
    };
    NumberFormat {
        decimal: decimal
            .filter(|text| !text.is_empty())
            .unwrap_or(fallback.decimal),
        separator: separator.unwrap_or(fallback.separator),
        // The last size but zero repeats.
        groups: first
            .into_iter()
            .chain(second.filter(|second| Some(*second) != first))
            .chain([0])
            .collect(),
    }
}

/// Short dates with the time to the second.
struct Dates {
    formatter: Owned,
    /// The zone it is set to, seconds from UTC.
    offset: Option<i32>,
}

impl Dates {
    fn of(locale: &Owned) -> Option<Self> {
        let formatter = Owned::new(unsafe {
            CFDateFormatterCreate(std::ptr::null(), locale.0, SHORT, MEDIUM)
        })?;
        Some(Self {
            formatter,
            offset: None,
        })
    }

    fn format(&mut self, value: time::OffsetDateTime) -> Option<String> {
        let offset = value.offset().whole_seconds();
        if self.offset != Some(offset) {
            let zone = Owned::new(unsafe {
                CFTimeZoneCreateWithTimeIntervalFromGMT(std::ptr::null(), f64::from(offset))
            })?;
            unsafe {
                CFDateFormatterSetProperty(self.formatter.0, kCFDateFormatterTimeZone, zone.0);
            }
            self.offset = Some(offset);
        }
        let at = value.unix_timestamp() as f64 - EPOCH_2001;
        let string = Owned::new(unsafe {
            CFDateFormatterCreateStringWithAbsoluteTime(std::ptr::null(), self.formatter.0, at)
        })?;
        // The narrow space before AM is missing from some of the fonts.
        Some(text(string.0)?.replace('\u{202f}', " "))
    }
}

/// Regional formatting by CoreFoundation, read once like the number format.
#[derive(Default)]
pub(crate) struct MacRegionalProvider {
    dates: Mutex<Option<Dates>>,
}

impl RegionalFormatProvider for MacRegionalProvider {
    fn number_format(&self) -> NumberFormat {
        chosen().as_ref().map(number_format).unwrap_or_default()
    }

    fn format_date_time(&self, value: time::OffsetDateTime) -> Option<String> {
        let mut dates = self.dates.lock().unwrap_or_else(|e| e.into_inner());
        if dates.is_none() {
            *dates = Dates::of(&chosen()?);
        }
        dates.as_mut()?.format(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use argus_view_logic::regional::{group, numeric_with};

    fn written(identifier: &str) -> String {
        let style = number_format(&named(identifier).unwrap());
        let whole = group("1234567", &style.separator, &style.groups);
        whole + &numeric_with(".25".into(), &style)
    }

    #[test]
    fn numbers_are_written_as_in_each_region() {
        assert_eq!(written("en_US"), "1,234,567.25");
        assert_eq!(written("zh_CN"), "1,234,567.25");
        assert_eq!(written("de_DE"), "1.234.567,25");
        assert_eq!(written("fr_FR"), "1\u{202f}234\u{202f}567,25");
        assert_eq!(written("hi_IN"), "12,34,567.25");
    }

    #[test]
    fn other_digits_give_way_to_those_figures_are_made_of() {
        let egypt = named("ar_EG").unwrap();
        assert!(!plain_digits(&egypt));
        assert!(plain_digits(&named("en_US").unwrap()));
        let plain = named(&with_plain_digits("ar_EG")).unwrap();
        assert!(plain_digits(&plain));
        assert_eq!(number_format(&plain).decimal, ".");
        assert_eq!(
            with_plain_digits("ar_SA@calendar=gregorian"),
            "ar_SA@calendar=gregorian;numbers=latn"
        );
    }

    #[test]
    fn times_are_those_of_the_offset_they_come_with() {
        let mut dates = Dates::of(&named("en_US").unwrap()).unwrap();
        let utc = time::OffsetDateTime::from_unix_timestamp(1_774_779_630).unwrap();
        assert_eq!(dates.format(utc).unwrap(), "3/29/26, 10:20:30 AM");
        let shanghai = utc.to_offset(time::UtcOffset::from_hms(8, 0, 0).unwrap());
        assert_eq!(dates.format(shanghai).unwrap(), "3/29/26, 6:20:30 PM");
        assert_eq!(dates.format(utc).unwrap(), "3/29/26, 10:20:30 AM");
    }

    #[test]
    fn this_machines_formats_are_read() {
        let provider = MacRegionalProvider::default();
        assert!(!provider.number_format().decimal.is_empty());
        let now = provider.format_date_time(time::OffsetDateTime::now_utc());
        assert!(now.is_some_and(|text| text.chars().any(|c| c.is_ascii_digit())));
    }
}
