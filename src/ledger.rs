use std::path::Path;
use std::sync::Mutex;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, Connection, OptionalExtension};

use crate::onchain::Incoming;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowRow {
    pub slug: String,
    pub open_until: Option<DateTime<Utc>>,
    pub applied: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub open: bool,
    pub open_until: Option<DateTime<Utc>>,
}

/// SQLite-backed payments and access windows. Timestamps are unix seconds.
pub struct Ledger {
    conn: Mutex<Connection>,
}

fn ts(secs: Option<i64>) -> Result<Option<DateTime<Utc>>> {
    secs.map(|s| DateTime::from_timestamp(s, 0).ok_or_else(|| anyhow!("bad timestamp {s}")))
        .transpose()
}

impl Ledger {
    pub fn open(path: &Path) -> Result<Ledger> {
        let conn = Connection::open(path).with_context(|| format!("open db {}", path.display()))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS payments(
                slug TEXT NOT NULL, txid TEXT NOT NULL, sats INTEGER NOT NULL,
                minutes INTEGER NOT NULL, at INTEGER NOT NULL,
                PRIMARY KEY(slug, txid));
             CREATE TABLE IF NOT EXISTS windows(
                slug TEXT PRIMARY KEY, open_until INTEGER, applied INTEGER NOT NULL DEFAULT 0);",
        )?;
        Ok(Ledger {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow!("ledger lock poisoned"))
    }

    /// Credits a payment once per (slug, txid). Returns the new window end,
    /// or `None` if the txid was already recorded.
    pub fn record_payment(
        &self,
        slug: &str,
        inc: &Incoming,
        minutes: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO payments(slug, txid, sats, minutes, at) VALUES (?1,?2,?3,?4,?5)",
            params![slug, inc.txid, inc.sats as i64, minutes, now.timestamp()],
        )?;
        if inserted == 0 {
            return Ok(None);
        }
        let current: Option<i64> = tx
            .query_row(
                "SELECT open_until FROM windows WHERE slug = ?1",
                [slug],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let base = ts(current)?.map_or(now, |u| u.max(now));
        let end = base + Duration::minutes(minutes);
        // A new credit means the gate state must be re-applied (applied = 0).
        tx.execute(
            "INSERT INTO windows(slug, open_until, applied) VALUES (?1,?2,0)
             ON CONFLICT(slug) DO UPDATE SET open_until = ?2, applied = 0",
            params![slug, end.timestamp()],
        )?;
        tx.commit()?;
        Ok(Some(end))
    }

    pub fn windows(&self) -> Result<Vec<WindowRow>> {
        let conn = self.conn()?;
        let mut stmt =
            conn.prepare("SELECT slug, open_until, applied FROM windows ORDER BY slug")?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(slug, until, applied)| {
                Ok(WindowRow {
                    slug,
                    open_until: ts(until)?,
                    applied: applied != 0,
                })
            })
            .collect()
    }

    pub fn set_applied(&self, slug: &str, applied: bool) -> Result<()> {
        self.conn()?.execute(
            "INSERT INTO windows(slug, open_until, applied) VALUES (?1, NULL, ?2)
             ON CONFLICT(slug) DO UPDATE SET applied = ?2",
            params![slug, applied as i64],
        )?;
        Ok(())
    }

    /// Clears the window only if it has really expired; returns whether it did.
    pub fn close_if_expired(&self, slug: &str, now: DateTime<Utc>) -> Result<bool> {
        let n = self.conn()?.execute(
            "UPDATE windows SET open_until = NULL, applied = 0
             WHERE slug = ?1 AND open_until IS NOT NULL AND open_until <= ?2",
            params![slug, now.timestamp()],
        )?;
        Ok(n > 0)
    }

    pub fn status(&self, slug: &str, now: DateTime<Utc>) -> Result<Status> {
        let until: Option<i64> = self
            .conn()?
            .query_row(
                "SELECT open_until FROM windows WHERE slug = ?1",
                [slug],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let open_until = ts(until)?;
        Ok(Status {
            open: open_until.is_some_and(|u| u > now),
            open_until,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onchain::Incoming;
    use chrono::{Duration, TimeZone, Utc};

    fn inc(txid: &str, confirmations: u32) -> Incoming {
        Incoming {
            txid: txid.into(),
            sats: 1000,
            confirmations,
        }
    }
    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap()
    }
    fn ledger() -> (tempfile::TempDir, Ledger) {
        let d = tempfile::tempdir().unwrap();
        let l = Ledger::open(&d.path().join("t.db")).unwrap();
        (d, l)
    }

    #[test]
    fn same_txid_credited_once() {
        let (_d, l) = ledger();
        let first = l.record_payment("c", &inc("a", 0), 60, t0()).unwrap();
        assert_eq!(first, Some(t0() + Duration::minutes(60)));
        let second = l.record_payment("c", &inc("a", 1), 60, t0()).unwrap();
        assert_eq!(second, None);
        let s = l.status("c", t0()).unwrap();
        assert_eq!(s.open_until, Some(t0() + Duration::minutes(60)));
    }

    #[test]
    fn payments_stack() {
        let (_d, l) = ledger();
        l.record_payment("c", &inc("a", 0), 60, t0()).unwrap();
        let end = l.record_payment("c", &inc("b", 0), 60, t0()).unwrap();
        assert_eq!(end, Some(t0() + Duration::minutes(120)));
        assert!(l.status("c", t0()).unwrap().open);
        let w = l.windows().unwrap();
        assert_eq!(w.len(), 1);
        assert!(!w[0].applied);
    }

    #[test]
    fn extends_from_now_when_expired() {
        let (_d, l) = ledger();
        l.record_payment("c", &inc("a", 0), 60, t0()).unwrap();
        let later = t0() + Duration::minutes(300);
        assert!(!l.status("c", later).unwrap().open);
        let end = l.record_payment("c", &inc("b", 0), 30, later).unwrap();
        assert_eq!(end, Some(later + Duration::minutes(30)));
    }

    #[test]
    fn close_if_expired_respects_extension() {
        let (_d, l) = ledger();
        l.record_payment("c", &inc("a", 0), 60, t0()).unwrap();
        l.set_applied("c", true).unwrap();
        let at_end = t0() + Duration::minutes(60);
        // extended just before closing
        l.record_payment("c", &inc("b", 0), 60, t0() + Duration::minutes(59))
            .unwrap();
        assert!(!l.close_if_expired("c", at_end).unwrap());
        assert!(l.status("c", at_end).unwrap().open);
        let end = t0() + Duration::minutes(120);
        assert!(l.close_if_expired("c", end).unwrap());
        let s = l.status("c", end).unwrap();
        assert!(!s.open);
        assert_eq!(s.open_until, None);
        assert!(!l.windows().unwrap()[0].applied);
    }
}
