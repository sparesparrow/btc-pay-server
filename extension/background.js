// Polls the gate every 30 s and redirects the client's domains (main frame only)
// to the gate page while the window is closed. Works as MV3 service worker (Chrome)
// and as background script (Firefox).
const api = globalThis.browser ?? globalThis.chrome;
const ALARM = 'paygate-poll';

function hostOf(url) {
  try { return new URL(url).hostname; } catch { return null; }
}

// Pure: the declarativeNetRequest rules for a closed window.
function buildRules(cfg) {
  const skip = [hostOf(cfg.page_url), hostOf(cfg.statusBase)].filter(Boolean);
  return (cfg.domains || []).map((domain, i) => ({
    id: i + 1,
    priority: 1,
    action: { type: 'redirect', redirect: { url: cfg.page_url } },
    condition: {
      urlFilter: `||${domain}^`,
      resourceTypes: ['main_frame'],
      // Never redirect the gate page or the status host: that would loop.
      excludedRequestDomains: skip.filter((h) => h !== domain),
    },
  })).filter((rule) => rule.action.redirect.url);
}

async function applyRules(open, cfg) {
  const old = await api.declarativeNetRequest.getDynamicRules();
  await api.declarativeNetRequest.updateDynamicRules({
    removeRuleIds: old.map((r) => r.id),
    addRules: open ? [] : buildRules(cfg),
  });
}

// The gate cannot be asked: what was last announced decides. A window that has not
// ended yet stays open; after its end, or when nothing was ever received, it is closed.
async function gateUnavailable(cfg) {
  const until = cfg.open_until ? Date.parse(cfg.open_until) : NaN;
  if (Number.isFinite(until) && Date.now() < until) return;
  await applyRules(false, cfg);
}

async function paygatePoll() {
  const cfg = await api.storage.local.get(['statusBase', 'slug', 'domains', 'page_url', 'open_until']);
  if (!cfg.statusBase || !cfg.slug) return;
  let open;
  let openUntil = null;
  try {
    const base = cfg.statusBase.replace(/\/+$/, '');
    const res = await fetch(`${base}/api/status/${encodeURIComponent(cfg.slug)}`, {
      cache: 'no-store',
      signal: AbortSignal.timeout(5000),
    });
    if (!res.ok) return gateUnavailable(cfg); // gate answered nonsense
    const body = await res.json();
    if (typeof body.open !== 'boolean') return gateUnavailable(cfg);
    open = body.open;
    openUntil = open && typeof body.open_until === 'string' ? body.open_until : null;
  } catch {
    return gateUnavailable(cfg); // gate unreachable
  }
  await applyRules(open, cfg);
  await api.storage.local.set({ lastOpen: open, open_until: openUntil });
}
globalThis.paygatePoll = paygatePoll;

function ensureAlarm() {
  api.alarms.create(ALARM, { periodInMinutes: 0.5, delayInMinutes: 0.1 });
}
api.alarms.onAlarm.addListener((a) => { if (a.name === ALARM) paygatePoll(); });
api.runtime.onInstalled.addListener(() => { ensureAlarm(); paygatePoll(); });
api.runtime.onStartup.addListener(() => { ensureAlarm(); paygatePoll(); });
api.storage.onChanged.addListener((changes, area) => {
  if (area === 'local' && (changes.statusBase || changes.slug || changes.domains || changes.page_url)) {
    paygatePoll();
  }
});
ensureAlarm();
