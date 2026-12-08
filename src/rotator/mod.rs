pub mod checker;
pub mod keyring;
pub mod targets;

pub use checker::{CheckStatus, check_key};
pub use keyring::{Key, Keyring};

use anyhow::{Context, Result};

pub fn rotate_to(keyring: &mut Keyring, provider: &str, target_index: usize) -> Result<()> {
    let prov_lower = provider.to_lowercase();
    let old_key = keyring
        .active_key_for_provider(&prov_lower)
        .with_context(|| format!("no active key for provider '{provider}'"))?;
    let old_name = old_key.name.clone();
    let new_key = keyring.keys[target_index].clone();

    targets::hermes::patch(&new_key.provider, &new_key.api_key)?;
    targets::codewhale::patch(&new_key.provider, &new_key.api_key)?;
    let lumen_patched = targets::lumen::patch(&new_key.provider, &new_key.api_key).unwrap_or(false);
    let zerostack_patched =
        targets::zerostack::patch(&new_key.provider, &new_key.api_key).unwrap_or(false);

    keyring
        .active
        .insert(new_key.provider.clone(), target_index);
    keyring.save()?;

    let provider_indices: Vec<usize> = keyring
        .keys
        .iter()
        .enumerate()
        .filter(|(_, k)| k.provider == new_key.provider)
        .map(|(i, _)| i)
        .collect();
    let pos = provider_indices
        .iter()
        .position(|&i| i == target_index)
        .unwrap_or(0);

    println!(
        "Rotated [{}] {} → {}  ({}/{})",
        new_key.provider,
        old_name,
        new_key.name,
        pos + 1,
        provider_indices.len()
    );
    println!("  ~/.hermes/.env         ✓");
    println!("  ~/.codewhale/secrets/secrets.json  ✓");
    if lumen_patched {
        println!("  ~/.config/lumen/lumen.config.json  ✓");
    }
    if zerostack_patched {
        println!("  ~/.config/zerostack/config.toml    ✓");
    }

    Ok(())
}
