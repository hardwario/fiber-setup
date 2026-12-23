//! FIBER Setup core: everything the desktop app and the CLI share. No Tauri.
//!
//! The flow: get the operating system image ([`image`]), put the FIBER into USB boot mode and
//! boot it into the mass-storage gadget ([`usb`], [`rpiboot`]), find its eMMC on the same USB
//! port ([`disk`]), write the image with the first-boot settings patched into its boot partition
//! ([`firstboot`]), and read it all back ([`flash`]).
//!
//! Linux finds the boards and disks in sysfs; macOS asks its I/O Registry (`macos`), Windows its
//! device and storage management (`windows`).

pub mod access;
pub mod awake;
pub mod catalog;
pub mod check;
pub mod disk;
pub mod event;
pub mod firstboot;
pub mod flash;
pub mod image;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod mbr;
pub mod platform;
pub mod rpiboot;
#[cfg(test)]
mod testimg;
pub mod update;
pub mod usb;
#[cfg(windows)]
pub mod windows;

pub use event::{Cancel, Cancelled, Event, Phase, was_cancelled};

/// The version of FIBER Setup, written into the first-boot files so a unit tells what set it up.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// TLS for every download: rustls on ring, with the Mozilla roots built in.
pub(crate) fn tls() -> ureq::tls::TlsConfig {
    #[expect(deprecated, reason = "ring has no post-quantum key exchange; nothing this app downloads is secret")]
    let ring = rustls::crypto::ring::default_provider();
    ureq::tls::TlsConfig::builder().unversioned_rustls_crypto_provider(std::sync::Arc::new(ring)).build()
}
