// Capture the checkout's base revision at build time, never at worker startup.
use std::{path::PathBuf, process::Command};

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim().to_owned())
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let branch = git(&["symbolic-ref", "-q", "HEAD"]);
    // Resolve these paths through Git; .git may point at a linked worktree.
    for name in ["HEAD", "packed-refs"].into_iter().chain(branch.as_deref()) {
        if let Some(path) = git(&["rev-parse", "--git-path", name]).map(PathBuf::from) {
            // Follow an absent loose branch ref only when needed: a new commit
            // on a packed branch creates it without changing HEAD or packed-refs.
            if path.exists() || branch.as_deref() == Some(name) {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
    if let Some(rev) = git(&["rev-parse", "--verify", "HEAD^{commit}"])
        .filter(|rev| matches!(rev.len(), 40 | 64) && rev.bytes().all(|ch| ch.is_ascii_hexdigit()))
    {
        println!("cargo:rustc-env=WOW_WORKER_GIT_REVISION={rev}");
    }
}
