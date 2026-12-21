//! A checked, little-endian WotLK WDBC reader with borrowed record slices.
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};

#[derive(Clone, Copy, Default)]
pub enum StringBlockPolicy {
    #[default]
    Exact,
    Within,
    Ignore,
}

pub struct ReadOptions {
    pub minimum_fields: usize,
    pub minimum_record_bytes: Option<usize>,
    pub require_exact_record_size: bool,
    pub validate_field_extent: bool,
    pub string_block_policy: StringBlockPolicy,
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            minimum_fields: 0,
            minimum_record_bytes: None,
            require_exact_record_size: false,
            validate_field_extent: true,
            string_block_policy: StringBlockPolicy::Exact,
        }
    }
}

pub struct WdbcFile {
    pub field_count: usize,
    pub record_size: usize,
    pub record_count: usize,
    records_end: usize,
    strings_end: usize,
    source: Vec<u8>,
}

impl WdbcFile {
    pub fn strings(&self) -> &[u8] {
        &self.source[self.records_end..self.strings_end]
    }

    pub fn source(&self) -> &[u8] {
        &self.source
    }

    pub fn records(&self) -> impl Iterator<Item = &[u8]> {
        self.source[20..self.records_end].chunks_exact(self.record_size.max(1))
    }

    pub fn integer_rows(
        &self,
        field_count: Option<usize>,
    ) -> Result<impl Iterator<Item = Vec<u32>>> {
        let fields = field_count.unwrap_or(self.field_count);
        ensure!(
            fields <= self.field_count && fields <= self.record_size / 4,
            "requested WDBC fields exceed the record layout"
        );
        Ok(self
            .records()
            .map(move |row| (0..fields).map(|i| u32_at(row, i)).collect()))
    }
}

/// Read a field from a record whose layout was previously checked.
pub fn u32_at(record: &[u8], field_index: usize) -> u32 {
    let offset = field_index * 4;
    u32::from_le_bytes(
        record[offset..offset + 4]
            .try_into()
            .expect("field layout checked"),
    )
}

pub fn f32_at(record: &[u8], field_index: usize) -> f32 {
    f32::from_bits(u32_at(record, field_index))
}

pub fn read_wdbc(path: &Path, options: ReadOptions) -> Result<WdbcFile> {
    let source = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    parse(source, path, options)
}

fn parse(source: Vec<u8>, path: &Path, options: ReadOptions) -> Result<WdbcFile> {
    ensure!(
        source.len() >= 20 && &source[..4] == b"WDBC",
        "{} has an invalid WDBC header",
        path.display()
    );
    let record_count = u32_at(&source, 1) as usize;
    let field_count = u32_at(&source, 2) as usize;
    let record_size = u32_at(&source, 3) as usize;
    let string_size = u32_at(&source, 4) as usize;
    let field_bytes = field_count
        .checked_mul(4)
        .with_context(|| format!("{} has an unsupported record layout", path.display()))?;
    let valid_extent = !options.validate_field_extent
        || if options.require_exact_record_size {
            record_size == field_bytes
        } else {
            record_size >= field_bytes
        };
    ensure!(
        (record_count == 0 || record_size != 0)
            && field_count >= options.minimum_fields
            && valid_extent
            && record_size >= options.minimum_record_bytes.unwrap_or(field_bytes),
        "{} has an unsupported record layout",
        path.display()
    );
    let records_end = record_count
        .checked_mul(record_size)
        .and_then(|bytes| bytes.checked_add(20))
        .filter(|&end| end <= source.len())
        .with_context(|| format!("{} has truncated records", path.display()))?;
    let string_end = records_end.checked_add(string_size);
    let strings_end = match options.string_block_policy {
        StringBlockPolicy::Exact => {
            ensure!(
                string_end == Some(source.len()),
                "{} is truncated or has trailing data",
                path.display()
            );
            source.len()
        }
        StringBlockPolicy::Within => string_end
            .filter(|&end| end <= source.len())
            .with_context(|| format!("{} is truncated", path.display()))?,
        StringBlockPolicy::Ignore => source.len(),
    };
    Ok(WdbcFile {
        field_count,
        record_size,
        record_count,
        records_end,
        strings_end,
        source,
    })
}

#[cfg(test)]
pub(crate) mod fixtures {
    pub fn bytes(fields: u32, rows: &[Vec<u32>], strings: &[u8]) -> Vec<u8> {
        let mut data = b"WDBC".to_vec();
        for value in [rows.len() as u32, fields, fields * 4, strings.len() as u32] {
            data.extend(value.to_le_bytes());
        }
        for row in rows {
            assert_eq!(row.len() as u32, fields);
            for value in row {
                data.extend(value.to_le_bytes());
            }
        }
        data.extend(strings);
        data
    }

    #[test]
    fn parses_borrowed_rows_and_validates_all_string_policies() {
        use super::*;
        let file = Path::new("synthetic.dbc");
        let mut synthetic = bytes(2, &[vec![1, 9]], b"\0");
        let dbc = parse(synthetic.clone(), file, ReadOptions::default()).unwrap();
        assert_eq!(dbc.record_count, 1);
        assert_eq!(
            dbc.integer_rows(Some(1)).unwrap().collect::<Vec<_>>(),
            [vec![1]]
        );
        assert!(dbc.integer_rows(Some(3)).is_err());
        synthetic.push(9);
        assert!(parse(synthetic.clone(), file, ReadOptions::default()).is_err());
        for (policy, expected) in [
            (StringBlockPolicy::Within, &b"\0"[..]),
            (StringBlockPolicy::Ignore, &b"\0\t"[..]),
        ] {
            let dbc = parse(
                synthetic.clone(),
                file,
                ReadOptions {
                    string_block_policy: policy,
                    ..ReadOptions::default()
                },
            )
            .unwrap();
            assert_eq!(dbc.strings(), expected);
        }
        synthetic.truncate(24);
        assert!(parse(synthetic, file, ReadOptions::default()).is_err());
    }
}
