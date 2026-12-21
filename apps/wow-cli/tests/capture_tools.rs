use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "wowctl-capture-tools-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wowctl"));
        cmd.current_dir(&self.0).env_remove("WOW_BOT_HOME");
        cmd
    }
    fn rows(&self, name: &str, rows: &[Value]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(
            &path,
            rows.iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>(),
        )
        .unwrap();
        path
    }
    fn report(&self, action: &Path, diagnostic: Option<&Path>, timeline: &str) -> Output {
        let mut command = self.command();
        command
            .args(["debug", "report", "--action"])
            .arg(action)
            .args(["--timeline", timeline]);
        if let Some(path) = diagnostic {
            command.arg("--diagnostic").arg(path);
        }
        command.output().unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn report_preserves_timeline_and_gaps_without_exporting_capture_data() {
    let f = Fixture::new();
    let packet = |time, opcode| {
        json!({"event":"packet","unix_ms":time,"opcode":opcode,"stream":"PRIVATE_STREAM",
        "direction":"C2S","body_len":7,"body_hex":"SECRET_PAYLOAD","fingerprint":"SECRET_HASH","body_truncated":true})
    };
    let action = f.rows(
        "PRIVATE_ACTION",
        &[
            json!({"event":"start","account":"PRIVATE_ACCOUNT"}),
            packet(105, 1),
            packet(100, 2),
            packet(90, 3),
            packet(90, 4),
            json!({"event":"mark","label":"PRIVATE_MARK"}),
            json!({"event":"position","x":112.0}),
            json!({"event":"stop"}),
        ],
    );
    let diag=f.rows("PRIVATE_DIAG",&[
        json!({"format_version":1,"unix_ms":90,"sequence":1,"run_id":"PRIVATE_A","record_type":"run_started"}),
        json!({"format_version":1,"unix_ms":91,"sequence":3,"run_id":"PRIVATE_B"}),
        json!({"format_version":1,"unix_ms":100,"sequence":4,"run_id":"PRIVATE_A","data":"SECRET"}),
        json!({"format_version":1,"unix_ms":102,"sequence":2,"run_id":"PRIVATE_A"}),
        json!({"format_version":1,"unix_ms":112,"sequence":5,"run_id":"PRIVATE_A"}),
    ]);
    let output = f.report(&action, Some(&diag), "3");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("PRIVATE") && !stdout.contains("SECRET"));
    let data: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(data["format_version"], 1);
    let action = &data["action"];
    assert_eq!(action["positions"], 1);
    assert_eq!(action["truncated"], 4);
    assert_eq!(action["timeline_omitted"], 1);
    assert_eq!(action["packet_window_ms"], 15);
    assert_eq!(action["top_packets"][0]["stream"], "other");
    assert_eq!(action["timeline"][0]["opcode"], 3);
    assert_eq!(action["timeline"][1]["opcode"], 4);
    assert_eq!(action["timeline"][2]["offset_ms"], 10);
    let diag = &data["diagnostics"][0];
    assert_eq!(diag["sequence_gaps"], 2);
    assert_eq!(diag["sequence_restarts"], 1);
    assert_eq!(diag["run_starts"], 1);
    assert_eq!(diag["within_packet_window"], 4);
}

#[test]
fn report_distinguishes_partial_input_and_read_failure() {
    let f = Fixture::new();
    let path = f.0.join("PRIVATE_BAD_PATH");
    fs::write(&path, b"{\"event\":\"start\"}\r\n{\"event\":").unwrap();
    let out = f.report(&path, None, "0");
    assert_eq!(out.status.code(), Some(2));
    let data: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(data["action"]["malformed"], 1);
    assert_eq!(data["action"]["status"], "incomplete");
    fs::write(&path, vec![b'x'; 64 * 1024 + 1]).unwrap();
    let invalid = f.report(&path, None, "0");
    assert_eq!(invalid.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("64 KiB"));
    fs::remove_file(&path).unwrap();
    let missing = f.report(&path, None, "0");
    assert_eq!(missing.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&missing.stderr).contains("PRIVATE_BAD_PATH"));
}

#[test]
fn native_benchmark_uses_only_the_synthetic_capture_root() {
    let f = Fixture::new();
    let bin = env!("CARGO_BIN_EXE_wowctl");
    let output = f
        .command()
        .args([
            "benchmark",
            "capture",
            "--baseline",
            bin,
            "--candidate",
            bin,
            "--profile",
            "idle",
            "--runs",
            "1",
            "--seconds",
            "1",
            "--portable",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(data["profile"], "idle");
    assert_eq!(data["output_equivalent"], true);
    let trial = &data["baseline"]["trials"][0];
    assert_eq!(trial["digest"].as_str().unwrap().len(), 64);
    assert!(trial["usage"]["user_s"].is_null());
    assert!(trial["usage"]["elapsed_ms"].as_f64().unwrap() > 0.);
}

#[test]
fn native_generator_writes_from_a_packaged_cli_outside_a_checkout() {
    let f = Fixture::new();
    let sql = f.0.join("source.sql");
    fs::write(
        &sql,
        concat!(
            "CREATE TABLE `creature_template` (\n",
            "  `entry` int,\n  `skinloot` int,\n  `type_flags` int\n",
            ") ENGINE=InnoDB;\n",
            "INSERT INTO `creature_template` VALUES (123,5,0),(124,0,0);\n",
        ),
    )
    .unwrap();
    let target = f.0.join("generated.rs");
    let help = f.command().args(["generate", "--help"]).output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("world-knowledge"));
    let output = f
        .command()
        .args(["generate", "skinning-catalog"])
        .arg(&sql)
        .arg(&target)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let native = fs::read_to_string(target).unwrap();
    assert!(native.contains("123"));
    assert!(!native.contains("124"));
}
