#![allow(dead_code)] // consumed by the watcher (plan task 5)
use crate::onchain::Incoming;
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use chrono::{DateTime, Utc};
use std::path::Path;
use std::sync::Mutex;

/// Upper bound for one credit (10 years) so absurd payments cannot overflow date arithmetic.
const MAX_MINUTES: i64 = 10 * 525_600;

pub struct Ledger {
    conn: Mutex<Connection>,
}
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

fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap_or_default()
}

impl Ledger {
    pub fn open(path: &Path) -> Result<Ledger> {
        let conn = Connection::open(path).with_context(|| format!("cannot open ledger {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS payments(
               slug TEXT NOT NULL, txid TEXT NOT NULL, sats INTEGER NOT NULL,
               minutes INTEGER NOT NULL, at INTEGER NOT NULL, PRIMARY KEY(slug, txid));
             CREATE TABLE IF NOT EXISTS windows(
               slug TEXT PRIMARY KEY, open_until INTEGER, applied INTEGER NOT NULL DEFAULT 0);",
        )?;
        Ok(Ledger { conn: Mutex::new(conn) })
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// New end of the window, or `None` when this `txid` was already credited for `slug`.
    /// With `minutes == 0` (below the minimum) the payment is only recorded and the returned
    /// instant is the unchanged end (or `now` when closed). Everything happens in one transaction.
    pub fn record_payment(&self, slug: &str, inc: &Incoming, minutes: i64, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
        let minutes = minutes.clamp(0, MAX_MINUTES);
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO payments(slug, txid, sats, minutes, at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![slug, inc.txid, inc.sats as i64, minutes, now.timestamp()],
        )?;
        if inserted == 0 {
            return Ok(None);
        }
        let current: Option<i64> = tx
            .query_row("SELECT open_until FROM windows WHERE slug = ?1", [slug], |r| r.get(0))
            .optional()?
            .flatten();
        let was_open = current.is_some_and(|u| u > now.timestamp());
        let base = current.filter(|_| was_open).unwrap_or(now.timestamp());
        if minutes == 0 {
            tx.commit()?;
            return Ok(Some(ts(base)));
        }
        let end = base + minutes * 60;
        // A window that was closed (or never opened) must be applied to NextDNS again.
        tx.execute(
            "INSERT INTO windows(slug, open_until, applied) VALUES (?1, ?2, 0)
             ON CONFLICT(slug) DO UPDATE SET open_until = ?2, applied = CASE WHEN ?3 THEN applied ELSE 0 END",
            params![slug, end, was_open],
        )?;
        tx.commit()?;
        Ok(Some(ts(end)))
    }

    pub fn windows(&self) -> Result<Vec<WindowRow>> {
        let conn = self.conn();
        let mut st = conn.prepare("SELECT slug, open_until, applied FROM windows ORDER BY slug")?;
        let rows = st.query_map([], |r| {
            Ok(WindowRow { slug: r.get(0)?, open_until: r.get::<_, Option<i64>>(1)?.map(ts), applied: r.get::<_, i64>(2)? != 0 })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn set_applied(&self, slug: &str, applied: bool) -> Result<()> {
        self.conn().execute(
            "INSERT INTO windows(slug, open_until, applied) VALUES (?1, NULL, ?2)
             ON CONFLICT(slug) DO UPDATE SET applied = ?2",
            params![slug, applied],
        )?;
        Ok(())
    }

    /// Closes the window only if it has really expired at `now` (a concurrent extension wins).
    pub fn close_if_expired(&self, slug: &str, now: DateTime<Utc>) -> Result<bool> {
        let n = self.conn().execute(
            "UPDATE windows SET open_until = NULL, applied = 0 WHERE slug = ?1 AND open_until IS NOT NULL AND open_until <= ?2",
            params![slug, now.timestamp()],
        )?;
        Ok(n > 0)
    }

    pub fn status(&self, slug: &str, now: DateTime<Utc>) -> Result<Status> {
        let until: Option<i64> = self
            .conn()
            .query_row("SELECT open_until FROM windows WHERE slug = ?1", [slug], |r| r.get(0))
            .optional()?
            .flatten();
        Ok(Status { open: until.is_some_and(|u| u > now.timestamp()), open_until: until.map(ts) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};

    fn t0() -> DateTime<Utc> { Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap() }
    fn inc(txid: &str, conf: u32) -> Incoming { Incoming { txid: txid.into(), sats: 1000, confirmations: conf } }
    fn mem() -> Ledger { Ledger::open(Path::new(":memory:")).unwrap() }

    #[test]
    fn same_txid_credited_once() {
        let l = mem();
        let end = l.record_payment("a", &inc("tx1", 0), 60, t0()).unwrap();
        assert_eq!(end, Some(t0() + Duration::minutes(60)));
        // same tx later seen confirmed: no second credit
        assert_eq!(l.record_payment("a", &inc("tx1", 1), 60, t0()).unwrap(), None);
        assert_eq!(l.status("a", t0()).unwrap().open_until, Some(t0() + Duration::minutes(60)));
    }
    #[test]
    fn same_txid_for_different_clients_is_independent() {
        let l = mem();
        assert!(l.record_payment("a", &inc("tx1", 0), 60, t0()).unwrap().is_some());
        assert!(l.record_payment("b", &inc("tx1", 0), 60, t0()).unwrap().is_some());
    }
    #[test]
    fn payments_stack() {
        let l = mem();
        l.record_payment("a", &inc("tx1", 0), 60, t0()).unwrap();
        let end = l.record_payment("a", &inc("tx2", 0), 60, t0() + Duration::minutes(10)).unwrap();
        assert_eq!(end, Some(t0() + Duration::minutes(120)));
    }
    #[test]
    fn extends_from_now_when_expired() {
        let l = mem();
        l.record_payment("a", &inc("tx1", 0), 60, t0()).unwrap();
        let later = t0() + Duration::minutes(500);
        let end = l.record_payment("a", &inc("tx2", 0), 30, later).unwrap();
        assert_eq!(end, Some(later + Duration::minutes(30)));
    }
    #[test]
    fn close_if_expired_respects_extension() {
        let l = mem();
        l.record_payment("a", &inc("tx1", 0), 60, t0()).unwrap();
        let end = t0() + Duration::minutes(60);
        assert!(!l.close_if_expired("a", end - Duration::seconds(1)).unwrap());
        l.record_payment("a", &inc("tx2", 0), 60, end - Duration::seconds(1)).unwrap();
        assert!(!l.close_if_expired("a", end).unwrap(), "extended window must stay open");
        assert!(l.close_if_expired("a", end + Duration::minutes(60)).unwrap());
        let st = l.status("a", end + Duration::minutes(60)).unwrap();
        assert_eq!((st.open, st.open_until), (false, None));
    }
    #[test]
    fn below_minimum_is_recorded_but_does_not_open() {
        let l = mem();
        assert!(l.record_payment("a", &inc("tx1", 0), 0, t0()).unwrap().is_some());
        assert!(!l.status("a", t0()).unwrap().open);
        assert_eq!(l.record_payment("a", &inc("tx1", 1), 60, t0()).unwrap(), None, "dust tx is not credited later");
    }
    #[test]
    fn new_window_needs_applying_and_applied_flag_is_kept_on_extension() {
        let l = mem();
        l.record_payment("a", &inc("tx1", 0), 60, t0()).unwrap();
        assert_eq!(l.windows().unwrap(), vec![WindowRow { slug: "a".into(), open_until: Some(t0() + Duration::minutes(60)), applied: false }]);
        l.set_applied("a", true).unwrap();
        l.record_payment("a", &inc("tx2", 0), 60, t0() + Duration::minutes(1)).unwrap();
        assert!(l.windows().unwrap()[0].applied, "extending an open, applied window needs no re-apply");
        // after expiry the close must be re-applied, and a payment during that gap re-opens (applied=false)
        let late = t0() + Duration::minutes(300);
        assert!(l.close_if_expired("a", late).unwrap());
        assert!(!l.windows().unwrap()[0].applied);
        l.set_applied("a", true).unwrap();
        l.record_payment("a", &inc("tx3", 0), 60, late).unwrap();
        assert!(!l.windows().unwrap()[0].applied);
    }
    #[test]
    fn state_survives_reopen() {
        let p = std::env::temp_dir().join(format!("paygate-test-{}.db", uuid::Uuid::new_v4()));
        {
            let l = Ledger::open(&p).unwrap();
            l.record_payment("a", &inc("tx1", 0), 60, t0()).unwrap();
        }
        let l = Ledger::open(&p).unwrap();
        assert_eq!(l.status("a", t0()).unwrap().open_until, Some(t0() + Duration::minutes(60)));
        assert_eq!(l.record_payment("a", &inc("tx1", 1), 60, t0()).unwrap(), None);
        std::fs::remove_file(&p).ok();
    }
}
