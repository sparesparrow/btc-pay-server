/// Minutes of access bought by `sats`; 0 when below `min_sats`.
pub fn minutes_for(sats: u64, price_sats_per_hour: u64, min_sats: u64) -> i64 {
    if price_sats_per_hour == 0 || sats < min_sats {
        return 0;
    }
    let minutes = (sats as u128 * 60) / price_sats_per_hour as u128;
    i64::try_from(minutes).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minutes_for_examples() {
        assert_eq!(minutes_for(1000, 1000, 500), 60);
        assert_eq!(minutes_for(499, 1000, 500), 0);
        assert_eq!(minutes_for(1500, 1000, 500), 90);
    }
}
