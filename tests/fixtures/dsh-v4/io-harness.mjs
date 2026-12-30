/** 仅用于合成核验：跨进程回执、公开 I/O 屏障与有界等待。 */
import assert from "node:assert/strict";
import { fork, spawn, spawnSync } from "node:child_process";
import fs from "node:fs/promises";
import {
  closeSync,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readdirSync,
  readFileSync,
  realpathSync,
  renameSync,
  writeFileSync,
} from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { isAbsolute, join, relative, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

const DEADLINE_MS = 15_000;
const COMMAND_DEADLINE_ENV = "SVAULT_COMMAND_DEADLINE";
const WINDOWS_CLOCK_SLOP_MS = 250;
const CLEANUP_POLL_MS = 20;
const DOTNET_EPOCH_TICKS = 621355968000000000n;
const realDateNow = Date.now;
const commandError = (code) => Object.assign(new Error(code), { code });
const msToDotNetTicks = (ms) => String(BigInt(Math.trunc(ms)) * 10_000n + DOTNET_EPOCH_TICKS);

export function parseLinuxProcStat(raw) {
  const open = raw.indexOf("(");
  const close = raw.lastIndexOf(")");
  if (open <= 0 || close <= open) return null;
  const pid = Number(raw.slice(0, open).trim());
  const fields = raw.slice(close + 1).trim().split(/\s+/);
  if (!Number.isSafeInteger(pid) || pid <= 0 || fields.length < 20) return null;
  const state = fields[0];
  const ppid = Number(fields[1]);
  const pgrp = Number(fields[2]);
  const session = Number(fields[3]);
  let starttime;
  try {
    starttime = BigInt(fields[19]);
  } catch {
    return null;
  }
  if (!Number.isSafeInteger(ppid) || !Number.isSafeInteger(pgrp) || !Number.isSafeInteger(session)) return null;
  return { pid, state, ppid, pgrp, session, starttime };
}

export function selectPosixDescendants(entries, { rootPid, rootExited, rootStartTicks = null }) {
  const live = entries.filter((entry) => entry && entry.state !== "Z");
  const rootEntry = live.find((entry) => entry.pid === rootPid);
  if (rootExited) {
    // Once waitpid has reaped the child, a live process with the same PID is a reused PID.
    if (rootEntry) return { reusedRoot: true, targets: [] };
    const targets = live.filter((entry) =>
      entry.pid !== rootPid &&
      (entry.pgrp === rootPid || entry.session === rootPid) &&
      (rootStartTicks === null || entry.starttime === undefined || entry.starttime >= rootStartTicks),
    );
    return { reusedRoot: false, targets };
  }
  if (rootEntry && rootStartTicks !== null && rootEntry.starttime !== undefined && rootEntry.starttime !== rootStartTicks) {
    return { reusedRoot: true, targets: [] };
  }
  const targets = live.filter((entry) =>
    (entry.pid === rootPid || entry.pgrp === rootPid || entry.session === rootPid) &&
    (rootStartTicks === null || entry.starttime === undefined || entry.starttime >= rootStartTicks),
  );
  return { reusedRoot: false, targets };
}

export function selectWindowsDescendants(entries, {
  rootPid,
  rootExited,
  spawnBeforeMs,
  spawnAfterMs,
  exitObservedRealMs = null,
}) {
  const minCreationMs = spawnBeforeMs - WINDOWS_CLOCK_SLOP_MS;
  const maxRootCreationMs = spawnAfterMs + WINDOWS_CLOCK_SLOP_MS;
  const maxDirectChildMs = (exitObservedRealMs ?? realDateNow()) + WINDOWS_CLOCK_SLOP_MS;
  const rootEntry = entries.find((entry) => entry.pid === rootPid);
  const rootMatchesSpawn = Boolean(
    rootEntry && rootEntry.creationMs >= minCreationMs && rootEntry.creationMs <= maxRootCreationMs,
  );
  const includeRoot = !rootExited && rootMatchesSpawn;
  // Once the direct child has exited, ANY live process with the same PID is treated as
  // reused (even inside the spawn clock window) and cuts off its descendants.
  const reusedRoot = rootExited ? Boolean(rootEntry) : Boolean(rootEntry && !rootMatchesSpawn);
  const reuseCutoffMs = rootExited
    ? (rootEntry ? rootEntry.creationMs : null)
    : (rootEntry && rootEntry.creationMs > maxRootCreationMs ? rootEntry.creationMs : null);

  const selected = [];
  const visited = new Set();
  if (includeRoot) {
    selected.push(rootEntry);
    visited.add(rootEntry.pid);
  }
  for (const entry of entries) {
    if (entry.pid === rootPid || entry.ppid !== rootPid) continue;
    if (entry.creationMs < minCreationMs || entry.creationMs > maxDirectChildMs) continue;
    if (reuseCutoffMs !== null && entry.creationMs >= reuseCutoffMs) continue;
    if (!visited.has(entry.pid)) {
      visited.add(entry.pid);
      selected.push(entry);
    }
  }
  for (let index = 0; index < selected.length; index += 1) {
    const parent = selected[index];
    for (const entry of entries) {
      if (visited.has(entry.pid)) continue;
      if (!includeRoot && entry.pid === rootPid) continue;
      if (entry.ppid !== parent.pid) continue;
      // Never pull in a node created earlier than its parent on the same host clock.
      if (entry.creationMs < parent.creationMs) continue;
      visited.add(entry.pid);
      selected.push(entry);
    }
  }
  return {
    reusedRoot,
    includeRoot,
    targets: selected.map(({ pid, creationMs }) => ({ pid, creationMs })),
  };
}

export function filterConfirmedWindowsHandles(locked, { rootPid, reuseCutoffTicks = null }) {
  const confirmedByPid = new Map();
  const confirmed = [];
  let unconfirmedSkipped = false;
  for (const item of locked) {
    if (item.ppid === rootPid) {
      if (reuseCutoffTicks === null || item.exactTicks < reuseCutoffTicks) {
        confirmedByPid.set(item.pid, item);
        confirmed.push(item);
      }
    } else {
      const parent = confirmedByPid.get(item.ppid);
      if (parent && item.exactTicks >= parent.exactTicks) {
        confirmedByPid.set(item.pid, item);
        confirmed.push(item);
      } else {
        unconfirmedSkipped = true;
      }
    }
  }
  return { confirmed, unconfirmedSkipped };
}

function readLinuxProcStat(pid) {
  try {
    return parseLinuxProcStat(readFileSync(`/proc/${pid}/stat`, "utf8"));
  } catch {
    return null;
  }
}

function readPosixProcessTable(remainingMs) {
  if (process.platform === "linux") {
    const entries = [];
    for (const name of readdirSync("/proc")) {
      if (!/^\d+$/.test(name)) continue;
      const parsed = readLinuxProcStat(Number(name));
      if (parsed) entries.push(parsed);
    }
    return entries;
  }
  const result = spawnSync("ps", ["-axo", "pid=,ppid=,pgid=,sess=,stat="], {
    encoding: "utf8",
    timeout: Math.max(500, remainingMs),
    windowsHide: true,
  });
  if (result.error || result.status !== 0 || result.signal !== null) return null;
  const entries = [];
  for (const line of result.stdout.split(/\r?\n/)) {
    const match = /^\s*(\d+)\s+(\d+)\s+(\d+)\s+(\d+)\s+(\S+)/.exec(line);
    if (!match) continue;
    entries.push({
      pid: Number(match[1]),
      ppid: Number(match[2]),
      pgrp: Number(match[3]),
      session: Number(match[4]),
      state: match[5][0],
    });
  }
  return entries;
}

async function cleanupPosixExitedDescendants(rootPid, { rootStartTicks, cleanupTimeout }) {
  const cleanupEnd = realDateNow() + cleanupTimeout;
  let anyKillFailed = false;
  while (true) {
    const remainingMs = cleanupEnd - realDateNow();
    const entries = readPosixProcessTable(remainingMs);
    if (!entries) return false;
    const { reusedRoot, targets } = selectPosixDescendants(entries, {
      rootPid,
      rootExited: true,
      rootStartTicks,
    });
    if (reusedRoot || targets.length === 0) return !anyKillFailed;
    for (const target of targets) {
      if (process.platform === "linux") {
        const current = readLinuxProcStat(target.pid);
        if (
          !current ||
          current.state === "Z" ||
          current.starttime !== target.starttime ||
          (current.pgrp !== rootPid && current.session !== rootPid)
        ) {
          continue;
        }
      }
      try {
        process.kill(target.pid, "SIGKILL");
      } catch (error) {
        if (error.code !== "ESRCH") anyKillFailed = true;
      }
    }
    const left = cleanupEnd - realDateNow();
    if (left <= 0) return false;
    await sleep(Math.min(CLEANUP_POLL_MS, left));
  }
}

function resolvePowerShell() {
  if (process.env.SystemRoot) {
    const full = join(process.env.SystemRoot, "System32", "WindowsPowerShell", "v1.0", "powershell.exe");
    if (existsSync(full)) return full;
  }
  return "powershell.exe";
}

const WINDOWS_EXITED_CLEANUP_SCRIPT = [
  "$ErrorActionPreference = 'Stop'",
  "$cfg = ConvertFrom-Json $env:SVAULT_CLEANUP_CONFIG",
  "$rootPid = [int]$cfg.rootPid",
  "$minCreationTicks = [long]$cfg.minCreationTicks",
  "$maxDirectChildTicks = [long]$cfg.maxDirectChildTicks",
  "$cleanupEndTicks = [long]$cfg.cleanupEndTicks",
  "$anyFailed = $false",
  "while ($true) {",
  "  $entries = @(Get-CimInstance Win32_Process -Property ProcessId,ParentProcessId,CreationDate | ForEach-Object {",
  "    if ($null -ne $_.CreationDate) {",
  "      [PSCustomObject]@{",
  "        pid = [int]$_.ProcessId",
  "        ppid = [int]$_.ParentProcessId",
  "        cimTicks = [long]$_.CreationDate.ToUniversalTime().Ticks",
  "      }",
  "    }",
  "  })",
  "  $rootEntry = $null",
  "  foreach ($e in $entries) { if ($e.pid -eq $rootPid) { $rootEntry = $e; break } }",
  "  $reuseCutoffTicks = if ($null -ne $rootEntry) { $rootEntry.cimTicks } else { $null }",
  "  $selected = New-Object System.Collections.ArrayList",
  "  $visited = @{}",
  "  foreach ($e in $entries) {",
  "    if ($e.pid -eq $rootPid -or $e.ppid -ne $rootPid) { continue }",
  "    if ($e.cimTicks -lt $minCreationTicks -or $e.cimTicks -gt $maxDirectChildTicks) { continue }",
  "    if ($null -ne $reuseCutoffTicks -and $e.cimTicks -ge $reuseCutoffTicks) { continue }",
  "    if (-not $visited.ContainsKey($e.pid)) {",
  "      $visited[$e.pid] = $true",
  "      [void]$selected.Add($e)",
  "    }",
  "  }",
  "  for ($i = 0; $i -lt $selected.Count; $i++) {",
  "    $parent = $selected[$i]",
  "    foreach ($e in $entries) {",
  "      if ($visited.ContainsKey($e.pid) -or $e.pid -eq $rootPid) { continue }",
  "      if ($e.ppid -ne $parent.pid) { continue }",
  "      if ($e.cimTicks -lt $parent.cimTicks) { continue }",
  "      $visited[$e.pid] = $true",
  "      [void]$selected.Add($e)",
  "    }",
  "  }",
  "  if ($selected.Count -eq 0) {",
  "    [PSCustomObject]@{ ok = (-not $anyFailed) } | ConvertTo-Json -Compress",
  "    exit 0",
  "  }",
  "  $locked = @()",
  "  $killedOrMatched = 0",
  "  $unconfirmedSkipped = $false",
  "  try {",
  "    foreach ($cand in $selected) {",
  "      $proc = $null",
  "      try {",
  "        $proc = [System.Diagnostics.Process]::GetProcessById($cand.pid)",
  "      } catch [System.ArgumentException] {",
  "        continue",
  "      } catch [System.InvalidOperationException] {",
  "        continue",
  "      } catch {",
  "        $anyFailed = $true",
  "        continue",
  "      }",
  "      $keep = $false",
  "      try {",
  "        # Explicitly open and pin the underlying native handle on .NET Framework before HasExited/StartTime.",
  "        [void]$proc.Handle",
  "        if (-not $proc.HasExited) {",
  "          $exactTicks = [long]$proc.StartTime.ToUniversalTime().Ticks",
  "          # Win32_Process.CreationDate is DMTF microsecond-truncated (10 ticks = 1 us).",
  "          # Keep this explicitly pinned handle open across verification and Kill().",
  "          $exactUsTicks = $exactTicks - ($exactTicks % 10)",
  "          if ($exactUsTicks -eq $cand.cimTicks) {",
  "            $locked += [PSCustomObject]@{ pid = $cand.pid; ppid = $cand.ppid; exactTicks = $exactTicks; proc = $proc }",
  "            $keep = $true",
  "          }",
  "        }",
  "      } catch [System.InvalidOperationException] {",
  "      } catch {",
  "        $anyFailed = $true",
  "      } finally {",
  "        if (-not $keep) { $proc.Dispose() }",
  "      }",
  "    }",
  "    $confirmedByPid = @{}",
  "    $toKill = New-Object System.Collections.ArrayList",
  "    foreach ($item in $locked) {",
  "      if ($item.ppid -eq $rootPid) {",
  "        if ($null -eq $reuseCutoffTicks -or $item.exactTicks -lt $reuseCutoffTicks) {",
  "          $confirmedByPid[$item.pid] = $item",
  "          [void]$toKill.Add($item)",
  "        }",
  "      } else {",
  "        if ($confirmedByPid.ContainsKey($item.ppid) -and $item.exactTicks -ge $confirmedByPid[$item.ppid].exactTicks) {",
  "          $confirmedByPid[$item.pid] = $item",
  "          [void]$toKill.Add($item)",
  "        } else {",
  "          $anyFailed = $true",
  "          $unconfirmedSkipped = $true",
  "        }",
  "      }",
  "    }",
  "    $killedOrMatched = $toKill.Count",
  "    foreach ($item in $toKill) {",
  "      try {",
  "        if (-not $item.proc.HasExited) {",
  "          $item.proc.Kill()",
  "          [void]$item.proc.WaitForExit(3000)",
  "        }",
  "      } catch [System.InvalidOperationException] {",
  "      } catch {",
  "        $exitedNow = $false",
  "        try { $exitedNow = $item.proc.HasExited } catch {}",
  "        if (-not $exitedNow) { $anyFailed = $true }",
  "      }",
  "    }",
  "  } finally {",
  "    foreach ($item in $locked) { try { $item.proc.Dispose() } catch {} }",
  "  }",
  "  if ($killedOrMatched -eq 0 -and $unconfirmedSkipped) {",
  "    [PSCustomObject]@{ ok = $false } | ConvertTo-Json -Compress",
  "    exit 0",
  "  }",
  "  if ([DateTime]::UtcNow.Ticks -ge $cleanupEndTicks) {",
  "    [PSCustomObject]@{ ok = $false } | ConvertTo-Json -Compress",
  "    exit 0",
  "  }",
  `  Start-Sleep -Milliseconds ${CLEANUP_POLL_MS}`,
  "}",
].join("\n");

function cleanupWindowsExitedDescendants(rootPid, {
  spawnBeforeMs,
  exitObservedRealMs,
  cleanupTimeout,
}) {
  const nowMs = realDateNow();
  const cleanupEndMs = nowMs + cleanupTimeout;
  const config = {
    rootPid,
    minCreationTicks: msToDotNetTicks(spawnBeforeMs - WINDOWS_CLOCK_SLOP_MS),
    maxDirectChildTicks: msToDotNetTicks((exitObservedRealMs ?? nowMs) + WINDOWS_CLOCK_SLOP_MS),
    cleanupEndTicks: msToDotNetTicks(cleanupEndMs),
  };
  const env = { ...process.env, SVAULT_CLEANUP_CONFIG: JSON.stringify(config) };
  const result = spawnSync(
    resolvePowerShell(),
    ["-NoProfile", "-NonInteractive", "-Command", WINDOWS_EXITED_CLEANUP_SCRIPT],
    {
      env,
      encoding: "utf8",
      timeout: Math.max(1_000, cleanupTimeout + 2_000),
      windowsHide: true,
    },
  );
  if (result.error || result.status !== 0 || result.signal !== null) return false;
  try {
    return JSON.parse(result.stdout.trim()).ok === true;
  } catch {
    return false;
  }
}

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
  const spawnBeforeMs = realDateNow();
  const child = spawn(command, args, { ...options, detached: process.platform !== "win32", windowsHide: true });
  const rootStartTicks = process.platform === "linux" && child.pid ? readLinuxProcStat(child.pid)?.starttime ?? null : null;
  let observed;
  let exitObservedRealMs = null;
  const exited = new Promise((accept) => {
    child.once("error", (error) => accept({ status: null, signal: null, exit_observed: false, error }));
    child.once("exit", (status, signal) => {
      exitObservedRealMs = realDateNow();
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
        let cleanupConfirmed = false;
        if (first.exit_observed && child.pid) {
          cleanupConfirmed = process.platform === "win32"
            ? cleanupWindowsExitedDescendants(child.pid, {
              spawnBeforeMs,
              exitObservedRealMs,
              cleanupTimeout,
            })
            : await cleanupPosixExitedDescendants(child.pid, {
              rootStartTicks,
              cleanupTimeout,
            });
        }
        return { ...first, error: commandError("ETIMEDOUT"), cleanup_confirmed: cleanupConfirmed };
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
    const cleanupStart = realDateNow();
    let treeStopped = false;
    if (child.pid && process.platform === "win32") {
      if (!observed) {
        // 必须在父进程仍存活时按 PID 找树，不能先 child.kill()；保留原生 taskkill /T 路径不依赖 CIM。
        const killed = spawnSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], {
          stdio: "ignore", windowsHide: true, timeout: cleanupTimeout,
        });
        treeStopped = !killed.error && killed.status === 0;
      } else {
        treeStopped = cleanupWindowsExitedDescendants(child.pid, {
          spawnBeforeMs,
          exitObservedRealMs,
          cleanupTimeout,
        });
      }
    } else if (child.pid) {
      if (!observed) {
        const currentRoot = process.platform === "linux" ? readLinuxProcStat(child.pid) : null;
        const reused = Boolean(
          currentRoot && rootStartTicks !== null && currentRoot.starttime !== rootStartTicks,
        );
        if (!reused) {
          try {
            process.kill(-child.pid, "SIGKILL");
            treeStopped = true;
          } catch (error) {
            treeStopped = error.code === "ESRCH";
          }
        }
      } else {
        treeStopped = true;
      }
    }
    const remainingWait = Math.max(0, cleanupTimeout - (realDateNow() - cleanupStart));
    const last = await Promise.race([exited, wait(remainingWait)]);
    if (last === expired) {
      child.unref();
    } else if (child.pid && process.platform !== "win32" && observed) {
      const remainingAfterExit = Math.max(0, cleanupTimeout - (realDateNow() - cleanupStart));
      treeStopped = treeStopped && await cleanupPosixExitedDescendants(child.pid, {
        rootStartTicks,
        cleanupTimeout: remainingAfterExit,
      });
    }
    return {
      status: null, signal: null, exit_observed: false, ...observed,
      error: commandError(code),
      cleanup_confirmed: treeStopped && last !== expired && Boolean(observed),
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
