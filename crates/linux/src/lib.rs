//! Linux `xdg-desktop-portal` ScreenCast + PipeWire adapter for [`nsh_screen_capture`].
//!
//! Install the capture backend with [`install_backend`] and register the optional
//! native preview view with [`register`] (or `nsh_platform_linux::set_components`).

use nsh_core::element::{Registry, native_components, native_module};

#[native_module("nsh-screen-capture-linux")]
fn native(_registry: &mut Registry) {}

#[cfg(target_os = "linux")]
mod adapter;
#[cfg(target_os = "linux")]
pub use adapter::{LinuxPortalPipeWireBackend, install_backend, register};

#[native_components(linux)]
fn components(components: &nsh_platform_linux::Components) {
    register(components);
}
