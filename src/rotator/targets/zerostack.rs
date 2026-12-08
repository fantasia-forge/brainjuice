use crate::util::{atomic_write, home_dir};
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

pub fn zerostack_config_path() -> Result<PathBuf> {
    let home = home_dir()?;
    let p1 = home.join(".config/zerostack/config.toml");
    if p1.exists() {
        return Ok(p1);
    }
    let p2 = home.join(".local/share/zerostack/config.toml");
    if p2.exists() {
        return Ok(p2);
    }
    Ok(p1)
}

pub fn patch(provider: &str, new_key: &str) -> Result<bool> {
    let path = zerostack_config_path()?;
    patch_file(&path, provider, new_key)
}

pub fn patch_file(path: &Path, provider: &str, new_key: &str) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }

    let content = fs::read_to_string(path)
        .with_context(|| format!("failed to read zerostack config at {}", path.display()))?;

    let mut value: toml::Table = match content.parse::<toml::Table>() {
        Ok(v) => v,
        Err(_) => return Ok(false),
    };

    let api_keys = value
        .entry("api_keys")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut();

    let Some(api_keys_table) = api_keys else {
        return Ok(false);
    };

    let prov_lower = provider.to_lowercase();
    api_keys_table.insert(prov_lower.clone(), toml::Value::String(new_key.to_string()));

    if prov_lower == "google" && api_keys_table.contains_key("gemini-proxy") {
        api_keys_table.insert(
            "gemini-proxy".to_string(),
            toml::Value::String(new_key.to_string()),
        );
    }

    let serialized =
        toml::to_string_pretty(&value).context("failed to serialize zerostack config")?;

    atomic_write(path, &(serialized + "\n"))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_dir(name: &str) -> PathBuf {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("brainjuice_test_zerostack_{name}_{timestamp}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_patch_zerostack_groq() {
        let dir = test_dir("groq");
        let path = dir.join("config.toml");

        let initial = r#"model = "llama3"

[api_keys]
groq = "old_groq"
"#;
        fs::write(&path, initial).unwrap();

        assert!(patch_file(&path, "groq", "new_groq").unwrap());

        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains(r#"groq = "new_groq""#));

        let _ = fs::remove_dir_all(&dir);
    }
}
