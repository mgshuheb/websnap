//! Terminal and JSON output.

use websnap_core::Error;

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
                println!("{:<width$} {value}", format!("{label}:"));
            }
        }
    }

    pub fn note(&self, msg: &str) {
        if !self.quiet && !self.json {
            println!("{msg}");
        }
    }

    pub fn warn(&self, msg: &str) {
        if !self.quiet {
            eprintln!("warning: {msg}");
        }
    }

    pub fn error(&self, e: &Error) {
        if self.json {
            let v = serde_json::json!({"error": {"kind": e.kind().as_str(), "message": e.to_string(), "transient": e.is_transient()}});
            println!("{v}");
        }
        eprintln!("error: {e}");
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
