//! `recap config`: print the path and effective configuration TOML.

use crate::config::Config;
use anyhow::Result;
use std::path::Path;

pub fn run(cfg: &Config, cfg_path: &Path) -> Result<()> {
    println!("# {}", cfg_path.display());
    let text = toml::to_string_pretty(cfg)?;
    print!("{text}");
    if !text.ends_with('\n') {
        println!();
    }
    Ok(())
}
