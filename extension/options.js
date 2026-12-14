const api = globalThis.browser ?? globalThis.chrome;
const $ = (id) => document.getElementById(id);
const msg = (text) => { $('msg').textContent = text; };

async function init() {
  const cfg = await api.storage.local.get(['statusBase', 'slug', 'domains', 'page_url']);
  $('statusBase').value = cfg.statusBase || '';
  $('slug').value = cfg.slug || '';
  $('domains').value = (cfg.domains || []).join('\n');
  $('page_url').value = cfg.page_url || '';
}

async function save() {
  const domains = $('domains').value.split('\n').map((d) => d.trim().toLowerCase()).filter(Boolean);
  await api.storage.local.set({
    statusBase: $('statusBase').value.trim().replace(/\/+$/, ''),
    slug: $('slug').value.trim(),
    domains,
    page_url: $('page_url').value.trim(),
  });
  msg('Uloženo.');
}

async function load() {
  const base = $('statusBase').value.trim().replace(/\/+$/, '');
  const slug = $('slug').value.trim();
  if (!base || !slug) return msg('Vyplň adresu brány a slug.');
  try {
    const res = await fetch(`${base}/api/client/${encodeURIComponent(slug)}`, {
      cache: 'no-store',
      signal: AbortSignal.timeout(5000),
    });
    if (!res.ok) return msg(`Brána odpověděla ${res.status}.`);
    const body = await res.json();
    $('domains').value = (body.domains || []).join('\n');
    $('page_url').value = body.page_url || '';
    msg('Domény načteny, ulož je tlačítkem Uložit.');
  } catch {
    msg('Bránu se nepodařilo kontaktovat.');
  }
}

$('save').addEventListener('click', save);
$('load').addEventListener('click', load);
init();
