import assert from "node:assert";
import { describe, test } from "node:test";
import { websocket } from "../../wreq-js.js";
import { withRawWebSocketServer } from "../helpers/raw-websocket-server.js";

// send() queues the message. What goes out is the data as it was at the time of the call.

describe("WebSocket send() payload", () => {
  test("is not affected by changes to the buffer after send()", { timeout: 10_000 }, async () => {
    await withRawWebSocketServer(
      () => undefined,
      async ({ url, frames }) => {
        const socket = await websocket(url);
        const received = async (count: number) => {
          while (frames.length < count) await new Promise((resolve) => setTimeout(resolve, 5));
        };

        const buffer = Buffer.from("buffer");
        const view = new Uint8Array(Buffer.from("-view-")).subarray(1, 5);
        const arrayBuffer = new Uint8Array(Buffer.from("array")).buffer;
        socket.send(buffer);
        socket.send(view);
        socket.send(arrayBuffer);
        socket.send(new Blob(["blob"]));
        buffer.fill("x");
        view.fill(0);
        new Uint8Array(arrayBuffer).fill(0);

        await received(4);
        assert.deepStrictEqual(
          frames.map(({ payload }) => payload.toString()),
          ["buffer", "view", "array", "blob"],
        );
        socket.close();
      },
    );
  });
});
