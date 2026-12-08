use crate::util::home_dir;
use anyhow::{Context, Result};
use std::fs;
use std::path::PathBuf;

pub fn config_dir() -> Result<PathBuf> {
    Ok(home_dir()?.join(".config/brainjuice"))
}

pub fn data_dir() -> Result<PathBuf> {
    Ok(home_dir()?.join(".local/share/brainjuice"))
}

pub fn keyring_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("keyring.toml"))
}

pub fn db_path() -> Result<PathBuf> {
    let dir = data_dir()?;
    fs::create_dir_all(&dir).with_context(|| format!("failed to create dir {}", dir.display()))?;
    Ok(dir.join("metrics.db"))
}

pub fn pidfile_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("proxy.pid"))
}

pub fn logfile_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("proxy.log"))
}
