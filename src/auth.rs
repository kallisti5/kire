use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::util;

/// Normalize a registry name for credential lookup.
///
/// Accepts shorthand, schemes, and paths:
///   docker.io
///   https://index.docker.io/v1/
///   registry-1.docker.io
///   ghcr.io/owner/image
///   localhost:5000
pub fn normalize_registry(value: &str) -> Result<String> {
    let mut text = value.trim();
    if text.is_empty() {
        bail!("registry name cannot be empty");
    }
    text = text
        .strip_prefix("https://")
        .or_else(|| text.strip_prefix("http://"))
        .unwrap_or(text);
    let host = text
        .split('/')
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches('/');
    if host.is_empty() {
        bail!("invalid registry name: {value}");
    }
    let host = host.to_ascii_lowercase();
    Ok(match host.as_str() {
        "registry-1.docker.io" | "index.docker.io" | "docker.io" => "docker.io".to_string(),
        other => other.to_string(),
    })
}

/// Path of the Docker-compatible auth file.
///
/// Honor KIRE_AUTHFILE, then XDG_CONFIG_HOME, then ~/.config/kire/auth.json.
pub fn auth_file_path() -> PathBuf {
    if let Some(path) = std::env::var_os("KIRE_AUTHFILE") {
        return PathBuf::from(path);
    }
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(config).join("kire/auth.json");
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/boot/home"));
    home.join(".config/kire/auth.json")
}

pub fn credentials(registry: &str) -> Result<Option<(String, String)>> {
    credentials_from(&auth_file_path(), registry)
}

pub fn username(registry: &str) -> Result<Option<String>> {
    Ok(credentials(registry)?.map(|(username, _)| username))
}

pub fn store(registry: &str, username: &str, password: &str) -> Result<()> {
    store_in(&auth_file_path(), registry, username, password)
}

pub fn remove(registry: &str) -> Result<bool> {
    remove_from(&auth_file_path(), registry)
}

pub fn credentials_from(path: &Path, registry: &str) -> Result<Option<(String, String)>> {
    let registry = normalize_registry(registry)?;
    let value = load_from(path)?;
    let Some(auths) = value.get("auths").and_then(Value::as_object) else {
        return Ok(None);
    };
    for key in candidate_keys(&registry) {
        let Some(entry) = auths.get(&key).and_then(Value::as_object) else {
            continue;
        };
        if let Some(encoded) = entry.get("auth").and_then(Value::as_str) {
            if let Some(credentials) = decode_auth(encoded) {
                return Ok(Some(credentials));
            }
        }
        if let (Some(username), Some(password)) = (
            entry.get("username").and_then(Value::as_str),
            entry.get("password").and_then(Value::as_str),
        ) {
            return Ok(Some((username.to_string(), password.to_string())));
        }
    }
    Ok(None)
}

pub fn store_in(path: &Path, registry: &str, username: &str, password: &str) -> Result<()> {
    let registry = normalize_registry(registry)?;
    let mut value = load_from(path)?;
    if !value.is_object() {
        value = json!({"auths": {}});
    }
    let object = value.as_object_mut().expect("object checked above");
    let auths = object
        .entry("auths")
        .or_insert_with(|| Value::Object(Map::new()));
    if !auths.is_object() {
        *auths = Value::Object(Map::new());
    }
    let encoded = STANDARD.encode(format!("{username}:{password}"));
    auths.as_object_mut().expect("auths checked above").insert(
        registry,
        json!({
            "auth": encoded,
        }),
    );
    save_to(path, &value)
}

pub fn remove_from(path: &Path, registry: &str) -> Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    let registry = normalize_registry(registry)?;
    let mut value = load_from(path)?;
    let Some(object) = value.as_object_mut() else {
        return Ok(false);
    };
    let Some(auths) = object.get_mut("auths").and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    let mut removed = false;
    for key in candidate_keys(&registry) {
        if auths.remove(&key).is_some() {
            removed = true;
        }
    }
    if removed {
        save_to(path, &value)?;
    }
    Ok(removed)
}

fn load_from(path: &Path) -> Result<Value> {
    if !path.is_file() {
        return Ok(json!({"auths": {}}));
    }
    let data = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let value: Value = serde_json::from_slice(&data)
        .with_context(|| format!("parsing auth file {}", path.display()))?;
    if !value.is_object() {
        bail!("auth file {} must contain a JSON object", path.display());
    }
    Ok(value)
}

fn save_to(path: &Path, value: &Value) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("auth file has no parent: {}", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("creating {}", parent.display()))?;
    let tmp = parent.join(format!(".auth.json.tmp.{}", util::random_hex(6)));
    let bytes = serde_json::to_vec_pretty(value)?;
    fs::write(&tmp, &bytes).with_context(|| format!("writing {}", tmp.display()))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting permissions on {}", tmp.display()))?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(path);
        fs::rename(&tmp, path).with_context(|| {
            format!(
                "renaming {} to {} (initial error: {err})",
                tmp.display(),
                path.display()
            )
        })?;
    }
    Ok(())
}

fn decode_auth(encoded: &str) -> Option<(String, String)> {
    let bytes = STANDARD
        .decode(encoded)
        .or_else(|_| STANDARD_NO_PAD.decode(encoded))
        .ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let (username, password) = text.split_once(':')?;
    Some((username.to_string(), password.to_string()))
}

fn candidate_keys(registry: &str) -> Vec<String> {
    let mut keys = vec![registry.to_string()];
    if registry == "docker.io" {
        keys.push("https://index.docker.io/v1/".to_string());
        keys.push("index.docker.io".to_string());
        keys.push("registry-1.docker.io".to_string());
    } else {
        keys.push(format!("https://{registry}"));
        keys.push(format!("https://{registry}/v1/"));
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_registry_names() {
        assert_eq!(normalize_registry("docker.io").unwrap(), "docker.io");
        assert_eq!(
            normalize_registry("https://index.docker.io/v1/").unwrap(),
            "docker.io"
        );
        assert_eq!(
            normalize_registry("ghcr.io/owner/image").unwrap(),
            "ghcr.io"
        );
        assert_eq!(
            normalize_registry("https://localhost:5000/").unwrap(),
            "localhost:5000"
        );
    }

    #[test]
    fn stores_and_removes_docker_style_credentials() {
        let dir = std::env::temp_dir().join(format!(
            "kire-auth-{}",
            util::random_hex(6)
        ));
        let path = dir.join("auth.json");
        store_in(&path, "docker.io", "alice", "s3cr3t:with:colons").unwrap();
        assert_eq!(
            credentials_from(&path, "registry-1.docker.io").unwrap(),
            Some((
                "alice".to_string(),
                "s3cr3t:with:colons".to_string()
            ))
        );
        let raw: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(raw["auths"]["docker.io"]["auth"].is_string());
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(remove_from(&path, "docker.io").unwrap());
        assert_eq!(credentials_from(&path, "docker.io").unwrap(), None);
        fs::remove_dir_all(dir).unwrap();
    }
}
