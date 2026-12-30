//! Headless NSH E2E tests verifying example applications under `examples/`.

use std::path::{Path, PathBuf};

use nsh_screen_capture::{CaptureFormat, CaptureFrame, RawRgbaFrame, decode_preview_rgba, encode_frame};
use nsh_testing::{TestRun, TestStatus, compiler, run_file};

fn example_src_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").join(name)
}

fn build_sample_png_bytes() -> Vec<u8> {
    let (width, height) = (64u32, 48u32);
    let mut pixels = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for y in 0..height {
        for x in 0..width {
            let tile = ((x / 8) + (y / 8)) % 2;
            let pixel = if tile == 0 {
                [30u8, 41, 59, 255]
            } else {
                [56u8, 189, 248, 255]
            };
            pixels.extend_from_slice(&pixel);
        }
    }
    let raw = RawRgbaFrame {
        width,
        height,
        pixels,
        timestamp_ms: 0.0,
    };
    encode_frame(&raw, CaptureFormat::Png)
        .expect("encode sample png")
        .bytes
}

fn copy_example_sources(example_name: &str, dest_dir: &Path) {
    let src_dir = example_src_dir(example_name);
    std::fs::create_dir_all(dest_dir).expect("create staged example dir");
    for filename in ["nsh.json", "tsconfig.json", "App.tsx", "App.test.tsx"] {
        let src = src_dir.join(filename);
        let dst = dest_dir.join(filename);
        std::fs::copy(&src, &dst)
            .unwrap_or_else(|err| panic!("copy '{}' -> '{}': {err}", src.display(), dst.display()));
    }
    let src_assets = src_dir.join("assets");
    if src_assets.is_dir() {
        let dst_assets = dest_dir.join("assets");
        std::fs::create_dir_all(&dst_assets).expect("create staged assets dir");
        for entry in std::fs::read_dir(&src_assets).expect("read example assets dir") {
            let entry = entry.expect("read asset dir entry");
            if entry.file_type().expect("asset file type").is_file() {
                let dst = dst_assets.join(entry.file_name());
                std::fs::copy(entry.path(), &dst).unwrap_or_else(|err| {
                    panic!("copy '{}' -> '{}': {err}", entry.path().display(), dst.display())
                });
            }
        }
    }
}

fn run_staged_example(staged_dir: &Path, work_dir: PathBuf) {
    let ui_sets = vec![nsh_screen_capture::registry()];
    let run = TestRun {
        ui_sets: ui_sets.clone(),
        compile: compiler(ui_sets),
        work_dir,
        filters: Vec::new(),
        only_tests: None,
        bail: None,
        retry: 0,
        trace: None,
        host: None,
        target: None,
        page_host: None,
    };
    let results = run_file(&run, &staged_dir.join("App.test.tsx"), &mut |_| {})
        .unwrap_or_else(|err| panic!("run example test in '{}': {err:?}", staged_dir.display()));
    assert!(!results.is_empty(), "expected at least one test in '{}'", staged_dir.display());
    let failures: Vec<_> = results
        .iter()
        .filter(|r| r.status != TestStatus::Passed || r.failure.is_some())
        .collect();
    assert!(
        failures.is_empty(),
        "example '{}' test(s) failed:\n{failures:#?}",
        staged_dir.display()
    );
}

#[test]
fn committed_sample_png_asset_matches_generator_and_decodes() {
    let expected = build_sample_png_bytes();
    assert!(expected.len() < 1024, "sample.png must be < 1 KB, got {} bytes", expected.len());
    let asset_path = example_src_dir("capture-studio")
        .join("assets")
        .join("sample.png");
    let committed = std::fs::read(&asset_path)
        .unwrap_or_else(|err| panic!("read committed '{}': {err}", asset_path.display()));
    assert_eq!(
        committed, expected,
        "committed assets/sample.png diverged from build_sample_png_bytes()"
    );
    let frame = CaptureFrame {
        width: 64,
        height: 48,
        format: CaptureFormat::Png,
        bytes: committed,
        timestamp_ms: 0.0,
    };
    let (w, h, rgba) = decode_preview_rgba(&frame, None).expect("decode committed sample.png");
    assert_eq!((w, h), (64, 48));
    assert_eq!(rgba.len(), 64 * 48 * 4);
}

#[test]
fn example_capture_studio_runs_headless_end_to_end() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let app_dir = tmp.path().join("capture-studio");
    let work_dir = tmp.path().join("work");
    copy_example_sources("capture-studio", &app_dir);

    run_staged_example(&app_dir, work_dir);
}
