const api = typeof browser !== "undefined" ? browser : chrome;
const $ = (id) => document.getElementById(id);

async function init() {
  const s = await api.storage.local.get(["statusBase", "slug", "domains", "pageUrl"]);
  $("statusBase").value = s.statusBase || "";
  $("slug").value = s.slug || "";
  $("domains").value = (s.domains || []).join("\n");
  $("pageUrl").value = s.pageUrl || "";
}

$("load").addEventListener("click", async () => {
  const base = $("statusBase").value.replace(/\/+$/, "");
  try {
    const res = await fetch(`${base}/api/client/${encodeURIComponent($("slug").value)}`);
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    const j = await res.json();
    $("domains").value = j.domains.join("\n");
    $("pageUrl").value = j.page_url;
    $("msg").textContent = "Načteno";
  } catch (e) {
    $("msg").textContent = `Chyba: ${e.message}`;
  }
});

$("save").addEventListener("click", async () => {
  await api.storage.local.set({
    statusBase: $("statusBase").value.trim(),
    slug: $("slug").value.trim(),
    domains: $("domains").value.split("\n").map((d) => d.trim()).filter(Boolean),
    pageUrl: $("pageUrl").value.trim(),
  });
  $("msg").textContent = "Uloženo";
});

init();
