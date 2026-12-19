/**
 * The client's opening HTTP/2 frames, reduced to what makes up a browser fingerprint:
 * the Akamai fields (SETTINGS, WINDOW_UPDATE, PRIORITY frames, pseudo-header order,
 * https://www.blackhat.com/docs/eu-17/materials/eu-17-Shuster-Passive-Fingerprinting-Of-HTTP2-Clients-wp.pdf)
 * plus the priority carried on the first HEADERS frame.
 */
export interface Http2Preface {
  /** "id:value" in wire order. */
  settings: string[];
  /** Connection-level WINDOW_UPDATE increment, 0 if none was sent. */
  windowUpdate: number;
  /** PRIORITY frames before the first request, as "stream:exclusive:dependency:weight". */
  priorityFrames: string[];
  /** Priority on the first HEADERS frame, as "exclusive:dependency:weight", if flagged. */
  headersPriority?: string;
  /** Pseudo-headers of the first request, as Akamai letters: m(ethod), a(uthority), s(cheme), p(ath). */
  pseudoHeaderOrder: string[];
  /** Stream ID of the first request, needed to answer it. */
  streamId: number;
}

export const HTTP2_PREFACE = Buffer.from("PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");

const FRAME_HEADERS = 0x1;
const FRAME_PRIORITY = 0x2;
const FRAME_SETTINGS = 0x4;
const FRAME_WINDOW_UPDATE = 0x8;
const FRAME_CONTINUATION = 0x9;
const FLAG_ACK = 0x1;
const FLAG_END_HEADERS = 0x4;
const FLAG_PADDED = 0x8;
const FLAG_PRIORITY = 0x20;

// RFC 7541 Appendix A: the only static entries a request's pseudo-headers can name.
const PSEUDO_BY_STATIC_INDEX: Record<number, string> = { 1: "a", 2: "m", 3: "m", 4: "p", 5: "p", 6: "s", 7: "s" };

/**
 * Parses the frames after the connection preface up to the end of the first request's
 * header block. Returns `undefined` while more bytes are needed.
 */
export function parseHttp2Preface(data: Buffer): Http2Preface | undefined {
  if (data.length < HTTP2_PREFACE.length) return undefined;
  if (!data.subarray(0, HTTP2_PREFACE.length).equals(HTTP2_PREFACE)) {
    throw new Error("client did not send the HTTP/2 connection preface");
  }

  const preface: Http2Preface = {
    settings: [],
    windowUpdate: 0,
    priorityFrames: [],
    pseudoHeaderOrder: [],
    streamId: 0,
  };
  let block: Buffer[] | undefined;
  let offset = HTTP2_PREFACE.length;

  while (offset + 9 <= data.length) {
    const length = data.readUIntBE(offset, 3);
    const type = data.readUInt8(offset + 3);
    const flags = data.readUInt8(offset + 4);
    const streamId = data.readUInt32BE(offset + 5) & 0x7fffffff;
    if (offset + 9 + length > data.length) return undefined;
    const payload = data.subarray(offset + 9, offset + 9 + length);
    offset += 9 + length;

    if (block) {
      if (type !== FRAME_CONTINUATION) throw new Error("header block interrupted before END_HEADERS");
      block.push(payload);
      if (flags & FLAG_END_HEADERS) {
        preface.pseudoHeaderOrder = pseudoHeaderOrder(Buffer.concat(block));
        return preface;
      }
      continue;
    }

    switch (type) {
      case FRAME_SETTINGS:
        if (flags & FLAG_ACK) break;
        for (let i = 0; i + 6 <= payload.length; i += 6) {
          preface.settings.push(`${payload.readUInt16BE(i)}:${payload.readUInt32BE(i + 2)}`);
        }
        break;
      case FRAME_WINDOW_UPDATE:
        if (streamId === 0) preface.windowUpdate = payload.readUInt32BE(0) & 0x7fffffff;
        break;
      case FRAME_PRIORITY:
        preface.priorityFrames.push(`${streamId}:${formatPriority(payload, 0)}`);
        break;
      case FRAME_HEADERS: {
        preface.streamId = streamId;
        let start = 0;
        let end = payload.length;
        if (flags & FLAG_PADDED) {
          end -= payload.readUInt8(0);
          start = 1;
        }
        if (flags & FLAG_PRIORITY) {
          preface.headersPriority = formatPriority(payload, start);
          start += 5;
        }
        block = [payload.subarray(start, end)];
        if (flags & FLAG_END_HEADERS) {
          preface.pseudoHeaderOrder = pseudoHeaderOrder(Buffer.concat(block));
          return preface;
        }
        break;
      }
    }
  }

  return undefined;
}

/** "exclusive:dependency:weight", weight as 1-256 like the Akamai format. */
function formatPriority(payload: Buffer, offset: number): string {
  const word = payload.readUInt32BE(offset);
  const exclusive = word >>> 31;
  const dependency = word & 0x7fffffff;
  const weight = payload.readUInt8(offset + 4) + 1;
  return `${exclusive}:${dependency}:${weight}`;
}

/** RFC 7541 §5.1 prefix integer. */
function readInteger(block: Buffer, offset: number, prefixBits: number): { value: number; next: number } {
  const mask = (1 << prefixBits) - 1;
  let value = block.readUInt8(offset) & mask;
  let next = offset + 1;
  if (value < mask) return { value, next };
  let shift = 0;
  let byte: number;
  do {
    byte = block.readUInt8(next++);
    value += (byte & 0x7f) * 2 ** shift;
    shift += 7;
  } while (byte & 0x80);
  return { value, next };
}

/**
 * Reads header field representations until the first regular header. Pseudo-header names
 * always come from the static table (a fresh connection has an empty dynamic table), so
 * no Huffman decoding is needed: values are skipped by their length.
 */
function pseudoHeaderOrder(block: Buffer): string[] {
  const order: string[] = [];
  let offset = 0;
  while (offset < block.length) {
    const byte = block.readUInt8(offset);
    let nameIndex: number;
    let hasValue: boolean;
    if (byte & 0x80) {
      ({ value: nameIndex, next: offset } = readInteger(block, offset, 7));
      hasValue = false;
    } else if ((byte & 0xc0) === 0x40) {
      ({ value: nameIndex, next: offset } = readInteger(block, offset, 6));
      hasValue = true;
    } else if ((byte & 0xe0) === 0x20) {
      ({ next: offset } = readInteger(block, offset, 5)); // dynamic table size update
      continue;
    } else {
      ({ value: nameIndex, next: offset } = readInteger(block, offset, 4));
      hasValue = true;
    }

    const pseudo = PSEUDO_BY_STATIC_INDEX[nameIndex];
    if (pseudo === undefined) break;
    order.push(pseudo);
    if (hasValue) {
      const { value: length, next } = readInteger(block, offset, 7);
      offset = next + length;
    }
  }
  return order;
}

export function akamai(preface: Http2Preface): string {
  const settings = preface.settings.join(";");
  const priority = preface.priorityFrames.length > 0 ? preface.priorityFrames.join(",") : "0";
  return `${settings}|${preface.windowUpdate || "00"}|${priority}|${preface.pseudoHeaderOrder.join(",")}`;
}

/** Server side of a minimal exchange: SETTINGS, SETTINGS ACK, then `:status: 200` with END_STREAM. */
export function http2Response(streamId: number): Buffer {
  const frame = (type: number, flags: number, stream: number, payload: Buffer) => {
    const header = Buffer.alloc(9);
    header.writeUIntBE(payload.length, 0, 3);
    header.writeUInt8(type, 3);
    header.writeUInt8(flags, 4);
    header.writeUInt32BE(stream, 5);
    return Buffer.concat([header, payload]);
  };
  return Buffer.concat([
    frame(FRAME_SETTINGS, 0, 0, Buffer.alloc(0)),
    frame(FRAME_SETTINGS, FLAG_ACK, 0, Buffer.alloc(0)),
    // 0x88: indexed static entry 8, ":status: 200". END_STREAM (0x1) | END_HEADERS (0x4).
    frame(FRAME_HEADERS, 0x1 | FLAG_END_HEADERS, streamId, Buffer.from([0x88])),
  ]);
}
