import assert from "node:assert";
import { describe, test } from "node:test";
import { WebSocket, type WebSocketCloseEvent, websocket } from "../../wreq-js.js";
import {
  closeFrame,
  OPCODE_BINARY,
  OPCODE_CLOSE,
  OPCODE_TEXT,
  type ReceivedFrame,
  withRawWebSocketServer,
} from "../helpers/raw-websocket-server.js";

// close() starts the closing handshake; messages already passed to send() still go out first.

function closed(socket: WebSocket): Promise<WebSocketCloseEvent> {
  return new Promise((resolve) => socket.addEventListener("close", resolve, { once: true }));
}

function summarize(frames: ReceivedFrame[]): string[] {
  return frames.map(({ opcode, payload }) => (opcode === OPCODE_CLOSE ? "close" : `${opcode}:${payload.toString()}`));
}

describe("WebSocket close() with queued messages", () => {
  test("delivers every queued message before the Close frame", { timeout: 10_000 }, async () => {
    await withRawWebSocketServer(
      () => undefined,
      async ({ url, frames, disconnected }) => {
        const socket = await websocket(url);
        const errors: unknown[] = [];
        socket.addEventListener("error", (event) => errors.push(event.message));
        const closeEvent = closed(socket);

        socket.send("first");
        socket.send(Buffer.from("second"));
        socket.send(new Blob(["third"]));
        socket.close(1000, "done");
        assert.strictEqual(socket.readyState, WebSocket.CLOSING);

        const event = await closeEvent;
        await disconnected;
        assert.deepStrictEqual(summarize(frames), [
          `${OPCODE_TEXT}:first`,
          `${OPCODE_BINARY}:second`,
          `${OPCODE_BINARY}:third`,
          "close",
        ]);
        assert.deepStrictEqual(errors, []);
        assert.strictEqual(event.code, 1000);
        assert.strictEqual(event.wasClean, true);
        assert.strictEqual(socket.bufferedAmount, 0);
      },
    );
  });

  test("reports the server's close code when the server closes first", { timeout: 10_000 }, async () => {
    await withRawWebSocketServer(
      (socket) => socket.once("data", () => socket.write(closeFrame(4002))),
      async ({ url }) => {
        const socket = await websocket(url);
        const errors: unknown[] = [];
        socket.addEventListener("error", (event) => errors.push(event.message));
        const closeEvent = closed(socket);

        // Enough for most of them to be still queued when the server's Close arrives.
        for (let i = 0; i < 2_000; i += 1) {
          socket.send("message");
        }

        const event = await closeEvent;
        await new Promise((resolve) => setTimeout(resolve, 50));
        assert.strictEqual(event.code, 4002);
        assert.deepStrictEqual(errors, []);
      },
    );
  });

  test("gives up blocked messages once the server has closed", { timeout: 20_000 }, async () => {
    await withRawWebSocketServer(
      (socket) => {
        socket.pause();
        setTimeout(() => socket.write(closeFrame(4001)), 100);
      },
      async ({ url }) => {
        const socket = await websocket(url, { closeTimeout: 1_000 });
        const closeEvent = closed(socket);
        for (let i = 0; i < 4; i += 1) {
          socket.send(Buffer.alloc(16 * 1024 * 1024));
        }
        socket.close();

        assert.strictEqual((await closeEvent).code, 4001);
        const deadline = Date.now() + 5_000;
        while (socket.bufferedAmount > 0 && Date.now() < deadline) {
          await new Promise((resolve) => setTimeout(resolve, 10));
        }
        assert.strictEqual(socket.bufferedAmount, 0);
      },
    );
  });

  test("closeTimeout also covers messages the server never reads", { timeout: 20_000 }, async () => {
    await withRawWebSocketServer(
      (socket) => socket.pause(),
      async ({ url }) => {
        const socket = await websocket(url, { closeTimeout: 300 });
        const closeEvent = closed(socket);

        // Far more than the socket buffers of both ends can take.
        for (let i = 0; i < 4; i += 1) {
          socket.send(Buffer.alloc(16 * 1024 * 1024));
        }
        const startedAt = Date.now();
        socket.close();

        const event = await closeEvent;
        const elapsed = Date.now() - startedAt;
        assert.strictEqual(event.code, 1006);
        assert.strictEqual(event.wasClean, false);
        assert.ok(elapsed >= 250 && elapsed < 5_000, `close event after ${elapsed} ms`);
      },
    );
  });
});
