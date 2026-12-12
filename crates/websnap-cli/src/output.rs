//! Terminal and JSON output.

use std::borrow::Cow;

use websnap_core::Error;

/// Escapes control characters, so that names and messages from snapshots
/// or peers cannot move the cursor, recolour the terminal or forge lines.
pub fn printable(s: &str) -> Cow<'_, str> {
    if !s.chars().any(char::is_control) {
        return Cow::Borrowed(s);
    }
    Cow::Owned(s.chars().map(|c| if c.is_control() { c.escape_default().to_string() } else { c.to_string() }).collect())
}

pub struct Out {
    pub json: bool,
    pub quiet: bool,
}

impl Out {
    /// Prints a result as JSON, or as aligned `label: value` rows.
    pub fn emit(&self, value: serde_json::Value, rows: impl FnOnce() -> Vec<(&'static str, String)>) {
        if self.json {
            println!("{value}");
        } else if !self.quiet {
            let rows = rows();
            let width = rows.iter().map(|(l, _)| l.len()).max().unwrap_or(0) + 1;
            for (label, value) in rows {
                println!("{:<width$} {}", format!("{label}:"), printable(&value));
            }
        }
    }

    pub fn note(&self, msg: &str) {
        if !self.quiet && !self.json {
            println!("{}", printable(msg));
        }
    }

    pub fn warn(&self, msg: &str) {
        if !self.quiet {
            eprintln!("warning: {}", printable(msg));
        }
    }

    pub fn error(&self, e: &Error) {
        if self.json {
            let v = serde_json::json!({"error": {"kind": e.kind().as_str(), "message": e.to_string(), "transient": e.is_transient()}});
            println!("{v}");
        }
        eprintln!("error: {}", printable(&e.to_string()));
    }
}

pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.2} {}", UNITS[u])
}

#[cfg(test)]
mod tests {
    #[test]
    fn escapes_control_characters() {
        assert_eq!(super::printable("a/b.txt"), "a/b.txt");
        assert_eq!(super::printable("x\u{1b}[31my\nf fake"), "x\\u{1b}[31my\\nf fake");
    }
}
