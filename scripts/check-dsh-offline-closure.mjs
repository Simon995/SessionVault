#!/usr/bin/env node
/** 只比对事先钉定的离线材料，不执行其中的工具，也不推断矩阵通过。 */
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { dirname, isAbsolute, join, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { loadDshInstallation, SUPPORTED_DSH_VERSIONS } from "./dsh-installed.mjs";
import { decodePathBytes, digestEntries, hashFile, sha256, treeDigest, walkPlainFiles } from "./dsh-tree-digest.mjs";
import { dshV4UsageEntries } from "./dsh-v4-usage-entries.mjs";
import { localPath, outside, plain } from "./dsh-offline-paths.mjs";

const repo = fileURLToPath(new URL("..", import.meta.url));
const toolNames = ["git", "cc", "rustc", "cargo", "rustfmt", "clippy", "node", "uv", "python", "zstandard"];
// Direct entries used by qualification (including its embedded reader and fixture peer).
const sdkEntries = ["dsh-session", "dsh-session-format-v3-to-v4", "dsh-session-persistence-jsonl",
  "dsh-token-meter", "dsh-llm", "dsh-llm/assistant-stream", "cordis"];
const packageNames = [...new Set(sdkEntries.map((id) => id.split("/")[0]))];
const readJson = (file) => JSON.parse(readFileSync(file, "utf8"));
const sha = (value, name) => assert(typeof value === "string" && /^[a-f0-9]{64}$/.test(value), `missing or invalid expected SHA-256: ${name}`);
const equal = (actual, expected, message) => assert(actual === expected, message);
const text = (value) => typeof value === "string" && value.trim() === value && value.length > 0;

function git(...args) {
  return decodePathBytes(execFileSync("git", ["--no-replace-objects", ...args], {
    cwd: repo,
    env: { ...process.env, GIT_NO_LAZY_FETCH: "1", GIT_OPTIONAL_LOCKS: "0" },
    stdio: ["ignore", "pipe", "ignore"],
    timeout: 15_000,
  }));
}

function verifySource(root, commit) {
  equal(git("rev-parse", "--verify", `${commit}^{commit}`).trim(), commit, "candidate is not the expected commit");
  const entries = new Map();
  for (const record of git("ls-tree", "-rz", "--full-tree", commit).split("\0").filter(Boolean)) {
    const match = /^(100644|100755) blob ([a-f0-9]{40})\t([^\n\r\t]+)$/.exec(record);
    assert(match, "candidate Git tree contains an unsupported entry");
    entries.set(match[3], match[2]);
  }
  const verified = [];
  walkPlainFiles(root, (name, path) => {
    assert(entries.has(name), "untracked or duplicate file in source tree");
    const bytes = readFileSync(path);
    const oid = createHash("sha1").update(`blob ${bytes.length}\0`).update(bytes).digest("hex");
    equal(oid, entries.get(name), "source file differs from candidate Git blob");
    entries.delete(name);
    verified.push([name, sha256(bytes)]);
  });
  equal(entries.size, 0, "source tree is missing tracked files");
  return digestEntries(verified);
}

function inspectPython(script, ...args) {
  // Only the host's trusted tools and checked-in inspector run. Do not run from the supplied tree.
  return spawnSync("uv", ["--no-config", "run", "--offline", "--no-project", "--no-python-downloads",
    "python", "-I", join(repo, "scripts", script), ...args], {
    cwd: repo, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"], timeout: 30_000,
  });
}

function verifyCargo(root, source, lock) {
  const project = plain(source, ["Cargo.toml"], "file");
  const result = inspectPython("dsh-offline-cargo-lock.py", lock, project);
  assert(result.status === 0, "could not confirm Cargo.lock registry requirements");
  const remaining = new Map(Object.entries(JSON.parse(result.stdout)));
  const tree = treeDigest(root, (name, digest) => {
    assert(remaining.has(name), "unexpected Cargo material; expected only locked .crate archives");
    equal(digest, remaining.get(name), "Cargo archive checksum differs from Cargo.lock");
    remaining.delete(name);
  });
  assert(remaining.size === 0, `missing locked Cargo archives: ${remaining.size}`);
  return tree;
}

function verifySdkFile(root, path, entry) {
  const inside = relative(root, path);
  const parts = inside.split(sep);
  assert(isAbsolute(path) && !isAbsolute(inside) && parts[0] && parts[0] !== ".." && /\.(?:js|mjs|cjs)$/.test(path),
    `SDK entry outside its package or not JavaScript: ${entry}`);
  try {
    plain(root, parts, "file");
  } catch {
    assert.fail(`SDK entry missing or not a plain file: ${entry}`);
  }
}

function verifySdkEntries(installation, packages) {
  for (const entry of sdkEntries) {
    const name = entry.split("/")[0];
    let path;
    try {
      path = installation.require.resolve(`@deepseek-ai/${entry}`);
    } catch {
      assert.fail(`SDK entry does not resolve: ${entry}`);
    }
    const root = packages.get(name);
    verifySdkFile(root, path, entry);
    if (entry === "dsh-token-meter") {
      for (const file of Object.values(dshV4UsageEntries(path))) {
        verifySdkFile(root, file, `${entry}/${relative(dirname(path), file).split(sep).join("/")}`);
      }
    }
  }
}

let check = "arguments";
try {
  const { values } = parseArgs({ options: {
    root: { type: "string" }, manifest: { type: "string" }, "manifest-sha256": { type: "string" },
    commit: { type: "string" }, target: { type: "string" },
  } });
  assert(typeof values.commit === "string" && /^[a-f0-9]{40}$/.test(values.commit), "explicit full candidate commit required");
  assert(typeof values.target === "string" && /^[a-z0-9_]+(?:-[a-z0-9_]+)+$/.test(values.target), "explicit target triple required");
  sha(values["manifest-sha256"], "independently pinned manifest");

  check = "bundle_root";
  const root = localPath(values.root, "directory");
  check = "expected_manifest";
  const manifestPath = localPath(values.manifest, "file");
  assert(outside(root, manifestPath), "expected manifest must be outside the bundle");
  const manifestBytes = readFileSync(manifestPath);
  const expectedManifestSha256 = sha256(manifestBytes);
  equal(expectedManifestSha256, values["manifest-sha256"], "expected manifest digest differs from independent pin");
  const expected = JSON.parse(manifestBytes.toString("utf8"));
  equal(expected.schemaVersion, 3, "unsupported preflight manifest schema");
  equal(expected.commit, values.commit, "manifest is for a different candidate commit");
  equal(expected.target, values.target, "manifest is for a different target triple");
  for (const key of ["lockSha256", "candidateManifestSha256", "toolchainSha256", "cargoSha256"]) sha(expected[key], key);
  const identities = new Set();
  for (const name of toolNames) {
    const tool = expected.tools?.[name];
    assert(text(tool?.version), `missing expected version: ${name}`);
    sha(tool.sha256, `tool identity: ${name}`);
    assert(!identities.has(tool.sha256), "tool identity digest reused across roles");
    identities.add(tool.sha256);
  }
  for (const version of SUPPORTED_DSH_VERSIONS) {
    sha(expected.sdk?.[version]?.installationSha256, `${version} installation`);
    sha(expected.sdk?.[version]?.packageSha256, `${version} package`);
  }

  check = "candidate_manifest";
  equal(hashFile(plain(root, ["candidate.json"], "file")), expected.candidateManifestSha256, "candidate manifest digest mismatch");
  check = "cargo_lock";
  const source = plain(root, ["source"], "directory");
  const lock = plain(source, ["Cargo.lock"], "file");
  equal(hashFile(lock), expected.lockSha256, "Cargo.lock digest mismatch");
  check = "source_tree";
  const sourceSha256 = verifySource(source, values.commit);

  check = "toolchain";
  const tools = plain(root, ["toolchain"], "directory");
  const receipt = readJson(plain(tools, ["receipt.json"], "file"));
  equal(receipt.target, values.target, "toolchain receipt target mismatch");
  const artifacts = toolNames.map((name) => {
    const observed = receipt.tools?.[name];
    equal(observed?.version, expected.tools[name].version, `toolchain version mismatch: ${name}`);
    assert(text(observed.path), `missing toolchain artifact path: ${name}`);
    return { name, path: observed.path, absolute: plain(tools, observed.path.split("/"), "file") };
  });
  const artifactDigests = new Map(artifacts.map(({ path }) => [path, null]));
  const toolTree = treeDigest(tools, (name, digest) => {
    if (artifactDigests.has(name)) artifactDigests.set(name, digest);
  });
  equal(toolTree.sha256, expected.toolchainSha256, "toolchain tree digest mismatch");
  for (const { name, path } of artifacts) {
    equal(artifactDigests.get(path), expected.tools[name].sha256, `tool artifact differs from pinned identity: ${name}`);
  }
  const toolArgs = artifacts.flatMap(({ name, absolute }) => [name, absolute]);
  const toolCheck = inspectPython("dsh-offline-toolcheck.py", values.target, ...toolArgs);
  if (toolCheck.status !== 0) {
    const failed = toolCheck.stdout?.trim();
    assert.fail(toolNames.includes(failed) ? `cannot confirm tool artifact format and target: ${failed}`
      : "unsupported target or could not inspect tool artifacts");
  }
  check = "cargo_dependencies";
  const cargo = verifyCargo(plain(root, ["cargo"], "directory"), source, lock);
  equal(cargo.sha256, expected.cargoSha256, "Cargo dependency tree digest mismatch");

  const sdk = {};
  for (const version of SUPPORTED_DSH_VERSIONS) {
    check = `sdk:${version}`;
    const installationRoot = plain(root, ["sdk", version], "directory");
    const scope = ["node_modules", "@deepseek-ai"];
    const anchor = plain(installationRoot, [...scope, "dsh", "package.json"], "file");
    // Reuse the accepted-version/name/physical-anchor checks without loading any SDK code.
    let installation;
    try {
      installation = loadDshInstallation(anchor);
    } catch {
      assert.fail("invalid SDK installation anchor");
    }
    equal(installation.version, version, "SDK anchor version mismatch");
    const packages = new Map(packageNames.map((name) => {
      const manifestPath = plain(installationRoot, [...scope, name, "package.json"], "file");
      equal(readJson(manifestPath).name, `@deepseek-ai/${name}`, "SDK companion package name mismatch");
      return [name, dirname(manifestPath)];
    }));
    const packageTree = treeDigest(dirname(installation.anchor));
    equal(packageTree.sha256, expected.sdk[version].packageSha256, "SDK package tree digest mismatch");
    const installationTree = treeDigest(installationRoot);
    equal(installationTree.sha256, expected.sdk[version].installationSha256, "SDK installation tree digest mismatch");
    verifySdkEntries(installation, packages);
    sdk[version] = { packageTree, installationTree };
  }
  console.log(JSON.stringify({ status: "archive_only", commit: values.commit, target: values.target,
    expectedManifestSha256, sourceSha256, lockSha256: expected.lockSha256, candidateManifestSha256: expected.candidateManifestSha256,
    archiveSha256: cargo.sha256, toolchainSha256: toolTree.sha256,
    cargo: { verifiedArchives: cargo.files, offlineBuildReady: false }, sdk, matrix: "not_run" }));
} catch (error) {
  const reason = error.code === "ERR_ASSERTION" && error.message ? error.message
    : typeof error.code === "string" ? error.code : "invalid_or_unreadable_input";
  // 不输出底层异常中的绝对路径或 manifest 内容。
  console.log(JSON.stringify({ status: "blocked", check, reason, matrix: "not_run" }));
  process.exitCode = 1;
}
