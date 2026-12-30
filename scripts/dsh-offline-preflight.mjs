import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { join, relative } from "node:path";
import { parseArgs } from "node:util";
import { createProtectedRun, runLoggedJsonCommand } from "../tests/fixtures/dsh-v4/io-harness.mjs";
import { localPath, outside, plain } from "./dsh-offline-paths.mjs";
import { hashFile, sha256 } from "./dsh-tree-digest.mjs";

const inputs = ["bundle", "manifest", "manifest-sha256", "commit", "target", "registry", "metadata-cargo", "metadata-rustc"];
const scope = { build: "not_run", matrix: "not_run" };
const timeout = 5 * 60_000;

function requireDigest(digest, label) {
  assert(typeof digest === "string" && /^[a-f0-9]{64}$/.test(digest), `missing or invalid SHA-256: ${label}`);
}

function checkReceipt(receipt, required) {
  for (const [field, expected] of Object.entries(required)) {
    assert(receipt?.[field] === expected, `validator receipt differs at ${field}`);
  }
}

export async function runOfflinePreflight(repo, args) {
  let check = "arguments";
  let run;
  let outcome;
  try {
    const { values } = parseArgs({ args, options: {
      "offline-preflight": { type: "boolean" },
      ...Object.fromEntries(inputs.map((key) => [`offline-${key}`, { type: "string" }])),
    } });
    assert(values["offline-preflight"], "offline inputs require --offline-preflight");
    const input = Object.fromEntries(inputs.map((key) => {
      const value = values[`offline-${key}`];
      assert(value, `missing --offline-${key}`);
      return [key, value];
    }));
    const pin = input["manifest-sha256"];
    requireDigest(pin, "independent manifest pin");
    assert(/^[a-f0-9]{40}$/.test(input.commit), "explicit full candidate commit required");
    assert(/^[a-z0-9_]+(?:-[a-z0-9_]+)+$/.test(input.target), "explicit target triple required");

    check = "inputs";
    const bundle = localPath(input.bundle, "directory");
    const registry = localPath(input.registry, "directory");
    assert(outside(bundle, registry) && outside(registry, bundle), "bundle and registry must be separate");
    const manifest = localPath(input.manifest, "file");
    assert(outside(bundle, manifest) && outside(registry, manifest), "expected manifest must be outside the bundle and registry");

    check = "expected_manifest";
    const bytes = readFileSync(manifest);
    assert(sha256(bytes) === pin, "expected manifest differs from independent pin");
    const expected = JSON.parse(bytes);
    assert(expected.schemaVersion === 3, "unsupported preflight manifest schema");
    assert(expected.commit === input.commit && expected.target === input.target, "expected manifest candidate or target differs");
    requireDigest(expected.indexSha256, "local registry index");
    for (const role of ["node", "cargo", "rustc"]) requireDigest(expected.metadataTools?.[role], `host metadata ${role}`);

    check = "metadata_tools";
    const node = localPath(process.execPath, "file");
    const cargo = localPath(input["metadata-cargo"], "file");
    const rustc = localPath(input["metadata-rustc"], "file");
    for (const path of [node, cargo, rustc]) {
      assert(outside(bundle, path) && outside(registry, path), "metadata tools must be outside the supplied material directories");
    }
    assert(hashFile(node) === expected.metadataTools.node, "host Node executable differs from the independent pin");

    run = createProtectedRun(repo, "dsh-offline-preflight-");
    const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !/^NODE_/i.test(key)));
    const runVerifier = async (script, parameters, name, superviseChildren = false) => {
      const output = await runLoggedJsonCommand(node, [join(repo, "scripts", script), ...parameters], {
        cwd: run, timeout, env, stem: join(run, name), superviseChildren,
      });
      return output.json;
    };

    check = "archive";
    const archive = await runVerifier("check-dsh-offline-closure.mjs", [
      "--root", bundle, "--manifest", manifest, "--manifest-sha256", pin,
      "--commit", input.commit, "--target", input.target,
    ], "archive");
    checkReceipt(archive, {
      status: "archive_only", matrix: scope.matrix, expectedManifestSha256: pin,
      commit: expected.commit, target: expected.target, lockSha256: expected.lockSha256,
      candidateManifestSha256: expected.candidateManifestSha256,
      archiveSha256: expected.cargoSha256, toolchainSha256: expected.toolchainSha256,
    });
    requireDigest(archive.sourceSha256, "verified Git source tree");
    assert(archive.cargo?.offlineBuildReady === false, "unexpected archive build status");

    check = "layout";
    const project = localPath(join(bundle, "source"), "directory");
    const layout = await runVerifier("check-dsh-cargo-layout.mjs", [
      "--parent-deadline", "--project", project, "--archive-root", join(bundle, "cargo"), "--registry", registry,
      "--source-sha256", archive.sourceSha256, "--lock-sha256", archive.lockSha256,
      "--archive-sha256", archive.archiveSha256, "--index-sha256", expected.indexSha256,
      "--metadata-cargo", cargo, "--metadata-cargo-sha256", expected.metadataTools.cargo,
      "--metadata-rustc", rustc, "--metadata-rustc-sha256", expected.metadataTools.rustc,
    ], "layout", true);
    checkReceipt(layout, {
      status: "layout_verified", ...scope, workspaceRoot: project, sourceSha256: archive.sourceSha256,
      lockSha256: archive.lockSha256, archiveSha256: archive.archiveSha256,
      indexSha256: expected.indexSha256, registryPackages: archive.cargo.verifiedArchives,
    });
    const effectiveLock = plain(project, ["Cargo.lock"], "file");
    checkReceipt(layout.effectiveLock, { path: effectiveLock, sha256: archive.lockSha256 });
    assert(hashFile(effectiveLock) === archive.lockSha256, "effective Cargo.lock changed during preflight");
    checkReceipt(layout.metadataTools?.["metadata-cargo"], { path: cargo, sha256: expected.metadataTools.cargo });
    checkReceipt(layout.metadataTools?.["metadata-rustc"], { path: rustc, sha256: expected.metadataTools.rustc });
    assert(hashFile(node) === expected.metadataTools.node, "host Node executable changed during preflight");

    outcome = { status: "offline_inputs_bound", ...scope, archive, layout, metadataNodeSha256: expected.metadataTools.node };
  } catch (error) {
    const reason = error.code === "ERR_ASSERTION" && error.message ? error.message
      : typeof error.code === "string" ? error.code : "invalid_or_unreadable_input";
    outcome = { status: "blocked", ...scope, check, reason };
  }
  if (run) {
    outcome.run = relative(repo, run);
    writeFileSync(join(run, "status.json"), JSON.stringify(outcome, null, 2), { flag: "wx" });
  }
  console.log(JSON.stringify(outcome));
  return outcome.status === "offline_inputs_bound" ? 0 : 1;
}
