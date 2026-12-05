import assert from "node:assert";
import { createServer } from "node:http";
import type { AddressInfo, Socket } from "node:net";
import { describe, test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { gzipSync } from "node:zlib";
import { fetch, RequestError } from "../../wreq-js.js";

// maxResponseBodySize caps what text()/json()/arrayBuffer()/... buffer. It is off unless set.

type Mode = "endless" | "bomb" | "small" | "sized";

const BOMB_DECODED = 8 * 1024 * 1024;
const SMALL_BODY = Buffer.alloc(100 * 1024, 97);
const SIZED_BODY = Buffer.alloc(4096, 98);

// "endless" streams forever, "bomb" is a few KB of gzip that inflates to 8 MiB, "small"
// is a 100 KiB chunked body and "sized" is 4 KiB with a Content-Length (read inline).
async function withServer(
  mode: Mode,
  run: (url: string, closedAt: () => number | undefined) => Promise<void>,
): Promise<void> {
  const sockets = new Set<Socket>();
  let closedAt: number | undefined;
  const chunk = Buffer.alloc(64 * 1024, 120);
  const bomb = gzipSync(Buffer.alloc(BOMB_DECODED, 0));
  const server = createServer((_req, res) => {
    if (mode === "bomb") {
      res.writeHead(200, { "content-type": "text/plain", "content-encoding": "gzip" });
      res.end(bomb);
      return;
    }
    if (mode === "sized") {
      res.writeHead(200, { "content-type": "text/plain", "content-length": String(SIZED_BODY.byteLength) });
      res.end(SIZED_BODY);
      return;
    }
    res.writeHead(200, { "content-type": "application/octet-stream" });
    if (mode === "small") {
      res.end(SMALL_BODY);
      return;
    }
    const pump = () => {
      while (res.write(chunk)) {}
      res.once("drain", pump);
    };
    pump();
  });
  server.on("connection", (socket: Socket) => {
    sockets.add(socket);
    socket.on("close", () => {
      closedAt = Date.now();
      sockets.delete(socket);
    });
    socket.on("error", () => undefined);
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as AddressInfo;
  try {
    await run(`http://127.0.0.1:${port}/`, () => closedAt);
  } finally {
    for (const socket of sockets) socket.destroy();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
}

async function waitForClose(closedAt: () => number | undefined, withinMs: number): Promise<number | undefined> {
  const deadline = Date.now() + withinMs;
  while (closedAt() === undefined && Date.now() < deadline) {
    await delay(10);
  }
  return closedAt();
}

const tooLarge = (limit: number) => (error: unknown) => {
  assert.ok(error instanceof RequestError, `expected RequestError, got ${String(error)}`);
  assert.strictEqual(error.message, `Response body exceeds maxResponseBodySize (${limit} bytes)`);
  return true;
};

describe("maxResponseBodySize", () => {
  test("an endless body is stopped at the limit and the connection is closed", async () => {
    await withServer("endless", async (url, closedAt) => {
      const limit = 1024 * 1024;
      const response = await fetch(url, { timeout: 10_000, maxResponseBodySize: limit });
      await assert.rejects(response.arrayBuffer(), tooLarge(limit));
      assert.ok((await waitForClose(closedAt, 2_000)) !== undefined, "socket should close at the limit");
    });
  });

  test("a gzip body is measured after decompression", async () => {
    await withServer("bomb", async (url) => {
      const limit = 1024 * 1024;
      const response = await fetch(url, { timeout: 10_000, maxResponseBodySize: limit });
      await assert.rejects(response.text(), tooLarge(limit));
    });
  });

  test("the limit also applies once response.body was touched", async () => {
    await withServer("endless", async (url, closedAt) => {
      const limit = 256 * 1024;
      const response = await fetch(url, { timeout: 10_000, maxResponseBodySize: limit });
      assert.ok(response.body);
      await assert.rejects(response.arrayBuffer(), tooLarge(limit));
      assert.ok((await waitForClose(closedAt, 2_000)) !== undefined, "socket should close at the limit");
    });
  });

  test("the limit applies to a body with a Content-Length that was read inline", async () => {
    await withServer("sized", async (url) => {
      const limit = 1024;
      const response = await fetch(url, { timeout: 10_000, maxResponseBodySize: limit });
      await assert.rejects(response.text(), tooLarge(limit));
    });
  });

  test("a clone keeps the limit", async () => {
    await withServer("small", async (url) => {
      const limit = 1024;
      const response = await fetch(url, { timeout: 10_000, maxResponseBodySize: limit });
      const copy = response.clone();
      await assert.rejects(copy.text(), tooLarge(limit));
      await response.body?.cancel();
    });
  });

  test("a body within the limit is returned whole", async () => {
    await withServer("small", async (url) => {
      const response = await fetch(url, { timeout: 10_000, maxResponseBodySize: SMALL_BODY.byteLength });
      const bytes = Buffer.from(await response.arrayBuffer());
      assert.ok(bytes.equals(SMALL_BODY));
    });
  });

  test("without the option nothing is limited", async () => {
    await withServer("bomb", async (url) => {
      const response = await fetch(url, { timeout: 10_000 });
      assert.strictEqual((await response.arrayBuffer()).byteLength, BOMB_DECODED);
    });
  });

  test("streaming is not limited", async () => {
    await withServer("small", async (url) => {
      const response = await fetch(url, { timeout: 10_000, maxResponseBodySize: 1024 });
      let received = 0;
      for await (const chunk of response.readable()) {
        received += (chunk as Buffer).byteLength;
      }
      assert.strictEqual(received, SMALL_BODY.byteLength);
    });
  });

  test("rejects a limit that is not a positive integer", async () => {
    for (const value of [0, -1, 1.5, Number.NaN, Number.POSITIVE_INFINITY, "10" as unknown as number]) {
      await assert.rejects(
        fetch("http://127.0.0.1:9/", { maxResponseBodySize: value }),
        (error: unknown) =>
          error instanceof RequestError && /maxResponseBodySize must be a positive integer/.test(error.message),
      );
    }
  });
});
