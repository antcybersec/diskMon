//! Linux pressure stall information (PSI) from `/proc/pressure/memory`.

/// The `some avg10` value: the share of the last 10 seconds in which at least one task
/// was stalled waiting for memory, as a percentage.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn some_avg10(text: &str) -> Option<f32> {
    let line = text.lines().find(|l| l.starts_with("some "))?;
    line.split_whitespace().find_map(|field| field.strip_prefix("avg10="))?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_some_avg10() {
        let text = "some avg10=12.34 avg60=5.00 avg300=1.00 total=123456\nfull avg10=3.00 avg60=1.00 avg300=0.10 total=999\n";
        assert_eq!(some_avg10(text), Some(12.34));
        assert_eq!(some_avg10("full avg10=3.00\n"), None);
        assert_eq!(some_avg10(""), None);
    }
}
