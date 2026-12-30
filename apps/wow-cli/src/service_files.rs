//! Offline file preparation for the macOS service wrapper. No service control.

use anyhow::{Context, Result, bail, ensure};
use clap::{Arg, ArgMatches, Command};
#[cfg(any(unix, test))]
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

#[cfg(any(unix, test))]
const BINARIES: [&str; 2] = ["wow-bot-supervisor", "wow-bot-worker"];
use wow_infra::config::{
    app::AppConfig,
    data_dir::AppPaths,
    source::load_toml_with_notices,
    startup_paths::{default_config_path, select_explicit_config},
    validation::validate_runtime_data,
};

const SERVICE_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

pub fn command() -> Command {
    let required = |name| Arg::new(name).long(name).required(true);
    Command::new("service-files")
        .about("Prepare macOS service files without starting or stopping services")
        .subcommand_required(true)
        .subcommand(
            Command::new("plist")
                .about("Write the supervisor launchd property list")
                .args(
                    [
                        "plist-path",
                        "root",
                        "supervisor",
                        "worker",
                        "data",
                        "console-log",
                        "label",
                    ]
                    .map(required),
                )
                .arg(Arg::new("service-config").long("service-config")),
        )
        .subcommand(
            Command::new("stage")
                .about("Copy a validated Cargo executable pair to a staging directory")
                .args(["artifacts", "staging"].map(required)),
        )
}

pub fn run(args: &ArgMatches) -> Result<()> {
    ensure!(
        cfg!(target_os = "macos"),
        "launchd service file preparation requires macOS"
    );
    match args.subcommand() {
        Some(("plist", args)) => {
            let output = Path::new(required(args, "plist-path")?);
            let root = required(args, "root")?;
            let data = required(args, "data")?;
            let explicit = args.get_one::<String>("service-config").map(Path::new);
            let (config, enabled) =
                check_service_config(Path::new(root), Path::new(data), explicit)?;
            let config_argument = config
                .to_str()
                .context("service config path is not UTF-8")?;
            let xml = write_job_xml(
                root,
                required(args, "supervisor")?,
                required(args, "worker")?,
                data,
                required(args, "console-log")?,
                required(args, "label")?,
                config_argument,
            )?;
            fs::write(output, xml)
                .with_context(|| format!("write supervisor property list {}", output.display()))?;
            println!(
                "Validated background configuration {} ({} enabled bot profiles).",
                config.display(),
                enabled
            );
            Ok(())
        }
        Some(("stage", args)) => {
            let artifacts = Path::new(required(args, "artifacts")?);
            let staging = Path::new(required(args, "staging")?);
            let input = File::open(artifacts)
                .with_context(|| format!("read Cargo artifacts {}", artifacts.display()))?;
            stage(BufReader::new(input), staging)
        }
        _ => bail!("invalid_arguments"),
    }
}

fn required<'a>(args: &'a ArgMatches, name: &str) -> Result<&'a str> {
    args.get_one::<String>(name)
        .map(String::as_str)
        .with_context(|| format!("missing --{name}"))
}

/// Match the supervisor's noninteractive config selection without creating
/// defaults, changing credential permissions, or connecting to any service.
fn check_service_config(
    root: &Path,
    data: &Path,
    explicit: Option<&Path>,
) -> Result<(PathBuf, usize)> {
    ensure!(
        root.is_absolute() && data.is_absolute(),
        "service root and data paths must be absolute"
    );
    let app_paths = AppPaths::from_root(data);
    let selected = match explicit {
        Some(path) => {
            ensure!(!path.as_os_str().is_empty(), "empty service config path");
            root.join(path)
        }
        None => default_config_path(&app_paths, Some(root)),
    };
    let config_path = select_explicit_config(selected, false, |_, _| {
        bail!("background service configuration cannot prompt")
    })?;
    let mut config = if config_path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    {
        // Retain the public diagnostic from the loader but not its parse
        // source snippets, which can contain private credential values.
        load_toml_with_notices(&config_path)
            .map_err(|error| anyhow::anyhow!("invalid service configuration or roster: {error}"))?
            .0
    } else {
        ensure!(
            wow_infra::security::paths::inspect_private_regular_file(&config_path)
                .with_context(|| format!(
                    "inspect service configuration {}",
                    config_path.display()
                ))?
                .is_some(),
            "service configuration disappeared: {}",
            config_path.display()
        );
        AppConfig::load(&config_path).map_err(|_| {
            anyhow::anyhow!(
                "invalid JSON service configuration {}",
                config_path.display()
            )
        })?
    };
    let enabled = config
        .accounts
        .iter()
        .filter(|account| account.enabled)
        .count();
    ensure!(enabled != 0, "no enabled bot account is configured");

    // Relative JSON runtime paths are interpreted by the supervisor from the
    // launch job's WorkingDirectory, not the caller's current directory.
    let assets = &mut config.runtime.runtime_data;
    assets.root = root.join(&assets.root);
    for path in [
        &mut assets.dbc,
        &mut assets.maps,
        &mut assets.vmaps,
        &mut assets.mmaps,
    ]
    .into_iter()
    .flatten()
    {
        *path = root.join(&*path);
    }
    validate_runtime_data(&config.runtime).map_err(anyhow::Error::msg)?;
    Ok((config_path, enabled))
}

fn write_job_xml(
    root: &str,
    supervisor: &str,
    worker: &str,
    data: &str,
    console_log: &str,
    label: &str,
    service_config: &str,
) -> Result<String> {
    let tmp_dir = Path::new(console_log)
        .parent()
        .and_then(Path::parent)
        .and_then(Path::to_str)
        .unwrap_or_default();
    let mut out = String::from(concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" ",
        "\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
        "<plist version=\"1.0\"><dict>\n",
    ));
    out.push_str("<key>EnvironmentVariables</key><dict>\n");
    for (key, value) in [
        ("PATH", SERVICE_PATH),
        ("RUST_LOG", "info"),
        ("TMPDIR", tmp_dir),
        ("WOW_BOT_HOME", data),
    ] {
        string_entry(&mut out, key, value)?;
    }
    out.push_str("</dict>\n<key>KeepAlive</key><true/>\n");
    string_entry(&mut out, "Label", label)?;
    string_entry(&mut out, "ProcessType", "Background")?;
    out.push_str("<key>ProgramArguments</key><array>\n");
    for arg in [
        supervisor,
        "--worker-bin",
        worker,
        "--config",
        service_config,
    ] {
        string_element(&mut out, arg)?;
    }
    out.push_str("</array>\n<key>RunAtLoad</key><true/>\n");
    string_entry(&mut out, "StandardErrorPath", console_log)?;
    string_entry(&mut out, "StandardOutPath", console_log)?;
    out.push_str("<key>ThrottleInterval</key><integer>10</integer>\n");
    string_entry(&mut out, "WorkingDirectory", root)?;
    out.push_str("</dict></plist>\n");
    Ok(out)
}

fn string_entry(out: &mut String, key: &str, value: &str) -> Result<()> {
    // Keys are fixed literals; only property values can come from paths or args.
    out.push_str("<key>");
    out.push_str(key);
    out.push_str("</key>");
    string_element(out, value)
}

fn string_element(out: &mut String, value: &str) -> Result<()> {
    out.push_str("<string>");
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            // Match the old plist writer's normalization of CRLF and CR.
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\t'
            | '\n'
            | ' '..='\u{d7ff}'
            | '\u{e000}'..='\u{fffd}'
            | '\u{10000}'..='\u{10ffff}' => {
                out.push(ch);
            }
            _ => bail!("invalid XML character in service property"),
        }
    }
    out.push_str("</string>\n");
    Ok(())
}

#[cfg(any(unix, test))]
fn reported_executables(input: impl BufRead) -> Result<[PathBuf; 2]> {
    let mut paths: [Option<PathBuf>; 2] = [None, None];
    for line in input.lines() {
        let line = line.context("read Cargo artifact record")?;
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if record["reason"].as_str() != Some("compiler-artifact") {
            continue;
        }
        let target = &record["target"];
        let Some(index) = BINARIES
            .iter()
            .position(|&name| target["name"].as_str() == Some(name))
        else {
            continue;
        };
        if target["kind"]
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|kind| kind.as_str() == Some("bin")))
            && let Some(executable) = record["executable"]
                .as_str()
                .filter(|path| !path.is_empty())
        {
            paths[index] = Some(PathBuf::from(executable));
        }
    }
    let [Some(supervisor), Some(worker)] = paths else {
        bail!("Cargo did not report both wow-bot executables");
    };
    Ok([supervisor, worker])
}

#[cfg(unix)]
fn stage(input: impl BufRead, staging: &Path) -> Result<()> {
    let paths = reported_executables(input)?;
    for path in &paths {
        // This is an access check for the current caller (like os.access),
        // not a check for the mere presence of an executable mode bit.
        let executable = path.is_file()
            && std::process::Command::new("/bin/test")
                .arg("-x")
                .arg(path)
                .status()
                .context("check executable access")?
                .success();
        ensure!(executable, "Cargo did not report both wow-bot executables");
    }
    // Validate both before staging either. Only the service wrapper promotes
    // the pair from its private staging directory into the installed location.
    for (name, source) in BINARIES.into_iter().zip(paths) {
        let destination = staging.join(name);
        fs::copy(&source, &destination).with_context(|| format!("stage {}", source.display()))?;
        // fs::copy preserves Unix permissions. Preserve times like copy2.
        let metadata = fs::metadata(&source)?;
        File::open(&destination)?.set_times(
            fs::FileTimes::new()
                .set_accessed(metadata.accessed()?)
                .set_modified(metadata.modified()?),
        )?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn stage(_input: impl BufRead, _staging: &Path) -> Result<()> {
    bail!("service binary staging requires Unix")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn plist_escapes_values_and_uses_expected_property_types() {
        let xml = write_job_xml(
            "/repo & <path>",
            "/service/supervisor",
            "/service/worker",
            "/repo/wow-bot-data",
            "/repo/tmp/logs/output",
            "com.wowbot.supervisor",
            "/service/config.toml",
        )
        .unwrap();
        assert!(
            xml.contains("<key>WorkingDirectory</key><string>/repo &amp; &lt;path&gt;</string>")
        );
        assert!(xml.contains("<key>TMPDIR</key><string>/repo/tmp</string>"));
        assert!(xml.contains("<key>KeepAlive</key><true/>"));
        assert!(xml.contains("<key>RunAtLoad</key><true/>"));
        assert!(xml.contains("<key>ThrottleInterval</key><integer>10</integer>"));
        let mut out = String::new();
        assert!(string_element(&mut out, "\0").is_err());
    }

    #[test]
    fn cargo_artifact_records_ignore_noise_and_choose_last_matching_bin() {
        let input = r#"
            not JSON
            {"reason":"compiler-artifact","target":{"name":"wow-bot-supervisor","kind":["bin"]},"executable":"/old"}
            {"reason":"compiler-message","target":{"name":"wow-bot-worker","kind":["bin"]},"executable":"/ignored"}
            {"reason":"compiler-artifact","target":{"name":"wow-bot-supervisor","kind":["bin"]},"executable":"/new path"}
            {"reason":"compiler-artifact","target":{"name":"wow-bot-supervisor","kind":["lib"]},"executable":"/ignored"}
            {"reason":"compiler-artifact","target":{"name":"wow-bot-worker","kind":["bin"]},"executable":"/worker"}
        "#;
        let actual = reported_executables(Cursor::new(input)).unwrap();
        assert_eq!(
            actual,
            [PathBuf::from("/new path"), PathBuf::from("/worker")]
        );
        assert!(reported_executables(Cursor::new("")).is_err());
    }
}
