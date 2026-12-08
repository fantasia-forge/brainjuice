use crate::paths;
use crate::util::atomic_write;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Keyring {
    #[serde(default)]
    pub active: HashMap<String, usize>,
    pub keys: Vec<Key>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Key {
    pub provider: String,
    pub name: String,
    pub api_key: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

impl Keyring {
    pub fn keyring_path() -> Result<PathBuf> {
        paths::keyring_path()
    }

    pub fn load() -> Result<Self> {
        let path = Self::keyring_path()?;
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            bail!("keyring not found at ~/.config/brainjuice/keyring.toml. Create it first.");
        }

        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read keyring at {}", path.display()))?;

        let mut keyring: Keyring =
            toml::from_str(&content).context("failed to parse keyring.toml")?;

        if keyring.keys.is_empty() {
            bail!("keyring is empty");
        }

        let providers = keyring.list_providers();
        for p in providers {
            let provider_indices: Vec<usize> = keyring
                .keys
                .iter()
                .enumerate()
                .filter(|(_, k)| k.provider == p)
                .map(|(i, _)| i)
                .collect();

            if provider_indices.is_empty() {
                bail!("provider '{p}' has no keys in keyring");
            }

            let current_active = keyring.active.get(&p).copied();
            match current_active {
                Some(idx) if keyring.keys.get(idx).is_some_and(|k| k.provider == p) => {}
                _ => {
                    keyring.active.insert(p, provider_indices[0]);
                }
            }
        }

        Ok(keyring)
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::keyring_path()?;
        self.save_to(&path)
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        let mut content =
            toml::to_string_pretty(self).context("failed to serialize keyring to TOML")?;
        if !content.ends_with('\n') {
            content.push('\n');
        }

        atomic_write(path, &content)?;
        Ok(())
    }

    pub fn list_providers(&self) -> Vec<String> {
        let mut providers: Vec<String> = self.keys.iter().map(|k| k.provider.clone()).collect();
        providers.sort();
        providers.dedup();
        providers
    }

    pub fn rotate_index_for_provider(&self, provider: &str) -> Result<usize> {
        let provider_indices: Vec<usize> = self
            .keys
            .iter()
            .enumerate()
            .filter(|(_, k)| k.provider == provider)
            .map(|(i, _)| i)
            .collect();

        if provider_indices.is_empty() {
            bail!("unknown provider '{provider}' or no keys found for it");
        }

        let enabled_count = provider_indices
            .iter()
            .filter(|&&i| self.keys[i].enabled)
            .count();

        if enabled_count == 0 {
            bail!("no enabled keys in keyring for provider '{provider}'");
        }
        if enabled_count == 1 {
            eprintln!(
                "only one enabled key in keyring for provider '{provider}', rotating to itself"
            );
        }

        let current_idx = *self.active.get(provider).unwrap_or(&provider_indices[0]);
        let pos = provider_indices
            .iter()
            .position(|&i| i == current_idx)
            .unwrap_or(0);
        let total = provider_indices.len();

        for step in 1..=total {
            let next_pos = (pos + step) % total;
            let candidate = provider_indices[next_pos];
            if self.keys[candidate].enabled {
                return Ok(candidate);
            }
        }

        bail!("no enabled keys in keyring for provider '{provider}'")
    }

    pub fn find_by_provider_and_name(&self, provider: &str, name: &str) -> Option<usize> {
        self.keys
            .iter()
            .position(|k| k.provider.eq_ignore_ascii_case(provider) && k.name == name)
    }

    pub fn active_key_for_provider(&self, provider: &str) -> Option<&Key> {
        let idx = *self.active.get(provider)?;
        self.keys.get(idx)
    }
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
        let dir = std::env::temp_dir().join(format!("brainjuice_test_keyring_{name}_{timestamp}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_load_missing_file_fails() {
        let dir = test_dir("missing");
        let path = dir.join("keyring.toml");

        let err = Keyring::load_from(&path).unwrap_err();
        assert_eq!(
            err.to_string(),
            "keyring not found at ~/.config/brainjuice/keyring.toml. Create it first."
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_load_empty_keys_fails() {
        let dir = test_dir("empty_keys");
        let path = dir.join("keyring.toml");

        fs::write(&path, "keys = []\n").unwrap();

        let err = Keyring::load_from(&path).unwrap_err();
        assert_eq!(err.to_string(), "keyring is empty");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_rotation_round_robin_per_provider() {
        let keyring = Keyring {
            active: HashMap::new(),
            keys: vec![
                Key {
                    provider: "google".into(),
                    name: "g1".into(),
                    api_key: "k1".into(),
                    enabled: true,
                },
                Key {
                    provider: "google".into(),
                    name: "g2".into(),
                    api_key: "k2".into(),
                    enabled: true,
                },
                Key {
                    provider: "groq".into(),
                    name: "rq1".into(),
                    api_key: "gk1".into(),
                    enabled: true,
                },
                Key {
                    provider: "groq".into(),
                    name: "rq2".into(),
                    api_key: "gk2".into(),
                    enabled: true,
                },
            ],
        };

        let path = test_dir("rot").join("keyring.toml");
        keyring.save_to(&path).unwrap();
        let loaded = Keyring::load_from(&path).unwrap();

        assert_eq!(loaded.rotate_index_for_provider("google").unwrap(), 1);
        assert_eq!(loaded.rotate_index_for_provider("groq").unwrap(), 3);
    }
}
