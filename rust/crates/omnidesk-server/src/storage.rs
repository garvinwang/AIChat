use std::path::{Component, Path, PathBuf};

/// Normalize a storage key and reject path traversal / absolute paths.
pub fn sanitize_storage_key(key: &str) -> Result<String, &'static str> {
    if key.is_empty() {
        return Err("Invalid storage key");
    }
    let normalized = key.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err("Invalid storage key");
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in normalized.split('/') {
        match part {
            "" | "." => continue,
            ".." => return Err("Invalid storage key"),
            p => parts.push(p),
        }
    }
    if parts.is_empty() {
        return Err("Invalid storage key");
    }
    Ok(parts.join("/"))
}

pub fn resolve_root(storage_dir: &str) -> PathBuf {
    let p = Path::new(storage_dir);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    }
}

/// Mirrors Node StorageService.ping(): ensure directory exists and is writable.
pub async fn ping(root: &Path) -> bool {
    if tokio::fs::create_dir_all(root).await.is_err() {
        return false;
    }
    let probe = root.join(format!(".ping-{}.tmp", uuid::Uuid::new_v4()));
    match tokio::fs::write(&probe, b"ok").await {
        Ok(()) => {
            let _ = tokio::fs::remove_file(&probe).await;
            true
        }
        Err(_) => false,
    }
}

pub fn join_key(root: &Path, key: &str) -> Result<PathBuf, &'static str> {
    let clean = sanitize_storage_key(key)?;
    let mut out = root.to_path_buf();
    for comp in Path::new(&clean).components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            _ => return Err("Invalid storage key"),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::sanitize_storage_key;

    #[test]
    fn rejects_traversal_and_absolute() {
        assert!(sanitize_storage_key("../etc/passwd").is_err());
        assert!(sanitize_storage_key("/etc/passwd").is_err());
        assert!(sanitize_storage_key("a/../../b").is_err());
        assert!(sanitize_storage_key("..").is_err());
        assert!(sanitize_storage_key("").is_err());
    }

    #[test]
    fn accepts_normal_keys() {
        assert_eq!(
            sanitize_storage_key("sites/123/brand/logo.png").unwrap(),
            "sites/123/brand/logo.png"
        );
        assert_eq!(sanitize_storage_key("./a//b").unwrap(), "a/b");
    }
}
