/** 仅用于合成核验：跨进程回执、公开 I/O 屏障与有界等待。 */
import assert from "node:assert/strict";
import { fork, spawn, spawnSync } from "node:child_process";
import fs from "node:fs/promises";
import { closeSync, lstatSync, mkdirSync, mkdtempSync, openSync, readFileSync, realpathSync, renameSync, writeFileSync } from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { isAbsolute, join, relative, resolve } from "node:path";

const DEADLINE_MS = 15_000;
const COMMAND_DEADLINE_ENV = "SVAULT_COMMAND_DEADLINE";
const commandError = (code) => Object.assign(new Error(code), { code });

export function inside(root, path) {
  const rel = relative(root, path);
  assert(
    rel !== "" &&
      !isAbsolute(rel) &&
      rel !== ".." &&
      !rel.startsWith("../") &&
      !rel.startsWith("..\\"),
  );
}

/** 仅复用父 target；每次创建独占新目录，拒绝链接且永不自动清理。 */
export function createProtectedRun(repo, prefix) {
  assert(/^[a-z0-9-]+-$/.test(prefix));
  const root = realpathSync(repo);
  const target = join(root, "target");
  try {
    mkdirSync(target);
  } catch (error) {
    assert.equal(error.code, "EEXIST");
  }
  const info = lstatSync(target);
  assert(info.isDirectory() && !info.isSymbolicLink());
  assert.equal(realpathSync(target), target);
  inside(root, realpathSync(target));
  const run = mkdtempSync(join(target, prefix));
  const created = lstatSync(run);
  assert(created.isDirectory() && !created.isSymbolicLink());
  assert.equal(realpathSync(run), run);
  inside(target, realpathSync(run));
  return run;
}

/** 超时时先终止进程树，再等待直接子进程退出；适用于输出直接写入文件的核验命令。 */
export async function runLoggedCommand(command, args, {
  timeout,
  deadline = Date.now() + timeout,
  cancellation,
  superviseChildren = false,
  cleanupTimeout = 10_000,
  ...options
}) {
  assert(Number.isSafeInteger(deadline), "a command requires a deadline");
  const remaining = deadline - Date.now();
  if (remaining <= 0 || cancellation?.aborted) {
    return { status: null, signal: null, exit_observed: false,
      error: commandError(remaining <= 0 ? "ETIMEDOUT" : "EPARENTLOST") };
  }
  const child = spawn(command, args, { ...options, detached: process.platform !== "win32", windowsHide: true });
  let observed;
  const exited = new Promise((accept) => {
    child.once("error", (error) => accept({ status: null, signal: null, exit_observed: false, error }));
    child.once("exit", (status, signal) => {
      observed = { status, signal, exit_observed: true, exit_observed_at: Date.now() };
      accept(observed);
    });
  });
  const expired = Symbol("expired");
  const lost = Symbol("lost");
  let timer;
  let onLost;
  const wait = (ms) => new Promise((accept) => {
    timer = setTimeout(() => accept(expired), ms);
  });
  const interrupted = new Promise((accept) => {
    onLost = () => accept(lost);
    cancellation?.addEventListener("abort", onLost, { once: true });
  });
  try {
    const first = await Promise.race([exited, wait(Math.max(0, deadline - Date.now())), interrupted]);
    clearTimeout(timer);
    if (first !== expired && first !== lost) {
      // An exit callback can run before the timer callback even after the shared deadline.
      if (first.exit_observed_at >= deadline) {
        return { ...first, error: commandError("ETIMEDOUT"), cleanup_confirmed: false };
      }
      return first;
    }

    if (superviseChildren) {
      // Give the watchdog time to publish the stage outcome before a tree kill can reach it.
      // The watchdog's own deadline still stops the command at the original cutoff.
      if (child.connected) child.disconnect();
      const settled = await Promise.race([exited, wait(cleanupTimeout)]);
      clearTimeout(timer);
      if (settled !== expired) return { ...settled, error: commandError("ETIMEDOUT") };
    }

    const code = first === lost && Date.now() < deadline ? "EPARENTLOST" : "ETIMEDOUT";
    let treeStopped = false;
    if (child.pid && process.platform === "win32") {
      // 必须在父进程仍存活时按 PID 找树，不能先 child.kill()。
      const killed = spawnSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], {
        stdio: "ignore", windowsHide: true, timeout: cleanupTimeout,
      });
      treeStopped = !killed.error && killed.status === 0;
    } else if (child.pid) {
      try {
        process.kill(-child.pid, "SIGKILL");
        treeStopped = true;
      } catch (error) {
        treeStopped = error.code === "ESRCH";
      }
    }
    const last = await Promise.race([exited, wait(cleanupTimeout)]);
    if (last === expired) child.unref();
    return {
      status: null, signal: null, exit_observed: false, ...observed,
      error: commandError(code),
      cleanup_confirmed: treeStopped && last !== expired && !!observed,
    };
  } finally {
    clearTimeout(timer);
    cancellation?.removeEventListener("abort", onLost);
  }
}

// The process that observes the actual child writes its native outcome, even if the caller has exited.
export async function writeCommandReceipt(command, args, { stem, superviseChildren = false, ...options }) {
  const stdoutFd = openSync(`${stem}.stdout.log`, "wx");
  let stderrFd;
  let result;
  try {
    stderrFd = openSync(`${stem}.stderr.log`, "wx");
    result = await runLoggedCommand(command, args, {
      ...options,
      superviseChildren,
      stdio: superviseChildren ? ["ignore", stdoutFd, stderrFd, "ipc"] : ["ignore", stdoutFd, stderrFd],
    });
  } finally {
    closeSync(stdoutFd);
    if (stderrFd !== undefined) closeSync(stderrFd);
  }
  const pending = `${stem}.outcome.tmp`;
  writeFileSync(pending, JSON.stringify({
    command, args, rc: result.status, signal: result.signal, exit_observed: result.exit_observed,
    exit_observed_at: result.exit_observed_at, error: result.error?.code, cleanup_confirmed: result.cleanup_confirmed,
  }, null, 2), { flag: "wx" });
  renameSync(pending, `${stem}.json`);
}

async function watchCommand(command, args, options) {
  // The observer must outlive its IPC parent long enough to settle the actual command.
  const child = fork(new URL("./io-command-watchdog.mjs", import.meta.url), [], {
    execArgv: [], detached: true, stdio: "ignore", windowsHide: true,
  });
  const disconnect = () => { if (child.connected) child.disconnect(); };
  const exited = new Promise((accept) => {
    child.once("error", accept);
    child.once("exit", () => accept());
  });
  try {
    process.once("disconnect", disconnect);
    if (!process.connected) disconnect();
    else child.send({ command, args, options }, (error) => { if (error) disconnect(); });
    const error = await exited;
    if (error) throw error;
  } finally {
    process.removeListener("disconnect", disconnect);
  }
}

/** Persist the command and deadline before launch. A missing native record leaves the exit unknown. */
export async function runLoggedJsonCommand(command, args, { stem, timeout, superviseChildren = false,
  useParentDeadline = false, ...options }) {
  let deadline;
  if (useParentDeadline) {
    deadline = Number(process.env[COMMAND_DEADLINE_ENV]);
    assert(process.connected && timeout === undefined && !superviseChildren && Number.isSafeInteger(deadline),
      "a nested command requires an IPC supervisor and its deadline");
  } else {
    assert(Number.isSafeInteger(timeout) && timeout > 0, "a command requires a positive deadline");
    deadline = Date.now() + timeout;
  }
  writeFileSync(`${stem}.started.json`, JSON.stringify({ command, args, deadline, state: "pending" }), { flag: "wx" });
  const execution = { ...options, stem, deadline };
  if (useParentDeadline) {
    await watchCommand(command, args, execution);
  } else {
    if (superviseChildren) {
      execution.env = { ...(options.env ?? process.env), [COMMAND_DEADLINE_ENV]: String(deadline) };
    }
    await writeCommandReceipt(command, args, { ...execution, superviseChildren });
  }
  let result;
  try {
    result = JSON.parse(readFileSync(`${stem}.json`, "utf8"));
  } catch (error) {
    if (error.code === "ENOENT") throw commandError("COMMAND_OUTCOME_UNKNOWN");
    throw error;
  }
  if (result.error) {
    throw Object.assign(commandError(result.error), { status: result.rc, signal: result.signal });
  }
  if (!result.exit_observed || result.rc !== 0 || result.signal) {
    throw Object.assign(new Error(`command failed: rc=${result.rc}, signal=${result.signal}`), {
      code: "COMMAND_FAILED", status: result.rc, signal: result.signal,
    });
  }
  const stdout = readFileSync(`${stem}.stdout.log`, "utf8").trim();
  const stderr = readFileSync(`${stem}.stderr.log`, "utf8");
  const json = JSON.parse(stdout);
  return { status: result.rc, stdout, stderr, json };
}

export async function bounded(promise) {
  let timer;
  try {
    return await Promise.race([
      promise,
      new Promise((_, reject) => {
        timer = setTimeout(
          () => reject(new Error("fixture deadline exceeded")),
          DEADLINE_MS,
        );
      }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

export async function startPeer(run, packagePath) {
  const child = fork(
    new URL("./persistence-peer.mjs", import.meta.url),
    ["--run", run, "--dsh-package", packagePath],
    { stdio: ["ignore", "ignore", "pipe", "ipc"] },
  );
  const pending = new Map();
  let next = 0;
  let ready;
  let readyFailed;
  const startup = new Promise((accept, reject) => {
    ready = accept;
    readyFailed = reject;
  });
  const exited = new Promise((accept) => {
    child.once("exit", (code, signal) => {
      const error = new Error(`fixture peer exited (${code ?? signal})`);
      readyFailed(error);
      for (const waiter of pending.values()) waiter.reject(error);
      pending.clear();
      accept({ code, signal });
    });
  });
  child.on("error", (error) => {
    readyFailed(error);
    for (const waiter of pending.values()) waiter.reject(error);
  });
  child.stderr.resume();
  child.on("message", (message) => {
    if (message.ready) return ready(message.pid);
    const waiter = pending.get(message.id);
    if (!waiter) return;
    pending.delete(message.id);
    if (message.ok) waiter.resolve(message.result);
    else
      waiter.reject(
        Object.assign(
          new Error("fixture peer operation failed"),
          message.error,
        ),
      );
  });
  const call = async (op, data = {}) => {
    const requestId = next++;
    try {
      return await bounded(
        new Promise((accept, reject) => {
          pending.set(requestId, { resolve: accept, reject });
          child.send({ ...data, op, requestId }, (error) => {
            if (error) reject(error);
          });
        }),
      );
    } finally {
      pending.delete(requestId);
    }
  };
  try {
    const pid = await bounded(startup);
    assert.notEqual(pid, process.pid);
    return {
      call,
      async stop() {
        try {
          await call("stop");
          assert.equal((await bounded(exited)).code, 0);
        } finally {
          if (child.exitCode === null && child.signalCode === null) {
            child.kill();
            await bounded(exited);
          }
        }
      },
    };
  } catch (error) {
    child.kill();
    await bounded(exited);
    throw error;
  }
}

/** 在真实 I/O 返回后、调用方获得结果前完成对照动作；finally 恢复方法。 */
export async function ioWindow(operation, path, onHit, action) {
  const original = fs[operation];
  const trace = [];
  fs[operation] = async (...args) => {
    const result = await original(...args);
    if (typeof args[0] === "string" && resolve(args[0]) === resolve(path)) {
      trace.push({ call: trace.length + 1, bytes: result?.byteLength });
      await onHit(trace.length);
    }
    return result;
  };
  syncBuiltinESMExports();
  try {
    const value = await bounded(Promise.resolve().then(action));
    assert(
      trace.length > 0,
      "the intended native I/O boundary was not reached",
    );
    return { value, trace };
  } finally {
    fs[operation] = original;
    syncBuiltinESMExports();
  }
}

/** 包装真正打开的句柄，只在指定大小的读取完成后设置屏障，不注入 reader 状态。 */
export async function fileReadWindow(path, size, onHit, action) {
  const original = fs.open;
  let hits = 0;
  fs.open = async (...args) => {
    const handle = await original(...args);
    if (resolve(args[0]) !== resolve(path)) return handle;
    const read = handle.read.bind(handle);
    handle.read = async (...readArgs) => {
      const value = await read(...readArgs);
      if (readArgs[0]?.length === size && value.bytesRead > 0) {
        hits += 1;
        await onHit(hits);
      }
      return value;
    };
    return handle;
  };
  syncBuiltinESMExports();
  try {
    const value = await bounded(Promise.resolve().then(action));
    assert(hits > 0, "the intended file-handle read was not reached");
    return { value, hits };
  } finally {
    fs.open = original;
    syncBuiltinESMExports();
  }
}
