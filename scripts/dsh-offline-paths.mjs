import assert from "node:assert/strict";
import { lstatSync, realpathSync } from "node:fs";
import { isAbsolute, join, parse, relative, sep } from "node:path";

// Reject links (including Windows junctions) before observing the next component.
export function plain(base, parts, type) {
  for (const [i, part] of parts.entries()) {
    assert(part && part !== "." && part !== ".." && !/[\\/:\0]/.test(part), "invalid path component");
    assert(process.platform !== "win32" || !/[. ]$/.test(part), "ambiguous Windows path component");
    base = join(base, part);
    const stat = lstatSync(base);
    assert(!stat.isSymbolicLink(), "linked input is not allowed");
    const directory = i < parts.length - 1 || type === "directory";
    assert(directory ? stat.isDirectory() : stat.isFile(), `expected plain ${directory ? "directory" : "file"}`);
  }
  return base;
}

export function localPath(input, type) {
  assert(typeof input === "string" && isAbsolute(input), "explicit absolute path required");
  const { root } = parse(input);
  const windows = process.platform === "win32";
  assert(!windows || /^[a-z]:[\\/]$/i.test(root), "local drive path required");
  const parts = input.slice(root.length).split(windows ? /[\\/]/ : "/").filter(Boolean);
  assert(parts.length > 0, "filesystem root is not an input path");
  return realpathSync.native(plain(root, parts, type));
}

export function outside(root, path) {
  const fromRoot = relative(root, path);
  return isAbsolute(fromRoot) || fromRoot === ".." || fromRoot.startsWith(`..${sep}`);
}
