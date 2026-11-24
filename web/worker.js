// Runs the wasm engine off the main thread so the page stays responsive.
// The engine is synchronous, but postMessage from here is delivered to the
// page while it runs, which is how progress gets out.
import init, { schema, builtinProfile, optimise, profileToml, describeProfile } from "./pkg/pdf_rutistin_wasm.js";

const ready = init().then(() => {
  const s = JSON.parse(schema());
  const builtins = Object.fromEntries(s.builtins.map((name) => [name, JSON.parse(builtinProfile(name))]));
  postMessage({ type: "ready", schema: s, builtins });
});

const handlers = {
  describe({ profile, seq }) {
    postMessage({ type: "describe", seq, lines: JSON.parse(describeProfile(JSON.stringify(profile))) });
  },

  toml({ profile }) {
    postMessage({ type: "toml", toml: profileToml(JSON.stringify(profile)) });
  },

  squeeze({ bytes, profile, password }) {
    const started = performance.now();
    const onProgress = (phase, done, total) => postMessage({ type: "progress", phase, done, total });
    try {
      const result = optimise(new Uint8Array(bytes), JSON.stringify(profile), password || undefined, onProgress);
      const output = result.output;
      const report = result.report;
      result.free();
      postMessage({ type: "done", output: output.buffer, report, ms: performance.now() - started }, [output.buffer]);
    } catch (e) {
      postMessage({ type: "error", message: e?.message ?? String(e) });
    }
  },
};

onmessage = async ({ data }) => {
  await ready;
  handlers[data.type]?.(data);
};
