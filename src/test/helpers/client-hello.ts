import { createHash } from "node:crypto";

/**
 * A parsed TLS ClientHello, reduced to the fields that make up a browser fingerprint.
 *
 * Values that a real browser randomizes on every connection (GREASE code points,
 * key share bytes, the ECH GREASE payload, the session ID) are kept out of the
 * fields or replaced with placeholders, so two captures of the same profile compare
 * equal. Code points are four-digit lowercase hex, as JA4 writes them.
 */
export interface ClientHello {
  legacyVersion: string;
  sessionIdLength: number;
  ciphers: string[];
  compressionMethods: number[];
  /** Extension types in wire order, GREASE replaced by "grease". */
  extensions: string[];
  serverName?: string;
  supportedGroups?: string[];
  ecPointFormats?: number[];
  signatureAlgorithms?: string[];
  alpn?: string[];
  supportedVersions?: string[];
  pskKeyExchangeModes?: number[];
  /** "group:length" per key share; the key bytes are random. */
  keyShares?: string[];
  certificateCompression?: string[];
  /** ALPS, keyed by its extension code point (0x4469 old, 0x44cd new). */
  applicationSettings?: { codepoint: string; protocols: string[] };
  recordSizeLimit?: number;
  delegatedCredentials?: string[];
  /** Length of the trust_anchors body; the ID order is shuffled by some profiles. */
  trustAnchorsLength?: number;
  echLength?: number;
  paddingLength?: number;
}

const EXT_SERVER_NAME = 0x0000;
const EXT_SUPPORTED_GROUPS = 0x000a;
const EXT_EC_POINT_FORMATS = 0x000b;
const EXT_SIGNATURE_ALGORITHMS = 0x000d;
const EXT_ALPN = 0x0010;
const EXT_PADDING = 0x0015;
const EXT_COMPRESS_CERTIFICATE = 0x001b;
const EXT_RECORD_SIZE_LIMIT = 0x001c;
const EXT_DELEGATED_CREDENTIALS = 0x0022;
const EXT_SUPPORTED_VERSIONS = 0x002b;
const EXT_PSK_KEY_EXCHANGE_MODES = 0x002d;
const EXT_KEY_SHARE = 0x0033;
const EXT_ALPS_OLD = 0x4469;
const EXT_ALPS_NEW = 0x44cd;
// draft-ietf-tls-trust-anchor-ids
const EXT_TRUST_ANCHORS = 0xca34;
const EXT_ECH = 0xfe0d;

/** RFC 8701: 0x0a0a, 0x1a1a, ... 0xfafa. */
export function isGrease(value: number): boolean {
  return (value & 0x0f0f) === 0x0a0a && value >> 8 === (value & 0xff);
}

const hex4 = (value: number) => value.toString(16).padStart(4, "0");
const codepoint = (value: number) => (isGrease(value) ? "grease" : hex4(value));

class Reader {
  private offset = 0;
  constructor(private readonly buf: Buffer) {}

  get remaining() {
    return this.buf.length - this.offset;
  }

  u8() {
    this.need(1);
    return this.buf.readUInt8(this.offset++);
  }

  u16() {
    this.need(2);
    const value = this.buf.readUInt16BE(this.offset);
    this.offset += 2;
    return value;
  }

  u24() {
    this.need(3);
    const value = this.buf.readUIntBE(this.offset, 3);
    this.offset += 3;
    return value;
  }

  bytes(length: number) {
    this.need(length);
    const out = this.buf.subarray(this.offset, this.offset + length);
    this.offset += length;
    return out;
  }

  vec8() {
    return new Reader(this.bytes(this.u8()));
  }

  vec16() {
    return new Reader(this.bytes(this.u16()));
  }

  u16List() {
    const out: number[] = [];
    while (this.remaining > 0) out.push(this.u16());
    return out;
  }

  u8List() {
    const out: number[] = [];
    while (this.remaining > 0) out.push(this.u8());
    return out;
  }

  private need(length: number) {
    if (this.offset + length > this.buf.length) {
      throw new Error(`ClientHello truncated: need ${length} bytes at ${this.offset}/${this.buf.length}`);
    }
  }
}

/**
 * Returns the ClientHello handshake message once `data` holds all of it, or `undefined`
 * if more bytes are needed. A large ClientHello (ML-KEM key shares, trust anchors) can
 * span several TCP reads and, in principle, several TLS records.
 */
export function extractClientHello(data: Buffer): Buffer | undefined {
  const fragments: Buffer[] = [];
  let offset = 0;
  let handshakeLength: number | undefined;

  while (offset + 5 <= data.length) {
    const contentType = data.readUInt8(offset);
    if (contentType !== 0x16) {
      throw new Error(`expected a TLS handshake record, got content type ${contentType}`);
    }
    const recordLength = data.readUInt16BE(offset + 3);
    if (offset + 5 + recordLength > data.length) return undefined;
    fragments.push(data.subarray(offset + 5, offset + 5 + recordLength));
    offset += 5 + recordLength;

    const handshake = Buffer.concat(fragments);
    if (handshakeLength === undefined && handshake.length >= 4) {
      if (handshake.readUInt8(0) !== 0x01) throw new Error("first handshake message is not a ClientHello");
      handshakeLength = handshake.readUIntBE(1, 3);
    }
    if (handshakeLength !== undefined && handshake.length >= 4 + handshakeLength) {
      return handshake.subarray(0, 4 + handshakeLength);
    }
  }
  return undefined;
}

export function parseClientHello(message: Buffer): ClientHello {
  const r = new Reader(message);
  if (r.u8() !== 0x01) throw new Error("not a ClientHello");
  const body = new Reader(r.bytes(r.u24()));

  const legacyVersion = hex4(body.u16());
  body.bytes(32); // random
  const sessionIdLength = body.vec8().remaining;
  const ciphers = body.vec16().u16List().map(codepoint);
  const compressionMethods = body.vec8().u8List();

  const hello: ClientHello = { legacyVersion, sessionIdLength, ciphers, compressionMethods, extensions: [] };
  if (body.remaining === 0) return hello;

  const extensions = body.vec16();
  while (extensions.remaining > 0) {
    const type = extensions.u16();
    const data = extensions.vec16();
    hello.extensions.push(codepoint(type));

    switch (type) {
      case EXT_SERVER_NAME: {
        const list = data.vec16();
        list.u8(); // name type: host_name
        const name = list.vec16();
        hello.serverName = name.bytes(name.remaining).toString("ascii");
        break;
      }
      case EXT_SUPPORTED_GROUPS:
        hello.supportedGroups = data.vec16().u16List().map(codepoint);
        break;
      case EXT_EC_POINT_FORMATS:
        hello.ecPointFormats = data.vec8().u8List();
        break;
      case EXT_SIGNATURE_ALGORITHMS:
        hello.signatureAlgorithms = data.vec16().u16List().map(codepoint);
        break;
      case EXT_ALPN:
        hello.alpn = readProtocolList(data.vec16());
        break;
      case EXT_PADDING:
        hello.paddingLength = data.remaining;
        break;
      case EXT_COMPRESS_CERTIFICATE:
        hello.certificateCompression = data.vec8().u16List().map(codepoint);
        break;
      case EXT_RECORD_SIZE_LIMIT:
        hello.recordSizeLimit = data.u16();
        break;
      case EXT_DELEGATED_CREDENTIALS:
        hello.delegatedCredentials = data.vec16().u16List().map(codepoint);
        break;
      case EXT_SUPPORTED_VERSIONS:
        hello.supportedVersions = data.vec8().u16List().map(codepoint);
        break;
      case EXT_PSK_KEY_EXCHANGE_MODES:
        hello.pskKeyExchangeModes = data.vec8().u8List();
        break;
      case EXT_KEY_SHARE: {
        const shares = data.vec16();
        hello.keyShares = [];
        while (shares.remaining > 0) {
          const group = shares.u16();
          const length = shares.vec16().remaining;
          hello.keyShares.push(isGrease(group) ? "grease" : `${hex4(group)}:${length}`);
        }
        break;
      }
      case EXT_ALPS_OLD:
      case EXT_ALPS_NEW:
        hello.applicationSettings = { codepoint: hex4(type), protocols: readProtocolList(data.vec16()) };
        break;
      case EXT_TRUST_ANCHORS:
        hello.trustAnchorsLength = data.remaining;
        break;
      case EXT_ECH:
        hello.echLength = data.remaining;
        break;
    }
  }
  return hello;
}

function readProtocolList(list: Reader): string[] {
  const out: string[] = [];
  while (list.remaining > 0) {
    const protocol = list.vec8();
    out.push(protocol.bytes(protocol.remaining).toString("ascii"));
  }
  return out;
}

const sha12 = (input: string) => createHash("sha256").update(input).digest("hex").slice(0, 12);

/**
 * JA4 (FoxIO, https://github.com/FoxIO-LLC/ja4/blob/main/technical_details/JA4.md) for a
 * TCP ClientHello. Ciphers and extensions are sorted, so JA4 alone misses a reorder; the
 * snapshot keeps the wire order next to it.
 */
export function ja4(hello: ClientHello): string {
  const versions = (hello.supportedVersions ?? []).filter((v) => v !== "grease");
  const top = [...versions].sort().at(-1) ?? hello.legacyVersion;
  const version = { "0304": "13", "0303": "12", "0302": "11", "0301": "10", "0300": "s3" }[top] ?? "00";

  const ciphers = hello.ciphers.filter((c) => c !== "grease");
  const extensions = hello.extensions.filter((e) => e !== "grease");
  const firstAlpn = hello.alpn?.[0];
  const alpn = firstAlpn ? `${firstAlpn[0]}${firstAlpn[firstAlpn.length - 1]}` : "00";
  const count = (n: number) => String(Math.min(n, 99)).padStart(2, "0");
  const a = `t${version}${extensions.includes("0000") ? "d" : "i"}${count(ciphers.length)}${count(extensions.length)}${alpn}`;

  const b = sha12([...ciphers].sort().join(","));

  const sortedExtensions = extensions.filter((e) => e !== "0000" && e !== "0010").sort();
  const sigalgs = (hello.signatureAlgorithms ?? []).filter((s) => s !== "grease");
  const c = sha12(
    sigalgs.length > 0 ? `${sortedExtensions.join(",")}_${sigalgs.join(",")}` : sortedExtensions.join(","),
  );

  return `${a}_${b}_${c}`;
}
