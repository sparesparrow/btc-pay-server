use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Serialize;
use std::sync::Mutex;

pub struct Db {
    conn: Mutex<Connection>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    Onchain,
    Lightning,
    Mock,
}

impl Method {
    pub fn as_str(&self) -> &'static str {
        match self {
            Method::Onchain => "onchain",
            Method::Lightning => "lightning",
            Method::Mock => "mock",
        }
    }
    pub fn parse(s: &str) -> Option<Method> {
        match s {
            "onchain" => Some(Method::Onchain),
            "lightning" => Some(Method::Lightning),
            "mock" => Some(Method::Mock),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Invoice {
    pub id: String,
    pub tier_id: String,
    pub minutes: i64,
    pub amount_sats: u64,
    pub method: Method,
    /// On-chain address or BOLT11 invoice
    pub pay_to: String,
    #[serde(skip)]
    pub derivation_index: Option<u32>,
    #[serde(skip)]
    pub baseline_sats: u64,
    #[serde(skip)]
    pub payment_hash: Option<String>,
    pub status: String, // pending | paid | expired
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub paid_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Window {
    pub open_until: Option<DateTime<Utc>>,
    /// true once on_open triggers ran successfully and on_close has not yet run
    pub triggered_open: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub id: i64,
    pub at: DateTime<Utc>,
    pub kind: String,
    pub open_until: Option<DateTime<Utc>>,
    pub invoice_id: Option<String>,
}

const INVOICE_COLS: &str = "id, tier_id, minutes, amount_sats, method, pay_to, derivation_index, \
    baseline_sats, payment_hash, status, created_at, expires_at, paid_at";

fn row_to_invoice(r: &Row) -> rusqlite::Result<Invoice> {
    let method: String = r.get(4)?;
    Ok(Invoice {
        id: r.get(0)?,
        tier_id: r.get(1)?,
        minutes: r.get(2)?,
        amount_sats: r.get::<_, i64>(3)? as u64,
        method: Method::parse(&method).unwrap_or(Method::Mock),
        pay_to: r.get(5)?,
        derivation_index: r.get::<_, Option<i64>>(6)?.map(|v| v as u32),
        baseline_sats: r.get::<_, i64>(7)? as u64,
        payment_hash: r.get(8)?,
        status: r.get(9)?,
        created_at: r.get(10)?,
        expires_at: r.get(11)?,
        paid_at: r.get(12)?,
    })
}

impl Db {
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS invoices (
                id TEXT PRIMARY KEY,
                tier_id TEXT NOT NULL,
                minutes INTEGER NOT NULL,
                amount_sats INTEGER NOT NULL,
                method TEXT NOT NULL,
                pay_to TEXT NOT NULL,
                derivation_index INTEGER,
                baseline_sats INTEGER NOT NULL DEFAULT 0,
                payment_hash TEXT,
                status TEXT NOT NULL,
                created_at TEXT NOT NULL,
                expires_at TEXT NOT NULL,
                paid_at TEXT,
                last_checked TEXT
             );
             CREATE TABLE IF NOT EXISTS window (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                open_until TEXT,
                triggered_open INTEGER NOT NULL DEFAULT 0
             );
             INSERT OR IGNORE INTO window (id, open_until, triggered_open) VALUES (1, NULL, 0);
             CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                at TEXT NOT NULL,
                kind TEXT NOT NULL,
                open_until TEXT,
                invoice_id TEXT
             );
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL);",
        )?;
        Ok(Db { conn: Mutex::new(conn) })
    }

    pub fn insert_invoice(&self, inv: &Invoice) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            &format!("INSERT INTO invoices ({INVOICE_COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)"),
            params![
                inv.id, inv.tier_id, inv.minutes, inv.amount_sats as i64, inv.method.as_str(),
                inv.pay_to, inv.derivation_index.map(|v| v as i64), inv.baseline_sats as i64,
                inv.payment_hash, inv.status, inv.created_at, inv.expires_at, inv.paid_at
            ],
        )?;
        Ok(())
    }

    pub fn get_invoice(&self, id: &str) -> Result<Option<Invoice>> {
        let c = self.conn.lock().unwrap();
        Ok(c.query_row(
            &format!("SELECT {INVOICE_COLS} FROM invoices WHERE id = ?1"),
            params![id],
            row_to_invoice,
        )
        .optional()?)
    }

    /// Invoices worth checking: pending, or expired-but-recent (late payments still count).
    pub fn invoices_to_check(&self, now: DateTime<Utc>, late_grace_hours: i64) -> Result<Vec<Invoice>> {
        let c = self.conn.lock().unwrap();
        let cutoff = now - chrono::Duration::hours(late_grace_hours);
        let mut st = c.prepare(&format!(
            "SELECT {INVOICE_COLS} FROM invoices
             WHERE status = 'pending' OR (status = 'expired' AND expires_at > ?1)"
        ))?;
        let rows = st.query_map(params![cutoff], row_to_invoice)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Next on-chain derivation index. Reuses an index whose invoice expired unpaid
    /// long ago (keeps the wallet inside its gap limit); payment detection uses a
    /// per-invoice baseline so old coins on a reused address never count.
    pub fn next_derivation_index(&self, now: DateTime<Utc>, reuse_after_hours: i64) -> Result<u32> {
        let c = self.conn.lock().unwrap();
        let cutoff = now - chrono::Duration::hours(reuse_after_hours);
        let reusable: Option<i64> = c
            .query_row(
                "SELECT derivation_index FROM invoices
                 WHERE method = 'onchain' AND derivation_index IS NOT NULL
                 GROUP BY derivation_index
                 HAVING SUM(status != 'expired') = 0 AND MAX(expires_at) < ?1
                 ORDER BY derivation_index LIMIT 1",
                params![cutoff],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(i) = reusable {
            return Ok(i as u32);
        }
        let cur: i64 = c
            .query_row("SELECT value FROM meta WHERE key = 'next_index'", [], |r| r.get(0))
            .optional()?
            .unwrap_or(0);
        c.execute(
            "INSERT INTO meta (key, value) VALUES ('next_index', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![cur + 1],
        )?;
        Ok(cur as u32)
    }

    pub fn window(&self) -> Result<Window> {
        let c = self.conn.lock().unwrap();
        Ok(c.query_row("SELECT open_until, triggered_open FROM window WHERE id = 1", [], |r| {
            Ok(Window { open_until: r.get(0)?, triggered_open: r.get::<_, i64>(1)? != 0 })
        })?)
    }

    /// Records that on_open triggers ran, and logs the 'opened' event.
    pub fn mark_opened(&self) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute("UPDATE window SET triggered_open = 1 WHERE id = 1", [])?;
        c.execute(
            "INSERT INTO events (at, kind, open_until) SELECT ?1, 'opened', open_until FROM window WHERE id = 1",
            params![Utc::now()],
        )?;
        Ok(())
    }

    /// Closes the window only if it is still expired (a payment may have extended it meanwhile).
    /// Returns true when it actually closed.
    pub fn mark_closed_if_expired(&self, now: DateTime<Utc>, log_event: bool) -> Result<bool> {
        let c = self.conn.lock().unwrap();
        let n = c.execute(
            "UPDATE window SET open_until = NULL, triggered_open = 0
             WHERE id = 1 AND (open_until IS NULL OR open_until <= ?1)",
            params![now],
        )?;
        if n > 0 && log_event {
            c.execute("INSERT INTO events (at, kind) VALUES (?1, 'closed')", params![now])?;
        }
        Ok(n > 0)
    }

    pub fn set_triggered(&self, v: bool) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute("UPDATE window SET triggered_open = ?1 WHERE id = 1", params![v as i64])?;
        Ok(())
    }

    /// Manual early close: makes the window expire now; the worker then runs on_close.
    pub fn expire_now(&self, now: DateTime<Utc>) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE window SET open_until = ?1 WHERE id = 1 AND open_until > ?1",
            params![now],
        )?;
        Ok(())
    }

    /// Marks unpaid invoices past their expiry as expired.
    pub fn expire_invoices(&self, now: DateTime<Utc>) -> Result<usize> {
        let c = self.conn.lock().unwrap();
        Ok(c.execute(
            "UPDATE invoices SET status = 'expired' WHERE status = 'pending' AND expires_at <= ?1",
            params![now],
        )?)
    }

    /// Atomically marks an invoice paid and extends the window. Returns false if it was already paid.
    pub fn mark_paid_and_extend(&self, inv: &Invoice, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let changed = tx.execute(
            "UPDATE invoices SET status = 'paid', paid_at = ?2 WHERE id = ?1 AND status != 'paid'",
            params![inv.id, now],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let cur: Option<DateTime<Utc>> =
            tx.query_row("SELECT open_until FROM window WHERE id = 1", [], |r| r.get(0))?;
        let base = match cur {
            Some(t) if t > now => t,
            _ => now,
        };
        let until = base + chrono::Duration::minutes(inv.minutes);
        tx.execute("UPDATE window SET open_until = ?1 WHERE id = 1", params![until])?;
        tx.execute(
            "INSERT INTO events (at, kind, open_until, invoice_id) VALUES (?1, 'paid', ?2, ?3)",
            params![now, until, inv.id],
        )?;
        tx.commit()?;
        Ok(Some(until))
    }

    pub fn add_event(&self, kind: &str, open_until: Option<DateTime<Utc>>, invoice_id: Option<&str>) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO events (at, kind, open_until, invoice_id) VALUES (?1, ?2, ?3, ?4)",
            params![Utc::now(), kind, open_until, invoice_id],
        )?;
        Ok(())
    }

    pub fn events_since(&self, since: i64, limit: i64) -> Result<Vec<Event>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(
            "SELECT id, at, kind, open_until, invoice_id FROM events WHERE id > ?1 ORDER BY id LIMIT ?2",
        )?;
        let rows = st.query_map(params![since, limit], |r| {
            Ok(Event { id: r.get(0)?, at: r.get(1)?, kind: r.get(2)?, open_until: r.get(3)?, invoice_id: r.get(4)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}
