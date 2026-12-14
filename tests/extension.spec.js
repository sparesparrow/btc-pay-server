// Run: NODE_PATH=/tmp/pw/node_modules xvfb-run -a node tests/extension.spec.js
// (or --headless=new via PAYGATE_HEADLESS=1; CHROMIUM=/path picks the browser,
// default /usr/bin/chromium). Plain node script, no test runner.
const assert = require('node:assert/strict');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const fs = require('node:fs');
const { chromium } = require('playwright-core');

const SLUG = 'testslug-aaaaaaaa';
const DOMAIN = 'paygate-test.example';
const EXT = path.resolve(__dirname, '..', 'extension');

const mock = { open: false, until: null, down: false, requests: 0 };

function startMock() {
  const server = http.createServer((req, res) => {
    const url = new URL(req.url, 'http://x');
    if (url.pathname === `/api/status/${SLUG}`) {
      mock.requests += 1;
      if (mock.down) return res.destroy();
      res.setHeader('content-type', 'application/json');
      return res.end(JSON.stringify({ open: mock.open, open_until: mock.until }));
    }
    if (url.pathname === `/api/client/${SLUG}`) {
      res.setHeader('content-type', 'application/json');
      return res.end(JSON.stringify({
        domains: [DOMAIN],
        page_url: `http://127.0.0.1:${server.address().port}/${SLUG}/`,
      }));
    }
    res.setHeader('content-type', 'text/html');
    res.end(url.pathname === `/${SLUG}/` ? '<title>GATE</title>' : '<title>REAL</title>');
  });
  return new Promise((ok) => server.listen(0, '127.0.0.1', () => ok(server)));
}

async function main() {
  const server = await startMock();
  const port = server.address().port;
  const base = `http://127.0.0.1:${port}`;
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'paygate-ext-'));
  const args = [
    `--disable-extensions-except=${EXT}`,
    `--load-extension=${EXT}`,
    `--host-resolver-rules=MAP ${DOMAIN} 127.0.0.1`,
    '--no-sandbox',
    '--ignore-certificate-errors',
  ];
  if (process.env.PAYGATE_HEADLESS) args.push('--headless=new');
  const ctx = await chromium.launchPersistentContext(profile, {
    executablePath: process.env.CHROMIUM || '/usr/bin/chromium',
    headless: false,
    args,
  });
  try {
    let [worker] = ctx.serviceWorkers();
    if (!worker) worker = await ctx.waitForEvent('serviceworker');
    const extId = new URL(worker.url()).host;
    const poll = () => worker.evaluate(() => self.paygatePoll());
    const rules = () => worker.evaluate(() => chrome.declarativeNetRequest.getDynamicRules());

    // Options page: "Načíst domény" fills domains and page_url from the gate.
    const opt = await ctx.newPage();
    await opt.goto(`chrome-extension://${extId}/options.html`);
    await opt.fill('#statusBase', base);
    await opt.fill('#slug', SLUG);
    await opt.click('#load');
    await opt.waitForFunction(() => document.querySelector('#domains').value.includes('paygate-test'));
    await opt.click('#save');
    await opt.waitForFunction(() => document.querySelector('#msg').textContent.length > 0);
    const stored = await worker.evaluate(() => chrome.storage.local.get(null));
    assert.deepEqual(stored.domains, [DOMAIN]);
    assert.equal(stored.page_url, `${base}/${SLUG}/`);
    await opt.close();

    const page = await ctx.newPage();

    // closed -> redirected to page_url
    mock.open = false;
    await poll();
    assert.equal((await rules()).length, 1);
    await page.goto(`https://${DOMAIN}/`).catch(() => {});
    assert.equal(page.url(), `${base}/${SLUG}/`);
    assert.equal(await page.title(), 'GATE');

    // the gate page itself is never redirected (no loop), nor are subresource-less gate hosts
    await page.goto(`${base}/${SLUG}/`);
    assert.equal(page.url(), `${base}/${SLUG}/`);

    // gate down -> last state (closed) stays
    mock.down = true;
    await poll();
    assert.equal((await rules()).length, 1, 'rules kept while gate is down');
    await page.goto(`https://${DOMAIN}/`).catch(() => {});
    assert.equal(page.url(), `${base}/${SLUG}/`);

    // open -> no redirect
    mock.down = false;
    mock.open = true;
    mock.until = new Date(Date.now() + 60 * 60 * 1000).toISOString();
    await poll();
    assert.equal((await rules()).length, 0);
    await page.goto(`http://${DOMAIN}:${port}/`);
    assert.equal(page.url(), `http://${DOMAIN}:${port}/`);
    assert.equal(await page.title(), 'REAL');

    // gate down while the announced window still runs -> stays open
    mock.down = true;
    await poll();
    assert.equal((await rules()).length, 0, 'open while the last announced window runs');

    // gate down after that window ended -> closed rules
    await worker.evaluate((past) => chrome.storage.local.set({ open_until: past }),
      new Date(Date.now() - 1000).toISOString());
    await poll();
    assert.equal((await rules()).length, 1, 'closed once the announced window is over');
    await page.goto(`https://${DOMAIN}/`).catch(() => {});
    assert.equal(page.url(), `${base}/${SLUG}/`);

    // gate down and nothing ever received -> closed rules, not open
    mock.down = false;
    mock.open = true;
    await poll();
    assert.equal((await rules()).length, 0);
    await worker.evaluate(() => chrome.storage.local.remove(['open_until', 'lastOpen']));
    mock.down = true;
    await poll();
    assert.equal((await rules()).length, 1, 'closed when no status was ever received');
    mock.down = false;
    await poll();
    assert.equal((await rules()).length, 0);

    // the alarm itself is registered with a 30 s period
    const alarm = await worker.evaluate(() => chrome.alarms.get('paygate-poll'));
    assert.equal(alarm.periodInMinutes, 0.5);

    console.log('extension.spec: all checks passed');
  } finally {
    await ctx.close();
    server.close();
    fs.rmSync(profile, { recursive: true, force: true });
  }
}

main().catch((e) => { console.error(e); process.exit(1); });
