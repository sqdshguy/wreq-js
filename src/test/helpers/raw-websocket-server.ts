import { createHash } from "node:crypto";
import { createServer } from "node:http";
import type { AddressInfo, Socket } from "node:net";

const WS_MAGIC_STRING = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

export const OPCODE_TEXT = 0x1;
export const OPCODE_BINARY = 0x2;
export const OPCODE_CLOSE = 0x8;

export interface ReceivedFrame {
  opcode: number;
  payload: Buffer;
}

export function closeFrame(code: number): Buffer {
  return Buffer.from([0x80 | OPCODE_CLOSE, 2, code >> 8, code & 0xff]);
}

interface RawWebSocketServer {
  url: string;
  /** Every frame the client sent, in order, unmasked. */
  frames: ReceivedFrame[];
  /** Resolves once the client's connection is closed. */
  disconnected: Promise<void>;
}

// A server that records the exact frames of one client. It answers the client's Close frame
// unless it sent its own first. `onOpen` runs right after the upgrade.
export async function withRawWebSocketServer(
  onOpen: (socket: Socket) => void,
  run: (server: RawWebSocketServer) => Promise<void>,
): Promise<void> {
  const frames: ReceivedFrame[] = [];
  const sockets = new Set<Socket>();
  let markDisconnected: () => void = () => undefined;
  const disconnected = new Promise<void>((resolve) => {
    markDisconnected = resolve;
  });

  const server = createServer();
  server.on("upgrade", (req, socket: Socket) => {
    const accept = createHash("sha1")
      .update(String(req.headers["sec-websocket-key"]) + WS_MAGIC_STRING)
      .digest("base64");
    socket.write(
      `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`,
    );
    sockets.add(socket);

    let pending = Buffer.alloc(0);
    socket.on("data", (chunk: Buffer) => {
      pending = Buffer.concat([pending, chunk]);
      while (true) {
        const parsed = readFrame(pending);
        if (!parsed) return;
        pending = pending.subarray(parsed.size);
        frames.push(parsed.frame);
        if (parsed.frame.opcode === OPCODE_CLOSE) {
          const code = parsed.frame.payload.length >= 2 ? parsed.frame.payload.readUInt16BE(0) : 1000;
          socket.end(closeFrame(code));
        }
      }
    });
    socket.on("error", () => undefined);
    // http.Server sockets allow half-open, so the client's FIN arrives as "end".
    socket.on("end", () => socket.destroy());
    socket.on("close", () => {
      sockets.delete(socket);
      markDisconnected();
    });
    onOpen(socket);
  });

  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as AddressInfo;
  try {
    await run({ url: `ws://127.0.0.1:${port}/`, frames, disconnected });
  } finally {
    for (const socket of sockets) socket.destroy();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
}

// Client frames are always masked: 2 header bytes, the extended length, 4 mask bytes, payload.
function readFrame(data: Buffer): { frame: ReceivedFrame; size: number } | undefined {
  if (data.length < 2) return undefined;
  const opcode = data.readUInt8(0) & 0x0f;
  let length = data.readUInt8(1) & 0x7f;
  let offset = 2;
  if (length === 126) {
    if (data.length < 4) return undefined;
    length = data.readUInt16BE(2);
    offset = 4;
  } else if (length === 127) {
    if (data.length < 10) return undefined;
    length = Number(data.readBigUInt64BE(2));
    offset = 10;
  }
  const size = offset + 4 + length;
  if (data.length < size) return undefined;
  const mask = data.subarray(offset, offset + 4);
  const payload = Buffer.from(data.subarray(offset + 4, size));
  for (let i = 0; i < payload.length; i += 1) {
    payload.writeUInt8(payload.readUInt8(i) ^ mask.readUInt8(i % 4), i);
  }
  return { frame: { opcode, payload }, size };
}
