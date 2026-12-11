//! Reader for `errors.csv` (`name,codes,description`).

use crate::ParseError;

/// One row of `errors.csv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorRow {
    /// Error name as written (`FLOOD_WAIT_X`).
    pub name: String,
    /// Error codes (default 400 when empty).
    pub codes: Vec<i32>,
    /// Description, may contain a `{placeholder}`.
    pub description: String,
}

/// Parses `errors.csv` (RFC 4180 subset: quoted fields with `""` escapes).
///
/// # Errors
/// Returns an error for malformed rows.
pub fn parse_errors_csv(text: &str) -> Result<Vec<ErrorRow>, ParseError> {
    let mut rows = Vec::new();
    for (lineno, line) in text.lines().enumerate().skip(1) {
        if line.trim().is_empty() {
            continue;
        }
        let fields = split_csv_line(line);
        let [name, codes, description] = fields.as_slice() else {
            return Err(ParseError::new(format!(
                "errors.csv:{}: expected 3 fields",
                lineno + 1
            )));
        };
        let mut parsed = Vec::new();
        for code in codes.split_whitespace() {
            parsed.push(code.parse::<i32>().map_err(|_| {
                ParseError::new(format!("errors.csv:{}: bad code `{code}`", lineno + 1))
            })?);
        }
        if parsed.is_empty() {
            parsed.push(400);
        }
        rows.push(ErrorRow {
            name: name.clone(),
            codes: parsed,
            description: description.clone(),
        });
    }
    Ok(rows)
}

fn split_csv_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, in_quotes) {
            ('"', true) if chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            ('"', _) => in_quotes = !in_quotes,
            (',', false) => fields.push(std::mem::take(&mut cur)),
            (c, _) => cur.push(c),
        }
    }
    fields.push(cur);
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_file() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../schema/errors.csv"
        ))
        .unwrap();
        let rows = parse_errors_csv(&text).unwrap();
        assert_eq!(rows.len(), 533);
        let api = rows
            .iter()
            .find(|r| r.name == "API_ID_PUBLISHED_FLOOD")
            .unwrap();
        assert_eq!(
            api.description,
            "This API id was published somewhere, you can't use it now"
        );
    }
}
