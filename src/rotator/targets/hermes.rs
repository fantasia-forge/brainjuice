use crate::util::{atomic_write, home_dir};
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

pub fn hermes_env_path() -> Result<PathBuf> {
    Ok(home_dir()?.join(".hermes/.env"))
}

pub fn env_var_name(provider: &str) -> String {
    match provider.to_lowercase().as_str() {
        "google" => "GEMINI_API_KEY".to_string(),
        other => format!("{}_API_KEY", other.to_uppercase()),
    }
}

pub fn patch(provider: &str, new_key: &str) -> Result<()> {
    let path = hermes_env_path()?;
    patch_file(&path, provider, new_key)
}

pub fn patch_file(path: &Path, provider: &str, new_key: &str) -> Result<()> {
    let content = if path.exists() {
        fs::read_to_string(path)
            .with_context(|| format!("failed to read hermes env file at {}", path.display()))?
    } else {
        String::new()
    };

    let var_name = env_var_name(provider);
    let target_prefix = format!("{var_name}=");
    let replacement = format!("{target_prefix}{new_key}");

    let mut lines: Vec<String> = content.lines().map(|s| s.to_string()).collect();
    let mut found = false;

    for line in lines.iter_mut() {
        if line.starts_with(&target_prefix) {
            *line = replacement.clone();
            found = true;
            break;
        }
    }

    if !found {
        lines.push(replacement);
    }

    let mut new_content = lines.join("\n");
    new_content.push('\n');

    atomic_write(path, &new_content)?;
    Ok(())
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
        let dir = std::env::temp_dir().join(format!("brainjuice_test_hermes_{name}_{timestamp}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_patch_hermes_google() {
        let dir = test_dir("google");
        let env_file = dir.join(".env");

        patch_file(&env_file, "google", "key_123").unwrap();

        let content = fs::read_to_string(&env_file).unwrap();
        assert_eq!(content, "GEMINI_API_KEY=key_123\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_patch_hermes_groq() {
        let dir = test_dir("groq");
        let env_file = dir.join(".env");

        patch_file(&env_file, "groq", "gsk_123").unwrap();

        let content = fs::read_to_string(&env_file).unwrap();
        assert_eq!(content, "GROQ_API_KEY=gsk_123\n");

        let _ = fs::remove_dir_all(&dir);
    }
}
