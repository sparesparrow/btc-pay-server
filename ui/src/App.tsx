import { useEffect, useMemo, useState } from "react";
import qrcode from "qrcode-generator";

type Status = { open: boolean; open_until: string | null };
type Client = { label: string; slug: string };
type Payment = { slug: string; txid: string; sats: number; minutes: number; at: string };

const DEMO_ADDR = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
const now = () => Date.now();

function demoStatus(slug: string): Status {
  if (slug === "demo-tablet-01") return { open: true, open_until: new Date(now() + 47 * 60000).toISOString() };
  return { open: false, open_until: null };
}
const DEMO_CLIENTS: Client[] = [
  { label: "Tablet", slug: "demo-tablet-01" },
  { label: "Telefon", slug: "demo-phone-02" },
];
const DEMO_PAYMENTS: Payment[] = [
  { slug: "demo-tablet-01", txid: "a1f3c9d2e87b4410c5aa9e3b6d7f2081b3c4d5e6f708192a3b4c5d6e7f809102", sats: 1500, minutes: 90, at: new Date(now() - 43 * 60000).toISOString() },
  { slug: "demo-phone-02", txid: "9be0417c2d58aa13f64e0b7d3c92a1e58f6d04b7c3a29e1d8f5b6a7c4e3d2f10", sats: 400, minutes: 0, at: new Date(now() - 5 * 3600000).toISOString() },
  { slug: "demo-tablet-01", txid: "07d4ee19ab3c5f2861b09d4e7a3c8f12e5d6b4a09c8e7f1023d4c5b6a7e8f901", sats: 1000, minutes: 60, at: new Date(now() - 26 * 3600000).toISOString() },
];

function useTick(ms = 1000) {
  const [t, setT] = useState(now());
  useEffect(() => { const i = setInterval(() => setT(now()), ms); return () => clearInterval(i); }, [ms]);
  return t;
}

function fmtLeft(until: string | null, t: number) {
  if (!until) return "–";
  const s = Math.max(0, Math.floor((Date.parse(until) - t) / 1000));
  const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), x = s % 60;
  const p = (n: number) => String(n).padStart(2, "0");
  return `${p(h)}:${p(m)}:${p(x)}`;
}
const hhmm = (iso: string) => new Date(iso).toLocaleTimeString("cs-CZ", { hour: "2-digit", minute: "2-digit" });

function useStatus(base: string, slug: string, demo: boolean) {
  const [st, setSt] = useState<Status | null>(null);
  const [err, setErr] = useState(false);
  useEffect(() => {
    let dead = false;
    const load = async () => {
      if (demo) { setSt(demoStatus(slug)); setErr(false); return; }
      try {
        const r = await fetch(`${base.replace(/\/$/, "")}/api/status/${slug}`);
        if (!r.ok) throw new Error(String(r.status));
        const j = (await r.json()) as Status;
        if (!dead) { setSt(j); setErr(false); }
      } catch { if (!dead) setErr(true); }
    };
    load();
    const i = setInterval(load, 15000);
    return () => { dead = true; clearInterval(i); };
  }, [base, slug, demo]);
  return { st, err };
}

function Badge({ open, err }: { open?: boolean; err?: boolean }) {
  const [c, txt] = err ? ["var(--pg-warn)", "NEDOSTUPNÉ"] : open ? ["var(--pg-ok)", "OTEVŘENO"] : ["var(--pg-dim)", "ZAVŘENO"];
  return <span style={{ color: c, border: `1px solid ${c}`, padding: "1px 8px", fontSize: 11, letterSpacing: 1 }}>{txt}</span>;
}

function Row({ c, base, demo, onDel }: { c: Client; base: string; demo: boolean; onDel: () => void }) {
  const t = useTick();
  const { st, err } = useStatus(base, c.slug, demo);
  return (
    <tr className="border-t" style={{ borderColor: "var(--pg-line)" }}>
      <td className="py-3 pr-4">{c.label}<div style={{ color: "var(--pg-dim)", fontSize: 11 }}>{c.slug}</div></td>
      <td className="pr-4"><Badge open={st?.open} err={err} /></td>
      <td className="pr-4 tabular-nums">{st?.open ? fmtLeft(st.open_until, t) : "–"}</td>
      <td className="pr-4" style={{ color: "var(--pg-dim)" }}>{st?.open && st.open_until ? `do ${hhmm(st.open_until)}` : ""}</td>
      <td><button onClick={onDel} style={{ color: "var(--pg-dim)" }} aria-label={`Odebrat ${c.label}`}>×</button></td>
    </tr>
  );
}

function Dashboard() {
  const [demo, setDemo] = useState(true);
  const [base, setBase] = useState("http://192.168.1.10:8080");
  const [clients, setClients] = useState<Client[]>(DEMO_CLIENTS);
  const [label, setLabel] = useState(""); const [slug, setSlug] = useState("");
  const shown = demo ? DEMO_CLIENTS : clients;
  return (
    <div className="space-y-6">
      <div className="pg-card p-4 flex flex-wrap items-end gap-4">
        <label className="flex items-center gap-2"><input type="checkbox" checked={demo} onChange={(e) => setDemo(e.target.checked)} /> ukázková data</label>
        <label className="flex flex-col gap-1 grow" style={{ opacity: demo ? 0.4 : 1 }}>
          <span style={{ color: "var(--pg-dim)", fontSize: 11 }}>URL brány</span>
          <input disabled={demo} value={base} onChange={(e) => setBase(e.target.value)} className="bg-transparent border px-2 py-1" style={{ borderColor: "var(--pg-line)" }} />
        </label>
      </div>
      <div className="pg-card p-4 overflow-x-auto">
        <table className="w-full text-sm">
          <thead style={{ color: "var(--pg-dim)", fontSize: 11, textAlign: "left" }}><tr><th>KLIENT</th><th>STAV</th><th>ZBÝVÁ</th><th></th><th></th></tr></thead>
          <tbody>{shown.map((c) => <Row key={c.slug} c={c} base={base} demo={demo} onDel={() => setClients(clients.filter((x) => x.slug !== c.slug))} />)}</tbody>
        </table>
        {!demo && (
          <form className="flex gap-2 mt-4" onSubmit={(e) => { e.preventDefault(); if (label && slug) { setClients([...clients.filter(c => !DEMO_CLIENTS.includes(c)), { label, slug }]); setLabel(""); setSlug(""); } }}>
            <input placeholder="jméno" value={label} onChange={(e) => setLabel(e.target.value)} className="bg-transparent border px-2 py-1 w-32" style={{ borderColor: "var(--pg-line)" }} />
            <input placeholder="slug" value={slug} onChange={(e) => setSlug(e.target.value)} className="bg-transparent border px-2 py-1 grow" style={{ borderColor: "var(--pg-line)" }} />
            <button className="border px-3" style={{ borderColor: "var(--pg-ok)", color: "var(--pg-ok)" }}>přidat</button>
          </form>
        )}
        <p className="mt-3" style={{ color: "var(--pg-dim)", fontSize: 11 }}>Slugy se drží jen v této stránce, nikam se neukládají. Prohlížeč z https stránky nedosáhne na http bránu (mixed content) – otevři panel z LAN nebo přes Tailscale.</p>
      </div>
      <div className="pg-card p-4 overflow-x-auto">
        <div className="mb-2" style={{ color: "var(--pg-dim)", fontSize: 11 }}>POSLEDNÍ PLATBY</div>
        {demo ? (
          <table className="w-full text-sm">
            <tbody>{DEMO_PAYMENTS.map((p) => (
              <tr key={p.txid} className="border-t" style={{ borderColor: "var(--pg-line)" }}>
                <td className="py-2 pr-4">{DEMO_CLIENTS.find((c) => c.slug === p.slug)?.label}</td>
                <td className="pr-4 tabular-nums">{p.sats} sats</td>
                <td className="pr-4" style={{ color: p.minutes ? "var(--pg-ok)" : "var(--pg-warn)" }}>{p.minutes ? `+${p.minutes} min` : "pod minimem"}</td>
                <td className="pr-4" style={{ color: "var(--pg-dim)" }}>{p.txid.slice(0, 10)}…</td>
                <td style={{ color: "var(--pg-dim)" }}>{hhmm(p.at)}</td>
              </tr>))}</tbody>
          </table>
        ) : <p style={{ color: "var(--pg-dim)" }}>Démon zatím platby přes API nevrací (jen <code>/api/status</code>). Chce to endpoint, např. <code>GET /api/payments</code> jen pro LAN/Tailscale.</p>}
      </div>
    </div>
  );
}

function QR({ text }: { text: string }) {
  const svg = useMemo(() => { const q = qrcode(0, "M"); q.addData(text); q.make(); return q.createSvgTag({ cellSize: 6, margin: 2, scalable: true }); }, [text]);
  return <div role="img" aria-label="QR kód s bitcoinovou adresou" className="bg-white p-1 w-52 h-52 [&>svg]:w-full [&>svg]:h-full" dangerouslySetInnerHTML={{ __html: svg }} />;
}

function ClientPage() {
  const [open, setOpen] = useState(false);
  const [copied, setCopied] = useState("");
  const t = useTick();
  const [until] = useState(() => new Date(now() + 47 * 60000).toISOString());
  const price = 1000, min = 500;
  const copy = async () => {
    try { await navigator.clipboard.writeText(DEMO_ADDR); setCopied("Zkopírováno"); }
    catch { setCopied("Zkopíruj ručně"); }
    setTimeout(() => setCopied(""), 2000);
  };
  return (
    <div className="max-w-md mx-auto space-y-4">
      <div className="flex items-center justify-between"><h1 className="text-xl">Tablet – platba</h1><Badge open={open} /></div>
      {open && <div className="pg-card p-4">Otevřeno do {hhmm(until)} · zbývá <span className="tabular-nums">{fmtLeft(until, t)}</span></div>}
      <div className="pg-card p-4 space-y-3">
        <div style={{ color: "var(--pg-dim)", fontSize: 11 }}>BITCOINOVÁ ADRESA</div>
        <code className="block break-all text-sm" style={{ userSelect: "all" }}>{DEMO_ADDR}</code>
        <div className="flex gap-2">
          <button onClick={copy} className="border px-3 py-2 grow" style={{ borderColor: "var(--pg-line)" }}>{copied || "Kopírovat adresu"}</button>
          <a href={`bitcoin:${DEMO_ADDR}`} className="border px-3 py-2 grow text-center" style={{ borderColor: "var(--pg-ok)", color: "var(--pg-ok)" }}>Otevřít v peněžence</a>
        </div>
        <div className="flex justify-center"><QR text={`bitcoin:${DEMO_ADDR}`} /></div>
      </div>
      <div className="pg-card p-4 text-sm space-y-1">
        <div>{price} sats = 1 hodina, minimum {min} sats</div>
        <div style={{ color: "var(--pg-dim)" }}>Okno se otevře po zachycení platby, obvykle do minuty.</div>
      </div>
      <label className="flex items-center gap-2" style={{ color: "var(--pg-dim)", fontSize: 12 }}><input type="checkbox" checked={open} onChange={(e) => setOpen(e.target.checked)} /> náhled: okno otevřené</label>
    </div>
  );
}

export default function App() {
  const [tab, setTab] = useState<"panel" | "client">("panel");
  return (
    <div className="min-h-screen p-4 sm:p-8" style={{ maxWidth: 860, margin: "0 auto" }}>
      <header className="flex items-baseline gap-6 mb-6">
        <span style={{ color: "var(--pg-ok)" }}>▌paygate</span>
        {(["panel", "client"] as const).map((k) => (
          <button key={k} onClick={() => setTab(k)} style={{ color: tab === k ? "var(--pg-fg)" : "var(--pg-dim)", borderBottom: tab === k ? "1px solid var(--pg-ok)" : "1px solid transparent" }}>
            {k === "panel" ? "Panel" : "Stránka klienta"}
          </button>))}
      </header>
      {tab === "panel" ? <Dashboard /> : <ClientPage />}
    </div>
  );
}
