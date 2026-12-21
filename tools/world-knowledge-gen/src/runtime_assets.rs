use anyhow::{Context, Result, bail};
use std::{ffi::OsString, path::PathBuf};
use wow_infra::{
    config::{
        app::AppConfig,
        data_dir::{AppPaths, adjacent_toml_config},
        source::load_runtime_data_toml,
    },
    world_knowledge::generate::generate_runtime_asset_manifest,
};

fn options(args: impl IntoIterator<Item = OsString>) -> Result<(Option<PathBuf>, Option<PathBuf>)> {
    let (mut config, mut output) = (None, None);
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--config" {
            if config.is_some() {
                bail!("--config may only be specified once");
            }
            config = Some(args.next().context("--config requires a path")?.into());
        } else if arg.to_string_lossy().starts_with('-') || output.is_some() {
            bail!("usage: world-knowledge-gen [--config PATH] [OUTPUT]");
        } else {
            output = Some(arg.into());
        }
    }
    Ok((config, output))
}

pub fn run(args: impl IntoIterator<Item = OsString>) -> Result<()> {
    let (config_override, output) = options(args)?;
    let paths = AppPaths::discover().map_err(anyhow::Error::msg)?;
    if output.is_none() {
        paths.ensure().map_err(anyhow::Error::msg)?;
    }
    let config = config_override
        .or_else(|| adjacent_toml_config().filter(|path| path.is_file()))
        .unwrap_or(paths.config);
    let runtime_data = if config
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    {
        load_runtime_data_toml(&config)
    } else {
        AppConfig::load(&config)
            .map(|config| config.runtime.runtime_data)
            .map_err(anyhow::Error::msg)
    }
    .with_context(|| format!("load {} before generating world data", config.display()))?;
    let out = output.unwrap_or_else(|| paths.generated.join("runtime-assets.json"));
    let manifest = generate_runtime_asset_manifest(&runtime_data.resolved(), &out)
        .with_context(|| format!("generate runtime asset manifest at {}", out.display()))?;
    println!(
        "wrote {} (dbc={}, maps={}, vmaps={}, mmaps={}, map_ids={})",
        out.display(),
        manifest.sources.dbc.files,
        manifest.sources.maps.files,
        manifest.sources.vmaps.files,
        manifest.sources.mmaps.files,
        manifest.map_ids.len(),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_config_keeps_positional_output() {
        let args = ["out.json", "--config", "game.toml"].map(OsString::from);
        assert_eq!(
            options(args).unwrap(),
            (Some("game.toml".into()), Some("out.json".into()))
        );
        assert!(options(["--config"].map(OsString::from)).is_err());
        assert!(options(["extra", "arguments"].map(OsString::from)).is_err());
    }
}
