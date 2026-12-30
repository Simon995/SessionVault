#!/usr/bin/env node
/** Preflight for a standard local registry; does not build or run the DSH matrix. */
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { lstatSync, mkdirSync, readdirSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { createProtectedRun, inside, runLoggedJsonCommand } from "../tests/fixtures/dsh-v4/io-harness.mjs";
import { hashFile, sha256, treeDigest } from "./dsh-tree-digest.mjs";
import { localPath, outside, plain } from "./dsh-offline-paths.mjs";

const repo = fileURLToPath(new URL("..", import.meta.url));
const registrySource = "registry+https://github.com/rust-lang/crates.io-index";
const timeout = 60_000;
const scope = { build: "not_run", matrix: "not_run" };

const basePins = ["lock-sha256", "archive-sha256"];
const bindingPins = ["source-sha256", "index-sha256", "metadata-cargo-sha256", "metadata-rustc-sha256"];
const hostTools = ["metadata-cargo", "metadata-rustc"];

function verifyMetadataTools(values) {
  return Object.fromEntries(hostTools.map((key) => {
    const path = localPath(values[key], "file");
    const digest = hashFile(path);
    assert(digest === values[`${key}-sha256`], `${key} executable differs from the independent pin`);
    return [key, { path, sha256: digest }];
  }));
}

// --config adds another configuration layer; Cargo still searches the cwd's ancestors.
function rejectAmbientCargoConfig(run) {
  for (let dir = run; ; dir = dirname(dir)) {
    for (const name of ["config", "config.toml"]) {
      const config = lstatSync(join(dir, ".cargo", name), { throwIfNoEntry: false });
      assert(!config, "ambient Cargo configuration is present in the verifier directory chain");
    }
    if (dirname(dir) === dir) break;
  }
}

function lockedCrates(lock, manifest) {
  const result = spawnSync("uv", ["--no-config", "run", "--offline", "--no-project", "--no-python-downloads", "python", "-I",
    join(repo, "scripts/dsh-offline-cargo-lock.py"), lock, manifest], {
    cwd: repo, timeout, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"],
  });
  assert(result.status === 0, "could not confirm the locked crates.io registry requirements");
  return new Map(Object.entries(JSON.parse(result.stdout)));
}

function verifyArchives(root, locked, expectedTree) {
  const unchecked = new Set(locked.keys());
  const tree = treeDigest(root, (name, digest) => {
    assert(unchecked.delete(name), "unexpected file in verified archive set");
    assert(digest === locked.get(name), "verified archive checksum differs from the lock");
  });
  assert(unchecked.size === 0, `missing verified archives: ${unchecked.size}`);
  assert(tree.sha256 === expectedTree, "archive tree digest differs from the independent pin");
}

function verifyRegistry(root, locked) {
  const index = join(root, "index");
  assert(readdirSync(root).includes("index"), "local registry index directory is missing");
  const indexSha256 = treeDigest(index).sha256;
  const unchecked = new Set(locked.keys());
  for (const name of readdirSync(root)) {
    if (name === "index") continue;
    assert(unchecked.delete(name), "unexpected file in local registry root");
    assert(hashFile(plain(root, [name], "file")) === locked.get(name), "local registry archive checksum differs from the lock");
  }
  assert(unchecked.size === 0, `missing local registry archives: ${unchecked.size}`);
  return indexSha256;
}

function verifyResolution(metadata, manifest, cargoHome, locked) {
  const root = metadata.packages.find(({ id }) => id === metadata.resolve?.root);
  assert(root?.source === null && realpathSync.native(root.manifest_path) === manifest, "Cargo did not resolve the selected root package");
  const nodes = new Set(metadata.resolve.nodes.map(({ id }) => id));
  const unpacked = realpathSync.native(join(cargoHome, "registry", "src"));
  const unchecked = new Set(locked.keys());
  for (const pkg of metadata.packages) {
    if (pkg === root) continue;
    assert(pkg.source === registrySource, "Cargo resolved an unexpected package source");
    assert(nodes.has(pkg.id) && unchecked.delete(`${pkg.name}-${pkg.version}.crate`), "Cargo resolved a package not present in the lock");
    inside(unpacked, realpathSync.native(pkg.manifest_path));
  }
  assert(unchecked.size === 0, `Cargo did not resolve all locked registry packages: ${unchecked.size}`);
}

let check = "arguments";
let run;
let workspaceExit;
let cargoExit;
try {
  const { values } = parseArgs({ options: {
    ...Object.fromEntries(["project", "archive-root", "registry", ...basePins, ...bindingPins, ...hostTools]
      .map((name) => [name, { type: "string" }])),
    "parent-deadline": { type: "boolean" },
  } });
  const supervised = values["parent-deadline"] === true;
  assert(!supervised || process.connected, "a parent deadline requires the qualification supervisor");
  const project = localPath(values.project, "directory");
  const archives = localPath(values["archive-root"], "directory");
  const registry = localPath(values.registry, "directory");
  assert(outside(archives, registry) && outside(registry, archives), "archive and local registry roots must be separate");
  const bound = [...bindingPins, ...hostTools].some((key) => Object.hasOwn(values, key));
  for (const key of bound ? [...basePins, ...bindingPins] : basePins) {
    assert(typeof values[key] === "string" && /^[a-f0-9]{64}$/.test(values[key]), `independently pinned ${key} required`);
  }

  let sourceSha256;
  if (bound) {
    check = "source";
    sourceSha256 = treeDigest(project).sha256;
    assert(sourceSha256 === values["source-sha256"], "project tree differs from the archived Git candidate");
  }
  check = "lock";
  const lock = plain(project, ["Cargo.lock"], "file");
  const manifest = realpathSync.native(plain(project, ["Cargo.toml"], "file"));
  const before = readFileSync(lock);
  const lockSha256 = sha256(before);
  assert(lockSha256 === values["lock-sha256"], "Cargo.lock differs from the independent pin");
  const locked = lockedCrates(lock, manifest);

  check = "archives";
  verifyArchives(archives, locked, values["archive-sha256"]);
  check = "registry";
  const indexSha256 = verifyRegistry(registry, locked);
  assert(!bound || indexSha256 === values["index-sha256"], "local registry index differs from the independent pin");

  let metadataTools;
  if (bound) {
    check = "metadata_tools";
    metadataTools = verifyMetadataTools(values);
  }

  check = "cargo_config";
  if (supervised) {
    const supervisorRun = localPath(process.cwd(), "directory");
    inside(join(realpathSync.native(repo), "target"), supervisorRun);
    run = join(supervisorRun, "cargo-layout");
    mkdirSync(run);
  } else {
    run = createProtectedRun(repo, "dsh-cargo-layout-gate-");
  }
  if (bound) rejectAmbientCargoConfig(run);
  const cargoHome = join(run, "cargo-home");
  mkdirSync(cargoHome);
  const config = join(run, "config.toml");
  writeFileSync(config, `[source.crates-io]\nreplace-with = "dsh-local"\n[source.dsh-local]\nlocal-registry = ${JSON.stringify(registry)}\n`);
  // Invoke from the trusted verifier, not from the selected project or registry.
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) =>
    !/^(CARGO(?:_|$)|RUSTC|RUSTDOC|RUSTFLAGS$)/i.test(key) && !(bound && /^RUSTUP/i.test(key))));
  const cargo = metadataTools?.["metadata-cargo"].path ?? "cargo";
  if (metadataTools) env.RUSTC = metadataTools["metadata-rustc"].path;
  const runCargo = (command, ...flags) => runLoggedJsonCommand(cargo, [
    "--config", config, command, "--locked", "--offline", ...flags, "--manifest-path", manifest,
  ], {
    cwd: run, timeout: supervised ? undefined : timeout, useParentDeadline: supervised,
    stem: join(run, `cargo-${command}`),
    env: { ...env, CARGO_HOME: cargoHome, CARGO_TARGET_DIR: join(run, "cargo-target"), CARGO_NET_OFFLINE: "true" },
  });

  check = "workspace";
  let located;
  try {
    located = await runCargo("locate-project", "--workspace", "--message-format", "json");
    workspaceExit = located.status;
  } catch (error) {
    if (Number.isInteger(error.status)) workspaceExit = error.status;
    throw error;
  }
  // Compare before opening anything at the returned root or asking Cargo to resolve it.
  const workspaceManifest = located.json?.root;
  assert(typeof workspaceManifest === "string" && relative(manifest, workspaceManifest) === "",
    "Cargo workspace manifest is outside the approved project root");
  assert(localPath(workspaceManifest, "file") === manifest, "Cargo workspace manifest differs from the approved project");

  check = "cargo_metadata";
  let metadata;
  try {
    assert(readFileSync(lock).equals(before), "Cargo.lock changed before Cargo metadata");
    const output = await runCargo("metadata", "--all-features", "--format-version", "1");
    cargoExit = output.status;
    metadata = output.json;
  } catch (error) {
    if (Number.isInteger(error.status)) cargoExit = error.status;
    throw error;
  } finally {
    const previous = check;
    check = "lock_stability";
    assert(readFileSync(lock).equals(before), "Cargo.lock bytes changed during preflight");
    check = previous;
  }
  check = "workspace_binding";
  assert(typeof metadata.workspace_root === "string" && relative(project, metadata.workspace_root) === "",
    "Cargo metadata used a workspace outside the approved project root");
  const workspaceRoot = localPath(metadata.workspace_root, "directory");
  assert(workspaceRoot === project, "Cargo metadata workspace differs from the approved project");
  const effectiveLock = plain(workspaceRoot, ["Cargo.lock"], "file");
  assert(effectiveLock === lock && readFileSync(effectiveLock).equals(before), "Cargo effective lock differs from the approved lock");

  check = "resolution";
  verifyResolution(metadata, manifest, cargoHome, locked);
  if (bound) {
    check = "source_stability";
    assert(treeDigest(project).sha256 === sourceSha256, "project tree changed during Cargo metadata");
    check = "registry_stability";
    assert(verifyRegistry(registry, locked) === indexSha256, "local registry index changed during Cargo metadata");
    check = "metadata_tools_stability";
    assert.deepEqual(verifyMetadataTools(values), metadataTools, "metadata tool paths changed during Cargo metadata");
  }
  console.log(JSON.stringify({ status: "layout_verified", ...scope, lockSha256, archiveSha256: values["archive-sha256"],
    workspaceRoot, effectiveLock: { path: effectiveLock, sha256: lockSha256 },
    sourceSha256, indexSha256, metadataTools, registryPackages: locked.size, run: relative(repo, run) }));
} catch (error) {
  const reason = error.code === "ERR_ASSERTION" ? error.message
    : error.code === "COMMAND_FAILED" ? `Cargo ${check === "workspace" ? "workspace discovery" : "offline metadata"} failed`
      : typeof error.code === "string" ? error.code : "invalid_or_unreadable_input";
  console.log(JSON.stringify({ status: "blocked", ...scope, check, reason, workspaceExit, cargoExit, run: run && relative(repo, run) }));
  process.exitCode = 1;
}
