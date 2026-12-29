import fs from "node:fs";

export function parsePluginArgs(argv = process.argv.slice(2)) {
  const out = {
    input: "",
    timelinePath: "",
    output: "",
    captionsPath: "",
    opts: {},
  };

  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--input") out.input = argv[++i] || "";
    else if (a === "--timeline") out.timelinePath = argv[++i] || "";
    else if (a === "--output") out.output = argv[++i] || "";
    else if (a === "--captions") out.captionsPath = argv[++i] || "";
    else if (a === "--opt") {
      const kv = argv[++i] || "";
      const eq = kv.indexOf("=");
      if (eq > 0) out.opts[kv.slice(0, eq)] = kv.slice(eq + 1);
      else if (kv) out.opts[kv] = "true";
    }
  }

  return out;
}

export function readTimeline(timelinePath) {
  if (!timelinePath) return {};
  return JSON.parse(fs.readFileSync(timelinePath, "utf8"));
}

export function formatVttTimestamp(ms) {
  const clamped = Math.max(0, Math.round(ms));
  const h = String(Math.floor(clamped / 3600000)).padStart(2, "0");
  const m = String(Math.floor((clamped % 3600000) / 60000)).padStart(2, "0");
  const s = String(Math.floor((clamped % 60000) / 1000)).padStart(2, "0");
  const rem = String(clamped % 1000).padStart(3, "0");
  return `${h}:${m}:${s}.${rem}`;
}

export function buildWebVtt(entries) {
  const lines = ["WEBVTT", ""];
  for (const e of entries) {
    lines.push(`${formatVttTimestamp(e.startMs)} --> ${formatVttTimestamp(e.endMs)}`);
    lines.push(e.text);
    lines.push("");
  }
  return lines.join("\n");
}

export async function runRecordingPlugin(handler, argv = process.argv.slice(2)) {
  const parsed = parsePluginArgs(argv);
  if (!parsed.input || !parsed.output) {
    throw new Error("missing required --input or --output argument");
  }
  const timeline = readTimeline(parsed.timelinePath);
  const res = await handler({
    input: parsed.input,
    output: parsed.output,
    timelinePath: parsed.timelinePath,
    captionsPath: parsed.captionsPath,
    opts: parsed.opts,
    timeline,
  });

  if (typeof res === "string" && parsed.captionsPath) {
    fs.writeFileSync(parsed.captionsPath, res, "utf8");
  } else if (res && typeof res.vtt === "string" && parsed.captionsPath) {
    fs.writeFileSync(parsed.captionsPath, res.vtt, "utf8");
  }

  if (!fs.existsSync(parsed.output)) {
    throw new Error(`plugin handler did not write output MP4 at ${parsed.output}`);
  }
}
