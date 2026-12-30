/** 安装约束与隔离目录回归；仅写 target 的独占合成目录，保留夹具。 */
import assert from "node:assert/strict";
import { existsSync, mkdirSync, readFileSync, realpathSync, symlinkSync, writeFileSync } from "node:fs";
import { spawn, spawnSync } from "node:child_process";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import test from "node:test";
import { setTimeout as wait } from "node:timers/promises";
import {
  createProtectedRun,
  filterConfirmedWindowsHandles,
  parseLinuxProcStat,
  runLoggedCommand,
  runLoggedJsonCommand,
  selectPosixDescendants,
  selectWindowsDescendants,
} from "../tests/fixtures/dsh-v4/io-harness.mjs";
import { loadDshInstallation, SUPPORTED_DSH_VERSION } from "./dsh-installed.mjs";

const repo = fileURLToPath(new URL("..", import.meta.url));
const run = createProtectedRun(repo, "dsh-loader-test-");
const makePackage = (version, name = "@deepseek-ai/dsh") => {
  const root = join(run, `package-${version}-${name === "@deepseek-ai/dsh" ? "dsh" : "other"}`);
  mkdirSync(root);
  const anchor = join(root, "package.json");
  writeFileSync(anchor, JSON.stringify({ name, version }), { flag: "wx" });
  return anchor;
};

test("旧版接受范围与默认值保留，显式 rc.2 返回真实版本", () => {
  assert.equal(SUPPORTED_DSH_VERSION, "0.2.2-rc.1");
  for (const version of ["0.2.1-rc.5", "0.2.2-rc.1", "0.2.2-rc.2"]) {
    const anchor = makePackage(version);
    const installed = loadDshInstallation(anchor);
    assert.equal(installed.version, version);
    assert.equal(installed.anchor, realpathSync(anchor));
  }
  assert.throws(() => loadDshInstallation(makePackage("0.0.0")), /unsupported/);
  assert.throws(() => loadDshInstallation(makePackage("0.2.2-rc.2", "other")));
});

test("pnpm 形态的目录链接解析到实际安装，不用逻辑路径解析依赖", async () => {
  const root = join(run, "actual-package");
  mkdirSync(root);
  writeFileSync(join(root, "package.json"), JSON.stringify({ name: "@deepseek-ai/dsh", version: "0.2.2-rc.2" }), { flag: "wx" });
  const linked = join(run, "linked-package");
  symlinkSync(root, linked, "junction");
  const makeDependency = (parent, marker) => {
    const dependency = join(parent, "node_modules", "qualification-marker");
    mkdirSync(dependency, { recursive: true });
    writeFileSync(join(dependency, "package.json"), JSON.stringify({ name: "qualification-marker", exports: "./index.mjs" }), { flag: "wx" });
    writeFileSync(join(dependency, "index.mjs"), `export const marker = ${JSON.stringify(marker)};`, { flag: "wx" });
    return join(dependency, "index.mjs");
  };
  const actualEntry = makeDependency(root, "actual");
  makeDependency(run, "logical-fallback");
  const installed = loadDshInstallation(join(linked, "package.json"));
  assert.equal(installed.anchor, realpathSync(join(root, "package.json")));
  assert.equal(installed.version, "0.2.2-rc.2");
  assert.equal(installed.require.resolve("qualification-marker"), realpathSync(actualEntry));
  assert.equal((await installed.load("qualification-marker")).marker, "actual");
});

test("每轮目录独占；拒绝 target 链接和带路径的 prefix", () => {
  assert.notEqual(createProtectedRun(repo, "dsh-loader-test-"), run);
  assert.throws(() => createProtectedRun(repo, "../escape-"));
  const fixtureRepo = join(run, "fixture-repo");
  const linkedTarget = join(run, "linked-target");
  mkdirSync(fixtureRepo);
  mkdirSync(linkedTarget);
  symlinkSync(linkedTarget, join(fixtureRepo, "target"), "junction");
  assert.throws(() => createProtectedRun(fixtureRepo, "refused-"));
});

test("命令保留自身非零 rc 与启动错误", async () => {
  const options = { cwd: repo, stdio: "ignore", timeout: 5_000 };
  const failed = await runLoggedCommand(process.execPath, ["--eval", "process.exit(7)"], options);
  assert.equal(failed.status, 7);
  assert.equal(failed.error, undefined);
  const missing = await runLoggedCommand(join(run, "missing-executable"), [], options);
  assert.equal(missing.error.code, "ENOENT");
});

async function assertFixtureExited(pidFile) {
  const pid = Number(readFileSync(pidFile, "utf8"));
  assert(Number.isSafeInteger(pid) && pid > 0);
  const deadline = Date.now() + 3_000;
  do {
    try {
      process.kill(pid, 0);
      if (process.platform === "linux") {
        // A terminated child may still be waiting for its adopting process to reap it.
        const stat = readFileSync(`/proc/${pid}/stat`, "utf8");
        if (stat.slice(stat.lastIndexOf(")") + 2).startsWith("Z ")) return "zombie";
      }
    } catch (error) {
      if (error.code === "ESRCH" || error.code === "ENOENT") return "absent";
      throw error;
    }
    await wait(30);
  } while (Date.now() < deadline);
  assert.fail("the recorded fixture process is still running after timeout");
}

test("命令超时收尾覆盖直接子进程与后代", async () => {
  const pidFile = join(run, "timeout-grandchild.pid");
  const grandchild = `require("node:fs").writeFileSync(${JSON.stringify(pidFile)}, String(process.pid)); setInterval(() => {}, 1000);`;
  const parent = `require("node:child_process").spawn(process.execPath, ["--eval", ${JSON.stringify(grandchild)}], { stdio: "ignore" }); setInterval(() => {}, 1000);`;
  const result = await runLoggedCommand(process.execPath, ["--eval", parent], {
    cwd: repo, stdio: "ignore", timeout: 2_000,
  });
  assert.equal(result.error.code, "ETIMEDOUT");
  assert.equal(result.cleanup_confirmed, true);
  await assertFixtureExited(pidFile);
});

test("JSON 调用先保留有效输出与非零退出记录，再拒绝通过", async () => {
  const stem = join(run, "json-nonzero");
  await assert.rejects(runLoggedJsonCommand(process.execPath, [
    "--eval", 'console.log(JSON.stringify({ ok: true })); console.error("diagnostic"); process.exitCode = 7;',
  ], { stem, cwd: repo, timeout: 5_000 }), (error) => {
    assert.equal(error.code, "COMMAND_FAILED");
    assert.equal(error.status, 7);
    // 失败抛出时，调用记录和两份输出已经落盘。
    const record = JSON.parse(readFileSync(`${stem}.json`, "utf8"));
    assert.equal(record.rc, 7);
    assert.equal(record.signal, null);
    assert.deepEqual(JSON.parse(readFileSync(`${stem}.stdout.log`, "utf8")), { ok: true });
    assert.equal(readFileSync(`${stem}.stderr.log`, "utf8").trim(), "diagnostic");
    return true;
  });
});

test("JSON 调用成功对照返回解析结果并保留退出记录", async () => {
  const stem = join(run, "json-success");
  const result = await runLoggedJsonCommand(process.execPath, [
    "--eval", 'console.log(JSON.stringify({ ok: true })); console.error("diagnostic");',
  ], { stem, cwd: repo, timeout: 5_000 });
  assert.equal(result.status, 0);
  assert.deepEqual(result.json, { ok: true });
  assert.equal(result.stderr.trim(), "diagnostic");
  assert.deepEqual(JSON.parse(readFileSync(`${stem}.stdout.log`, "utf8")), result.json);
  const record = JSON.parse(readFileSync(`${stem}.json`, "utf8"));
  assert.equal(record.command, process.execPath);
  assert.equal(record.rc, 0);
  assert.equal(record.signal, null);
  assert.equal(record.error, undefined);
});

test("原生退出先于定时器时仍按观察时间判定是否过期", async (t) => {
  const began = Date.now();
  const timeout = 10_000;
  const deadline = began + timeout;
  let now = began;
  // Only advance the observer's clock. The real timer and native process still race normally.
  t.mock.method(Date, "now", () => now);
  for (const [label, observedAt] of [["before", deadline - 1], ["at", deadline], ["after", deadline + 1]]) {
    now = began;
    const stem = join(run, `json-observed-${label}`);
    const command = runLoggedJsonCommand(process.execPath, ["--eval", 'console.log("{}")'], {
      stem, cwd: repo, timeout,
    });
    now = observedAt;
    if (observedAt < deadline) assert.deepEqual((await command).json, {});
    else await assert.rejects(command, { code: "ETIMEDOUT", status: 0, signal: null });
    const record = JSON.parse(readFileSync(`${stem}.json`, "utf8"));
    assert.equal(record.rc, 0);
    assert.equal(record.signal, null);
    assert.equal(record.exit_observed, true);
    assert.equal(record.exit_observed_at, observedAt);
    assert.equal(record.error, observedAt < deadline ? undefined : "ETIMEDOUT");
    assert.equal(record.cleanup_confirmed, observedAt < deadline ? undefined : true);
  }
});

test("原生退出观察晚于截止时仍收尾存活后代并保留原生 rc 且不误杀无关进程", async (t) => {
  const unrelatedPidFile = join(run, "unrelated-sibling.pid");
  const unrelatedCode = `const fs = require("node:fs"); fs.writeFileSync(${JSON.stringify(`${unrelatedPidFile}.tmp`)}, String(process.pid), { flag: "wx" }); fs.renameSync(${JSON.stringify(`${unrelatedPidFile}.tmp`)}, ${JSON.stringify(unrelatedPidFile)}); setInterval(() => {}, 1000);`;
  const unrelated = spawn(process.execPath, ["--eval", unrelatedCode], {
    cwd: repo,
    stdio: "ignore",
    detached: process.platform === "win32",
    windowsHide: true,
  });
  const waitPidFile = async (file) => {
    const end = Date.now() + 5_000;
    while (!existsSync(file) && Date.now() < end) await wait(20);
    assert(existsSync(file), `timed out waiting for ${file}`);
    const pid = Number(readFileSync(file, "utf8"));
    assert(Number.isSafeInteger(pid) && pid > 0);
    return pid;
  };
  const unrelatedPid = await waitPidFile(unrelatedPidFile);
  try {
    const began = Date.now();
    const timeout = 10_000;
    const deadline = began + timeout;
    let now = began;
    t.mock.method(Date, "now", () => now);
    for (const [label, exitCode, observedAt] of [
      ["rc0-at-deadline", 0, deadline],
      ["rc7-after-deadline", 7, deadline + 5],
    ]) {
      now = began;
      const stem = join(run, `late-exit-descendant-${label}`);
      const grandchildPidFile = join(run, `late-exit-grandchild-${label}.pid`);
      const grandchildCode = `const fs = require("node:fs"); fs.writeFileSync(${JSON.stringify(`${grandchildPidFile}.tmp`)}, String(process.pid), { flag: "wx" }); fs.renameSync(${JSON.stringify(`${grandchildPidFile}.tmp`)}, ${JSON.stringify(grandchildPidFile)}); setInterval(() => {}, 1000);`;
      const parentCode = `const fs = require("node:fs"); const c = require("node:child_process").spawn(process.execPath, ["--eval", ${JSON.stringify(grandchildCode)}], { stdio: "ignore", detached: process.platform === "win32", windowsHide: true }); c.unref(); const poll = () => { if (fs.existsSync(${JSON.stringify(grandchildPidFile)})) { console.log(JSON.stringify({ ok: true })); process.exit(${exitCode}); } setTimeout(poll, 20); }; poll();`;
      const command = runLoggedJsonCommand(process.execPath, ["--eval", parentCode], {
        stem,
        cwd: repo,
        timeout,
      });
      now = observedAt;
      await assert.rejects(command, { code: "ETIMEDOUT", status: exitCode, signal: null });
      const record = JSON.parse(readFileSync(`${stem}.json`, "utf8"));
      assert.equal(record.rc, exitCode);
      assert.equal(record.signal, null);
      assert.equal(record.exit_observed, true);
      assert.equal(record.exit_observed_at, observedAt);
      assert.equal(record.error, "ETIMEDOUT");
      assert.equal(record.cleanup_confirmed, true);
      assert.deepEqual(JSON.parse(readFileSync(`${stem}.stdout.log`, "utf8")), { ok: true });
      const state = await assertFixtureExited(grandchildPidFile);
      process.kill(unrelatedPid, 0);
      t.diagnostic(`${label}: rc=${record.rc}, grandchild=${state}, unrelated=${unrelatedPid} alive`);
    }
  } finally {
    try { process.kill(unrelatedPid, "SIGKILL"); } catch {}
    await assertFixtureExited(unrelatedPidFile);
  }
});

test("Windows 与 POSIX 后代筛选拒绝误杀复用 PID 并保留原后代树", () => {
  const winEntries = [
    { pid: 400, ppid: 1, creationMs: 5_000 }, // Reused root PID created after original spawn
    { pid: 401, ppid: 400, creationMs: 5_100 }, // Child of reused PID (must not be killed)
    { pid: 402, ppid: 400, creationMs: 1_050 }, // True direct child created while original root lived
    { pid: 403, ppid: 402, creationMs: 1_120 }, // True grandchild
    { pid: 404, ppid: 402, creationMs: 1_049 }, // Older unrelated process pointing to reused 402 PID
    { pid: 999, ppid: 1, creationMs: 1_060 }, // Unrelated process
  ];
  const winExited = selectWindowsDescendants(winEntries, {
    rootPid: 400,
    rootExited: true,
    spawnBeforeMs: 1_000,
    spawnAfterMs: 1_010,
    exitObservedRealMs: 1_200,
  });
  assert.equal(winExited.reusedRoot, true);
  assert.equal(winExited.includeRoot, false);
  assert.deepEqual(winExited.targets.map((item) => item.pid), [402, 403]);

  // Reused PID inside the 250ms spawn window must still cut off its own children once rootExited=true.
  const winFastReuse = selectWindowsDescendants([
    { pid: 400, ppid: 1, creationMs: 1_100 },
    { pid: 401, ppid: 400, creationMs: 1_110 },
  ], {
    rootPid: 400,
    rootExited: true,
    spawnBeforeMs: 1_000,
    spawnAfterMs: 1_010,
    exitObservedRealMs: 1_200,
  });
  assert.equal(winFastReuse.reusedRoot, true);
  assert.equal(winFastReuse.includeRoot, false);
  assert.deepEqual(winFastReuse.targets, []);

  // Even when a true earlier direct child also survives, the fast-reused root and its child are cut off.
  const winFastReuseWithTrueChild = selectWindowsDescendants([
    { pid: 400, ppid: 1, creationMs: 1_100 },
    { pid: 401, ppid: 400, creationMs: 1_110 },
    { pid: 402, ppid: 400, creationMs: 1_050 },
    { pid: 404, ppid: 402, creationMs: 1_049 },
  ], {
    rootPid: 400,
    rootExited: true,
    spawnBeforeMs: 1_000,
    spawnAfterMs: 1_010,
    exitObservedRealMs: 1_200,
  });
  assert.equal(winFastReuseWithTrueChild.reusedRoot, true);
  assert.equal(winFastReuseWithTrueChild.includeRoot, false);
  assert.deepEqual(winFastReuseWithTrueChild.targets.map((item) => item.pid), [402]);

  const winLiveTimeout = selectWindowsDescendants(winEntries, {
    rootPid: 400,
    rootExited: false,
    spawnBeforeMs: 1_000,
    spawnAfterMs: 1_010,
    exitObservedRealMs: null,
  });
  assert.equal(winLiveTimeout.reusedRoot, true);
  assert.equal(winLiveTimeout.includeRoot, false);
  assert.deepEqual(winLiveTimeout.targets.map((item) => item.pid), [402, 403]);

  // Recursive handle confirmation: a descendant whose parent was not confirmed must be skipped and flagged.
  const confirmedChain = filterConfirmedWindowsHandles([
    { pid: 402, ppid: 400, exactTicks: 10_500n },
    { pid: 403, ppid: 402, exactTicks: 11_200n },
  ], { rootPid: 400, reuseCutoffTicks: 12_000n });
  assert.equal(confirmedChain.unconfirmedSkipped, false);
  assert.deepEqual(confirmedChain.confirmed.map((item) => item.pid), [402, 403]);

  const unconfirmedParent = filterConfirmedWindowsHandles([
    { pid: 403, ppid: 402, exactTicks: 11_200n }, // Parent 402 was not locked/confirmed
    { pid: 405, ppid: 403, exactTicks: 11_300n }, // Cascades to grandchild
  ], { rootPid: 400, reuseCutoffTicks: null });
  assert.equal(unconfirmedParent.unconfirmedSkipped, true);
  assert.deepEqual(unconfirmedParent.confirmed, []);

  const earlierLockedChild = filterConfirmedWindowsHandles([
    { pid: 402, ppid: 400, exactTicks: 10_500n },
    { pid: 404, ppid: 402, exactTicks: 10_499n }, // Earlier than confirmed parent
    { pid: 405, ppid: 404, exactTicks: 10_600n }, // Cascades to child of unconfirmed 404
  ], { rootPid: 400, reuseCutoffTicks: null });
  assert.equal(earlierLockedChild.unconfirmedSkipped, true);
  assert.deepEqual(earlierLockedChild.confirmed.map((item) => item.pid), [402]);

  const parsedWithParens = parseLinuxProcStat(
    "512 (node (worker)) S 1 500 500 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 123456 0 0",
  );
  assert.deepEqual(parsedWithParens, {
    pid: 512, state: "S", ppid: 1, pgrp: 500, session: 500, starttime: 123456n,
  });

  // POSIX: if rootPid is alive after waitpid reaped original child, rootPid was reused.
  const posixReused = selectPosixDescendants([
    { pid: 500, state: "S", ppid: 1, pgrp: 500, session: 500, starttime: 900n },
    { pid: 501, state: "S", ppid: 500, pgrp: 500, session: 500, starttime: 901n },
  ], { rootPid: 500, rootExited: true, rootStartTicks: 100n });
  assert.equal(posixReused.reusedRoot, true);
  assert.deepEqual(posixReused.targets, []);

  // POSIX: when original root is absent, surviving members of its pgrp/session are selected.
  const posixSurviving = selectPosixDescendants([
    { pid: 501, state: "S", ppid: 1, pgrp: 500, session: 500, starttime: 105n },
    { pid: 502, state: "S", ppid: 501, pgrp: 502, session: 500, starttime: 110n },
    { pid: 503, state: "Z", ppid: 1, pgrp: 500, session: 500, starttime: 104n },
    { pid: 504, state: "S", ppid: 1, pgrp: 600, session: 600, starttime: 105n },
  ], { rootPid: 500, rootExited: true, rootStartTicks: 100n });
  assert.equal(posixSurviving.reusedRoot, false);
  assert.deepEqual(posixSurviving.targets.map((item) => item.pid), [501, 502]);
});

test("JSON 调用拒绝尾随输出与空结果，并接受完整多行 JSON", async () => {
  for (const [index, output] of ['{"ok":true}\nerror', '{"ok":true}\n{"ok":false}', ''].entries()) {
    const stem = join(run, `json-invalid-${index}`);
    await assert.rejects(runLoggedJsonCommand(process.execPath, [
      "--eval", `process.stdout.write(${JSON.stringify(output)});`,
    ], { stem, cwd: repo, timeout: 5_000 }), SyntaxError);
    assert.equal(JSON.parse(readFileSync(`${stem}.json`, "utf8")).rc, 0);
    assert.equal(readFileSync(`${stem}.stdout.log`, "utf8"), output);
  }
  const result = await runLoggedJsonCommand(process.execPath, [
    "--eval", 'console.log(JSON.stringify({ ok: true }, null, 2));',
  ], { stem: join(run, "json-multiline"), cwd: repo, timeout: 5_000 });
  assert.deepEqual(result.json, { ok: true });
});

test("JSON 调用超时保留部分输出、错误与进程树收尾记录", async () => {
  const stem = join(run, "json-timeout");
  const childCode = 'process.stdout.write("partial-json"); setInterval(() => {}, 1000);';
  const parentCode = `const child = require("node:child_process").spawn(process.execPath, ["--eval", ${JSON.stringify(childCode)}], { stdio: ["ignore", "inherit", "inherit"] }); console.error(child.pid); setInterval(() => {}, 1000);`;
  await assert.rejects(runLoggedJsonCommand(process.execPath, ["--eval", parentCode], {
    stem, cwd: repo, timeout: 2_000,
  }), { code: "ETIMEDOUT" });
  const record = JSON.parse(readFileSync(`${stem}.json`, "utf8"));
  assert.equal(record.error, "ETIMEDOUT");
  assert.equal(record.cleanup_confirmed, true);
  assert.equal(readFileSync(`${stem}.stdout.log`, "utf8"), "partial-json");
  await assertFixtureExited(`${stem}.stderr.log`);
});

test("外层 JSON 超时后实际退出内层 Node 测试进程", async (t) => {
  const stem = join(run, "outer-timeout");
  const inner = join(run, "nested-test");
  const pidFile = join(run, "nested-test.pid");
  const fixture = join(run, "nested-stall.test.mjs");
  const harness = new URL("../tests/fixtures/dsh-v4/io-harness.mjs", import.meta.url).href;
  writeFileSync(fixture, `import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync, renameSync, writeFileSync } from "node:fs";
test("stall under supervisor", async () => {
  assert.equal(JSON.parse(readFileSync(${JSON.stringify(`${inner}.started.json`)}, "utf8")).state, "pending");
  const pidFile = ${JSON.stringify(pidFile)};
  writeFileSync(pidFile + ".tmp", String(process.pid), { flag: "wx" });
  renameSync(pidFile + ".tmp", pidFile);
  await new Promise(() => setTimeout(() => process.exit(91), 15_000));
});`);
  const worker = `import { runLoggedJsonCommand } from ${JSON.stringify(harness)};
await runLoggedJsonCommand(process.execPath, ["--test", ${JSON.stringify(fixture)}], {
  stem: ${JSON.stringify(inner)}, useParentDeadline: true,
});`;
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => key !== "NODE_TEST_CONTEXT"));
  await assert.rejects(runLoggedJsonCommand(process.execPath, ["--input-type=module", "--eval", worker], {
    stem, cwd: repo, env, timeout: 2_500, superviseChildren: true,
  }), { code: "ETIMEDOUT" });
  const record = JSON.parse(readFileSync(`${stem}.json`, "utf8"));
  assert.equal(record.error, "ETIMEDOUT");
  assert.equal(record.exit_observed, true);
  const outerStart = JSON.parse(readFileSync(`${stem}.started.json`, "utf8"));
  const innerStart = JSON.parse(readFileSync(`${inner}.started.json`, "utf8"));
  assert.equal(innerStart.deadline, outerStart.deadline);
  assert.equal(innerStart.state, "pending");
  const native = JSON.parse(readFileSync(`${inner}.json`, "utf8"));
  assert.equal(native.error, "ETIMEDOUT");
  assert.equal(native.exit_observed, true);
  assert.equal(native.cleanup_confirmed, true);
  const state = await assertFixtureExited(pidFile);
  t.diagnostic(`outer rc=${record.rc}, signal=${record.signal}, inner rc=${native.rc}, signal=${native.signal}, nested fixture=${state}`);
});

for (const [phase, loseSupervisor] of [
  ["locate-project", "process.exit(23);"],
  ["metadata", "process.disconnect();"],
]) {
  test(`上级失联后确定退出 ${phase} 子进程并保留原生回执`, async (t) => {
    const stem = join(run, `lost-${phase}`);
    const inner = join(run, `cargo-${phase}`);
    const pidFile = `${inner}.pid`;
    const harness = new URL("../tests/fixtures/dsh-v4/io-harness.mjs", import.meta.url).href;
    const child = `import { existsSync, renameSync, writeFileSync } from "node:fs";
import { setTimeout as wait } from "node:timers/promises";
const pidFile = ${JSON.stringify(pidFile)};
const pendingPid = pidFile + ".tmp";
setTimeout(() => process.exit(91), 15_000);
writeFileSync(pendingPid, "", { flag: "wx" });
while (!existsSync(pidFile + ".publish")) await wait(20);
writeFileSync(pendingPid, String(process.pid));
renameSync(pendingPid, pidFile);`;
    const worker = `import assert from "node:assert/strict";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { setTimeout as wait } from "node:timers/promises";
import { runLoggedJsonCommand } from ${JSON.stringify(harness)};
const pidFile = ${JSON.stringify(pidFile)};
const pendingPid = pidFile + ".tmp";
const stage = runLoggedJsonCommand(process.execPath, ["--input-type=module", "--eval", ${JSON.stringify(child)}], {
  stem: ${JSON.stringify(inner)}, useParentDeadline: true,
}).then(() => ({ succeeded: true }), ({ code }) => ({ code }));
while (!existsSync(pendingPid)) await wait(20);
assert.equal(readFileSync(pendingPid, "utf8"), "");
assert(!existsSync(pidFile), "an incomplete PID cannot signal readiness");
writeFileSync(pidFile + ".publish", "", { flag: "wx" });
while (!existsSync(pidFile)) await wait(20);
const pid = Number(readFileSync(pidFile, "utf8"));
assert(Number.isSafeInteger(pid) && pid > 0);
process.kill(pid, 0);
assert.equal(JSON.parse(readFileSync(${JSON.stringify(`${inner}.started.json`)}, "utf8")).state, "pending");
assert(!existsSync(${JSON.stringify(`${inner}.json`)}));
${loseSupervisor}
console.log(JSON.stringify({ ...(await stage), connected: process.connected }));`;
    const outer = runLoggedJsonCommand(process.execPath, ["--input-type=module", "--eval", worker], {
      stem, cwd: repo, timeout: 10_000, superviseChildren: true,
    });
    if (phase === "locate-project") await assert.rejects(outer, { code: "COMMAND_FAILED", status: 23 });
    else assert.deepEqual((await outer).json, { code: "EPARENTLOST", connected: false });
    const state = await assertFixtureExited(pidFile);
    const receiptPath = `${inner}.json`;
    const evidenceDeadline = Date.now() + 3_000;
    while (!existsSync(receiptPath) && Date.now() < evidenceDeadline) await wait(30);
    const native = JSON.parse(readFileSync(receiptPath, "utf8"));
    const start = JSON.parse(readFileSync(`${inner}.started.json`, "utf8"));
    assert.equal(start.state, "pending");
    assert.equal(start.deadline, JSON.parse(readFileSync(`${stem}.started.json`, "utf8")).deadline);
    assert.equal(native.error, "EPARENTLOST");
    assert.equal(native.exit_observed, true);
    assert.equal(native.cleanup_confirmed, true);
    assert.notEqual(native.rc, 23);
    assert.notEqual(native.rc, 91);
    t.diagnostic(`${phase}: rc=${native.rc}, signal=${native.signal}, fixture=${state}`);
  });
}

test("缺少最终回执时保留启动记录并报告内层终态未知", async () => {
  const stem = join(run, "unknown-supervisor");
  const inner = join(run, "unknown-stage");
  const harness = new URL("../tests/fixtures/dsh-v4/io-harness.mjs", import.meta.url).href;
  // An occupied log path stops the observer before it can publish a final receipt.
  writeFileSync(`${inner}.stdout.log`, "occupied", { flag: "wx" });
  const worker = `import { runLoggedJsonCommand } from ${JSON.stringify(harness)};
try {
  await runLoggedJsonCommand(process.execPath, ["--eval", "process.exit(17)"], {
    stem: ${JSON.stringify(inner)}, useParentDeadline: true,
  });
} catch ({ code, status }) {
  console.log(JSON.stringify({ code, status }));
}`;
  const result = await runLoggedJsonCommand(process.execPath, ["--input-type=module", "--eval", worker], {
    stem, cwd: repo, timeout: 5_000, superviseChildren: true,
  });
  assert.deepEqual(result.json, { code: "COMMAND_OUTCOME_UNKNOWN" });
  assert.equal(JSON.parse(readFileSync(`${inner}.started.json`, "utf8")).state, "pending");
  assert(!existsSync(`${inner}.json`));
});

const runQualification = (args, env = process.env) => {
  const result = spawnSync(process.execPath, ["scripts/verify-dsh-rc2-qualification.mjs", ...args], {
    cwd: repo, env, encoding: "utf8", timeout: 30_000,
  });
  assert.ifError(result.error);
  const first = JSON.parse(result.stdout.trim().split(/\r?\n/)[0]);
  return { result, status: JSON.parse(readFileSync(join(repo, first.run, "status.json"), "utf8")) };
};

test("验收预检失败也持久化 failed 终态", () => {
  const { result, status } = runQualification(["--dsh-package", join(run, "absent-package.json")]);
  assert.equal(result.status, 1);
  assert.equal(status.status, "failed");
  assert.equal(status.error.code, "ENOENT");
});

test("验收复核包目录外的依赖入口字节", () => {
  const root = join(run, "binding-fixture");
  const pkg = join(root, "package");
  mkdirSync(pkg, { recursive: true });
  const anchor = join(pkg, "package.json");
  writeFileSync(anchor, JSON.stringify({ name: "@deepseek-ai/dsh", version: "0.2.2-rc.2" }), { flag: "wx" });
  let mutableEntry;
  for (const name of ["dsh-session", "dsh-session-format-v3-to-v4", "dsh-session-persistence-jsonl", "dsh-token-meter"]) {
    const module = join(root, "node_modules", "@deepseek-ai", name);
    mkdirSync(module, { recursive: true });
    writeFileSync(join(module, "package.json"), JSON.stringify({ name: `@deepseek-ai/${name}`, exports: "./index.mjs" }), { flag: "wx" });
    const entry = join(module, "index.mjs");
    writeFileSync(entry, "export const marker = 1;", { flag: "wx" });
    mutableEntry = entry;
  }
  const hook = join(root, "mutate-entry.mjs");
  writeFileSync(hook, `import { writeFileSync } from "node:fs"; if (process.execArgv.includes("--eval")) writeFileSync(${JSON.stringify(mutableEntry)}, "export const marker = 2;");`, { flag: "wx" });
  const args = ["--dsh-package", anchor, "--only", "script-syntax"];
  const changed = runQualification(args, {
    ...process.env, NODE_OPTIONS: `${process.env.NODE_OPTIONS ?? ""} --import=${pathToFileURL(hook).href}`,
  });
  assert.equal(changed.result.status, 1);
  assert.equal(changed.status.status, "failed");
  assert.equal(changed.status.commands[0].rc, 0);
  assert.equal(changed.status.installation_binding_matches, true);
  assert.equal(changed.status.module_entry_binding_matches, false);
  const unchanged = runQualification(args);
  assert.equal(unchanged.result.status, 0);
  assert.equal(unchanged.status.status, "passed");
  assert.equal(unchanged.status.full_qualification, false);
  assert.equal(unchanged.status.module_entry_binding_matches, true);
  // 最终摘要读取失败必须覆盖 running 状态，而非只依赖子命令 rc。
  writeFileSync(hook, `import { unlinkSync } from "node:fs"; if (process.execArgv.includes("--eval")) unlinkSync(${JSON.stringify(mutableEntry)});`);
  const removed = runQualification(args, {
    ...process.env, NODE_OPTIONS: `${process.env.NODE_OPTIONS ?? ""} --import=${pathToFileURL(hook).href}`,
  });
  assert.equal(removed.result.status, 1);
  assert.equal(removed.status.status, "failed");
  assert.equal(removed.status.commands[0].rc, 0);
  assert.equal(removed.status.error.code, "MODULE_NOT_FOUND");
});
