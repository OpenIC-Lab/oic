use serde::Serialize;

use crate::cli::OutputFormat;
use crate::models::{OicError, Violation};

pub fn print_json<T: Serialize>(val: &T) -> Result<(), OicError> {
    let raw = serde_json::to_string_pretty(val)
        .map_err(|e| OicError::General(format!("serialize JSON: {e}")))?;
    println!("{raw}");
    Ok(())
}

/// Prints a clean Unix/Docker-style borderless aligned table to stdout.
pub fn print_table(headers: &[&str], rows: &[Vec<String>]) {
    let cols = headers.len();
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate().take(cols) {
            let w = cell.chars().count();
            if w > widths[i] {
                widths[i] = w;
            }
        }
    }

    let format_row = |cells: &[String]| -> String {
        let mut out = String::new();
        for (i, cell) in cells.iter().enumerate() {
            if i + 1 == cols {
                out.push_str(cell);
            } else {
                let pad = widths[i].saturating_sub(cell.chars().count()) + 3;
                out.push_str(cell);
                for _ in 0..pad {
                    out.push(' ');
                }
            }
        }
        out
    };

    let header_cells: Vec<String> = headers.iter().map(|s| (*s).to_string()).collect();
    println!("{}", format_row(&header_cells));
    for row in rows {
        println!("{}", format_row(row));
    }
}

pub fn emit_violations_stderr(violations: &[Violation], format: OutputFormat) {
    if format == OutputFormat::Json {
        if let Ok(raw) = serde_json::to_string_pretty(&serde_json::json!({
            "passed": false,
            "violations": violations,
        })) {
            println!("{raw}");
        }
    }
    eprintln!(
        "oic: desensitization guard blocked {} sensitive item(s):",
        violations.len()
    );
    for v in violations {
        match v.line {
            Some(line) => eprintln!("  - [{}] line {}: {} ({})", v.rule, line, v.message, v.snippet),
            None => eprintln!("  - [{}] {} ({})", v.rule, v.message, v.snippet),
        }
    }
}
