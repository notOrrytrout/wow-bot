use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, File},
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
};

mod quest;
mod small;
mod world;

pub fn run(command: &str, args: &[OsString]) -> Result<()> {
    match command {
        "generate-skinning-catalog" => {
            let (input, output) = pair(args, "CREATURE_TEMPLATE OUTPUT")?;
            small::skinning(&input, &output)
        }
        "generate-profession-processing" => {
            let (input, output) = pair(args, "WORLD_SQL OUTPUT")?;
            small::professions(&input, &output)
        }
        "generate-transport-catalog" => small::transport(args),
        "generate-quest-spell-hints" => quest::run(args),
        "build-world-knowledge" => world::run(args, false),
        "generate-world-knowledge" => world::run(args, true),
        _ => bail!("unknown catalog command: {command}"),
    }
}

fn pair(args: &[OsString], usage: &str) -> Result<(PathBuf, PathBuf)> {
    let [input, output] = args else {
        bail!("expected {usage}")
    };
    Ok((input.into(), output.into()))
}

fn sha256(path: &Path) -> Result<String> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut digest = Sha256::new();
    let mut block = vec![0; 1024 * 1024];
    loop {
        let n = f.read(&mut block)?;
        if n == 0 {
            break;
        }
        digest.update(&block[..n]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn schema(path: &Path) -> Result<Vec<String>> {
    let mut create = false;
    let mut columns = Vec::new();
    let mut reader =
        BufReader::new(File::open(path).with_context(|| format!("open {}", path.display()))?);
    let mut bytes = Vec::new();
    while reader.read_until(b'\n', &mut bytes)? != 0 {
        let line = String::from_utf8_lossy(&bytes);
        if line.starts_with("CREATE TABLE") {
            create = true;
        } else if create {
            if line.starts_with(") ENGINE=") {
                break;
            }
            if let Some((name, after)) = line
                .trim_start()
                .strip_prefix('`')
                .and_then(|s| s.split_once('`'))
                && after.starts_with(char::is_whitespace)
            {
                columns.push(name.to_owned());
            }
        }
        bytes.clear();
    }
    ensure!(
        !columns.is_empty(),
        "could not discover columns in {}",
        path.display()
    );
    Ok(columns)
}

fn schema_rows<const N: usize>(
    path: &Path,
    names: [&str; N],
    mut on_row: impl FnMut([Option<&str>; N]) -> Result<()>,
) -> Result<()> {
    let columns = schema(path)?;
    let positions = names.map(|name| {
        columns
            .iter()
            .position(|col| col.eq_ignore_ascii_case(name))
            .with_context(|| format!("{} is missing expected column {name}", path.display()))
    });
    let positions = positions.into_iter().collect::<Result<Vec<_>>>()?;
    let cols = columns.iter().map(|s| Some(s.as_str())).collect::<Vec<_>>();
    crate::sql_dump::for_each_row(path, None, Some(&cols), |row| {
        ensure!(
            positions.iter().all(|i| *i < row.len()),
            "INSERT row is missing expected fields"
        );
        on_row(std::array::from_fn(|i| row[positions[i]].as_deref()))
    })
}

fn integer(field: Option<&str>) -> Result<i64> {
    Ok(field
        .filter(|s| !s.is_empty())
        .unwrap_or("0")
        .trim()
        .parse()?)
}

fn required(field: Option<&Option<String>>) -> Result<i64> {
    let field = field
        .and_then(|s| s.as_deref())
        .context("missing required integer")?;
    Ok(field.trim().parse()?)
}

fn default_catalog() -> PathBuf {
    let repo = crate::checkout_root();
    let infra = repo.join("crates/wow-infra/data/world-knowledge/azerothcore-catalog.json");
    if infra.exists() {
        infra
    } else {
        repo.join("crates/wow-policy/data/azerothcore-quest-hints.json")
    }
}

fn atomic_json(output: &Path, document: &serde_json::Value) -> Result<()> {
    use std::{
        io::Write,
        sync::atomic::{AtomicU64, Ordering},
    };
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let output_name = output
        .file_name()
        .context("missing output file name")?
        .to_string_lossy();
    let (mut handle, temporary) = loop {
        let n = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(".{output_name}.{}.{n}.tmp", std::process::id()));
        match File::options()
            .create_new(true)
            .write(true)
            .open(&temporary)
        {
            Ok(handle) => break (handle, temporary),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    };
    let write = serde_json::to_writer(&mut handle, document)
        .map_err(anyhow::Error::from)
        .and_then(|()| handle.flush().map_err(anyhow::Error::from));
    drop(handle);
    let result = write.and_then(|()| fs::rename(&temporary, output).map_err(anyhow::Error::from));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn atomic_catalog_publication_preserves_other_files_and_replaces_existing() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("wow-catalog-publish-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let result = (|| {
            let output = dir.join("nested").join("document.json");
            atomic_json(&output, &json!({"version": 1}))?;
            let unrelated = output.with_extension("json.tmp");
            fs::write(&unrelated, b"unrelated")?;
            atomic_json(&output, &json!({"version": 2}))?;
            assert_eq!(fs::read_to_string(output)?, r#"{"version":2}"#);
            assert_eq!(fs::read(unrelated)?, b"unrelated");
            assert_eq!(fs::read_dir(dir.join("nested"))?.count(), 2);
            Ok(())
        })();
        fs::remove_dir_all(dir)?;
        result
    }
}
