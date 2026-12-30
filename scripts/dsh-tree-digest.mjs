/** 原 rc.2 验收采用的有序文件树摘要；不追随树内链接。 */
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { closeSync, lstatSync, openSync, readSync, readdirSync } from "node:fs";
import { join, relative, sep } from "node:path";

export const sha256 = (bytes) => createHash("sha256").update(bytes).digest("hex");

export function hashFile(path) {
  const hash = createHash("sha256");
  const buffer = Buffer.allocUnsafe(64 * 1024);
  const fd = openSync(path, "r");
  try {
    for (let bytes; (bytes = readSync(fd, buffer)) !== 0;) hash.update(buffer.subarray(0, bytes));
    return hash.digest("hex");
  } finally {
    closeSync(fd);
  }
}

export function decodePathBytes(bytes) {
  const name = bytes.toString("utf8");
  assert(Buffer.from(name, "utf8").equals(bytes), "invalid UTF-8 in tree path");
  return name;
}

export function walkPlainFiles(root, visit) {
  assert(lstatSync(root).isDirectory(), "expected plain directory");
  const walk = (dir) => {
    const entries = readdirSync(dir, { encoding: "buffer" }).map((bytes) => ({ bytes, name: decodePathBytes(bytes) }));
    // Retain the historical ordering and break collation ties by the exact name bytes.
    entries.sort((a, b) => a.name.localeCompare(b.name, "en") || Buffer.compare(a.bytes, b.bytes));
    for (const { name } of entries) {
      assert(!name.includes("\\"), "ambiguous file name in digest tree");
      const path = join(dir, name);
      const info = lstatSync(path);
      assert(!info.isSymbolicLink(), "package digest refuses linked contents");
      if (info.isDirectory()) walk(path);
      else {
        assert(info.isFile(), "expected plain file");
        visit(relative(root, path).split(sep).join("/"), path);
      }
    }
  };
  walk(root);
}

export const digestEntries = (entries) => sha256(JSON.stringify(entries));

export function treeDigest(root, verifyFile) {
  const entries = [];
  walkPlainFiles(root, (name, path) => {
    const digest = hashFile(path);
    verifyFile?.(name, digest);
    entries.push([name, digest]);
  });
  return { files: entries.length, sha256: digestEntries(entries) };
}
