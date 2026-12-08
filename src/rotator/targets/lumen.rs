use crate::util::{atomic_write, home_dir};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

pub fn lumen_config_path() -> Result<PathBuf> {
    let home = home_dir()?;
    Ok(home.join(".config/lumen/lumen.config.json"))
}

fn provider_matches(provider: &str, key_name: &str) -> bool {
    let p = provider.to_lowercase();
    let k = key_name.to_lowercase();

    if p == k {
        return true;
    }

    let is_google = matches!(p.as_str(), "google" | "gemini");
    let is_gemini = matches!(k.as_str(), "google" | "gemini");
    if is_google && is_gemini {
        return true;
    }

    let prefix_matches =
        |alias: &str| k.starts_with(alias) && k.as_bytes().get(alias.len()) == Some(&b'-');

    if is_google && (prefix_matches("google") || prefix_matches("gemini")) {
        return true;
    }

    prefix_matches(&p)
}

pub fn patch(provider: &str, new_key: &str) -> Result<bool> {
    let path = lumen_config_path()?;
    patch_file(&path, provider, new_key)
}

pub fn patch_file(path: &Path, provider: &str, new_key: &str) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }

    let content = fs::read_to_string(path)
        .with_context(|| format!("failed to read lumen config at {}", path.display()))?;

    let mut value: Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => return Ok(false),
    };

    let Some(obj) = value.as_object_mut() else {
        return Ok(false);
    };

    let mut patched = false;

    if let Some(root_provider) = obj.get("provider").and_then(|v| v.as_str())
        && provider_matches(provider, root_provider)
    {
        obj.insert("api_key".to_string(), Value::String(new_key.to_string()));
        patched = true;
    }

    if let Some(providers) = obj.get_mut("providers").and_then(|v| v.as_object_mut()) {
        for (name, prov_obj) in providers.iter_mut() {
            if provider_matches(provider, name)
                && let Some(prov_obj) = prov_obj.as_object_mut()
            {
                prov_obj.insert("api_key".to_string(), Value::String(new_key.to_string()));
                patched = true;
            }
        }
    }

    if !patched {
        return Ok(false);
    }

    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"  ");
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
    value
        .serialize(&mut ser)
        .context("failed to serialize lumen config")?;

    let mut serialized =
        String::from_utf8(buf).context("failed to encode lumen config as UTF-8")?;
    serialized.push('\n');

    atomic_write(path, &serialized)?;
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
        let dir = std::env::temp_dir().join(format!("brainjuice_test_lumen_{name}_{timestamp}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_patch_lumen_groq() {
        let dir = test_dir("groq");
        let path = dir.join("lumen.config.json");

        let initial = r#"{
  "provider": "groq",
  "model": "qwen/qwen3.8-27b",
  "api_key": "old_groq",
  "providers": {
    "groq": {
      "api_key": "old_groq_provider"
    },
    "gemini": {
      "api_key": "old_gemini_provider"
    }
  }
}"#;
        fs::write(&path, initial).unwrap();

        assert!(patch_file(&path, "groq", "new_groq").unwrap());

        let after = fs::read_to_string(&path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&after).unwrap();

        assert_eq!(v["api_key"], "new_groq");
        assert_eq!(v["provider"], "groq");
        let providers = v["providers"].as_object().unwrap();
        assert_eq!(providers["groq"]["api_key"], "new_groq");
        assert_eq!(providers["gemini"]["api_key"], "old_gemini_provider");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_patch_lumen_google_matches_gemini() {
        let dir = test_dir("google");
        let path = dir.join("lumen.config.json");

        let initial = r#"{
  "provider": "gemini",
  "api_key": "old_gemini",
  "providers": {
    "gemini": {
      "api_key": "old_gemini_provider"
    },
    "gemini-proxy": {
      "api_key": "old_gemini_proxy_provider",
      "base_url": "http://127.0.0.1:8088/v1beta/openai",
      "wire": "openai"
    },
    "google-eu": {
      "api_key": "old_google_eu_provider"
    }
  }
}"#;
        fs::write(&path, initial).unwrap();

        assert!(patch_file(&path, "google", "new_gemini").unwrap());

        let after = fs::read_to_string(&path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&after).unwrap();

        assert_eq!(v["api_key"], "new_gemini");
        let providers = v["providers"].as_object().unwrap();
        assert_eq!(providers["gemini"]["api_key"], "new_gemini");
        assert_eq!(providers["gemini-proxy"]["api_key"], "new_gemini");
        assert_eq!(providers["google-eu"]["api_key"], "new_gemini");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_patch_lumen_groq_with_arbitrary_suffix() {
        let dir = test_dir("groq_suffix");
        let path = dir.join("lumen.config.json");

        let initial = r#"{
  "providers": {
    "groq": {
      "api_key": "old_groq"
    },
    "groq-whatever": {
      "api_key": "old_groq_whatever"
    },
    "groq-eu": {
      "api_key": "old_groq_eu"
    },
    "openrouter": {
      "api_key": "old_openrouter"
    }
  }
}"#;
        fs::write(&path, initial).unwrap();

        assert!(patch_file(&path, "groq", "new_groq").unwrap());

        let after = fs::read_to_string(&path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&after).unwrap();

        let providers = v["providers"].as_object().unwrap();
        assert_eq!(providers["groq"]["api_key"], "new_groq");
        assert_eq!(providers["groq-whatever"]["api_key"], "new_groq");
        assert_eq!(providers["groq-eu"]["api_key"], "new_groq");
        assert_eq!(providers["openrouter"]["api_key"], "old_openrouter");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_patch_lumen_file_missing_returns_false() {
        let dir = test_dir("missing");
        let path = dir.join("lumen.config.json");
        assert!(!patch_file(&path, "groq", "new_groq").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }
}
