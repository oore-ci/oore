//! Wording that operations share when they answer a person.

/// "5m ago" for a Unix time in seconds.
pub fn ago(epoch: i64) -> String {
    let now = chrono::Utc::now().timestamp();
    let seconds = (now - epoch).max(0);
    match seconds {
        0..60 => format!("{seconds}s ago"),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86_400 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

pub fn short_sha(sha: Option<&str>) -> String {
    sha.unwrap_or_default().chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_read_in_the_largest_unit() {
        let now = chrono::Utc::now().timestamp();
        assert_eq!(ago(now - 5), "5s ago");
        assert_eq!(ago(now - 125), "2m ago");
        assert_eq!(ago(now - 7300), "2h ago");
        assert_eq!(ago(now - 3 * 86_400), "3d ago");
    }
}
