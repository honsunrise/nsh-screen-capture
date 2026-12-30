import os from "os";
import { expect, open, test } from "nsh/test";

function hostDesktopPlatform(): "macos" | "windows" | "linux" {
  const current = os.platform();
  if (current === "macos" || current === "windows" || current === "linux") {
    return current;
  }
  return "linux";
}

test("scans capture sources gracefully and renders sample PNG preview", async () => {
  const app = await open("./App.tsx", { platform: hostDesktopPlatform() });

  await app.waitFor("text:Screen Capture Studio");
  expect(app.texts().some((line) => line.includes("Backend available:"))).toBe(true);

  await app.press("Refresh Sources");
  await app.waitFor("text:Scan state: done");
  expect(
    app
      .texts()
      .some((line) => line.startsWith("Sources: ") || line.startsWith("Sources unavailable: ")),
  ).toBe(true);

  await app.press("Load Sample Preview");
  await app.waitFor("text:Frame: 64x48 (png)");
  expect(app.texts().some((line) => line.includes("Sample preview loaded: 64x48 (png"))).toBe(true);
});
