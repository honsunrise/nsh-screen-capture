//! macOS `ScreenCaptureKit` / CoreGraphics adapter for [`nsh_screen_capture`].

use nsh_core::element::{Registry, native_components, native_module};

#[native_module("nsh-screen-capture-apple")]
fn native(_registry: &mut Registry) {}

#[cfg(target_os = "macos")]
mod adapter;
#[cfg(target_os = "macos")]
pub use adapter::{AppleScreenCaptureKitBackend, install_backend, register, register_components};

#[native_components(macos)]
fn macos_components(components: &nsh_platform_macos::Components) {
    register_components(components);
}
