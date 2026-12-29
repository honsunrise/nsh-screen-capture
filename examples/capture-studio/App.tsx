import { readFile } from "fs/promises";
import { mount, Scroll, signal, Text, View } from "nsh";
import { Window } from "nsh/desktop";
import {
  CapturePreview,
  ScreenCapture,
  type CaptureFrame,
  type CaptureSource,
} from "nsh-screen-capture";

const SAMPLE_PNG_PATH = "${pluginDir}/assets/sample.png";
const SAMPLE_WIDTH = 64;
const SAMPLE_HEIGHT = 48;

function formatError(err: unknown): string {
  if (err && typeof err === "object") {
    const code = "code" in err ? String((err as { code?: unknown }).code ?? "") : "";
    const message = "message" in err ? String((err as { message?: unknown }).message ?? err) : String(err);
    return code ? `[${code}] ${message}` : message;
  }
  return String(err);
}

function ActionButton(props: { label: string; disabled?: boolean; primary?: boolean; onPress: () => void }) {
  const baseClass = props.primary
    ? "rounded-md bg-primary px-4 py-2 active:bg-primary/90"
    : "rounded-md border border-border bg-secondary px-4 py-2";
  const textClass = props.primary ? "text-primary-foreground" : "text-secondary-foreground";
  return (
    <View
      role="button"
      onPress={() => {
        if (!props.disabled) {
          props.onPress();
        }
      }}
      class={baseClass}
    >
      <Text class={textClass}>{props.label}</Text>
    </View>
  );
}

function App() {
  const available = ScreenCapture.available();
  let initialPermission = "unknown";
  try {
    initialPermission = ScreenCapture.permissionStatus();
  } catch (err) {
    initialPermission = `error (${formatError(err)})`;
  }

  const busy = signal(false);
  const status = signal("Idle — refresh sources, capture a frame, or load the sample preview");
  const scanState = signal("Scan state: idle");
  const sourcesSummary = signal("Sources not scanned yet");
  const sources = signal<CaptureSource[]>([]);
  const previewFrame = signal<CaptureFrame | undefined>(undefined);
  const frameSummary = signal("Frame: none");

  const refreshSources = () => {
    try {
      const discovered = ScreenCapture.listSources();
      sources.set(discovered);
      const displays = discovered.filter((s) => s.kind === "display").length;
      const windows = discovered.filter((s) => s.kind === "window").length;
      sourcesSummary.set(`Sources: ${displays} display(s), ${windows} window(s) (${discovered.length} total)`);
      scanState.set("Scan state: done");
      status.set(`Discovered ${discovered.length} capture source(s)`);
    } catch (err) {
      sources.set([]);
      const detail = formatError(err);
      sourcesSummary.set(`Sources unavailable: ${detail}`);
      scanState.set("Scan state: done");
      status.set(`Source scan finished with status: ${detail}`);
    }
  };

  const captureOnce = () => {
    try {
      const frame = ScreenCapture.captureOnce({ format: "png", includeCursor: false });
      previewFrame.set(frame);
      frameSummary.set(`Frame: ${frame.width}x${frame.height} (${frame.format})`);
      status.set(`Captured live frame: ${frame.width}x${frame.height} (${frame.format}, ${frame.bytes.length} bytes)`);
    } catch (err) {
      const detail = formatError(err);
      status.set(`Capture unavailable: ${detail}`);
    }
  };

  const loadSamplePreview = async () => {
    busy.set(true);
    try {
      const raw = await readFile(SAMPLE_PNG_PATH);
      const bytes = raw instanceof Uint8Array ? raw : new Uint8Array(raw);
      const sample: CaptureFrame = {
        width: SAMPLE_WIDTH,
        height: SAMPLE_HEIGHT,
        format: "png",
        bytes,
        timestampMs: Date.now(),
      };
      previewFrame.set(sample);
      frameSummary.set(`Frame: ${sample.width}x${sample.height} (${sample.format})`);
      status.set(`Sample preview loaded: ${sample.width}x${sample.height} (${sample.format}, ${bytes.length} bytes)`);
    } catch (err) {
      status.set(`Sample load failed: ${formatError(err)}`);
    } finally {
      busy.set(false);
    }
  };

  return (
    <Scroll class="flex-1 bg-background">
      <View class="p-6 gap-4">
        <Text class="text-2xl font-semibold text-foreground">Screen Capture Studio</Text>
        <Text class="text-sm text-muted-foreground">
          {`Backend available: ${String(available)} · Permission: ${initialPermission}`}
        </Text>

        <View class="flex-row flex-wrap gap-3">
          <ActionButton label="Refresh Sources" disabled={busy()} onPress={refreshSources} />
          <ActionButton label="Capture Once" primary disabled={busy()} onPress={captureOnce} />
          <ActionButton
            label="Load Sample Preview"
            disabled={busy()}
            onPress={() => void loadSamplePreview()}
          />
        </View>

        <View class="gap-1 rounded-md border border-border bg-card p-4">
          <Text class="text-sm font-medium text-foreground">{status()}</Text>
          <Text class="text-xs text-muted-foreground">{scanState()}</Text>
          <Text class="text-xs text-muted-foreground">{sourcesSummary()}</Text>
          <Text class="text-xs text-muted-foreground">{frameSummary()}</Text>
          {sources().map((source) => (
            <Text class="text-xs text-muted-foreground">
              {`• [${source.kind}] ${source.title} (${source.width}x${source.height}, id=${source.id})`}
            </Text>
          ))}
        </View>

        <View class="rounded-md border border-border bg-card p-3">
          <Text class="text-xs font-medium text-muted-foreground">Preview Surface</Text>
          <CapturePreview frame={previewFrame()} width={320} height={240} />
        </View>
      </View>
    </Scroll>
  );
}

mount(() => (
  <Window id="main" title="nsh-screen-capture Studio Example" width={720} height={640}>
    {App}
  </Window>
));
