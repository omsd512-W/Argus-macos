//! Platform adapters own native window, activation and shell integration.
mod collation;
#[cfg(target_os = "windows")]
mod regional;
#[cfg(target_os = "macos")]
#[path = "regional_macos.rs"]
mod regional;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub(crate) use windows::*;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::*;

/// Registers platform-specific collation and regional format providers with
/// `argus_view_logic`.
pub(crate) fn register_view_providers() {
    argus_view_logic::collation::set_provider(collation::IcuCollationProvider::default());
    #[cfg(target_os = "windows")]
    argus_view_logic::regional::set_provider(regional::Win32RegionalProvider);
    #[cfg(target_os = "macos")]
    argus_view_logic::regional::set_provider(regional::MacRegionalProvider::default());
}
