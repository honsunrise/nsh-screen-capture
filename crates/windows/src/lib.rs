//! Windows Graphics Capture / GDI adapter for [`nsh_screen_capture`].

use nsh_core::element::{Registry, native_components, native_module};

#[native_module("nsh-screen-capture-windows")]
fn native(_registry: &mut Registry) {}

#[cfg(windows)]
mod adapter;
#[cfg(windows)]
pub use adapter::{WindowsGraphicsCaptureBackend, install_backend, register};

#[native_components(windows)]
fn components(components: &nsh_platform_windows::Components) {
    register(components);
}
