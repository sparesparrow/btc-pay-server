// Run: node tests/extension.spec.js   (needs `playwright`; headless via --headless=new,
// or `xvfb-run node tests/extension.spec.js` with PAYGATE_HEADED=1)
const assert = require("node:assert/strict");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const fs = require("node:fs");
const { chromium } = require("playwright");

const EXT = path.resolve(__dirname, "..", "extension");
const GATED = "https://paygate-test.example/";

async function main() {
  let open = false;
  const mock = http.createServer((req, res) => {
    if (req.url === "/api/status/testslug") {
      res.setHeader("content-type", "application/json");
      res.end(JSON.stringify({ open, open_until: null }));
    } else if (req.url === "/page") {
      res.setHeader("content-type", "text/html");
      res.end("<title>PAYGATE-PAGE</title>pay here");
    } else {
      res.statusCode = 404;
      res.end();
    }
  });
  await new Promise((r) => mock.listen(0, "127.0.0.1", r));
  const base = `http://127.0.0.1:${mock.address().port}`;
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), "paygate-ext-"));
  const headed = process.env.PAYGATE_HEADED === "1";
  const ctx = await chromium.launchPersistentContext(profile, {
    headless: false, // extensions need a real browser; --headless=new provides one without a display
    args: [
      ...(headed ? [] : ["--headless=new"]),
      `--disable-extensions-except=${EXT}`,
      `--load-extension=${EXT}`,
    ],
  });
  try {
    let [sw] = ctx.serviceWorkers();
    if (!sw) sw = await ctx.waitForEvent("serviceworker", { timeout: 15000 });
    await sw.evaluate(
      (cfg) => chrome.storage.local.set(cfg),
      { statusBase: base, slug: "testslug", domains: ["paygate-test.example"], pageUrl: `${base}/page` },
    );
    const poll = async () => {
      await sw.evaluate(() => poll());
    };
    const page = await ctx.newPage();

    // closed -> redirected to page_url
    await poll();
    await page.goto(GATED).catch(() => {});
    assert.equal(page.url(), `${base}/page`, "closed window must redirect");
    assert.match(await page.title(), /PAYGATE-PAGE/);

    // open -> rules removed, no redirect
    open = true;
    await poll();
    await page.goto("about:blank").catch(() => {});
    await page.goto(GATED).catch(() => {}); // unresolvable host: stays on about:blank
    assert.notEqual(page.url(), `${base}/page`, "open window must not redirect");

    // gate down -> last state kept (open stays open)
    mock.close();
    await poll();
    await page.goto("about:blank").catch(() => {});
    await page.goto(GATED).catch(() => {}); // unresolvable host: stays on about:blank
    assert.notEqual(page.url(), `${base}/page`, "unreachable gate keeps last state");
    console.log("extension.spec: ok");
  } finally {
    await ctx.close();
    mock.closeAllConnections?.();
    mock.close();
    fs.rmSync(profile, { recursive: true, force: true });
  }
}
main().catch((e) => {
  console.error(e);
  process.exit(1);
});
