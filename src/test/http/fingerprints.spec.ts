/**
 * TLS and HTTP/2 fingerprint snapshots for every browser profile.
 *
 * Each profile's ClientHello and opening HTTP/2 frames are captured on a local server and
 * compared with `src/test/fingerprints/profiles.json`. A dependency bump (wreq, wreq-util, btls,
 * http2) can change what
 * an existing profile puts on the wire without failing any other test: requests keep
 * working, but the fingerprint no longer matches the browser. This test is what catches it.
 *
 * Updating the snapshot:
 *   UPDATE_FINGERPRINTS=missing npm test   adds profiles that have no snapshot yet and
 *                                          leaves every existing entry untouched. Safe for
 *                                          automated dependency bumps.
 *   UPDATE_FINGERPRINTS=all npm test       rewrites every entry and drops removed profiles.
 *                                          Only after reviewing why the wire format changed.
 */
import assert from "node:assert";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { after, before, describe, test } from "node:test";
import { fileURLToPath } from "node:url";
import type { BrowserProfile } from "../../wreq-js.js";
import { getEmulationHeaders, getProfiles, fetch as wreqFetch } from "../../wreq-js.js";
import { type ClientHello, ja4 } from "../helpers/client-hello.js";
import {
  type CapturedConnection,
  type FingerprintServer,
  startFingerprintServer,
} from "../helpers/client-hello-server.js";
import { akamai, type Http2Preface } from "../helpers/http2-preface.js";

const SNAPSHOT_PATH = resolve(dirname(fileURLToPath(import.meta.url)), "..", "fingerprints", "profiles.json");
const UPDATE = process.env.UPDATE_FINGERPRINTS;
if (UPDATE !== undefined && UPDATE !== "missing" && UPDATE !== "all") {
  throw new Error(`UPDATE_FINGERPRINTS must be "missing" or "all", got "${UPDATE}"`);
}

// `.invalid` never resolves (RFC 6761); the request reaches the server only through
// `resolve`. A hostname rather than an IP literal, so the client sends SNI as it would
// to a real site.
const HOST = "fingerprint.invalid";
// Headers follow the OS; TLS should not, but pin it so a default change cannot move the
// snapshot.
const OS = "macos";

type TlsSnapshot = Omit<ClientHello, "extensions" | "serverName" | "echLength"> & {
  /**
   * JA4 of the normalized hello. For ECH profiles the padding extension is dropped first, so
   * when a connection happens to be padded, a live JA4 counts one more extension.
   */
  ja4: string;
  /** ECH GREASE is sent; its payload length is random per connection (186-282 bytes in BoringSSL). */
  ech?: true;
  /** "permuted" when the profile shuffles extensions per connection (Chrome since 110). */
  extensionOrder: "fixed" | "permuted";
  /** Wire order for fixed profiles, sorted for permuted ones. */
  extensions: string[];
};

interface Http2Snapshot {
  /** SETTINGS|WINDOW_UPDATE|PRIORITY frames|pseudo-header order, as tls.peet.ws prints it. */
  akamai: string;
  /** Priority on the first HEADERS frame, "exclusive:dependency:weight". */
  headersPriority?: string;
}

interface Snapshot {
  /** ALPN protocol the server picked from the client's offer (the server offers h2 first). */
  protocol: string;
  tls: TlsSnapshot;
  http2?: Http2Snapshot;
  /**
   * The profile's request headers in order, as "name: value". Taken from getEmulationHeaders(),
   * which profiles.spec.ts checks against the wire; reading them here would need HPACK Huffman.
   */
  headers: string[];
}

function loadSnapshots(): Record<string, Snapshot> {
  return existsSync(SNAPSHOT_PATH) ? JSON.parse(readFileSync(SNAPSHOT_PATH, "utf8")) : {};
}

/**
 * Drops what a real browser randomizes per connection. The ECH GREASE payload length is
 * random, and the padding extension (0x0015) pads the ClientHello past 512 bytes, so its
 * presence and length follow the ECH length. Without ECH, padding is deterministic and kept.
 */
function normalize(hello: ClientHello): ClientHello & { ech?: true } {
  const { echLength, paddingLength, ...rest } = hello;
  if (echLength === undefined) return paddingLength === undefined ? rest : { ...rest, paddingLength };
  return { ...rest, ech: true, extensions: rest.extensions.filter((type) => type !== "0015") };
}

function toHttp2Snapshot(preface: Http2Preface | undefined): Http2Snapshot | undefined {
  if (!preface) return undefined;
  const snapshot: Http2Snapshot = { akamai: akamai(preface) };
  if (preface.headersPriority) snapshot.headersPriority = preface.headersPriority;
  return snapshot;
}

function toSnapshot(first: CapturedConnection, second: CapturedConnection, headers: string[]): Snapshot {
  const snapshot: Snapshot = { protocol: first.protocol, tls: toTlsSnapshot(first.tls, second.tls), headers };
  const http2 = toHttp2Snapshot(first.http2);
  assert.deepStrictEqual(
    { protocol: second.protocol, http2: toHttp2Snapshot(second.http2) },
    { protocol: snapshot.protocol, http2 },
    "HTTP/2 preface differs between two connections of the same profile",
  );
  if (http2) snapshot.http2 = http2;
  return snapshot;
}

function toTlsSnapshot(rawFirst: ClientHello, rawSecond: ClientHello): TlsSnapshot {
  const first = normalize(rawFirst);
  const second = normalize(rawSecond);
  const { extensions: firstExtensions, serverName: _a, ...firstRest } = first;
  const { extensions: secondExtensions, serverName: _b, ...secondRest } = second;

  // Everything but extension order must be identical across connections; anything else
  // that varies would make the snapshot flaky and is worth knowing about.
  assert.deepStrictEqual(secondRest, firstRest, "ClientHello differs between two connections of the same profile");
  assert.deepStrictEqual(
    [...secondExtensions].sort(),
    [...firstExtensions].sort(),
    "extension set differs between two connections of the same profile",
  );

  const permuted = firstExtensions.join() !== secondExtensions.join();
  return {
    ja4: ja4(first),
    ...firstRest,
    extensionOrder: permuted ? "permuted" : "fixed",
    extensions: permuted ? [...firstExtensions].sort() : firstExtensions,
  };
}

describe("TLS and HTTP/2 fingerprint snapshots", () => {
  let server: FingerprintServer;
  const snapshots = loadSnapshots();
  const captured: Record<string, Snapshot> = {};
  const profiles = getProfiles();

  before(async () => {
    server = await startFingerprintServer();
  });

  after(async () => {
    await server.close();
    if (!UPDATE) return;
    const next = UPDATE === "all" ? captured : { ...captured, ...snapshots };
    const sorted = Object.fromEntries(
      Object.keys(next)
        .sort()
        .map((key) => [key, next[key]]),
    );
    // Short lists (ciphers, extensions, groups) on one line, so a change is a one-line diff;
    // long ones (headers) one item per line, so the changed header stands out.
    const json = JSON.stringify(sorted, null, 2).replace(/\[\s+([^[\]{}]*?)\s+\]/g, (match, items: string) => {
      const inline = `[${items.split(/,\n\s+/).join(", ")}]`;
      return inline.length <= 300 ? inline : match;
    });
    writeFileSync(SNAPSHOT_PATH, `${json}\n`);
  });

  const captureOnce = async (browser: BrowserProfile) => {
    const connection = await server.capture(async () => {
      const response = await wreqFetch(`https://${HOST}:${server.port}/`, {
        browser,
        os: OS,
        insecure: true,
        resolve: { [HOST]: `127.0.0.1:${server.port}` },
        timeout: 10_000,
      });
      assert.equal(response.status, 200);
      await response.text();
    });
    const hello = connection.tls;
    assert.equal(hello.serverName, HOST, "client should send SNI");
    // fetch() without a session must never resume: a PSK would link this request to an
    // earlier one, and the snapshot would depend on test order.
    assert.ok(!hello.extensions.includes("0029"), "isolated fetch() must not offer a pre_shared_key");
    return connection;
  };

  for (const profile of profiles) {
    test(profile, async () => {
      const browser = profile as BrowserProfile;
      const headers = [...getEmulationHeaders(browser, OS)].map(([name, value]) => `${name}: ${value}`);
      const snapshot = toSnapshot(await captureOnce(browser), await captureOnce(browser), headers);
      captured[profile] = snapshot;

      const expected = snapshots[profile];
      if (expected === undefined) {
        if (UPDATE) return;
        assert.fail(`no snapshot for ${profile}; run UPDATE_FINGERPRINTS=missing npm test and commit profiles.json`);
      }
      if (UPDATE === "all") return;
      assert.deepStrictEqual(snapshot, expected, `${profile} no longer sends what profiles.json recorded`);
    });
  }

  test("every snapshot belongs to a profile that still exists", () => {
    if (UPDATE === "all") return;
    const known = new Set<string>(profiles);
    const removed = Object.keys(snapshots).filter((name) => !known.has(name));
    assert.deepStrictEqual(removed, [], "profiles removed; run UPDATE_FINGERPRINTS=all npm test if intended");
  });
});
