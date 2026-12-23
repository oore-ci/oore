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

/// A table with the ID in the first column, columns padded to fit.
pub fn render_table(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|cell| cell.chars().count()).collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let mut text = String::new();
        for (index, cell) in cells.iter().enumerate() {
            if index + 1 == cells.len() {
                text.push_str(cell);
            } else {
                let pad = widths[index].saturating_sub(cell.chars().count());
                text.push_str(cell);
                text.push_str(&" ".repeat(pad + 2));
            }
        }
        text.trim_end().to_string() + "\n"
    };
    let mut out = line(header.to_vec());
    for row in rows {
        out.push_str(&line(row.iter().map(String::as_str).collect()));
    }
    out
}

pub fn human_size(bytes: Option<i64>) -> String {
    let Some(bytes) = bytes else {
        return String::new();
    };
    let bytes = bytes.max(0) as f64;
    match bytes {
        b if b >= 1024.0 * 1024.0 * 1024.0 => format!("{:.1} GB", b / 1024.0 / 1024.0 / 1024.0),
        b if b >= 1024.0 * 1024.0 => format!("{:.1} MB", b / 1024.0 / 1024.0),
        b if b >= 1024.0 => format!("{:.0} KB", b / 1024.0),
        b => format!("{b} B"),
    }
}

/// An option's text, or nothing when it is blank.
pub fn filled(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// `2026-11-16 20:44 UTC`.
pub fn time(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0)
        .map(|time| time.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "-".to_string())
}

/// A fraction from 0 to 1 in percent.
pub fn percent(fraction: f64) -> String {
    let value = fraction * 100.0;
    if (value - value.round()).abs() < 0.05 {
        format!("{value:.0}%")
    } else {
        format!("{value:.1}%")
    }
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

    #[test]
    fn tables_pad_every_column_but_the_last() {
        let table = render_table(
            &["ID", "APP", "REPOSITORY"],
            &[
                vec!["p1".into(), "Coin".into(), "zerodha/coin".into()],
                vec!["p22".into(), "Kite".into(), String::new()],
            ],
        );
        assert_eq!(
            table,
            "ID   APP   REPOSITORY\np1   Coin  zerodha/coin\np22  Kite\n"
        );
    }

    #[test]
    fn rollout_percentages_read_cleanly() {
        assert_eq!(percent(0.2), "20%");
        assert_eq!(percent(0.025), "2.5%");
        assert_eq!(percent(1.0), "100%");
    }
}
