import assert from "node:assert";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { after, before, describe, test } from "node:test";
import { fetch } from "../../wreq-js.js";

describe("Response.redirected", () => {
  // "/gate" sets a cookie and redirects to itself until the cookie comes back.
  const server = createServer((req, res) => {
    if (req.url === "/gate" && !req.headers.cookie) {
      res.writeHead(302, { location: "/gate", "set-cookie": "seen=1" });
    }
    res.end("ok");
  });
  let host = "";

  before(async () => {
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    host = `127.0.0.1:${(server.address() as AddressInfo).port}`;
  });
  after(() => new Promise<void>((resolve) => server.close(() => resolve())));

  test("is false when the URL has a fragment or credentials", async () => {
    for (const url of [`http://${host}/page#section`, `http://user:pass@${host}/page`]) {
      const response = await fetch(url, { timeout: 10_000 });
      assert.strictEqual(response.status, 200);
      assert.strictEqual(response.redirected, false, url);
      assert.strictEqual(response.clone().redirected, false, url);
    }
  });

  test("is true when a redirect leads back to the same URL", async () => {
    const response = await fetch(`http://${host}/gate`, { timeout: 10_000 });
    assert.strictEqual(response.status, 200);
    assert.strictEqual(response.url, `http://${host}/gate`);
    assert.strictEqual(response.redirected, true);
    assert.strictEqual(response.clone().redirected, true);
  });

  test("is false for a redirect that was not followed", async () => {
    const response = await fetch(`http://${host}/gate`, { redirect: "manual", timeout: 10_000 });
    assert.strictEqual(response.status, 302);
    assert.strictEqual(response.redirected, false);
  });
});
