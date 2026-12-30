import { writeCommandReceipt } from "./io-harness.mjs";

const cancellation = new AbortController();
const request = await new Promise((resolve) => {
  if (!process.connected) return resolve();
  process.once("message", resolve);
  process.once("disconnect", () => {
    cancellation.abort();
    resolve();
  });
});

if (request) {
  const { command, args, options } = request;
  try {
    await writeCommandReceipt(command, args, { ...options, cancellation: cancellation.signal });
  } finally {
    if (process.connected) process.disconnect();
  }
}
