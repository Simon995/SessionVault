/** 只用固定 Git 归档和合成包；任何 SDK 或工具都不应被执行。 */
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import {
  accessSync,
  constants as fsConstants,
  copyFileSync,
  chmodSync,
  lstatSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  renameSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { delimiter, dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { createProtectedRun, runLoggedJsonCommand } from "../tests/fixtures/dsh-v4/io-harness.mjs";
import { localPath } from "./dsh-offline-paths.mjs";
import { hashFile, sha256, treeDigest } from "./dsh-tree-digest.mjs";

const repo = fileURLToPath(new URL("..", import.meta.url));
const candidateCommit = "6247494ddb771f11ff89b81355a2806457e9980d";
const target = "x86_64-unknown-linux-gnu";
const versions = ["0.2.1-rc.5", "0.2.2-rc.1", "0.2.2-rc.2"];
const TEST_ROOT_ENV = "SVAULT_DSH_OFFLINE_TEST_ROOT";
const HOST_CARGO_ENV = "SVAULT_DSH_OFFLINE_CARGO";
const HOST_RUSTC_ENV = "SVAULT_DSH_OFFLINE_RUSTC";
const REQUIRE_CANDIDATE_ENV = "SVAULT_DSH_OFFLINE_REQUIRE_CANDIDATE";
const HOST_LOOKUP_TIMEOUT_MS = 15_000;

function findAmbientCargoConfig(start) {
  for (let dir = start; ; dir = dirname(dir)) {
    for (const name of ["config", "config.toml"]) {
      const config = join(dir, ".cargo", name);
      if (lstatSync(config, { throwIfNoEntry: false })) return config;
    }
    if (dirname(dir) === dir) break;
  }
  return null;
}

function createFixtureRun(configuredRoot = process.env[TEST_ROOT_ENV]) {
  if (configuredRoot === undefined || configuredRoot === "") {
    return createProtectedRun(repo, "dsh-offline-test-");
  }
  const isolatedRoot = localPath(configuredRoot, "directory");
  const ambient = findAmbientCargoConfig(isolatedRoot);
  assert(!ambient, "isolated fixture root has ambient Cargo configuration in its directory chain");
  const created = createProtectedRun(isolatedRoot, "dsh-offline-test-");
  assert(!findAmbientCargoConfig(created), "created isolated fixture run has ambient Cargo configuration");
  return created;
}

function getEnvInsensitive(sourceEnv, targetKey) {
  const upper = targetKey.toUpperCase();
  const entry = Object.entries(sourceEnv).find(([key]) => key.toUpperCase() === upper);
  return entry?.[1];
}

function findExecutableInPath(role, pathValue) {
  const names = process.platform === "win32" ? [`${role}.exe`, role] : [role];
  for (const dir of (pathValue ?? "").split(delimiter).filter(Boolean)) {
    for (const name of names) {
      const candidate = join(dir, name);
      try {
        accessSync(candidate, process.platform === "win32" ? fsConstants.F_OK : fsConstants.X_OK);
        const resolved = realpathSync.native(candidate);
        if (lstatSync(resolved).isFile()) return localPath(resolved, "file");
      } catch {}
    }
  }
  return null;
}

function resolveHostToolchains(sourceEnv = process.env, {
  lookupTimeout = HOST_LOOKUP_TIMEOUT_MS,
  rustupExe = "rustup",
  rustupArgs = (role) => ["which", role],
} = {}) {
  const explicitCargo = sourceEnv[HOST_CARGO_ENV];
  const explicitRustc = sourceEnv[HOST_RUSTC_ENV];
  const hasCargo = explicitCargo !== undefined && explicitCargo !== "";
  const hasRustc = explicitRustc !== undefined && explicitRustc !== "";
  if (hasCargo || hasRustc) {
    assert(hasCargo && hasRustc, `${HOST_CARGO_ENV} and ${HOST_RUSTC_ENV} must both be set`);
    return {
      cargo: localPath(explicitCargo, "file"),
      rustc: localPath(explicitRustc, "file"),
    };
  }
  const lookupEnv = {
    ...Object.fromEntries(Object.entries(sourceEnv).filter(([key]) => !/^RUSTUP_AUTO_INSTALL$/i.test(key))),
    RUSTUP_AUTO_INSTALL: "0",
  };
  return Object.fromEntries(["cargo", "rustc"].map((role) => {
    const result = spawnSync(rustupExe, rustupArgs(role), {
      cwd: repo,
      env: lookupEnv,
      encoding: "utf8",
      timeout: lookupTimeout,
      windowsHide: true,
    });
    if (!result.error && result.status === 0 && result.signal === null) {
      const resolved = result.stdout.trim();
      assert(resolved, `rustup returned an empty path for ${role}`);
      return [role, localPath(realpathSync.native(resolved), "file")];
    }
    if (result.error?.code === "ENOENT") {
      const fromPath = findExecutableInPath(role, getEnvInsensitive(sourceEnv, "PATH"));
      assert(fromPath, `could not locate host ${role} without rustup; set ${HOST_CARGO_ENV} and ${HOST_RUSTC_ENV}`);
      return [role, fromPath];
    }
    const detail = result.error?.code ?? `rc=${result.status}${result.signal ? `, signal=${result.signal}` : ""}`;
    assert.fail(`host ${role} lookup via rustup failed (${detail}); set ${HOST_CARGO_ENV} and ${HOST_RUSTC_ENV}`);
  }));
}

function inspectGitCandidate(repoDir, commitHash) {
  const gitEnv = { ...process.env, GIT_NO_LAZY_FETCH: "1", GIT_OPTIONAL_LOCKS: "0" };
  const exists = spawnSync("git", ["--no-replace-objects", "rev-parse", "--verify", "--quiet", `${commitHash}^{commit}`], {
    cwd: repoDir,
    env: gitEnv,
    encoding: "utf8",
    timeout: 15_000,
    windowsHide: true,
  });
  assert.ifError(exists.error);
  assert.equal(exists.signal, null);
  if (exists.status === 0 && exists.stdout.trim() === commitHash) {
    return { present: true, shallow: false };
  }
  const shallow = spawnSync("git", ["rev-parse", "--is-shallow-repository"], {
    cwd: repoDir,
    env: gitEnv,
    encoding: "utf8",
    timeout: 15_000,
    windowsHide: true,
  });
  assert.ifError(shallow.error);
  assert.equal(shallow.signal, null);
  assert.equal(shallow.status, 0, shallow.stderr);
  return { present: false, shallow: shallow.stdout.trim() === "true" };
}

const run = createFixtureRun();
const bundle = join(run, "bundle");
const manifest = join(run, "expected.json");
const source = join(bundle, "source");
const checker = "scripts/check-dsh-offline-closure.mjs";
const fixtureRepo = join(run, "git-fixture");

function write(path, value) {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, typeof value === "string" || Buffer.isBuffer(value) ? value : JSON.stringify(value));
}

const candidate = join(bundle, "candidate.json");
const lock = join(source, "Cargo.lock");
const tools = join(bundle, "toolchain");
const receipt = join(tools, "receipt.json");
const cargo = join(bundle, "cargo");
const installRoot = (version) => join(bundle, "sdk", version);
const packageRoot = (version, name = "dsh") => join(installRoot(version), "node_modules", "@deepseek-ai", name);
const anchor = (version, name) => join(packageRoot(version, name), "package.json");
const observed = { target, tools: {} };
write(candidate, { synthetic: true });

// Header-only ELF fixture: no executable instructions, no execute permission required.
function elf(type = 2) {
  const bytes = Buffer.alloc(120);
  bytes.set([0x7f, 0x45, 0x4c, 0x46, 2, 1, 1]);
  bytes.writeUInt16LE(type, 16);
  bytes.writeUInt16LE(62, 18);
  bytes.writeUInt32LE(1, 20);
  bytes.writeBigUInt64LE(type === 2 ? 0x400077n : 0n, 24);
  bytes.writeBigUInt64LE(64n, 32);
  bytes.writeUInt16LE(64, 52);
  bytes.writeUInt16LE(56, 54);
  bytes.writeUInt16LE(1, 56);
  bytes.writeUInt32LE(1, 64);
  bytes.writeUInt32LE(5, 68);
  bytes.writeBigUInt64LE(0x400000n, 80);
  bytes.writeBigUInt64LE(120n, 96);
  bytes.writeBigUInt64LE(120n, 104);
  bytes.writeBigUInt64LE(4096n, 112);
  return bytes;
}

for (const name of ["git", "cc", "rustc", "cargo", "rustfmt", "clippy", "node", "uv", "python"]) {
  observed.tools[name] = { version: "fixture-1", path: `artifacts/${name}` };
  write(join(tools, observed.tools[name].path), Buffer.concat([elf(), Buffer.from(name)]));
}
const wheelName = "zstandard-0.0.0-cp314-cp314-manylinux_2_28_x86_64.whl";
observed.tools.zstandard = { version: "0.0.0", path: `artifacts/${wheelName}` };
const wheel = join(tools, observed.tools.zstandard.path);

function runPython(code, ...args) {
  execFileSync("uv", ["--no-config", "run", "--offline", "--no-project", "--no-python-downloads",
    "python", "-I", "-c", code, ...args], { cwd: repo });
}

function makeWheel(path, image, platform = "manylinux_2_28_x86_64", record = "standard") {
  runPython(`import base64, csv, hashlib, io, sys, zipfile
path, image, platform, record = sys.argv[1:]
dist = 'zstandard-0.0.0.dist-info'
files = {
    f'{dist}/WHEEL': ('Wheel-Version: 1.0\\nRoot-Is-Purelib: false\\nTag: cp314-cp314-' + platform + '\\n').encode(),
    f'{dist}/METADATA': b'Metadata-Version: 2.1\\nName: zstandard\\nVersion: 0.0.0\\n',
    'zstandard/backend_c.cpython-314-x86_64-linux-gnu.so': bytes.fromhex(image),
}
record_name = f'{dist}/RECORD'
if record in ('long', 'corrupt-tail'):
    files.update({f'zstandard/example-data-{index:03}.txt': b'example' for index in range(96)})
with zipfile.ZipFile(path, 'w') as archive:
    for name, data in files.items():
        archive.writestr(name, data)
    if record in ('standard', 'long', 'corrupt-tail'):
        result = io.StringIO(newline='')
        rows = csv.writer(result)
        for name, data in files.items():
            digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b'=').decode()
            rows.writerow([name, 'sha256=' + digest, len(data)])
        rows.writerow([record_name, '', ''])
        archive.writestr(record_name, result.getvalue())
    elif record == 'empty':
        archive.writestr(record_name, b'')
if record == 'corrupt-tail':
    with zipfile.ZipFile(path) as archive:
        member = archive.getinfo(record_name)
        assert member.compress_type == zipfile.ZIP_STORED and member.file_size > 8192
    with open(path, 'r+b') as stream:
        stream.seek(member.header_offset + 26)
        name_size = int.from_bytes(stream.read(2), 'little')
        extra_size = int.from_bytes(stream.read(2), 'little')
        # Keep the prefix, both ZIP headers and the CRC intact. Change one payload byte near EOF.
        stream.seek(name_size + extra_size + member.file_size - 2, io.SEEK_CUR)
        byte = stream.read(1)
        assert byte == bytes([13])
        stream.seek(-1, io.SEEK_CUR)
        stream.write(bytes([32]))`, path, image.toString("hex"), platform, record);
}
makeWheel(wheel, elf(3));
write(receipt, observed);

// Metadata can unpack and resolve these crates. Compiling the fixture or a dependency must fail.
const registry = join(run, "registry");
const index = join(registry, "index");
const indexEntry = join(index, "me", "mb", "member");
const memberVersions = ["1.0.0", "2.0.0"];
const archives = memberVersions.map((version) => `member-${version}.crate`);
const rustSource = 'compile_error!("preflight must not build");';
mkdirSync(cargo, { recursive: true });
mkdirSync(registry);
const records = memberVersions.map((version, n) => {
  const crate = join(cargo, archives[n]);
  const crateManifest = `[package]\nname = "member"\nversion = "${version}"\nedition = "2021"\n`;
  runPython(`import io, sys, tarfile
with tarfile.open(sys.argv[1], 'w:gz') as tar:
    for name, contents in (("Cargo.toml", sys.argv[3]), ("src/lib.rs", sys.argv[4])):
        data = contents.encode()
        info = tarfile.TarInfo(sys.argv[2] + '/' + name)
        info.size = len(data)
        tar.addfile(info, io.BytesIO(data))`, crate, `member-${version}`, crateManifest, rustSource);
  copyFileSync(crate, join(registry, archives[n]));
  return { name: "member", vers: version, deps: [], cksum: hashFile(crate), features: {}, yanked: false };
});
write(indexEntry, records.map((record) => JSON.stringify(record)).join("\n") + "\n");
write(lock, `version = 4\n\n[[package]]\nname = "fixture"\nversion = "0.0.0"\ndependencies = ${JSON.stringify(memberVersions.map((version) => `member ${version}`))}\n` +
  records.map(({ vers, cksum }) => `\n[[package]]\nname = "member"\nversion = "${vers}"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\nchecksum = "${cksum}"\n`).join(""));
write(join(source, "Cargo.toml"), '[package]\nname = "fixture"\nversion = "0.0.0"\nedition = "2021"\n\n[dependencies]\n' +
  memberVersions.map((version, n) => `member_${n + 1} = { package = "member", version = "=${version}" }\n`).join(""));
write(join(source, "src/lib.rs"), rustSource);
for (const name of ["Cargo.toml", "Cargo.lock", "src/lib.rs"]) write(join(fixtureRepo, name), readFileSync(join(source, name)));
const gitFixture = (...args) => execFileSync("git", ["-c", "core.autocrlf=false", ...args], {
  cwd: fixtureRepo, encoding: "utf8", env: { ...process.env, GIT_AUTHOR_NAME: "fixture", GIT_AUTHOR_EMAIL: "fixture@example.com",
    GIT_COMMITTER_NAME: "fixture", GIT_COMMITTER_EMAIL: "fixture@example.com",
    GIT_AUTHOR_DATE: "2000-01-01T00:00:00Z", GIT_COMMITTER_DATE: "2000-01-01T00:00:00Z" },
}).trim();
gitFixture("init", "--quiet", "--template=");
gitFixture("add", "--", "Cargo.toml", "Cargo.lock", "src/lib.rs");
const commit = gitFixture("commit-tree", gitFixture("write-tree"), "-m", "offline fixture");
const driver = "scripts/verify-dsh-rc2-qualification.mjs";
const layoutChecker = "scripts/check-dsh-cargo-layout.mjs";
for (const name of [checker, layoutChecker, driver, "scripts/dsh-offline-preflight.mjs", "scripts/dsh-offline-paths.mjs",
  "scripts/dsh-offline-cargo-lock.py", "scripts/dsh-offline-toolcheck.py", "scripts/dsh-installed.mjs",
  "scripts/dsh-tree-digest.mjs", "scripts/dsh-v4-usage-entries.mjs", "tests/fixtures/dsh-v4/io-harness.mjs",
  "tests/fixtures/dsh-v4/io-command-watchdog.mjs"]) {
  write(join(fixtureRepo, name), readFileSync(join(repo, name)));
}
for (const version of versions) {
  const unexecutable = 'throw new Error("SDK must not execute in preflight");';
  for (const name of ["dsh", "dsh-session", "dsh-session-format-v3-to-v4", "dsh-session-persistence-jsonl", "dsh-token-meter", "dsh-llm", "cordis"]) {
    const pkg = { name: `@deepseek-ai/${name}`, version, main: "index.js" };
    if (name === "dsh-llm") {
      pkg.exports = { ".": "./index.js", "./assistant-stream": { require: "./stream.cjs", import: "./unused.mjs" } };
      write(join(packageRoot(version, name), "stream.cjs"), unexecutable);
      write(join(packageRoot(version, name), "unused.mjs"), unexecutable);
    } else if (name === "dsh-token-meter") {
      pkg.main = "lib/index.js";
      for (const file of ["turn-usage.js", "usage-projection.js"]) {
        write(join(packageRoot(version, name), "lib", "types", file), unexecutable);
        write(join(packageRoot(version, name), "types", file), unexecutable);
      }
    }
    write(anchor(version, name), pkg);
    write(join(packageRoot(version, name), pkg.main), unexecutable);
  }
}

const expected = {
  schemaVersion: 3, commit, target,
  lockSha256: hashFile(lock), candidateManifestSha256: hashFile(candidate),
  toolchainSha256: treeDigest(tools).sha256, cargoSha256: treeDigest(cargo).sha256,
  tools: Object.fromEntries(Object.entries(observed.tools).map(([name, { version, path }]) => [name, {
    version, sha256: hashFile(join(tools, path)),
  }])),
  sdk: Object.fromEntries(versions.map((version) => [version, {
    installationSha256: treeDigest(installRoot(version)).sha256,
    packageSha256: treeDigest(packageRoot(version)).sha256,
  }])),
};

function check(options = {}) {
  const { expectation = expected, root = bundle, requestedTarget = target, expectedPath = manifest,
    pin = sha256(JSON.stringify(expectation)), selectedCommit = commit, trustedRepo = fixtureRepo } = options;
  write(expectedPath, expectation);
  const child = spawnSync(process.execPath, [join(trustedRepo, checker),
    "--root", root, "--manifest", expectedPath, "--commit", selectedCommit, "--target", requestedTarget,
    ...(pin === null ? [] : ["--manifest-sha256", pin]),
  ], { cwd: run, encoding: "utf8", timeout: 60_000 });
  assert.ifError(child.error);
  assert.equal(child.stderr, "");
  assert.equal(child.signal, null);
  const output = JSON.parse(child.stdout);
  assert.equal(output.matrix, "not_run");
  return [child.status, output];
}

function blocked(step, reason, options) {
  const [rc, output] = check(options);
  assert.equal(rc, 1, JSON.stringify(output));
  assert.equal(output.status, "blocked");
  assert.equal(output.check, step);
  assert.match(output.reason, reason);
}

function replace(path, value, body) {
  const before = readFileSync(path);
  try {
    write(path, value);
    body();
  } finally {
    write(path, before);
  }
}

function without(path, body) {
  const save = join(run, "withheld");
  renameSync(path, save);
  try { body(); } finally { renameSync(save, path); }
}

test("digest keeps the historical sorted relative-path and per-file hash framing", () => {
  const root = join(run, "digest");
  write(join(root, "b"), "second");
  write(join(root, "a", "first"), "first");
  const pairs = [["a/first", sha256("first")], ["b", sha256("second")]];
  assert.deepEqual(treeDigest(root), { files: 2, sha256: sha256(JSON.stringify(pairs)) });
});

test("collation-equivalent UTF-8 names retain distinct hash entries in byte order", () => {
  const root = join(run, "collation-tie");
  const composed = "é";
  const decomposed = "é";
  assert.equal(composed.localeCompare(decomposed, "en"), 0);
  write(join(root, composed), "first-created");
  write(join(root, decomposed), "second-created");
  const pairs = [[decomposed, sha256("second-created")], [composed, sha256("first-created")]];
  assert.deepEqual(treeDigest(root), { files: 2, sha256: sha256(JSON.stringify(pairs)) });
});

test("Linux refuses an invalid byte name instead of aliasing a literal replacement character", {
  skip: process.platform !== "linux" && "Linux byte paths required",
}, (t) => {
  const root = join(run, "byte-names");
  const filename = Buffer.from([0xff]);
  const mergedName = "�";
  write(join(root, mergedName), "literal UTF-8 name");
  assert.equal(treeDigest(root).files, 1);
  try {
    writeFileSync(Buffer.concat([Buffer.from(`${root}/`), filename]), "invalid byte name", { flag: "wx" });
  } catch (error) {
    if (["EINVAL", "EILSEQ", "EEXIST"].includes(error.code)) {
      return t.skip("test filesystem cannot represent distinct non-UTF-8 names");
    }
    throw error;
  }
  assert(readdirSync(root, { encoding: "buffer" }).some((name) => name.equals(filename)));
  assert.throws(() => treeDigest(root), /invalid UTF-8 in tree path/);
});

test("a Git tree's non-UTF-8 name cannot match the material's replacement character", () => {
  const material = join(source, "�");
  const manifestBlob = gitFixture("rev-parse", `${commit}:Cargo.toml`);
  const records = execFileSync("git", ["ls-tree", "-z", commit], { cwd: fixtureRepo });
  const entry = Buffer.concat([Buffer.from(`100644 blob ${manifestBlob}\t`), Buffer.from([0xff, 0])]);
  const tree = execFileSync("git", ["mktree", "-z"], {
    cwd: fixtureRepo, input: Buffer.concat([records, entry]), encoding: "utf8",
  }).trim();
  const invalidCommit = gitFixture("commit-tree", tree, "-m", "fixture with raw name byte");
  write(material, readFileSync(join(source, "Cargo.toml")));
  try {
    blocked("source_tree", /invalid UTF-8 in tree path/, {
      selectedCommit: invalidCommit, expectation: { ...expected, commit: invalidCommit },
    });
  } finally {
    renameSync(material, join(run, "withheld-replacement-name"));
  }
});

test("verified archive set and three synthetic SDK trees do not imply offline Cargo readiness", () => {
  const [rc, output] = check();
  assert.equal(rc, 0, JSON.stringify(output));
  assert.equal(output.status, "archive_only");
  assert.deepEqual(output.cargo, { verifiedArchives: archives.length, offlineBuildReady: false });
  assert.equal(output.commit, commit);
  assert.equal(output.target, target);
  assert.deepEqual(Object.keys(output.sdk).sort(), versions);
});

test("missing expected digest blocks even when all bytes are present", () => {
  const expectation = structuredClone(expected);
  delete expectation.sdk[versions[1]].packageSha256;
  blocked("expected_manifest", /expected SHA-256/, { expectation });
});

test("an outside manifest still needs an independently pinned digest", () => {
  blocked("arguments", /independently pinned manifest/, { pin: null });
  replace(candidate, "substitute candidate and change the outside manifest too", () => {
    blocked("expected_manifest", /differs from independent pin/, {
      expectation: { ...expected, candidateManifestSha256: hashFile(candidate) },
      pin: sha256(JSON.stringify(expected)),
    });
  });
  blocked("expected_manifest", /must be outside/, { expectedPath: join(bundle, "expected.json") });
});

test("wrong expected commit or target is not used to select a different bundle", () => {
  blocked("expected_manifest", /different candidate commit/, { expectation: { ...expected, commit: "0".repeat(40) } });
  blocked("expected_manifest", /different target triple/, { requestedTarget: "x86_64-pc-windows-msvc" });
});

test("changed candidate manifest and changed lock are distinguished", () => {
  replace(candidate, "other manifest", () => blocked("candidate_manifest", /digest mismatch/));
  replace(lock, "other lock", () => blocked("cargo_lock", /digest mismatch/));
});

test("source files must match Git, including missing entries and lock outside the candidate", () => {
  const path = join(source, "Cargo.toml");
  replace(path, "not from commit", () => blocked("source_tree", /Git blob/));
  without(path, () => blocked("source_tree", /missing tracked files/));
  replace(lock, "other lock", () => blocked("source_tree", /Git blob/, { expectation: { ...expected, lockSha256: hashFile(lock) } }));
});

test("toolchain receipt, artifact presence and tree digest are checked separately", () => {
  const windowsTarget = "x86_64-pc-windows-msvc";
  replace(receipt, { ...observed, target: windowsTarget }, () => {
    blocked("toolchain", /receipt target/);
    blocked("toolchain", /unsupported target/, {
      requestedTarget: windowsTarget,
      expectation: { ...expected, target: windowsTarget, toolchainSha256: treeDigest(tools).sha256 },
    });
  });
  const changed = structuredClone(observed);
  changed.tools.node.version = "fixture-2";
  replace(receipt, changed, () => blocked("toolchain", /version mismatch: node/));
  const node = join(tools, observed.tools.node.path);
  without(node, () => blocked("toolchain", /ENOENT/));
  replace(node, "other tool bytes", () => blocked("toolchain", /tree digest mismatch/));
});

test("matching tool tree digest cannot authorize a tool identity substitution", () => {
  const toolPath = (name) => join(tools, observed.tools[name].path);
  const expectation = structuredClone(expected);
  delete expectation.tools.cc.sha256;
  blocked("expected_manifest", /tool identity: cc/, { expectation });
  expectation.tools.cc.sha256 = expected.tools.node.sha256;
  blocked("expected_manifest", /digest reused across roles/, { expectation });

  const cc = readFileSync(toolPath("cc"));
  const node = readFileSync(toolPath("node"));
  const repinTree = () => ({ expectation: { ...expected, toolchainSha256: treeDigest(tools).sha256 } });
  // Both binaries pass the architecture gate and advertise the same version.
  replace(toolPath("node"), cc, () => {
    replace(toolPath("cc"), node, () => blocked("toolchain", /differs from pinned identity: cc/, repinTree()));
  });
  const reusedPath = structuredClone(observed);
  reusedPath.tools.node.path = reusedPath.tools.cc.path;
  replace(receipt, reusedPath, () => blocked("toolchain", /differs from pinned identity: node/, repinTree()));
});

test("same pinned receipt and matching hashes do not approve the wrong target binaries", () => {
  const testTool = (name, bytes) => replace(join(tools, observed.tools[name].path), bytes, () => {
    const expectation = structuredClone(expected);
    expectation.toolchainSha256 = treeDigest(tools).sha256;
    expectation.tools[name].sha256 = sha256(bytes);
    blocked("toolchain", new RegExp(`artifact format and target: ${name}`), { expectation });
  });
  const pe = Buffer.alloc(128);
  pe.write("MZ");
  pe.writeUInt32LE(64, 60);
  pe.write("PE\0\0", 64);
  pe.writeUInt16LE(0x8664, 68);
  testTool("node", pe);
  const armElf = (type) => {
    const bytes = elf(type);
    bytes.writeUInt16LE(183, 18);
    return bytes;
  };
  testTool("cc", armElf(2));
  const wrongWheelDir = join(run, "wrong-wheel");
  mkdirSync(wrongWheelDir);
  const wrongWheel = join(wrongWheelDir, wheelName);
  makeWheel(wrongWheel, armElf(3));
  testTool("zstandard", readFileSync(wrongWheel));
  makeWheel(wrongWheel, elf(3), "linux_x86_64");
  testTool("zstandard", readFileSync(wrongWheel));
});

test("archive_only requires an intact wheel RECORD even when the substituted wheel is pinned", () => {
  const variant = join(run, "record-variant", wheelName);
  mkdirSync(dirname(variant));
  for (const record of ["long", "missing", "empty", "corrupt-tail"]) {
    makeWheel(variant, elf(3), undefined, record);
    const bytes = readFileSync(variant);
    replace(wheel, bytes, () => {
      const expectation = structuredClone(expected);
      expectation.toolchainSha256 = treeDigest(tools).sha256;
      expectation.tools.zstandard.sha256 = sha256(bytes);
      if (record === "long") {
        const [rc, output] = check({ expectation });
        assert.equal(rc, 0, JSON.stringify(output));
        assert.equal(output.status, "archive_only");
      } else {
        blocked("toolchain", /artifact format and target: zstandard/, { expectation });
      }
    });
  }
});

test("Cargo requires every locked archive and verifies the lock checksum independently of the tree digest", () => {
  const file = join(cargo, archives[1]);
  const repinned = () => ({ expectation: { ...expected, cargoSha256: treeDigest(cargo).sha256 } });
  without(file, () => blocked("cargo_dependencies", /missing locked Cargo archives: 1/, repinned()));
  replace(file, "wrong but hashed archive", () => blocked("cargo_dependencies", /checksum differs from Cargo.lock/, repinned()));
  blocked("cargo_dependencies", /tree digest mismatch/, { expectation: { ...expected, cargoSha256: "0".repeat(64) } });
});

test("the fixed candidate lock is parsed and rejects a bundle with no locked real archives", (t) => {
  const requireCandidate = process.env[REQUIRE_CANDIDATE_ENV] === "1";
  const status = inspectGitCandidate(repo, candidateCommit);
  if (!status.present) {
    if (status.shallow && !requireCandidate) {
      return t.skip(`shallow clone omits historical commit ${candidateCommit.slice(0, 7)}`);
    }
    assert.fail(`missing historical candidate commit ${candidateCommit} in ${status.shallow ? "strict shallow" : "non-shallow"} repository`);
  }
  // Reuse the real Git blob check for 6247494 without reading any actual dependency cache.
  const realSource = join(run, "candidate-source");
  mkdirSync(realSource);
  execFileSync("git", ["-c", "core.autocrlf=false", "-c", "core.eol=lf", "archive", "--format=tar", "--output", join(run, "source.tar"), candidateCommit], {
    cwd: repo,
    env: { ...process.env, GIT_NO_LAZY_FETCH: "1", GIT_OPTIONAL_LOCKS: "0" },
    timeout: 30_000,
    windowsHide: true,
  });
  // GNU tar treats a drive-letter colon in an archive argument as a remote host.
  execFileSync("tar", ["-xf", "source.tar", "-C", "candidate-source"], {
    cwd: run,
    timeout: 30_000,
    windowsHide: true,
  });
  const syntheticSource = join(run, "synthetic-source");
  renameSync(source, syntheticSource);
  renameSync(realSource, source);
  try {
    without(cargo, () => {
      mkdirSync(cargo);
      try {
        blocked("cargo_dependencies", /missing locked Cargo archives: [1-9]/, {
          trustedRepo: repo, selectedCommit: candidateCommit,
          expectation: { ...expected, commit: candidateCommit, lockSha256: hashFile(lock), cargoSha256: treeDigest(cargo).sha256 },
        });
      } finally {
        renameSync(cargo, join(run, "empty-cargo"));
      }
    });
  } finally {
    renameSync(source, realSource);
    renameSync(syntheticSource, source);
  }
});

test("shallow clones are distinguished for fixture skip while the formal closure gate still requires the commit object", () => {
  const originRepo = join(run, "shallow-origin");
  const shallowRepo = join(run, "shallow-clone");
  mkdirSync(originRepo);
  const gitAt = (cwd, ...args) => execFileSync("git", ["-c", "core.autocrlf=false", ...args], {
    cwd,
    encoding: "utf8",
    timeout: 15_000,
    windowsHide: true,
    env: {
      ...process.env,
      GIT_NO_LAZY_FETCH: "1",
      GIT_OPTIONAL_LOCKS: "0",
      GIT_AUTHOR_NAME: "fixture",
      GIT_AUTHOR_EMAIL: "fixture@example.com",
      GIT_COMMITTER_NAME: "fixture",
      GIT_COMMITTER_EMAIL: "fixture@example.com",
      GIT_AUTHOR_DATE: "2000-01-01T00:00:00Z",
      GIT_COMMITTER_DATE: "2000-01-01T00:00:00Z",
    },
  }).trim();
  gitAt(originRepo, "init", "--quiet", "--template=");
  write(join(originRepo, "Cargo.toml"), readFileSync(join(source, "Cargo.toml")));
  write(join(originRepo, "Cargo.lock"), readFileSync(lock));
  write(join(originRepo, "src", "lib.rs"), readFileSync(join(source, "src", "lib.rs")));
  gitAt(originRepo, "add", "--", "Cargo.toml", "Cargo.lock", "src/lib.rs");
  gitAt(originRepo, "commit", "--quiet", "-m", "historical commit");
  const historical = gitAt(originRepo, "rev-parse", "HEAD");
  write(join(originRepo, "src", "lib.rs"), `${rustSource}\n// second\n`);
  gitAt(originRepo, "add", "--", "src/lib.rs");
  gitAt(originRepo, "commit", "--quiet", "-m", "tip commit");
  gitAt(run, "clone", "--quiet", "--depth", "1", pathToFileURL(originRepo).href, shallowRepo);

  assert.deepEqual(inspectGitCandidate(originRepo, historical), { present: true, shallow: false });
  assert.deepEqual(inspectGitCandidate(originRepo, "0".repeat(40)), { present: false, shallow: false });
  assert.deepEqual(inspectGitCandidate(shallowRepo, historical), { present: false, shallow: true });

  for (const name of [checker, "scripts/dsh-offline-paths.mjs", "scripts/dsh-offline-cargo-lock.py",
    "scripts/dsh-offline-toolcheck.py", "scripts/dsh-installed.mjs", "scripts/dsh-tree-digest.mjs",
    "scripts/dsh-v4-usage-entries.mjs"]) {
    write(join(shallowRepo, name), readFileSync(join(repo, name)));
  }
  blocked("source_tree", /invalid_or_unreadable_input|candidate is not the expected commit/, {
    trustedRepo: shallowRepo,
    selectedCommit: historical,
    expectation: { ...expected, commit: historical },
  });
});

test("isolated fixture root preflight rejects ambient Cargo configs and links while accepting clean roots", () => {
  const cleanRoot = join(run, "clean-isolated-root");
  mkdirSync(cleanRoot);
  if (!findAmbientCargoConfig(cleanRoot)) {
    const isolated = createFixtureRun(cleanRoot);
    assert(isolated.startsWith(join(cleanRoot, "target")));
  }
  for (const name of ["config", "config.toml"]) {
    const dirtyAncestor = join(run, `dirty-ancestor-${name}`);
    const childRoot = join(dirtyAncestor, "child-root");
    mkdirSync(childRoot, { recursive: true });
    write(join(dirtyAncestor, ".cargo", name), "[net]\noffline = false\n");
    assert.throws(() => createFixtureRun(childRoot), /ambient Cargo configuration/);
  }
  const linkedRoot = join(run, "linked-isolated-root");
  symlinkSync(cleanRoot, linkedRoot, "junction");
  assert.throws(() => createFixtureRun(linkedRoot), /linked input/);
  assert.throws(() => createFixtureRun("relative-root"), /absolute path required/);
});

test("host toolchain resolver supports explicit paths, disables rustup auto-install, and enforces lookup timeout", () => {
  const explicitDir = join(run, "explicit-tools");
  const fakeCargo = join(explicitDir, process.platform === "win32" ? "cargo.exe" : "cargo");
  const fakeRustc = join(explicitDir, process.platform === "win32" ? "rustc.exe" : "rustc");
  write(fakeCargo, "cargo-fixture");
  write(fakeRustc, "rustc-fixture");
  if (process.platform !== "win32") {
    chmodSync(fakeCargo, 0o755);
    chmodSync(fakeRustc, 0o755);
  }

  assert.deepEqual(
    resolveHostToolchains({
      PATH: "",
      RUSTUP_TOOLCHAIN: "missing-fixture-toolchain",
      [HOST_CARGO_ENV]: fakeCargo,
      [HOST_RUSTC_ENV]: fakeRustc,
    }),
    { cargo: realpathSync.native(fakeCargo), rustc: realpathSync.native(fakeRustc) },
  );
  assert.throws(
    () => resolveHostToolchains({ [HOST_CARGO_ENV]: fakeCargo }),
    /must both be set/,
  );
  assert.throws(
    () => resolveHostToolchains({ [HOST_CARGO_ENV]: "relative-cargo", [HOST_RUSTC_ENV]: fakeRustc }),
    /absolute path required/,
  );

  // When rustup is absent (ENOENT), lookup falls back to PATH without invoking auto-install.
  assert.deepEqual(
    resolveHostToolchains({ PATH: explicitDir }, { rustupExe: join(run, "missing-rustup") }),
    { cargo: realpathSync.native(fakeCargo), rustc: realpathSync.native(fakeRustc) },
  );
  assert.throws(
    () => resolveHostToolchains({ PATH: "" }, { rustupExe: join(run, "missing-rustup") }),
    /could not locate host cargo without rustup/,
  );

  // Default rustup lookup passes RUSTUP_AUTO_INSTALL=0 and fails fast on a missing toolchain.
  const rustupProbeEnv = {
    ...Object.fromEntries(Object.entries(process.env).filter(([key]) => !/^RUSTUP_AUTO_INSTALL$/i.test(key))),
    RUSTUP_AUTO_INSTALL: "0",
  };
  const rustupProbe = spawnSync("rustup", ["--version"], {
    env: rustupProbeEnv,
    encoding: "utf8",
    timeout: 5_000,
    windowsHide: true,
  });
  if (!rustupProbe.error && rustupProbe.status === 0) {
    assert.throws(
      () => resolveHostToolchains({
        ...process.env,
        [HOST_CARGO_ENV]: "",
        [HOST_RUSTC_ENV]: "",
        RUSTUP_AUTO_INSTALL: "1",
        RUSTUP_TOOLCHAIN: "not-installed-offline-fixture-toolchain",
        HTTP_PROXY: "http://127.0.0.1:1",
        HTTPS_PROXY: "http://127.0.0.1:1",
      }, { lookupTimeout: 5_000 }),
      /host cargo lookup via rustup failed/,
    );
  }

  // Enforce timeout on a stalled toolchain lookup process without invoking a shell.
  assert.throws(
    () => resolveHostToolchains({ PATH: "" }, {
      rustupExe: process.execPath,
      rustupArgs: () => ["--eval", "setTimeout(() => {}, 10000)"],
      lookupTimeout: 250,
    }),
    /ETIMEDOUT/,
  );
});

test("one supported SDK version cannot substitute for another", () => {
  replace(anchor(versions[0]), { name: "@deepseek-ai/dsh", version: versions[1] }, () => blocked(`sdk:${versions[0]}`, /version mismatch/));
});

test("missing companion and changed package or installation bytes block separately", () => {
  const version = versions[2];
  const step = `sdk:${version}`;
  without(anchor(version, "dsh-session"), () => blocked(step, /ENOENT/));
  replace(join(packageRoot(version), "index.js"), "changed primary", () => blocked(step, /package tree digest mismatch/));
  replace(join(packageRoot(version, "dsh-session"), "index.js"), "changed dependency", () => blocked(step, /installation tree digest mismatch/));
});

test("matching SDK hashes do not approve missing or out-of-package matrix entries", () => {
  const version = versions[1];
  const step = `sdk:${version}`;
  const repinned = () => ({ expectation: { ...expected, sdk: { ...expected.sdk, [version]: {
    ...expected.sdk[version], installationSha256: treeDigest(installRoot(version)).sha256,
  } } } });
  without(join(packageRoot(version, "dsh-llm"), "stream.cjs"), () => {
    blocked(step, /does not resolve: dsh-llm\/assistant-stream/, repinned());
  });
  replace(anchor(version, "dsh-session"), { name: "@deepseek-ai/dsh-session", main: "../dsh/index.js" }, () => {
    blocked(step, /entry outside its package.*dsh-session/, repinned());
  });
});

for (const file of ["turn-usage.js", "usage-projection.js"]) {
  test(`the matrix usage entry ${file} must exist beside the resolved meter entry`, () => {
    const version = versions[1];
    without(join(packageRoot(version, "dsh-token-meter"), "lib", "types", file), () => {
      const expectation = structuredClone(expected);
      expectation.sdk[version].installationSha256 = treeDigest(installRoot(version)).sha256;
      const [rc, output] = check({ expectation });
      assert.equal(rc, 1, JSON.stringify(output));
      assert.equal(output.status, "blocked");
      assert.equal(output.check, `sdk:${version}`);
      assert.equal(output.reason, `SDK entry missing or not a plain file: dsh-token-meter/types/${file}`);
    });
  });
}

test("no default root, linked root or linked SDK material is accepted", () => {
  blocked("bundle_root", /absolute path required/, { root: "relative" });
  blocked("bundle_root", /invalid path component/, { root: `${run}/../bundle` });
  if (process.platform === "win32") {
    blocked("bundle_root", /local drive path required/, { root: "\\bundle" });
  }
  const linked = join(run, "linked");
  symlinkSync(bundle, linked, "junction");
  blocked("bundle_root", /linked input/, { root: linked });
  const version = versions[2];
  const linkedPackage = join(installRoot(version), "unlisted-link");
  symlinkSync(tools, linkedPackage, "junction");
  try {
    blocked(`sdk:${version}`, /linked contents/);
  } finally {
    renameSync(linkedPackage, join(run, "withheld-sdk-link"));
  }
});

test("qualification binds both native receipts before any build or SDK import", async (t) => {
  const host = resolveHostToolchains();
  const locked = readFileSync(lock);
  const indexSha256 = treeDigest(index).sha256;
  const metadataTools = { node: hashFile(process.execPath), cargo: hashFile(host.cargo), rustc: hashFile(host.rustc) };
  const pinned = { ...expected, indexSha256, metadataTools };
  const callerCache = join(run, "caller-cargo-home");
  mkdirSync(callerCache);
  const precedence = {
    CARGO_HOME: callerCache, CARGO_NET_OFFLINE: "false",
    RUSTC: join(run, "wrong-rustc"), RUSTC_WRAPPER: join(run, "wrong-wrapper"),
    RUSTUP_TOOLCHAIN: "not-installed-fixture-toolchain",
  };
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !Object.hasOwn(precedence, key.toUpperCase())));
  const readResult = (directory, name) => JSON.parse(readFileSync(join(directory, name), "utf8"));

  function qualify({ values = pinned, selectedCommit = commit, pin, cargoExe = host.cargo, rustcExe = host.rustc,
    mode = true, allInputs = true, extra = [] } = {}) {
    write(manifest, values);
    const child = spawnSync(process.execPath, [join(fixtureRepo, driver), ...(mode ? ["--offline-preflight"] : []),
      ...(allInputs ? ["--offline-bundle", bundle, "--offline-manifest", manifest,
        "--offline-manifest-sha256", pin ?? sha256(JSON.stringify(values)), "--offline-commit", selectedCommit,
        "--offline-target", target, "--offline-registry", registry,
        "--offline-metadata-cargo", cargoExe, "--offline-metadata-rustc", rustcExe] : []),
      ...extra], { cwd: run, env: { ...env, ...precedence }, encoding: "utf8", timeout: 90_000 });
    assert.ifError(child.error);
    assert.equal(child.signal, null);
    assert.equal(child.stderr, "");
    assert.deepEqual(readdirSync(callerCache), []);
    const result = JSON.parse(child.stdout);
    assert.equal(result.build, "not_run");
    assert.equal(result.matrix, "not_run");
    if (child.status === 0) assert.equal(result.status, "offline_inputs_bound");
    else assert.equal(child.status, 1);
    const evidence = result.run && join(fixtureRepo, result.run);
    if (evidence) assert.deepEqual(readResult(evidence, "status.json"), result);
    return { rc: child.status, result, evidence };
  }

  function block(check, options, phase, cargoLaunched = false) {
    const { rc, result, evidence } = qualify(options);
    assert.equal(rc, 1, JSON.stringify(result));
    assert.equal(result.status, "blocked");
    assert.equal(result.check, check, JSON.stringify(result));
    if (!phase) {
      assert.equal(evidence, undefined);
      return;
    }
    const native = readResult(evidence, `${check}.json`);
    assert.equal(native.rc, 1);
    assert.equal(native.signal, null);
    const terminal = readResult(evidence, `${check}.stdout.log`);
    assert.equal(terminal.status, "blocked");
    assert.equal(terminal.check, phase, JSON.stringify(terminal));
    if (check === "archive") assert(!readdirSync(evidence).includes("layout.json"));
    if (cargoLaunched) {
      const cargoRun = join(fixtureRepo, terminal.run);
      assert.equal(readResult(cargoRun, "cargo-metadata.json").rc, terminal.cargoExit);
      assert.equal(terminal.cargoExit, 101);
    } else if (terminal.run) {
      assert(!readdirSync(join(fixtureRepo, terminal.run)).includes("cargo-metadata.json"));
    }
    return terminal;
  }

  await t.test("runs the pinned executable, resolves the two crates, and leaves both receipts", () => {
    const { rc, result, evidence } = qualify();
    assert.equal(rc, 0, JSON.stringify(result));
    assert.equal(result.archive.status, "archive_only");
    assert.equal(result.archive.expectedManifestSha256, hashFile(manifest));
    assert.equal(result.archive.sourceSha256, treeDigest(source).sha256);
    assert.equal(result.archive.toolchainSha256, pinned.toolchainSha256);
    assert.equal(result.layout.status, "layout_verified");
    assert.equal(result.layout.sourceSha256, result.archive.sourceSha256);
    assert.equal(result.layout.lockSha256, sha256(locked));
    assert.equal(result.layout.archiveSha256, pinned.cargoSha256);
    assert.equal(result.layout.indexSha256, indexSha256);
    assert.equal(result.layout.registryPackages, archives.length);
    assert.equal(result.metadataNodeSha256, metadataTools.node);
    for (const name of ["archive", "layout"]) {
      const record = readResult(evidence, `${name}.json`);
      assert.equal(record.rc, 0);
      assert.equal(record.signal, null);
    }
    const metadataRun = join(fixtureRepo, result.layout.run);
    assert.equal(metadataRun, join(evidence, "cargo-layout"));
    const layoutStart = readResult(evidence, "layout.started.json");
    assert(Number.isSafeInteger(layoutStart.deadline));
    for (const phase of ["locate-project", "metadata"]) {
      const start = readResult(metadataRun, `cargo-${phase}.started.json`);
      const terminal = readResult(metadataRun, `cargo-${phase}.json`);
      assert.deepEqual(start, {
        command: host.cargo, args: terminal.args, deadline: layoutStart.deadline, state: "pending",
      });
      assert.equal(terminal.command, host.cargo);
      assert.equal(terminal.args[2], phase);
      assert.equal(terminal.exit_observed, true);
      assert(Number.isSafeInteger(terminal.exit_observed_at) && terminal.exit_observed_at < start.deadline);
      assert.equal(terminal.rc, 0);
      assert.equal(terminal.signal, null);
    }
    assert.equal(readResult(metadataRun, "cargo-locate-project.stdout.log").root, join(source, "Cargo.toml"));
    assert.equal(readResult(metadataRun, "cargo-metadata.stdout.log").workspace_root, source);
    assert.equal(result.layout.workspaceRoot, source);
    assert.deepEqual(result.layout.effectiveLock, { path: lock, sha256: sha256(locked) });
    const native = readResult(metadataRun, "cargo-metadata.json");
    assert.deepEqual(native.args.slice(2, 5), ["metadata", "--locked", "--offline"]);
    assert.equal(native.args.at(-1), join(source, "Cargo.toml"));
    assert.equal(result.layout.metadataTools["metadata-rustc"].path, host.rustc);
    assert.equal(result.layout.metadataTools["metadata-rustc"].sha256, metadataTools.rustc);
    assert.deepEqual(readFileSync(lock), locked);
  });

  await t.test("blocks the parent workspace before metadata can use its lock instead of the pinned child lock", async (t) => {
    const parentManifest = join(bundle, "Cargo.toml");
    const parentLock = join(bundle, "Cargo.lock");
    const fixtureLock = join(fixtureRepo, "Cargo.lock");
    const staleLock = Buffer.from(locked.toString().replace(/^dependencies = .*\n/m, ""));
    assert(!staleLock.equals(locked));
    const config = join(run, "workspace-control.toml");
    write(config, `[source.crates-io]\nreplace-with = "fixture"\n[source.fixture]\nlocal-registry = ${JSON.stringify(registry)}\n`);
    const nativeMetadata = (scenario) => runLoggedJsonCommand(host.cargo, [
      "--config", config, "metadata", "--offline", "--locked", "--all-features", "--format-version", "1",
      "--manifest-path", join(source, "Cargo.toml"),
    ], {
      cwd: run, stem: join(run, scenario), timeout: 30_000,
      env: { ...env, CARGO_HOME: join(run, `${scenario}-home`), CARGO_NET_OFFLINE: "true" },
    });
    write(parentManifest, '[workspace]\nmembers = ["source"]\nresolver = "2"\n');
    write(parentLock, locked);
    write(lock, staleLock);
    write(fixtureLock, staleLock);
    try {
      gitFixture("add", "--", "Cargo.lock");
      const selectedCommit = gitFixture("commit-tree", gitFixture("write-tree"), "-m", "fixture with stale child lock");
      const native = await nativeMetadata("native-parent-lock");
      assert.equal(native.status, 0);
      assert.equal(native.json.workspace_root, bundle);
      assert.deepEqual(readFileSync(lock), staleLock);
      assert.deepEqual(readFileSync(parentLock), locked);

      const rejected = block("layout", { selectedCommit, values: {
        ...pinned, commit: selectedCommit, lockSha256: sha256(staleLock),
      } }, "workspace");
      assert.equal(rejected.workspaceExit, 0);
      assert.equal(rejected.cargoExit, undefined);
      const rejectedRun = join(fixtureRepo, rejected.run);
      assert.equal(readResult(rejectedRun, "cargo-locate-project.stdout.log").root, parentManifest);
      assert(!readdirSync(rejectedRun).some((name) => name.startsWith("cargo-metadata")));

      renameSync(parentLock, join(run, "withheld-parent.lock"));
      await assert.rejects(nativeMetadata("native-without-parent-lock"), { code: "COMMAND_FAILED", status: 101 });
      assert.deepEqual(readFileSync(lock), staleLock);
      t.diagnostic("native metadata with parent lock rc=0, without rc=101, gate blocked after locate-project rc=0");
    } finally {
      renameSync(parentManifest, join(run, "withheld-parent.toml"));
      if (readdirSync(bundle).includes("Cargo.lock")) renameSync(parentLock, join(run, "unexpected-parent.lock"));
      write(lock, locked);
      write(fixtureLock, locked);
      gitFixture("add", "--", "Cargo.lock");
    }
  });

  await t.test("requires offline mode and rejects mixed, incomplete, or historical receipt arguments", () => {
    const historical = join(run, "historical-receipts.json");
    write(historical, { archive: "archive_only", layout: "layout_verified" });
    block("arguments", { mode: false });
    block("arguments", { allInputs: false });
    block("arguments", { extra: ["--only", "build-snapshot"] });
    block("arguments", { extra: ["--dsh-package", anchor(versions[2])] });
    block("arguments", { extra: ["--offline-receipts", historical] });
  });

  await t.test("blocks a changed pin, different candidate, and incomplete manifest", () => {
    const { indexSha256: _omitted, ...noIndex } = pinned;
    block("expected_manifest", { pin: sha256("other expectation") });
    block("expected_manifest", { values: { ...pinned, commit: "0".repeat(40) } });
    block("expected_manifest", { values: noIndex });
    block("metadata_tools", { values: { ...pinned, metadataTools: { ...metadataTools, node: sha256("other node") } } });
  });

  await t.test("blocks missing SDK or archive and a replaced lock, source, or target tool before running layout", () => {
    without(anchor(versions[2]), () => block("archive", {}, `sdk:${versions[2]}`));
    without(join(cargo, archives[0]), () => block("archive", {}, "cargo_dependencies"));
    replace(lock, "substituted lock", () => block("archive", {}, "cargo_lock"));
    replace(join(source, "src/lib.rs"), "substituted source", () => block("archive", {}, "source_tree"));
    replace(join(tools, observed.tools.cargo.path), elf(), () => block("archive", {}, "toolchain"));
    assert.deepEqual(readFileSync(lock), locked);
  });

  await t.test("blocks a still-resolvable index with different bytes before starting Cargo", () => {
    const changed = records.map((record) => JSON.stringify(record) + " ").join("\n") + "\n";
    replace(indexEntry, changed, () => {
      const standalone = spawnSync(process.execPath, [join(fixtureRepo, layoutChecker),
        "--project", source, "--archive-root", cargo, "--registry", registry,
        "--lock-sha256", pinned.lockSha256, "--archive-sha256", pinned.cargoSha256,
      ], { cwd: run, encoding: "utf8", timeout: 90_000 });
      assert.ifError(standalone.error);
      assert.equal(standalone.signal, null);
      assert.equal(standalone.status, 0, standalone.stdout);
      const output = JSON.parse(standalone.stdout);
      assert.equal(output.status, "layout_verified");
      assert.notEqual(output.indexSha256, indexSha256);
      block("layout", {}, "registry");
    });
  });

  await t.test("blocks substituted host executables before starting Cargo", () => {
    block("layout", { cargoExe: process.execPath }, "metadata_tools");
    block("layout", { rustcExe: process.execPath }, "metadata_tools");
  });

  await t.test("refuses to merge an inherited Cargo config into the pinned source replacement", () => {
    const ambient = join(fixtureRepo, ".cargo", "config.toml");
    write(ambient, '[net]\noffline = false\n');
    try {
      block("layout", {}, "cargo_config");
    } finally {
      renameSync(ambient, join(run, "withheld-cargo-config.toml"));
    }
  });

  await t.test("blocks an independently pinned but incomplete index on Cargo's native failure", () => {
    replace(indexEntry, `${JSON.stringify(records[0])}\n`, () => {
      block("layout", { values: { ...pinned, indexSha256: treeDigest(index).sha256 } }, "cargo_metadata", true);
      assert.deepEqual(readFileSync(lock), locked);
    });
  });
});
