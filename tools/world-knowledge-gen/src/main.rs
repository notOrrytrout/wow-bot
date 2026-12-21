use anyhow::Result;
use std::ffi::OsString;

fn main() -> Result<()> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|first| {
        first == "--help"
            || first == "-h"
            || world_knowledge_gen::COMMANDS
                .iter()
                .any(|(name, _)| first == *name)
    }) {
        world_knowledge_gen::run_cli("world-knowledge-gen", &args)
    } else {
        // Keep the existing runtime-asset manifest command line compatible.
        world_knowledge_gen::runtime_assets::run(args)
    }
}
