// Builds murmela-transcribe-worker (workers/transcribe): transcribe.cpp with
// Metal in a process of its own, for Whisper, the GGUF Qwen and Silero VAD.
// Its own Cargo workspace keeps transcribe.cpp's patched ggml out of the app
// binary. tauri.conf.json packages the result into
// Murmela.app/Contents/Resources/workers/transcribe/.
import { spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readdirSync } from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { resolveWorkerSigningIdentity } from "./local-signing.mjs";

if (process.platform !== "darwin" || process.arch !== "arm64") process.exit(0);
const root = resolve(fileURLToPath(new URL("..", import.meta.url)));
const crate = join(root, "workers/transcribe");
const bundle = join(root, "src-tauri/bundle/transcribe");
const name = "murmela-transcribe-worker";
// Must match the exact pin in workers/transcribe/Cargo.toml.
const transcribeCpp = "0.5.2";

function run(command, args, options = {}) {
  const result = spawnSync(command, args, { cwd: root, stdio: "inherit", ...options });
  if (result.status !== 0) throw new Error(`${command} failed (${result.status ?? result.error})`);
  return result;
}

// --locked: the versions in workers/transcribe/Cargo.lock, nothing newer.
run("cargo", ["build", "--release", "--locked", "--manifest-path", join(crate, "Cargo.toml")]);
mkdirSync(bundle, { recursive: true });
const helper = join(bundle, name);
copyFileSync(join(crate, "target/release", name), helper);
run("codesign", ["--force", "--sign", resolveWorkerSigningIdentity(), helper]);

// transcribe.cpp's licence and its list of vendored code (ggml, miniaudio,
// model ports), from the exact crate source that was compiled.
const registry = join(process.env.CARGO_HOME ?? join(homedir(), ".cargo"), "registry/src");
const source = readdirSync(registry)
  .map((index) => join(registry, index, `transcribe-cpp-sys-${transcribeCpp}`))
  .find((directory) => existsSync(join(directory, "LICENSE")));
if (!source) throw new Error(`transcribe-cpp-sys ${transcribeCpp} source not found in ${registry}.`);
copyFileSync(join(source, "LICENSE"), join(root, "src-tauri/licenses/transcribe.cpp-MIT.txt"));
copyFileSync(join(source, "THIRD-PARTY-LICENSES.md"), join(root, "src-tauri/licenses/transcribe.cpp-THIRD-PARTY.md"));
