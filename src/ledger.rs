//! SQLite book of credited payments and open time windows.

use crate::onchain::Incoming;
use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Times are stored as Unix seconds.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS payments (
    slug TEXT NOT NULL,
    txid TEXT NOT NULL,
    sats INTEGER NOT NULL,
    minutes INTEGER NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (slug, txid)
);
CREATE TABLE IF NOT EXISTS spent (
    slug TEXT NOT NULL,
    outpoint TEXT NOT NULL,
    PRIMARY KEY (slug, outpoint)
);
CREATE TABLE IF NOT EXISTS windows (
    slug TEXT PRIMARY KEY,
    open_until INTEGER,
    applied INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS rewrites (
    slug TEXT NOT NULL,
    domain TEXT NOT NULL,
    id TEXT NOT NULL,
    content TEXT NOT NULL,
    PRIMARY KEY (slug, domain, id)
);
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowRow {
    pub slug: String,
    pub open_until: Option<DateTime<Utc>>,
    /// NextDNS is known to match the open window.
    pub applied: bool,
}

/// A NextDNS rewrite this daemon created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewriteRow {
    pub slug: String,
    pub domain: String,
    pub id: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// `None` whenever closed.
    pub open_until: Option<DateTime<Utc>>,
    /// NextDNS has been changed to match the open window; always `false` when closed.
    pub applied: bool,
}

pub struct Ledger {
    conn: Mutex<Connection>,
}

impl Ledger {
    pub fn open(path: &Path) -> Result<Ledger> {
        let conn = Connection::open(path)
            .with_context(|| format!("cannot open database {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)
            .with_context(|| format!("cannot prepare database {}", path.display()))?;
        Ok(Ledger {
            conn: Mutex::new(conn),
        })
    }

    /// Every change is a transaction, so a panic elsewhere leaves no half state.
    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Books a payment once and extends the window from `max(now, open_until)`.
    /// Returns the new end, or `None` when nothing was added: a known txid,
    /// zero minutes, or a replacement of an already booked transaction.
    pub fn record_payment(
        &self,
        slug: &str,
        inc: &Incoming,
        minutes: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        let mut conn = self.conn();
        let db = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let known: bool = db.query_row(
            "SELECT EXISTS (SELECT 1 FROM payments WHERE slug = ?1 AND txid = ?2)",
            params![slug, inc.txid],
            |row| row.get(0),
        )?;
        if known {
            return Ok(None);
        }
        // An outpoint seen before means this replaces a booked transaction (RBF).
        let mut replacement = false;
        for outpoint in &inc.spends {
            let added = db.execute(
                "INSERT OR IGNORE INTO spent (slug, outpoint) VALUES (?1, ?2)",
                params![slug, outpoint],
            )?;
            replacement |= added == 0;
        }
        let minutes = if replacement { 0 } else { minutes.max(0) };
        db.execute(
            "INSERT INTO payments (slug, txid, sats, minutes, at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                slug,
                inc.txid,
                i64::try_from(inc.sats).context("amount out of range")?,
                minutes,
                now.timestamp()
            ],
        )?;

        let mut end = None;
        if minutes > 0 {
            let current: Option<i64> = db
                .query_row(
                    "SELECT open_until FROM windows WHERE slug = ?1",
                    [slug],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            let from = current.map_or(now.timestamp(), |until| until.max(now.timestamp()));
            let until = TimeDelta::try_minutes(minutes)
                .and_then(|add| time(from).ok()?.checked_add_signed(add))
                .context("window end out of range")?;
            db.execute(
                "INSERT INTO windows (slug, open_until) VALUES (?1, ?2)
                 ON CONFLICT (slug) DO UPDATE SET open_until = excluded.open_until",
                params![slug, until.timestamp()],
            )?;
            end = Some(until);
        }
        db.commit()?;
        Ok(end)
    }

    /// True once the client has a window row (after `baseline` or a credited payment).
    pub fn is_known(&self, slug: &str) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS (SELECT 1 FROM windows WHERE slug = ?1)",
            [slug],
            |row| row.get(0),
        )?)
    }

    /// First sight of a client: books every visible transaction with 0 minutes, so that
    /// history (a reused address, a lost database) is never credited. Keeps an existing window.
    pub fn baseline(&self, slug: &str, incoming: &[Incoming], now: DateTime<Utc>) -> Result<()> {
        let mut conn = self.conn();
        let db = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        db.execute("INSERT OR IGNORE INTO windows (slug, open_until) VALUES (?1, NULL)", [slug])?;
        for inc in incoming {
            db.execute(
                "INSERT OR IGNORE INTO payments (slug, txid, sats, minutes, at) VALUES (?1, ?2, ?3, 0, ?4)",
                params![
                    slug,
                    inc.txid,
                    i64::try_from(inc.sats).context("amount out of range")?,
                    now.timestamp()
                ],
            )?;
            for outpoint in &inc.spends {
                db.execute(
                    "INSERT OR IGNORE INTO spent (slug, outpoint) VALUES (?1, ?2)",
                    params![slug, outpoint],
                )?;
            }
        }
        db.commit()?;
        Ok(())
    }

    pub fn windows(&self) -> Result<Vec<WindowRow>> {
        let conn = self.conn();
        let mut query =
            conn.prepare("SELECT slug, open_until, applied FROM windows ORDER BY slug")?;
        let rows = query.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, bool>(2)?,
            ))
        })?;
        rows.map(|row| {
            let (slug, until, applied) = row?;
            Ok(WindowRow {
                slug,
                open_until: until.map(time).transpose()?,
                applied,
            })
        })
        .collect()
    }

    pub fn set_applied(&self, slug: &str, applied: bool) -> Result<()> {
        self.conn().execute(
            "UPDATE windows SET applied = ?2 WHERE slug = ?1",
            params![slug, applied],
        )?;
        Ok(())
    }

    /// Remembers a rewrite this daemon created (or adopted).
    pub fn record_rewrite(&self, slug: &str, domain: &str, id: &str, content: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO rewrites (slug, domain, id, content) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (slug, domain, id) DO UPDATE SET content = excluded.content",
            params![slug, domain, id, content],
        )?;
        Ok(())
    }

    pub fn rewrites(&self) -> Result<Vec<RewriteRow>> {
        let conn = self.conn();
        let mut query = conn
            .prepare("SELECT slug, domain, id, content FROM rewrites ORDER BY slug, domain, id")?;
        let rows = query.query_map([], |row| {
            Ok(RewriteRow {
                slug: row.get(0)?,
                domain: row.get(1)?,
                id: row.get(2)?,
                content: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn forget_rewrite(&self, id: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM rewrites WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Forgets what is known about NextDNS: every window is applied again.
    pub fn reset_applied(&self) -> Result<()> {
        self.conn().execute("UPDATE windows SET applied = 0", [])?;
        Ok(())
    }

    /// Forgets a window that has ended; `false` if there is none or it still runs.
    pub fn close_if_expired(&self, slug: &str, now: DateTime<Utc>) -> Result<bool> {
        // A NULL `open_until` never compares as expired.
        let closed = self.conn().execute(
            "UPDATE windows SET open_until = NULL, applied = 0
             WHERE slug = ?1 AND open_until <= ?2",
            params![slug, now.timestamp()],
        )?;
        Ok(closed > 0)
    }

    pub fn status(&self, slug: &str, now: DateTime<Utc>) -> Result<Status> {
        let row: Option<(Option<i64>, bool)> = self
            .conn()
            .query_row(
                "SELECT open_until, applied FROM windows WHERE slug = ?1",
                [slug],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (until, applied) = row.unwrap_or((None, false));
        let open_until = until.map(time).transpose()?.filter(|until| *until > now);
        Ok(Status {
            open_until,
            applied: open_until.is_some() && applied,
        })
    }
}

fn time(seconds: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp(seconds, 0).context("stored time out of range")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const SLUG: &str = "slug-aaaaaaaa";

    fn ledger() -> (TempDir, Ledger) {
        let dir = TempDir::new().unwrap();
        let ledger = Ledger::open(&dir.path().join("paygate.db")).unwrap();
        (dir, ledger)
    }

    fn at(minutes: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + minutes * 60, 0).unwrap()
    }

    fn tx(txid: &str, spends: &[&str]) -> Incoming {
        Incoming {
            txid: txid.into(),
            sats: 1000,
            confirmations: 0,
            spends: spends.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn open_until(ledger: &Ledger, slug: &str) -> Option<DateTime<Utc>> {
        let windows = ledger.windows().unwrap();
        windows.into_iter().find(|w| w.slug == slug).and_then(|w| w.open_until)
    }

    #[test]
    fn rewrites_are_recorded_and_forgotten() {
        let (_dir, ledger) = ledger();
        ledger.record_rewrite(SLUG, "a.example", "r1", "10.0.0.1").unwrap();
        ledger.record_rewrite(SLUG, "a.example", "r1", "10.0.0.2").unwrap();
        ledger.record_rewrite(SLUG, "b.example", "r2", "10.0.0.2").unwrap();
        let rows = ledger.rewrites().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].content, "10.0.0.2");
        ledger.forget_rewrite("r1").unwrap();
        assert_eq!(ledger.rewrites().unwrap().len(), 1);
    }

    #[test]
    fn same_txid_credited_once() {
        let (_dir, ledger) = ledger();
        let mut inc = tx("t1", &["prev:0"]);
        let first = ledger.record_payment(SLUG, &inc, 60, at(0)).unwrap();
        assert_eq!(first, Some(at(60)));
        inc.confirmations = 1;
        assert_eq!(ledger.record_payment(SLUG, &inc, 60, at(5)).unwrap(), None);
        assert_eq!(open_until(&ledger, SLUG), Some(at(60)));
        // The same transaction may pay another client too.
        let other = ledger.record_payment("slug-bbbbbbbb", &inc, 60, at(5)).unwrap();
        assert_eq!(other, Some(at(65)));
    }

    #[test]
    fn payments_stack() {
        let (_dir, ledger) = ledger();
        ledger.record_payment(SLUG, &tx("t1", &["a:0"]), 60, at(0)).unwrap();
        let end = ledger.record_payment(SLUG, &tx("t2", &["b:0"]), 60, at(10)).unwrap();
        assert_eq!(end, Some(at(120)));
        assert_eq!(open_until(&ledger, SLUG), Some(at(120)));
    }

    #[test]
    fn extends_from_now_when_expired() {
        let (_dir, ledger) = ledger();
        ledger.record_payment(SLUG, &tx("t1", &[]), 60, at(0)).unwrap();
        let end = ledger.record_payment(SLUG, &tx("t2", &[]), 30, at(500)).unwrap();
        assert_eq!(end, Some(at(530)));
    }

    #[test]
    fn close_if_expired_respects_extension() {
        let (_dir, ledger) = ledger();
        assert!(!ledger.close_if_expired(SLUG, at(0)).unwrap());
        ledger.record_payment(SLUG, &tx("t1", &[]), 60, at(0)).unwrap();
        ledger.set_applied(SLUG, true).unwrap();
        ledger.record_payment(SLUG, &tx("t2", &[]), 60, at(59)).unwrap();
        // An extension keeps the applied flag.
        assert!(ledger.windows().unwrap()[0].applied);
        assert!(!ledger.close_if_expired(SLUG, at(60)).unwrap());
        assert_eq!(open_until(&ledger, SLUG), Some(at(120)));
        assert!(ledger.close_if_expired(SLUG, at(120)).unwrap());
        assert_eq!(
            ledger.windows().unwrap(),
            [WindowRow { slug: SLUG.into(), open_until: None, applied: false }]
        );
        assert!(!ledger.close_if_expired(SLUG, at(121)).unwrap());
    }

    #[test]
    fn rbf_replacement_not_credited_twice() {
        let (_dir, ledger) = ledger();
        ledger.record_payment(SLUG, &tx("t1", &["a:0", "b:1"]), 60, at(0)).unwrap();
        let replaced = tx("t2", &["b:1", "c:0"]);
        assert_eq!(ledger.record_payment(SLUG, &replaced, 60, at(1)).unwrap(), None);
        // A further replacement that dropped the first inputs is caught as well.
        let again = tx("t3", &["c:0"]);
        assert_eq!(ledger.record_payment(SLUG, &again, 60, at(2)).unwrap(), None);
        assert_eq!(open_until(&ledger, SLUG), Some(at(60)));
        // Outpoints are remembered per client.
        let other = ledger.record_payment("slug-bbbbbbbb", &replaced, 60, at(1)).unwrap();
        assert_eq!(other, Some(at(61)));
    }

    #[test]
    fn zero_minutes_is_booked_without_window() {
        let (_dir, ledger) = ledger();
        let inc = tx("t1", &["a:0"]);
        assert_eq!(ledger.record_payment(SLUG, &inc, 0, at(0)).unwrap(), None);
        assert!(ledger.windows().unwrap().is_empty());
        // Booked: the same txid cannot be credited later.
        assert_eq!(ledger.record_payment(SLUG, &inc, 60, at(1)).unwrap(), None);
        assert!(ledger.windows().unwrap().is_empty());
    }

    #[test]
    fn baseline_marks_known_and_never_credits_history() {
        let (_dir, ledger) = ledger();
        assert!(!ledger.is_known(SLUG).unwrap());
        ledger.baseline(SLUG, &[tx("old", &["o:0"])], at(0)).unwrap();
        assert!(ledger.is_known(SLUG).unwrap());
        assert_eq!(ledger.status(SLUG, at(1)).unwrap().open_until, None);
        assert_eq!(ledger.record_payment(SLUG, &tx("old", &[]), 60, at(1)).unwrap(), None);
        // A replacement of the old transaction is not credited either.
        assert_eq!(ledger.record_payment(SLUG, &tx("rbf", &["o:0"]), 60, at(1)).unwrap(), None);
        // A baseline again keeps a running window.
        ledger.record_payment(SLUG, &tx("new", &[]), 60, at(2)).unwrap();
        ledger.baseline(SLUG, &[], at(3)).unwrap();
        assert_eq!(ledger.status(SLUG, at(3)).unwrap().open_until, Some(at(62)));
    }

    #[test]
    fn status_follows_the_window() {
        let (_dir, ledger) = ledger();
        let closed = Status { open_until: None, applied: false };
        assert_eq!(ledger.status(SLUG, at(0)).unwrap(), closed);
        ledger.record_payment(SLUG, &tx("t1", &[]), 60, at(0)).unwrap();
        let open = Status { open_until: Some(at(60)), applied: false };
        assert_eq!(ledger.status(SLUG, at(59)).unwrap(), open);
        assert_eq!(ledger.status(SLUG, at(60)).unwrap(), closed);
    }

    #[test]
    fn status_reports_whether_nextdns_matches() {
        let (_dir, ledger) = ledger();
        ledger.record_payment(SLUG, &tx("t1", &[]), 60, at(0)).unwrap();
        assert!(!ledger.status(SLUG, at(1)).unwrap().applied);
        ledger.set_applied(SLUG, true).unwrap();
        let status = ledger.status(SLUG, at(1)).unwrap();
        assert!(status.open_until.is_some() && status.applied);
        // Closed is never "applied", whatever the flag says.
        assert!(!ledger.status(SLUG, at(61)).unwrap().applied);
    }

    #[test]
    fn survives_reopen() {
        let (dir, ledger) = ledger();
        ledger.record_payment(SLUG, &tx("t1", &["a:0"]), 60, at(0)).unwrap();
        ledger.set_applied(SLUG, true).unwrap();
        drop(ledger);
        let ledger = Ledger::open(&dir.path().join("paygate.db")).unwrap();
        assert_eq!(
            ledger.windows().unwrap(),
            [WindowRow { slug: SLUG.into(), open_until: Some(at(60)), applied: true }]
        );
        assert_eq!(ledger.record_payment(SLUG, &tx("t1", &[]), 60, at(1)).unwrap(), None);
        assert_eq!(ledger.record_payment(SLUG, &tx("t2", &["a:0"]), 60, at(1)).unwrap(), None);
    }

    #[test]
    fn huge_minutes_do_not_panic() {
        let (_dir, ledger) = ledger();
        assert!(ledger.record_payment(SLUG, &tx("t1", &[]), i64::MAX, at(0)).is_err());
        // Nothing half-written.
        let end = ledger.record_payment(SLUG, &tx("t1", &[]), 60, at(0)).unwrap();
        assert_eq!(end, Some(at(60)));
    }

    #[test]
    fn reset_applied_clears_all_flags() {
        let (_dir, ledger) = ledger();
        ledger.record_payment(SLUG, &tx("t1", &[]), 60, at(0)).unwrap();
        ledger.set_applied(SLUG, true).unwrap();
        ledger.reset_applied().unwrap();
        assert!(!ledger.windows().unwrap()[0].applied);
        assert_eq!(open_until(&ledger, SLUG), Some(at(60)));
    }
}
