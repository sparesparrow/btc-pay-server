//! How much time a payment buys.

/// Ten years; keeps absurd amounts out of date arithmetic.
pub const MAX_MINUTES: i64 = 10 * 365 * 24 * 60;

/// Whole minutes bought by `sats`, rounded down; 0 below `min_sats`.
pub fn minutes_for(sats: u64, price_sats_per_hour: u64, min_sats: u64) -> i64 {
    if sats < min_sats || price_sats_per_hour == 0 {
        return 0;
    }
    let minutes = u128::from(sats) * 60 / u128::from(price_sats_per_hour);
    minutes.min(MAX_MINUTES as u128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minutes_are_proportional_to_sats() {
        assert_eq!(minutes_for(1000, 1000, 500), 60);
        assert_eq!(minutes_for(1500, 1000, 500), 90);
        assert_eq!(minutes_for(500, 1000, 500), 30);
        // Rounded down.
        assert_eq!(minutes_for(999, 1000, 500), 59);
    }

    #[test]
    fn nothing_below_minimum() {
        assert_eq!(minutes_for(499, 1000, 500), 0);
        assert_eq!(minutes_for(0, 1000, 0), 0);
    }

    #[test]
    fn extreme_values_are_bounded() {
        assert_eq!(minutes_for(u64::MAX, 1, 0), MAX_MINUTES);
        assert_eq!(minutes_for(1000, 0, 0), 0);
    }
}
