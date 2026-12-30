# nsh-screen-capture Examples

Standalone [Native Shell (NSH)](https://nsh.dev) (`0.11.1`) TSX applications demonstrating screen capture discovery, single-frame capture, and `<CapturePreview />` rendering with `nsh-screen-capture`.

| Example | APIs Demonstrated | Capabilities |
| --- | --- | --- |
| [`capture-studio`](./capture-studio) | `ScreenCapture.available`, `ScreenCapture.permissionStatus`, `ScreenCapture.listSources`, `ScreenCapture.captureOnce`, `<CapturePreview />` | `windows`, `fs.read`, `fs.write` |

## Integrating `nsh-screen-capture` into Your NSH App

Add `nsh-screen-capture` to your app's `nsh.json`:

```sh
nsh add --path /path/to/nsh-screen-capture
```

Declare filesystem capabilities for reading bundled preview fixtures or saving captures via `captureToFile`:

```json
{
  "capabilities": {
    "windows": true,
    "fs": {
      "read": ["${pluginDir}/assets"],
      "write": ["${dataDir}/captures"]
    }
  },
  "dependencies": {
    "nsh-screen-capture": {
      "path": "../.."
    }
  }
}
```

## Running the Examples

A valid sample PNG asset (`examples/capture-studio/assets/sample.png`) is committed so `<CapturePreview />` renders interactively even on headless machines without a registered OS capture adapter:

```sh
devenv shell -- nsh run crates/nsh-screen-capture/examples/capture-studio
```

## Automated Headless Verification

The example application (`App.tsx` and `App.test.tsx`) is verified end-to-end by the integration test suite:

```sh
devenv shell -- cargo test --locked -p nsh-screen-capture --test examples_e2e
```
