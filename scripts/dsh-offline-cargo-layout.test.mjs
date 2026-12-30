import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  copyFileSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  writeFileSync,
} from "node:fs";
import { basename, dirname, join, normalize, relative, sep } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createProtectedRun, inside } from "../tests/fixtures/dsh-v4/io-harness.mjs";
import { sha256, treeDigest } from "./dsh-tree-digest.mjs";

const repo = fileURLToPath(new URL("..", import.meta.url));
const checker = join(repo, "scripts", "check-dsh-cargo-layout.mjs");
const rootName = "layout-fixture";
const memberName = "member";
const version = "1.0.0";
const memberDir = `${memberName}-${version}`;
const archiveName = `${memberDir}.crate`;
const registrySource = "registry+https://github.com/rust-lang/crates.io-index";
const manifest = (name) => `[package]\nname = "${name}"\nversion = "${version}"\nedition = "2021"\n`;
const memberManifest = manifest(memberName);
const makeArchive = `import io, sys, tarfile
archive, member, manifest = sys.argv[1:]
with tarfile.open(archive, "w:gz") as tar:
    for path, content in (("Cargo.toml", manifest.encode()), ("src/lib.rs", b"")):
        entry = tarfile.TarInfo(member + "/" + path)
        entry.size = len(content)
        tar.addfile(entry, io.BytesIO(content))`;
const timeout = 30_000;
const cargoVariables = /^(CARGO(?:_|$)|RUSTC|RUSTDOC|RUSTFLAGS$)/i;

function cargoMetadata(project, scenario, registry, lock) {
  const cargoHome = join(scenario, "cargo-home");
  mkdirSync(cargoHome);
  assert.deepEqual(readdirSync(cargoHome), []);
  const config = join(scenario, "config.toml");
  writeFileSync(config, `[source.crates-io]
replace-with = "fixture"

[source.fixture]
local-registry = ${JSON.stringify(registry)}
`);

  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) =>
    !cargoVariables.test(key),
  ));
  const result = spawnSync("cargo", [
    "--config", config, "metadata", "--offline", "--locked", "--format-version", "1",
  ], {
    cwd: project,
    env: { ...env, CARGO_HOME: cargoHome, LC_ALL: "C" },
    encoding: "utf8",
    timeout,
    windowsHide: true,
  });
  assert.deepEqual(readFileSync(join(project, "Cargo.lock")), lock);
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  assert(Number.isInteger(result.status));
  return { result, cargoHome };
}

function writeProject(project, lock) {
  mkdirSync(join(project, "src"), { recursive: true });
  writeFileSync(join(project, "Cargo.toml"), `${manifest(rootName)}
[dependencies]
${memberName} = "=${version}"
`);
  writeFileSync(join(project, "src", "lib.rs"), "");
  writeFileSync(join(project, "Cargo.lock"), lock);
}

function blocked({ result, output }, check) {
  assert.equal(result.status, 1, JSON.stringify(output));
  assert.equal(output.status, "blocked");
  assert.equal(output.check, check, JSON.stringify(output));
  assert.match(output.reason, /\S/);
  if (check === "cargo_metadata") {
    assert(Number.isInteger(output.cargoExit) && output.cargoExit !== 0, JSON.stringify(output));
  } else {
    assert.equal(output.cargoExit, undefined, JSON.stringify(output));
  }
}

test("Cargo offline metadata distinguishes raw archives from a local registry", async (t) => {
  const run = createProtectedRun(repo, "dsh-offline-cargo-layout-");
  const project = join(run, "project");
  const archiveOnly = join(run, "archive-only");
  const localRegistry = join(run, "local-registry");
  const rawRegistry = join(archiveOnly, "registry");
  const indexedRegistry = join(localRegistry, "registry");
  const rawArchive = join(rawRegistry, archiveName);
  const indexedArchive = join(indexedRegistry, archiveName);
  mkdirSync(rawRegistry, { recursive: true });
  mkdirSync(indexedRegistry, { recursive: true });

  const python = spawnSync("uv", [
    "--no-config", "run", "--offline", "--no-project", "--no-python-downloads",
    "python", "-I", "-c", makeArchive, rawArchive, memberDir, memberManifest,
  ], {
    cwd: run,
    env: { ...process.env, UV_CACHE_DIR: join(run, "uv-cache") },
    encoding: "utf8",
    timeout,
    windowsHide: true,
  });
  assert.ifError(python.error);
  assert.equal(python.status, 0, python.stderr);
  copyFileSync(rawArchive, indexedArchive);
  const archive = readFileSync(rawArchive);
  assert.deepEqual(readFileSync(indexedArchive), archive);
  const checksum = sha256(archive);
  const indexRecord = {
    name: memberName, vers: version, deps: [], cksum: checksum, features: {}, yanked: false,
  };
  function writeIndexEntry(registry, record) {
    // Cargo's index stores four-or-more-character names as <first two>/<next two>/<name>.
    const entry = join(registry, "index", memberName.slice(0, 2), memberName.slice(2, 4), memberName);
    mkdirSync(dirname(entry), { recursive: true });
    writeFileSync(entry, `${JSON.stringify(record)}\n`);
  }

  const lock = Buffer.from(`version = 4

[[package]]
name = "${rootName}"
version = "${version}"
dependencies = ["${memberName}"]

[[package]]
name = "${memberName}"
version = "${version}"
source = "${registrySource}"
checksum = "${checksum}"
`);
  writeProject(project, lock);

  await t.test("archive-only source replacement fails because the index is missing", (t) => {
    assert.deepEqual(readdirSync(rawRegistry), [archiveName]);
    const { result } = cargoMetadata(project, archiveOnly, rawRegistry, lock);
    assert.equal(result.status, 101, result.stderr);
    assert.match(result.stderr, /failed to (?:query|update) replaced source registry `crates-io`/);
    const indexError = result.stderr.match(/^\s*(local registry index path is not a directory): (.+)$/m);
    assert(indexError, result.stderr);
    assert.equal(normalize(indexError[2]), join(rawRegistry, "index"));
    t.diagnostic(`cargo rc=${result.status}, ${indexError[1]}, lock bytes unchanged`);
  });

  writeIndexEntry(indexedRegistry, indexRecord);
  await t.test("indexed local registry resolves and unpacks the same locked archive", (t) => {
    const { result, cargoHome } = cargoMetadata(project, localRegistry, indexedRegistry, lock);
    assert.equal(result.status, 0, result.stderr);
    const metadata = JSON.parse(result.stdout);
    const member = metadata.packages.find(({ name }) => name === memberName);
    assert(member, "metadata omitted the synthetic registry dependency");
    assert.equal(member.version, version);
    assert.equal(member.source, registrySource);
    const rootNode = metadata.resolve.nodes.find(({ id }) => id === metadata.resolve.root);
    assert.deepEqual(rootNode?.dependencies, [member.id]);

    const unpacked = realpathSync(member.manifest_path);
    inside(realpathSync(join(cargoHome, "registry", "src")), unpacked);
    assert.equal(basename(dirname(unpacked)), memberDir);
    assert.equal(basename(unpacked), "Cargo.toml");
    assert.equal(readFileSync(unpacked, "utf8"), memberManifest);
    const library = member.targets.find(({ kind }) => kind.includes("lib"));
    assert(library, "metadata omitted the synthetic library target");
    const libraryPath = realpathSync(library.src_path);
    assert.equal(libraryPath, join(dirname(unpacked), "src", "lib.rs"));
    assert.equal(readFileSync(libraryPath).length, 0);
    t.diagnostic(`cargo rc=${result.status}, ${relative(run, unpacked).split(sep).join("/")}, lock bytes unchanged`);
  });

  await t.test("layout CLI checks the pinned archives and Cargo's local registry", async (t) => {
    const callerCargoHome = join(run, "caller-cargo-home");
    const temp = join(run, "tmp");
    mkdirSync(callerCargoHome);
    mkdirSync(temp);
    const closedProxy = "http://127.0.0.1:1";
    const overrides = {
      CARGO_HOME: callerCargoHome, LC_ALL: "C",
      UV_CACHE_DIR: join(run, "uv-cache"), UV_OFFLINE: "1", UV_NO_PYTHON_DOWNLOADS: "1",
      TMPDIR: temp, TMP: temp, TEMP: temp,
      HTTP_PROXY: closedProxy, HTTPS_PROXY: closedProxy, ALL_PROXY: closedProxy, NO_PROXY: "",
    };
    const env = Object.fromEntries(Object.entries(process.env).filter(([key]) =>
      !cargoVariables.test(key) && !Object.hasOwn(overrides, key.toUpperCase()),
    ));
    function checkLayout({ inputProject = project, archiveRoot = rawRegistry, registry = indexedRegistry,
      lockSha256, archiveSha256 } = {}) {
      const lockPath = join(inputProject, "Cargo.lock");
      const before = readFileSync(lockPath);
      const result = spawnSync(process.execPath, [checker,
        "--project", inputProject, "--archive-root", archiveRoot, "--registry", registry,
        "--lock-sha256", lockSha256 ?? sha256(before),
        "--archive-sha256", archiveSha256 ?? treeDigest(archiveRoot).sha256,
      ], {
        cwd: run,
        env: { ...env, ...overrides },
        encoding: "utf8",
        timeout: 90_000,
        windowsHide: true,
      });
      assert.deepEqual(readFileSync(lockPath), before);
      assert.deepEqual(readdirSync(callerCargoHome), []);
      assert.ifError(result.error);
      assert.equal(result.signal, null);
      assert.match(result.stdout, /\S/, result.stderr);
      const output = JSON.parse(result.stdout);
      assert.equal(output.build, "not_run");
      assert.equal(output.matrix, "not_run");
      if (output.run) {
        const evidence = join(repo, output.run);
        inside(join(repo, "target"), evidence);
        const record = JSON.parse(readFileSync(join(evidence, "cargo-metadata.json"), "utf8"));
        for (const arg of ["metadata", "--offline", "--locked"]) assert(record.args.includes(arg));
        assert.equal(record.rc, output.status === "layout_verified" ? 0 : output.cargoExit);
      }
      return { result, output };
    }

    await t.test("accepts the pinned archive set and complete local registry", () => {
      const { result, output } = checkLayout();
      assert.equal(result.status, 0, JSON.stringify(output));
      assert.equal(output.status, "layout_verified");
      assert.equal(output.registryPackages, 1);
      assert.equal(output.lockSha256, sha256(lock));
      assert.equal(output.archiveSha256, treeDigest(rawRegistry).sha256);
    });

    await t.test("blocks a wrong Cargo.lock pin at lock", () => {
      blocked(checkLayout({ lockSha256: sha256("") }), "lock");
    });

    await t.test("blocks a pinned lock with a non-crates.io source at lock", () => {
      const foreignProject = join(run, "foreign-source-project");
      const foreignLock = lock.toString().replace(registrySource, "registry+https://example.invalid/index");
      writeProject(foreignProject, foreignLock);
      blocked(checkLayout({ inputProject: foreignProject }), "lock");
    });

    await t.test("Cargo refuses to rewrite the pinned lock for a changed manifest", () => {
      const changed = join(run, "changed-manifest-project");
      writeProject(changed, lock);
      writeFileSync(join(changed, "Cargo.toml"), manifest(rootName));
      const checked = checkLayout({ inputProject: changed });
      blocked(checked, "cargo_metadata");
      const stderr = readFileSync(join(repo, checked.output.run, "cargo-metadata.stderr.log"), "utf8");
      assert.match(stderr, /(?:cannot update the lock file|needs to be updated).*--locked/);
    });

    await t.test("blocks a wrong archive tree pin at archives", () => {
      blocked(checkLayout({ archiveSha256: sha256("") }), "archives");
    });

    const corruptArchive = Buffer.concat([archive, Buffer.from("corrupt")]);
    for (const [name, contents] of [["missing", null], ["corrupt", corruptArchive]]) {
      await t.test(`blocks a ${name} source archive at archives even with a matching tree pin`, () => {
        const archiveRoot = join(run, `${name}-source-archive`);
        mkdirSync(archiveRoot);
        if (contents) writeFileSync(join(archiveRoot, archiveName), contents);
        blocked(checkLayout({ archiveRoot }), "archives");
      });

      await t.test(`blocks a ${name} local registry archive at registry`, () => {
        const registry = join(run, `${name}-registry-archive`);
        writeIndexEntry(registry, indexRecord);
        if (contents) writeFileSync(join(registry, archiveName), contents);
        blocked(checkLayout({ registry }), "registry");
      });
    }

    await t.test("blocks a local registry with no index directory at registry", () => {
      const registry = join(run, "no-index-registry");
      mkdirSync(registry);
      copyFileSync(rawArchive, join(registry, archiveName));
      blocked(checkLayout({ registry }), "registry");
    });

    const incompleteIndexes = [
      ["missing-member", null],
      ["invalid-member", { name: memberName }],
      ["wrong-version", { ...indexRecord, vers: "2.0.0" }],
    ];
    for (const [name, record] of incompleteIndexes) {
      await t.test(`Cargo fails offline for ${name} and leaves Cargo.lock unchanged`, () => {
        const registry = join(run, `${name}-registry`);
        mkdirSync(join(registry, "index"), { recursive: true });
        copyFileSync(rawArchive, join(registry, archiveName));
        if (record) writeIndexEntry(registry, record);
        blocked(checkLayout({ registry }), "cargo_metadata");
      });
    }
  });
});
