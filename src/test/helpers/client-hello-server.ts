import { readFileSync } from "node:fs";
import { type AddressInfo, createServer, type Socket } from "node:net";
import { dirname, resolve } from "node:path";
import { createServer as createTlsServer, type TLSSocket } from "node:tls";
import { fileURLToPath } from "node:url";
import { type ClientHello, extractClientHello, parseClientHello } from "./client-hello.js";
import { type Http2Preface, http2Response, parseHttp2Preface } from "./http2-preface.js";

const CERTS_DIR = resolve(dirname(fileURLToPath(import.meta.url)), "certs");

export interface CapturedConnection {
  tls: ClientHello;
  /** Negotiated ALPN protocol. */
  protocol: string;
  /** Set when the client spoke HTTP/2. */
  http2?: Http2Preface;
}

export interface FingerprintServer {
  port: number;
  /** Runs `request` and returns what the one connection it opened sent. */
  capture(request: () => Promise<unknown>): Promise<CapturedConnection>;
  close(): Promise<void>;
}

/**
 * A server that records each connection's ClientHello and opening HTTP/2 frames.
 *
 * Node's TLS stack does not expose the ClientHello, so a plain TCP server reads it off the
 * socket first, puts the bytes back, and hands the socket to a TLS server. After the
 * handshake the decrypted bytes are read directly too: Node's HTTP/2 server does not expose
 * SETTINGS order or PRIORITY frames. The request is answered with a minimal hand-written
 * response, which is all fetch() needs to resolve.
 */
export async function startFingerprintServer(): Promise<FingerprintServer> {
  type Connection = { tls?: ClientHello; protocol?: string; http2?: Http2Preface; error?: Error };
  const connections: Connection[] = [];
  // Keyed by the client's port: the TLS socket wraps the same TCP connection, so this pairs
  // the two even if an earlier handshake failed.
  const byClientPort = new Map<number, Connection>();
  const sockets = new Set<Socket>();

  const tlsServer = createTlsServer({
    key: readFileSync(resolve(CERTS_DIR, "self-signed.key")),
    cert: readFileSync(resolve(CERTS_DIR, "self-signed.crt")),
    ALPNProtocols: ["h2", "http/1.1"],
  });
  tlsServer.on("tlsClientError", () => {});

  const server = createServer((socket) => {
    sockets.add(socket);
    socket.on("close", () => sockets.delete(socket));
    socket.on("error", () => {});

    const record: Connection = {};
    connections.push(record);
    if (socket.remotePort !== undefined) byClientPort.set(socket.remotePort, record);

    let buffered = Buffer.alloc(0);
    const onData = (chunk: Buffer) => {
      buffered = Buffer.concat([buffered, chunk]);
      try {
        const message = extractClientHello(buffered);
        if (!message) return;
        record.tls = parseClientHello(message);
      } catch (error) {
        record.error = error instanceof Error ? error : new Error(String(error));
        socket.destroy();
        return;
      }
      socket.off("data", onData);
      socket.pause();
      socket.unshift(buffered);
      tlsServer.emit("connection", socket);
    };
    socket.on("data", onData);
  });

  tlsServer.on("secureConnection", (tlsSocket: TLSSocket) => {
    tlsSocket.on("error", () => {});
    const record = tlsSocket.remotePort === undefined ? undefined : byClientPort.get(tlsSocket.remotePort);
    if (!record) {
      tlsSocket.destroy();
      return;
    }
    record.protocol = tlsSocket.alpnProtocol || "http/1.1";

    let buffered = Buffer.alloc(0);
    tlsSocket.on("data", (chunk: Buffer) => {
      if (record.http2 || record.error) return;
      buffered = Buffer.concat([buffered, chunk]);
      try {
        if (record.protocol === "h2") {
          const preface = parseHttp2Preface(buffered);
          if (!preface) return;
          record.http2 = preface;
          tlsSocket.end(http2Response(preface.streamId));
        } else if (buffered.includes("\r\n\r\n")) {
          // No current profile lands here (all negotiate h2); kept so one that does gets a
          // response and fails on the snapshot diff instead of timing out.
          tlsSocket.end("HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        }
      } catch (error) {
        record.error = error instanceof Error ? error : new Error(String(error));
        tlsSocket.destroy();
      }
    });
  });

  await new Promise<void>((resolveListen) => server.listen(0, "127.0.0.1", resolveListen));
  const { port } = server.address() as AddressInfo;

  return {
    port,
    async capture(request) {
      const before = connections.length;
      await request();
      const opened = connections.slice(before);
      if (opened.length !== 1) throw new Error(`expected one TLS connection, saw ${opened.length}`);
      const [connection] = opened;
      if (connection?.error) throw connection.error;
      if (!connection?.tls || !connection.protocol) throw new Error("connection closed before the handshake finished");
      const captured: CapturedConnection = { tls: connection.tls, protocol: connection.protocol };
      if (connection.http2) captured.http2 = connection.http2;
      return captured;
    },
    async close() {
      for (const socket of sockets) socket.destroy();
      await new Promise<void>((done) => server.close(() => done()));
    },
  };
}
