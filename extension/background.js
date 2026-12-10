// Paygate: redirect gated domains to the payment page while the window is closed.
const api = typeof browser !== "undefined" ? browser : chrome;
const ALARM = "paygate-poll";
const RULE_BASE = 1000;

async function settings() {
  const s = await api.storage.local.get(["statusBase", "slug", "domains", "pageUrl"]);
  return s;
}

async function setRules(domains, pageUrl, open) {
  const old = await api.declarativeNetRequest.getDynamicRules();
  const remove = old.map((r) => r.id);
  const add = open
    ? []
    : domains.map((d, i) => ({
        id: RULE_BASE + i,
        priority: 1,
        action: { type: "redirect", redirect: { url: pageUrl } },
        condition: { urlFilter: `||${d}^`, resourceTypes: ["main_frame"] },
      }));
  await api.declarativeNetRequest.updateDynamicRules({ removeRuleIds: remove, addRules: add });
}

async function poll() {
  const { statusBase, slug, domains, pageUrl } = await settings();
  if (!statusBase || !slug || !domains || !pageUrl) return;
  let open;
  try {
    const res = await fetch(`${statusBase.replace(/\/+$/, "")}/api/status/${encodeURIComponent(slug)}`, {
      cache: "no-store",
    });
    if (!res.ok) return; // keep last state
    open = (await res.json()).open === true;
  } catch (_) {
    return; // gate unreachable: keep last state
  }
  await setRules(domains, pageUrl, open);
}

api.alarms.onAlarm.addListener((a) => {
  if (a.name === ALARM) poll();
});
api.runtime.onInstalled.addListener(() => {
  // Chrome clamps alarms to >= 30 s; 0.5 min is the minimum.
  api.alarms.create(ALARM, { periodInMinutes: 0.5 });
  poll();
});
api.runtime.onStartup.addListener(() => {
  api.alarms.create(ALARM, { periodInMinutes: 0.5 });
  poll();
});
api.storage.onChanged.addListener(() => poll());
