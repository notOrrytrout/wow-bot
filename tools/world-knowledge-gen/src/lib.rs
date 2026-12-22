use anyhow::{Result, bail};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};
mod catalog_tools;
mod dbc;
mod dbc_tools;
pub mod runtime_assets;
mod sql_dump;

pub const COMMANDS: &[(&str, &str)] = &[
    ("assets", "[--config PATH] [--content-identity] [OUTPUT]"),
    ("spell-catalog", "--dbc-dir DBC [--output FILE]"),
    ("spell-ranges", "--dbc-dir DBC [--output FILE]"),
    (
        "combat-priorities",
        "--dbc-dir DBC [--spell-catalog FILE] [--seed FILE] [--output FILE]",
    ),
    ("faction-templates", "DBC OUTPUT"),
    ("talent-tree-metadata", "DBC [--output FILE]"),
    ("craft-recipes", "DBC WORLD_SQL OUTPUT"),
    ("skinning-catalog", "CREATURE_TEMPLATE_SQL OUTPUT"),
    ("profession-processing", "WORLD_SQL OUTPUT"),
    (
        "transport-catalog",
        "[--transports-sql FILE] [--gameobject-template-sql FILE] [--taxipathnode-sql FILE | --taxipathnode-dbc FILE] [--output FILE]",
    ),
    (
        "quest-spell-hints",
        "AZEROTHCORE --dbc-dir DBC [--quest-hints FILE] [--output FILE] [--verbose-unresolved]",
    ),
    ("world-services", "AZEROTHCORE OUTPUT [--dbc-dir DBC]"),
    (
        "world-knowledge",
        "AZEROTHCORE --dbc-dir DBC [--quest-catalog FILE] [--output FILE]",
    ),
];

fn find_checkout(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|root| {
            root.join("tools/world-knowledge-gen/Cargo.toml").is_file()
                && root.join("crates/wow-infra/Cargo.toml").is_file()
        })
        .map(Path::to_path_buf)
}

pub(crate) fn checkout_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    find_checkout(&cwd)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().and_then(find_checkout))
        })
        .unwrap_or(cwd)
}

pub fn print_help(program: &str) {
    println!("Usage: {program} <command> [options]\n\nOffline data generators:\n");
    for (name, usage) in COMMANDS {
        println!("  {name:<23} {usage}");
    }
    println!(
        "\nRun from a checkout for repository-relative defaults, or pass explicit input and output paths."
    );
}

pub fn run_cli(program: &str, args: &[OsString]) -> Result<()> {
    let Some(first) = args.first() else {
        print_help(program);
        return Ok(());
    };
    if first == "--help" || first == "-h" {
        print_help(program);
        return Ok(());
    }
    let Some((name, usage)) = COMMANDS.iter().find(|(name, _)| first == *name) else {
        bail!("unknown generator; use {program} --help");
    };
    if args[1..].iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("Usage: {program} {name} {usage}");
        return Ok(());
    }
    let args = &args[1..];
    match *name {
        "assets" => runtime_assets::run(args.iter().cloned()),
        "spell-catalog"
        | "spell-ranges"
        | "combat-priorities"
        | "faction-templates"
        | "talent-tree-metadata"
        | "craft-recipes" => dbc_tools::run(name, args),
        "skinning-catalog" => catalog_tools::run("generate-skinning-catalog", args),
        "profession-processing" => catalog_tools::run("generate-profession-processing", args),
        "transport-catalog" => catalog_tools::run("generate-transport-catalog", args),
        "quest-spell-hints" => catalog_tools::run("generate-quest-spell-hints", args),
        "world-services" => catalog_tools::run("build-world-knowledge", args),
        "world-knowledge" => catalog_tools::run("generate-world-knowledge", args),
        _ => unreachable!("every advertised generator has a handler"),
    }
}
