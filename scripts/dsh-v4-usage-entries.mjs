/** Relative to Node's resolved meter entry, not the package root or its exports. */
import { dirname, join } from "node:path";

export function dshV4UsageEntries(meterEntry) {
  const base = dirname(meterEntry);
  return {
    meter: join(base, "types", "turn-usage.js"),
    projection: join(base, "types", "usage-projection.js"),
  };
}
