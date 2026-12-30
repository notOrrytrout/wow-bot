//! Synthetic, offline benchmark. Child capture uses an isolated data root.
use anyhow::{Context, Result, bail, ensure};
use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    process::{Child, Command as ProcessCommand, ExitStatus, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const PROFILES: [(&str, usize, u64); 6] = [
    ("idle", 3, 30),
    ("light", 25, 30),
    ("test4", 83, 30),
    ("busy", 250, 30),
    ("stress", 1000, 30),
    ("sustained", 100, 300),
];
const STREAMS: [&str; 4] = [
    "navigation",
    "movement-heartbeats",
    "transitions",
    "network",
];

pub fn command() -> Command {
    Command::new("capture")
        .about("Compare wowctl builds on synthetic offline capture streams")
        .arg(
            Arg::new("baseline")
                .long("baseline")
                .required(true)
                .value_parser(value_parser!(PathBuf)),
        )
        .arg(
            Arg::new("runs")
                .long("runs")
                .default_value("3")
                .value_parser(value_parser!(u16).range(1..=20)),
        )
        .arg(
            Arg::new("seconds")
                .long("seconds")
                .value_parser(value_parser!(u64).range(1..=300)),
        )
        .arg(
            Arg::new("portable")
                .long("portable")
                .action(ArgAction::SetTrue)
                .help("Measure elapsed time without operating-system CPU/RSS counters"),
        )
}

pub fn run(args: &ArgMatches) -> Result<u8> {
    // Existing wowctl global --profile and --candidate flags work here too.
    let profile = args
        .get_one::<String>("profile")
        .map(String::as_str)
        .unwrap_or("test4");
    let &(_, rate, default_duration) = PROFILES
        .iter()
        .find(|(name, _, _)| *name == profile)
        .context("unknown benchmark profile")?;
    let duration = args
        .get_one::<u64>("seconds")
        .copied()
        .unwrap_or(default_duration);
    let runs = *args.get_one::<u16>("runs").expect("default repetitions");
    let baseline = fs::canonicalize(
        args.get_one::<PathBuf>("baseline")
            .expect("required baseline"),
    )
    .context("baseline executable not found")?;
    let candidate = args
        .get_one::<String>("candidate")
        .map(fs::canonicalize)
        .transpose()
        .context("candidate executable not found")?;
    let portable = args.get_flag("portable");
    let mut all_trials = Vec::new();
    let mut report = json!({"profile":profile, "rate":rate, "seconds":duration});
    for (label, executable) in [
        ("baseline", Some(&baseline)),
        ("candidate", candidate.as_ref()),
    ] {
        let Some(executable) = executable else {
            continue;
        };
        ensure!(executable.is_file(), "{label} is not an executable file");
        let trials: Vec<_> = (0..runs)
            .map(|_| trial(executable, rate, duration, portable))
            .collect::<Result<_>>()?;
        let medians = [
            "user_s",
            "system_s",
            "rss_bytes",
            "elapsed_ms",
            "completion_delay_ms",
        ]
        .map(|key| {
            let mut values: Vec<_> = trials
                .iter()
                .filter_map(|trial| trial["usage"][key].as_f64())
                .collect();
            let value = if values.len() != trials.len() {
                None
            } else {
                values.sort_unstable_by(f64::total_cmp);
                let n = values.len();
                Some((values[(n - 1) / 2] + values[n / 2]) / 2.0)
            };
            (key.to_owned(), json!(value))
        })
        .into_iter()
        .collect::<serde_json::Map<_, _>>();
        all_trials.extend(
            trials
                .iter()
                .map(|result| (result["digest"].clone(), result["quality"].clone())),
        );
        report[label] = json!({"median":medians, "trials":trials});
    }
    let equivalent = all_trials.windows(2).all(|pair| pair[0] == pair[1]);
    report["output_equivalent"] = json!(equivalent);
    let mut output = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut output, &report)?;
    writeln!(output)?;
    Ok(if equivalent { 0 } else { 1 })
}

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Result<Self> {
        static NONCE: AtomicU64 = AtomicU64::new(0);
        let epoch = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let temporary_root = fs::canonicalize(std::env::temp_dir())
            .context("resolving benchmark temporary directory")?;
        for _ in 0..32 {
            let root = temporary_root.join(format!(
                "wowctl-capture-bench-{}-{epoch}-{}",
                std::process::id(),
                NONCE.fetch_add(1, Ordering::Relaxed)
            ));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            #[cfg(not(unix))]
            let _ = &mut builder;
            match builder.create(&root) {
                Ok(()) => return Ok(Self(root)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error).context("creating isolated benchmark directory"),
            }
        }
        bail!("could not allocate an isolated benchmark directory");
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard {
    child: Child,
    #[cfg(unix)]
    timed: bool,
    finished: bool,
}
impl ChildGuard {
    fn poll(&mut self) -> Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        self.finished = status.is_some();
        Ok(status)
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        #[cfg(unix)]
        if self.timed {
            // The measurement wrapper and only its own child share a new group.
            // Kill the group on early failure, never a process by name.
            let _ = ProcessCommand::new("/bin/kill")
                .args(["-KILL", "--", &format!("-{}", self.child.id())])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_record(files: &mut [BufWriter<File>], index: usize) -> Result<()> {
    let stream = index % files.len();
    let row = json!({"format_version":1,"run_id":"synthetic","lane":7,
        "unix_ms":10000+index,"sequence":index/files.len()+1,
        "record_type":"movement_step_selected","movement_id":1+index/80,
        "from":{"x":1,"y":2,"z":3},"to":{"x":2,"y":2,"z":3}});
    serde_json::to_writer(&mut files[stream], &row)?;
    writeln!(files[stream])?;
    Ok(())
}

fn trial(binary: &Path, rate: usize, duration: u64, portable: bool) -> Result<Value> {
    let scratch = Scratch::new()?;
    let root = &scratch.0;
    let output = root.join("bundle");
    let mut files = STREAMS
        .iter()
        .map(|stream| -> Result<_> {
            let directory = root.join("logs").join(stream);
            fs::create_dir_all(&directory)?;
            Ok(BufWriter::new(File::create(directory.join("7.jsonl"))?))
        })
        .collect::<Result<Vec<_>>>()?;
    for index in 0..files.len() {
        write_record(&mut files, index)?;
    }
    for file in &mut files {
        file.flush()?;
    }
    let timed = !portable
        && cfg!(any(target_os = "macos", target_os = "linux"))
        && Path::new("/usr/bin/time").is_file();
    let mut command = if timed {
        let mut command = ProcessCommand::new("/usr/bin/time");
        #[cfg(target_os = "macos")]
        command.args(["-p", "-l"]);
        #[cfg(target_os = "linux")]
        command.args(["-f", "WOWBENCH %U %S %M", "--"]);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        command.arg(binary);
        command
    } else {
        ProcessCommand::new(binary)
    };
    let help = ProcessCommand::new(binary).arg("--help").output()?;
    let duration_flag = if String::from_utf8_lossy(&help.stdout).contains("--duration") {
        "--duration"
    } else {
        "--timeout" // legacy baseline binary called this measurement duration a timeout
    };
    command
        .arg("--home")
        .arg(root)
        .args([
            "debug",
            "capture",
            "--offline",
            "--lane",
            "7",
            "--run",
            "synthetic",
            "--limit",
            "10000",
            duration_flag,
        ])
        .arg(duration.to_string())
        .arg("--output")
        .arg(&output)
        .arg("--json")
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(File::create(root.join("stdout"))?)
        .stderr(File::create(root.join("stderr"))?);
    let start = Instant::now();
    let mut process = ChildGuard {
        child: command
            .spawn()
            .context("starting the selected offline wowctl executable")?,
        #[cfg(unix)]
        timed,
        finished: false,
    };
    let channels = files.len();
    let mut index = channels;
    for tick in 1..duration * 20 - 9 {
        let until = start + Duration::from_millis(tick * 50);
        thread::sleep(until.saturating_duration_since(Instant::now()));
        let goal = channels + rate * tick as usize / 20;
        while index < goal {
            write_record(&mut files, index)?;
            index += 1;
        }
        for file in &mut files {
            file.flush()?;
        }
    }
    // The finite capture has its own requested measurement duration.
    // A child exit is the test result; silence is not a failure classification.
    let status = loop {
        if let Some(status) = process.poll()? {
            break status;
        }
        thread::sleep(Duration::from_millis(10));
    };
    ensure!(
        status.success(),
        "offline capture failed (use --portable if OS resource counters are unavailable)"
    );
    let elapsed = start.elapsed().as_secs_f64();
    let stderr = fs::read_to_string(root.join("stderr"))?;
    let (user, system, rss) = if timed {
        parse_usage(&stderr)
    } else {
        (None, None, None)
    };
    let usage = json!({"user_s":user,"system_s":system,"rss_bytes":rss,"elapsed_ms":elapsed*1000.0,
        "completion_delay_ms":((elapsed-duration as f64)*1000.0).max(0.0)});
    let report: Value = serde_json::from_reader(File::open(root.join("stdout"))?)?;
    let quality: Value = serde_json::from_reader(File::open(output.join("quality.json"))?)?;
    let (digest, raw_digest) = digests(&output.join("events.jsonl"))?;
    Ok(
        json!({"usage":usage,"sent":index,"retained":report["records"],"counters":report["capture_performance"],
        "quality":quality,"digest":digest,"raw_digest":raw_digest}),
    )
}

fn parse_usage(stderr: &str) -> (Option<f64>, Option<f64>, Option<u64>) {
    if let Some(row) = stderr
        .lines()
        .find_map(|line| line.strip_prefix("WOWBENCH "))
    {
        let mut values = row.split_whitespace();
        return (
            values.next().and_then(|v| v.parse().ok()),
            values.next().and_then(|v| v.parse().ok()),
            values
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .and_then(|kb| kb.checked_mul(1024)),
        );
    }
    let (mut user, mut system, mut rss) = (None, None, None);
    for line in stderr.lines() {
        let words: Vec<_> = line.split_whitespace().collect();
        match words.as_slice() {
            ["user", number] => user = number.parse().ok(),
            ["sys", number] => system = number.parse().ok(),
            [number, "maximum", "resident", "set", "size", ..] => rss = number.parse().ok(),
            _ => {}
        }
    }
    (user, system, rss)
}

fn digests(path: &Path) -> Result<(String, String)> {
    let (mut raw, mut canonical) = (Sha256::new(), Sha256::new());
    let mut source = BufReader::new(File::open(path)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        if source.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        raw.update(&line);
        let mut value: Value = serde_json::from_slice(&line)?;
        value.sort_all_objects();
        canonical.update(serde_json::to_vec(&value)?);
        canonical.update(b"\n");
    }
    Ok((
        format!("{:x}", canonical.finalize()),
        format!("{:x}", raw.finalize()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn usage_formats_are_normalized_without_fake_windows_numbers() {
        assert_eq!(
            parse_usage("WOWBENCH 0.02 0.03 12\n"),
            (Some(0.02), Some(0.03), Some(12 * 1024))
        );
        assert_eq!(
            parse_usage("user 0.02\nsys 0.03\n     12288 maximum resident set size"),
            (Some(0.02), Some(0.03), Some(12288))
        );
        assert_eq!(parse_usage(""), (None, None, None));
    }
}
