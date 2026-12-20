use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
const OWNER_MARKER: &str = ".wow-bot-owned";
pub fn adopt_managed_dir(path: &Path) -> io::Result<PathBuf> {
    if path.exists() {
        let mut entries = fs::read_dir(path)?;
        let nonempty = entries.next().transpose()?.is_some();
        if nonempty && !path.join(OWNER_MARKER).exists() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "non-empty log directory lacks ownership marker",
            ));
        }
    }
    fs::create_dir_all(path)?;
    if !path.join(OWNER_MARKER).exists() {
        fs::write(path.join(OWNER_MARKER), b"wow-bot managed logs\n")?;
    }
    Ok(path.to_path_buf())
}
pub(super) fn open_jsonl_append(path: &Path) -> io::Result<File> {
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path)?;
    if file.metadata()?.len() != 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut tail = [0];
        file.read_exact(&mut tail)?;
        if tail[0] != b'\n' {
            // Leave a truncated prior record visible to diagnostics, but do
            // not concatenate it with the first valid record of a new run.
            file.write_all(b"\n")?;
        }
    }
    Ok(file)
}

pub struct JsonlRunLog {
    file: File,
}
impl JsonlRunLog {
    pub fn open(p: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self {
            file: open_jsonl_append(p.as_ref())?,
        })
    }
    pub fn append_json(&mut self, line: &str) -> io::Result<()> {
        self.file.write_all(line.as_bytes())?;
        self.file.write_all(b"\n")?;
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_recovers_the_record_boundary_after_truncated_output() {
        let path = std::env::temp_dir().join(format!("wow-jsonl-test-{}", std::process::id()));
        fs::write(&path, br#"{"unfinished""#).unwrap();
        JsonlRunLog::open(&path)
            .unwrap()
            .append_json(r#"{"next":1}"#)
            .unwrap();
        JsonlRunLog::open(&path)
            .unwrap()
            .append_json(r#"{"next":2}"#)
            .unwrap();
        let body = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(
            body.lines().collect::<Vec<_>>(),
            vec![r#"{"unfinished""#, r#"{"next":1}"#, r#"{"next":2}"#]
        );
    }
}
