import assert from "node:assert";
import { describe, test } from "node:test";
import { WebSocket, type WebSocketCloseEvent } from "../../wreq-js.js";
import { closeFrame, OPCODE_CLOSE, withRawWebSocketServer } from "../helpers/raw-websocket-server.js";

// A server that starts the closing handshake must get a Close frame back (RFC 6455, 5.5.1),
// or it has to treat the connection as closed abnormally.

describe("WebSocket closed by the server", () => {
  for (const [name, frame, code, reply] of [
    ["an application code", closeFrame(4001), 4001, 4001],
    ["going away", closeFrame(1001), 1001, 1001],
    ["no code", Buffer.from([0x88, 0]), 1005, undefined],
  ] as const) {
    test(`answers a Close frame with ${name}`, { timeout: 10_000 }, async () => {
      await withRawWebSocketServer(
        (socket) => setTimeout(() => socket.write(frame), 50),
        async ({ url, frames, disconnected }) => {
          const socket = new WebSocket(url);
          const event = await new Promise<WebSocketCloseEvent>((resolve) => {
            socket.addEventListener("close", resolve, { once: true });
          });
          await disconnected;

          assert.strictEqual(event.code, code);
          assert.deepStrictEqual(
            frames.map(({ opcode }) => opcode),
            [OPCODE_CLOSE],
          );
          const payload = frames[0]?.payload;
          assert.strictEqual(payload?.length ? payload.readUInt16BE(0) : undefined, reply);
          assert.strictEqual(event.wasClean, true);
        },
      );
    });
  }

  test("a connection that ends without a Close frame is not clean", { timeout: 10_000 }, async () => {
    await withRawWebSocketServer(
      (socket) => setTimeout(() => socket.destroy(), 50),
      async ({ url }) => {
        const socket = new WebSocket(url);
        const event = await new Promise<WebSocketCloseEvent>((resolve) => {
          socket.addEventListener("close", resolve, { once: true });
        });
        assert.strictEqual(event.code, 1006);
        assert.strictEqual(event.wasClean, false);
      },
    );
  });
});
