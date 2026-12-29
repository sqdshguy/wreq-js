import assert from "node:assert";
import { createServer, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { describe, test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { fetch, type RequestEvent } from "../../wreq-js.js";

async function withServer(
  respond: (res: ServerResponse) => Promise<void>,
  run: (url: string) => Promise<void>,
): Promise<void> {
  const server = createServer((_req, res) => void respond(res));
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    await run(`http://127.0.0.1:${(server.address() as AddressInfo).port}/`);
  } finally {
    server.closeAllConnections();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
}

function assertTimestampsAscend(events: RequestEvent[]): void {
  const timestamps = events.map(({ timestamp }) => timestamp);
  assert.deepStrictEqual(
    timestamps,
    [...timestamps].sort((a, b) => a - b),
  );
}

describe("onRequestEvent for streamed bodies", () => {
  test("reports an error when the body breaks off during text()", { timeout: 10_000 }, async () => {
    await withServer(
      async (res) => {
        res.write("partial");
        await delay(50);
        res.destroy();
      },
      async (url) => {
        const events: RequestEvent[] = [];
        const response = await fetch(url, { onRequestEvent: (event) => events.push(event) });
        await assert.rejects(response.text());
        await delay(20);

        const last = events.at(-1);
        assert.strictEqual(last?.type, "error");
        assert.ok(last.message);
        assert.ok(events.every(({ type }) => type !== "body_complete" && type !== "done"));
        assertTimestampsAscend(events);
      },
    );
  });

  test("body events carry the time since the request started", { timeout: 10_000 }, async () => {
    await withServer(
      async (res) => {
        await delay(60);
        res.write("first");
        await delay(60);
        res.end("second");
      },
      async (url) => {
        const events: RequestEvent[] = [];
        const response = await fetch(url, { onRequestEvent: (event) => events.push(event) });
        assert.strictEqual(await response.text(), "firstsecond");
        await delay(20);

        assertTimestampsAscend(events);
        const done = events.find(({ type }) => type === "done");
        assert.ok(done && done.timestamp >= 100, `done at ${done?.timestamp} ms`);
      },
    );
  });
});
