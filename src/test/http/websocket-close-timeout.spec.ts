import assert from "node:assert";
import { createHash } from "node:crypto";
import { createServer } from "node:http";
import type { AddressInfo, Socket } from "node:net";
import { describe, test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import type { WebSocketCloseEvent } from "../../wreq-js.js";
import { RequestError, WebSocket } from "../../wreq-js.js";

// close() must not wait forever for a server that never completes the closing handshake.

const WS_MAGIC_STRING = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

// Accepts the upgrade, then ignores everything the client sends, the Close frame included,
// and keeps the TCP connection open. Reports when the server saw the socket close.
async function withSilentServer(
  run: (url: string, closedAt: () => number | undefined) => Promise<void>,
): Promise<void> {
  const sockets = new Set<Socket>();
  let closedAt: number | undefined;
  const server = createServer();
  server.on("upgrade", (req, socket: Socket) => {
    const accept = createHash("sha1")
      .update(String(req.headers["sec-websocket-key"]) + WS_MAGIC_STRING)
      .digest("base64");
    socket.write(
      `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`,
    );
    sockets.add(socket);
    socket.on("data", () => undefined);
    socket.on("error", () => undefined);
    // http.Server sockets allow half-open, so the client's FIN arrives as "end".
    socket.on("end", () => socket.destroy());
    socket.on("close", () => {
      closedAt = Date.now();
      sockets.delete(socket);
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as AddressInfo;
  try {
    await run(`ws://127.0.0.1:${port}/`, () => closedAt);
  } finally {
    for (const socket of sockets) socket.destroy();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
}

function opened(socket: WebSocket): Promise<void> {
  return new Promise((resolve, reject) => {
    socket.addEventListener("open", () => resolve(), { once: true });
    socket.addEventListener("error", () => reject(new Error("WebSocket failed to open")), { once: true });
  });
}

describe("WebSocket close timeout", () => {
  test("close() tears the connection down when the server never answers", { timeout: 10_000 }, async () => {
    await withSilentServer(async (url, closedAt) => {
      const socket = new WebSocket(url, { closeTimeout: 200 });
      await opened(socket);

      const closed = new Promise<WebSocketCloseEvent>((resolve) => {
        socket.addEventListener("close", (event) => resolve(event), { once: true });
      });
      const startedAt = Date.now();
      socket.close();
      assert.strictEqual(socket.readyState, WebSocket.CLOSING);

      const event = await closed;
      const elapsed = Date.now() - startedAt;
      assert.strictEqual(event.code, 1006);
      assert.strictEqual(event.wasClean, false);
      assert.strictEqual(socket.readyState, WebSocket.CLOSED);
      assert.ok(elapsed >= 150 && elapsed < 3_000, `close event after ${elapsed} ms`);

      const deadline = Date.now() + 2_000;
      while (closedAt() === undefined && Date.now() < deadline) {
        await delay(10);
      }
      assert.ok(closedAt() !== undefined, "the server should see the socket close");
    });
  });

  test("rejects an invalid closeTimeout", () => {
    for (const value of [-1, 1.5, Number.NaN, Number.POSITIVE_INFINITY]) {
      assert.throws(
        () => new WebSocket("ws://127.0.0.1:9/", { closeTimeout: value }),
        (error: unknown) => error instanceof RequestError && /closeTimeout must be/.test(error.message),
      );
    }
  });
});
