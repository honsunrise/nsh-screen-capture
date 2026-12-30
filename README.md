# libscreencap

Pure-Rust cross-platform screen, window, and region capture core, RGBA/PNG/JPEG image pipeline, and Linux `xdg-desktop-portal` ScreenCast client, shipped with its [Native Shell](https://nsh.dev) (`0.12.0`) module (`nsh-screen-capture`), `CapturePreview` component, and `[workspace]`-isolated platform adapters.

Repository: <https://github.com/honsunrise/libscreencap>

## Workspace Layout

- **Root crate (`libscreencap`)**:
  - Pure-Rust capture core (`#![forbid(unsafe_code)]`, `#![deny(missing_docs)]`) with zero `nsh-core` dependency by default (`default = []`), and optional `nsh` feature (`nsh-core` `JsObject`/`PropEnum` derives and `JsError` conversion).
  - Image pipeline (`image` crate): `CaptureRegion` validation/clamping, straight RGBA8 cropping, and PNG/JPEG encoding/decoding with bounded allocation limits (`MAX_FRAME_RGBA_BYTES`).
  - Linux `xdg-desktop-portal` (`org.freedesktop.portal.ScreenCast`) D-Bus probe, session client, and SPA video buffer extraction via `zbus` with bounded timeouts.
  - `ScreenCaptureBackend` trait (`set_backend`, `backend`, `active_backend`, `is_capture_available`, `query_permission_status`, `list_sources`, `capture_with_options`) for host-registered platform adapters.
- **Native Shell sub-crate (`crates/nsh-screen-capture` / `nsh-screen-capture`)**:
  - Re-exports the `libscreencap` public types, errors, modules, and functions for backward compatibility.
  - `ScreenCapture` NSH module (`available`, `permissionStatus`, `listSources`, `captureOnce`, `captureToFile`).
  - `CapturePreview` reactive NSH component rendering `CaptureFrame` buffers via `ImageSrc::rgba`, plus `decode_frame_prop`, `decode_preview_rgba`, and `downscale_rgba_to_max_dimension`.
  - `capabilities.fs.write` + symlink-escape + regular-file authorization and atomic directory-locked file output for `captureToFile`.
- **`[workspace]`-isolated OS adapters** (excluded from the root Cargo workspace):
  - `crates/linux` (`nsh-screen-capture-linux`): `org.freedesktop.portal.ScreenCast` + PipeWire capture (display, window, region, cursor) and GTK4 `nsh-screen-capture.preview` native view.
  - `crates/apple` (`nsh-screen-capture-apple`): CoreGraphics `CGDisplayCreateImage` main-display capture (display and region without cursor) and AppKit `NSImageView` preview view.
  - `crates/windows` (`nsh-screen-capture-windows`): Win32 GDI virtual-desktop capture with cursor compositing (display, region, and cursor) and Direct2D preview view.

Because each OS adapter declares its own `[workspace]`, the root workspace compiles and passes all tests without `pipewire`, `gtk4`, `objc2`, or `windows` SDK dependencies.

## Usage

### Pure Rust (`libscreencap`)

```rust
use libscreencap::{
    CaptureFormat, CaptureOptions, CaptureRegion, ResolvedCaptureOptions, capture_with_options,
    crop_rgba, decode_to_rgba, encode_frame, is_capture_available,
};

if is_capture_available() {
    let resolved = ResolvedCaptureOptions::from_options(Some(CaptureOptions {
        region: Some(CaptureRegion { x: 0, y: 0, width: 640, height: 360 }),
        format: Some(CaptureFormat::Png),
        ..Default::default()
    }));
    let frame = capture_with_options(&resolved)?;
    let (w, h, rgba) = decode_to_rgba(&frame)?;
}
```

### Native Shell TSX (`nsh-screen-capture`)

```tsx
import { CapturePreview, ScreenCapture } from "nsh-screen-capture";

if (ScreenCapture.available()) {
  const frame = ScreenCapture.captureOnce({ format: "png", includeCursor: false });
  return <CapturePreview frame={frame} width={640} height={360} />;
}
```

## NSH Capabilities & OS Permissions

Writing captures with `captureToFile` requires `capabilities.fs.write` in `nsh.json`:

```json
{
  "capabilities": {
    "fs": {
      "write": ["${dataDir}/captures"]
    }
  }
}
```

Package metadata (`[package.metadata.nsh.macos.infoPlist]` in `crates/nsh-screen-capture/Cargo.toml`) declares `NSScreenCaptureUsageDescription` for macOS bundles. On Linux, desktop capture requires a running `xdg-desktop-portal` + PipeWire session.

**Known upstream limitation (`nsh-core 0.12.0` on Windows):** Creating a new file for the first time under a shorter authorized `capabilities.fs.write` root when a created ancestor path reaches `>= 260` UTF-8 bytes, or overwriting an already-existing file whose full path reaches `>= 260` UTF-8 bytes inside a shorter authorized root, is rejected with `ERR_ACCESS_DENIED` by `nsh_core::access::Access::authorize_file_with_paths`, because `nsh-core 0.12.0` keeps the `\\?\` verbatim prefix on existing paths/ancestors `>= 260` UTF-8 bytes while stripping it from shorter root paths. `nsh-screen-capture` delegates all filesystem capability checks strictly to `nsh-core` without bypassing them; resolving this requires upgrading `nsh-core` once fixed upstream.

### Native Preview Component (`nsh-screen-capture.preview`)

When passing a `frame` JSON prop directly to the optional native preview component (`nsh-screen-capture.preview`), `frame.bytes` accepts:

- a JSON array of byte integers (`number[]`),
- a contiguous numeric-keyed JSON object (`{"0": 255, "1": 0, ...}`, matching `nsh-js` `Uint8Array` prop serialization), or
- a standard RFC 4648 base64 string (recommended for larger frames to stay below NSH's `1 << 20` per-prop JSON entry limit).

## Examples

Complete, standalone Native Shell (`0.12.0`) TSX example applications live under [`crates/nsh-screen-capture/examples/`](crates/nsh-screen-capture/examples/README.md):

- [`crates/nsh-screen-capture/examples/capture-studio`](crates/nsh-screen-capture/examples/capture-studio): Interactive Screen Capture & Preview Studio demonstrating `ScreenCapture.available`, `ScreenCapture.permissionStatus`, `ScreenCapture.listSources`, `ScreenCapture.captureOnce`, and `<CapturePreview />` with a committed sample PNG fallback for headless hosts.

## Platform Support

| Platform | Adapter Crate | Underlying API | Supported Targets | `includeCursor` | Unsupported Requests |
|---|---|---|---|---|---|
| Linux | `crates/linux` (`nsh-screen-capture-linux`) | `xdg-desktop-portal` ScreenCast + PipeWire | Display, Window, Region | Supported | Unknown `sourceId` or conflicting `kind` returns `EINVAL` |
| Windows | `crates/windows` (`nsh-screen-capture-windows`) | Win32 GDI virtual desktop + cursor compositing | Virtual Display, Region | Supported | `kind: "window"` and `window:*` IDs return `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` |
| macOS | `crates/apple` (`nsh-screen-capture-apple`) | CoreGraphics (`CGDisplayCreateImage`) | Main Display, Region | Unsupported (`false` only) | `kind: "window"`, `window:*` IDs, and `includeCursor: true` return `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` |

## Development

This repository uses [devenv](https://devenv.sh/) (native 2.x workflow) with:

- Pinned Rust toolchain in `rust-toolchain.toml` (`1.99.1`, MSRV `1.97`) via `oxalica/rust-overlay`
- Nightly `rustfmt` (`RUSTFMT`) and `taplo` for Rust and TOML formatting
- Native Shell CLI (`nsh 0.12.0`) via [`honsunrise/nsh-nix`](https://github.com/honsunrise/nsh-nix)

Enter the shell or run project commands directly (works identically in CI without direnv):

```sh
# Enter interactive development shell
devenv shell

# Verify tools provided by the environment
devenv shell -- nsh --version

# Format TOML and Rust sources
devenv shell -- taplo format
devenv shell -- cargo fmt --all

# Run the full check suite (taplo, rustfmt, clippy, tests, and docs)
devenv shell rust-check
```

## License

Apache-2.0
