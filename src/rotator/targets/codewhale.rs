use crate::util::{atomic_write, home_dir};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

pub fn codewhale_secrets_path() -> Result<PathBuf> {
    Ok(home_dir()?.join(".codewhale/secrets/secrets.json"))
}

pub fn patch(provider: &str, new_key: &str) -> Result<()> {
    let path = codewhale_secrets_path()?;
    patch_file(&path, provider, new_key)
}

pub fn patch_file(path: &Path, provider: &str, new_key: &str) -> Result<()> {
    if !path.exists() {
        bail!("codewhale secrets not found — is codewhale installed?");
    }

    let content = fs::read_to_string(path)
        .with_context(|| format!("failed to read codewhale secrets at {}", path.display()))?;

    let mut value: serde_json::Value =
        serde_json::from_str(&content).context("failed to parse codewhale secrets.json")?;

    let entries = value
        .get_mut("entries")
        .and_then(|e| e.as_object_mut())
        .context("unexpected secrets.json format")?;

    let key_name = provider.to_lowercase();
    entries.insert(key_name, serde_json::Value::String(new_key.to_string()));

    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"  ");
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
    value
        .serialize(&mut ser)
        .context("failed to serialize codewhale secrets")?;

    let mut serialized =
        String::from_utf8(buf).context("failed to encode secrets.json as UTF-8")?;
    serialized.push('\n');

    atomic_write(path, &serialized)?;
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
        let dir =
            std::env::temp_dir().join(format!("brainjuice_test_codewhale_{name}_{timestamp}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_patch_codewhale_provider() {
        let dir = test_dir("provider");
        let path = dir.join("secrets.json");

        let initial = r#"{
  "entries": {
    "google": "old_google",
    "groq": "old_groq"
  }
}
"#;
        fs::write(&path, initial).unwrap();

        patch_file(&path, "groq", "new_groq_key").unwrap();

        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains("\"groq\": \"new_groq_key\""));
        assert!(updated.contains("\"google\": \"old_google\""));

        let _ = fs::remove_dir_all(&dir);
    }
}
