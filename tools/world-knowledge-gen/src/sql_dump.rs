//! Stream literal MySQL dump rows without running any SQL.
use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
    sync::LazyLock,
};

static INSERT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*INSERT\s+INTO\s+(?:`([^`]+)`|(\w+))\s*(?:\(([^)]*)\)\s*)?VALUES\b")
        .expect("valid INSERT pattern")
});

pub fn for_each_row(
    path: &Path,
    table: Option<&str>,
    columns: Option<&[Option<&str>]>,
    mut on_row: impl FnMut(Vec<Option<String>>) -> Result<()>,
) -> Result<()> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut bytes = Vec::new();
    let mut active = false;
    let mut needs_row = false;
    let mut quoted = false;
    let mut escaped = false;
    let mut was_quoted = false;
    let mut order = None;
    let mut width = 0;
    let mut row = None::<Vec<_>>;
    let mut value = String::new();
    let mut line_number = 0;
    while reader.read_until(b'\n', &mut bytes)? != 0 {
        line_number += 1;
        let result = (|| {
            // The legacy text reader normalizes Windows CRLF even inside quoted values.
            let normalized = if let Some(line) = bytes.strip_suffix(b"\r\n") {
                std::borrow::Cow::Owned([line, b"\n"].concat())
            } else {
                std::borrow::Cow::Borrowed(bytes.as_slice())
            };
            let decoded = String::from_utf8_lossy(&normalized);
            let line = if !active {
                let Some(insert) = INSERT.captures(&decoded) else {
                    return Ok(());
                };
                let name = &insert.get(1).or_else(|| insert.get(2)).unwrap().as_str();
                if table.is_some_and(|table| !table.eq_ignore_ascii_case(name)) {
                    return Ok(());
                }
                order = None;
                if let (Some(header), Some(columns)) = (insert.get(3), columns) {
                    let mut indexed = BTreeMap::new();
                    for (i, name) in header.as_str().split(',').enumerate() {
                        let name = name.trim().trim_matches('`').to_ascii_lowercase();
                        ensure!(
                            indexed.insert(name, i).is_none(),
                            "duplicate INSERT columns"
                        );
                    }
                    width = indexed.len();
                    order = Some(
                        columns
                            .iter()
                            .map(|name| {
                                name.map(|n| {
                                    indexed
                                        .get(&n.to_ascii_lowercase())
                                        .copied()
                                        .context("required INSERT columns are missing")
                                })
                                .transpose()
                            })
                            .collect::<Result<Vec<_>>>()?,
                    );
                }
                active = true;
                needs_row = true;
                &decoded[insert.get(0).unwrap().end()..]
            } else {
                &decoded
            };
            let mut chars = line.chars().peekable();
            while let Some(ch) = chars.next() {
                if quoted {
                    if escaped {
                        value.push(match ch {
                            '0' => '\0',
                            'b' => '\u{8}',
                            'n' => '\n',
                            'r' => '\r',
                            't' => '\t',
                            'Z' => '\u{1a}',
                            _ => ch,
                        });
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == '\'' {
                        if chars.next_if_eq(&'\'').is_some() {
                            value.push(ch);
                        } else {
                            quoted = false;
                        }
                    } else {
                        value.push(ch);
                    }
                } else if let Some(values) = &mut row {
                    if ch == '\'' && value.is_empty() && !was_quoted {
                        quoted = true;
                        was_quoted = true;
                    } else if ch == ',' || ch == ')' {
                        let raw = if was_quoted {
                            value.as_str()
                        } else {
                            value.trim()
                        };
                        ensure!(was_quoted || !raw.is_empty(), "empty SQL value");
                        values.push(if !was_quoted && raw.eq_ignore_ascii_case("NULL") {
                            None
                        } else {
                            Some(raw.to_owned())
                        });
                        value.clear();
                        was_quoted = false;
                        if ch == ')' {
                            let values = row.take().unwrap();
                            if let Some(order) = &order {
                                ensure!(
                                    values.len() == width,
                                    "INSERT row width differs from its header"
                                );
                                on_row(
                                    order
                                        .iter()
                                        .map(|i| i.and_then(|i| values[i].clone()))
                                        .collect(),
                                )?;
                            } else {
                                on_row(values)?;
                            }
                            needs_row = false;
                        }
                    } else if !was_quoted
                        && (!value.is_empty() || !ch.is_whitespace())
                        && !matches!(ch, '(' | '\'')
                    {
                        value.push(ch);
                    } else if !ch.is_whitespace() {
                        bail!("expected a value delimiter");
                    }
                } else if !ch.is_whitespace() {
                    match (ch, needs_row) {
                        ('(', true) => row = Some(Vec::new()),
                        (',', false) => needs_row = true,
                        (';', false) => {
                            active = false;
                            break;
                        }
                        _ => bail!("expected a row or statement delimiter"),
                    }
                }
            }
            Ok(())
        })();
        result.with_context(|| format!("{}:{line_number}", path.display()))?;
        bytes.clear();
    }
    ensure!(!active, "{}: truncated INSERT statement", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn parse(body: &[u8], columns: Option<&[Option<&str>]>) -> Result<Vec<Vec<Option<String>>>> {
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "wow-sql-test-{}-{}.sql",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        File::options()
            .write(true)
            .create_new(true)
            .open(&path)?
            .write_all(body)?;
        let mut rows = Vec::new();
        let result = for_each_row(&path, Some("x"), columns, |row| {
            rows.push(row);
            Ok(())
        });
        std::fs::remove_file(path)?;
        result.map(|()| rows)
    }

    #[test]
    fn named_columns_and_multirow_escaped_literals() -> Result<()> {
        let rows = parse(
            b"INSERT INTO other VALUES (9);\nINSERT INTO `X` (`B`, `A`) VALUES\n('comma,\\nquote''', 2), (NULL, 3), ('NULL', 4);\n",
            Some(&[Some("a"), None, Some("b")]),
        )?;
        assert_eq!(
            rows,
            [
                vec![Some("2".into()), None, Some("comma,\nquote'".into())],
                vec![Some("3".into()), None, None],
                vec![Some("4".into()), None, Some("NULL".into())],
            ]
        );
        Ok(())
    }

    #[test]
    fn multiline_literals_normalize_crlf_and_keep_quoted_whitespace() -> Result<()> {
        let rows = parse(
            b"INSERT INTO x VALUES (1,' a,;()  ','one\r\ntwo');\r\n",
            None,
        )?;
        assert_eq!(
            rows,
            [vec![
                Some("1".into()),
                Some(" a,;()  ".into()),
                Some("one\ntwo".into())
            ]]
        );
        Ok(())
    }

    #[test]
    fn rejects_missing_columns_bad_width_and_truncated_rows() {
        for sql in [
            "INSERT INTO x (b) VALUES (1);",
            "INSERT INTO x (a,b) VALUES (1);",
            "INSERT INTO x VALUES ('unterminated",
            "INSERT INTO x (a,A) VALUES (1,2);",
        ] {
            assert!(parse(sql.as_bytes(), Some(&[Some("a")])).is_err(), "{sql}");
        }
    }
}
