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

async function paygatePoll() {
  const cfg = await api.storage.local.get(['statusBase', 'slug', 'domains', 'page_url']);
  if (!cfg.statusBase || !cfg.slug) return;
  let open;
  try {
    const base = cfg.statusBase.replace(/\/+$/, '');
    const res = await fetch(`${base}/api/status/${encodeURIComponent(cfg.slug)}`, {
      cache: 'no-store',
      signal: AbortSignal.timeout(5000),
    });
    if (!res.ok) return; // gate answered nonsense: keep the last state
    const body = await res.json();
    if (typeof body.open !== 'boolean') return;
    open = body.open;
  } catch {
    return; // gate unreachable: keep the last state
  }
  await applyRules(open, cfg);
  await api.storage.local.set({ lastOpen: open });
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
