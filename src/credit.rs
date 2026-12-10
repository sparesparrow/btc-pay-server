#![allow(dead_code)] // consumed by the watcher (plan task 5)

/// Minutes bought by `sats` (integer, rounded down); 0 below `min_sats` or when the price is 0.
pub fn minutes_for(sats: u64, price_sats_per_hour: u64, min_sats: u64) -> i64 {
    if sats < min_sats || price_sats_per_hour == 0 {
        return 0;
    }
    let m = sats as u128 * 60 / price_sats_per_hour as u128;
    i64::try_from(m).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_hour_at_price() { assert_eq!(minutes_for(1000, 1000, 500), 60); }
    #[test]
    fn below_minimum_is_zero() { assert_eq!(minutes_for(499, 1000, 500), 0); }
    #[test]
    fn rounds_down_to_whole_minutes() {
        assert_eq!(minutes_for(1500, 1000, 500), 90);
        assert_eq!(minutes_for(501, 1000, 500), 30); // 501*60/1000 = 30.06
    }
    #[test]
    fn zero_price_buys_nothing_and_huge_amounts_do_not_overflow() {
        assert_eq!(minutes_for(1000, 0, 0), 0);
        assert!(minutes_for(u64::MAX, 1, 0) > 0);
    }
}
