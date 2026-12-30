use crate::atomic_file::resolve_write_path;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::{fs, sync::RwLock};
use uuid::Uuid;

pub fn display_path(path: &Path) -> String {
    let text = path.display().to_string();
    let Some(rest) = text.strip_prefix(r"\\?\") else {
        return text;
    };
    rest.strip_prefix(r"UNC\")
        .map(|unc| format!(r"\\{unc}"))
        .unwrap_or_else(|| rest.to_string())
}

/// Compare containment after stripping Windows verbatim prefixes.
///
/// `canonicalize` on Windows yields `\\?\C:\...` while callers often still
/// hold `C:\...`. Component `starts_with` rejects that pair without this step.
pub fn path_is_within(path: &Path, root: &Path) -> bool {
    Path::new(&display_path(path)).starts_with(Path::new(&display_path(root)))
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub(crate) struct EnvironmentFile(BTreeMap<String, String>);

impl EnvironmentFile {
    fn validate(&self) -> Result<()> {
        for (name, value) in &self.0 {
            validate_environment_name(name)?;
            validate_environment_value(value)?;
        }
        Ok(())
    }
}

pub struct AgentEnvironment {
    path: Option<PathBuf>,
    values: RwLock<EnvironmentFile>,
    revision: AtomicU64,
}

impl AgentEnvironment {
    pub fn in_memory() -> Self {
        Self {
            path: None,
            values: RwLock::new(EnvironmentFile::default()),
            revision: AtomicU64::new(0),
        }
    }

    pub async fn load(directory: &Path) -> Result<Self> {
        let path = directory.join("environment.json");
        let values: EnvironmentFile = read_json(&path).await?;
        values
            .validate()
            .with_context(|| format!("invalid Agent environment in {}", display_path(&path)))?;
        if !path.exists() {
            write_json(&path, &values, true).await?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .await
                .with_context(|| format!("cannot secure {}", display_path(&path)))?;
        }
        Ok(Self {
            path: Some(path),
            values: RwLock::new(values),
            revision: AtomicU64::new(0),
        })
    }

    pub async fn names(&self) -> Vec<String> {
        self.values.read().await.0.keys().cloned().collect()
    }

    pub async fn get(&self, name: &str) -> Result<Option<String>> {
        validate_environment_name(name)?;
        Ok(self.values.read().await.0.get(name).cloned())
    }

    pub async fn snapshot(&self) -> BTreeMap<String, String> {
        self.values.read().await.0.clone()
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub async fn reload(&self) -> Result<()> {
        let values = self.prepare_reload().await?;
        self.commit_reload(values).await;
        Ok(())
    }

    pub(crate) async fn prepare_reload(&self) -> Result<Option<EnvironmentFile>> {
        let Some(path) = &self.path else {
            return Ok(None);
        };
        let values: EnvironmentFile = read_json(path).await?;
        values
            .validate()
            .with_context(|| format!("invalid Agent environment in {}", display_path(path)))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .await
                .with_context(|| format!("cannot secure {}", display_path(path)))?;
        }
        Ok(Some(values))
    }

    pub(crate) async fn commit_reload(&self, values: Option<EnvironmentFile>) {
        let Some(values) = values else {
            return;
        };
        let mut current = self.values.write().await;
        if *current != values {
            *current = values;
            self.revision.fetch_add(1, Ordering::Release);
        }
    }

    pub async fn snapshot_with_revision(&self) -> (BTreeMap<String, String>, u64) {
        let values = self.values.read().await;
        let revision = self.revision.load(Ordering::Acquire);
        (values.0.clone(), revision)
    }

    pub async fn set(&self, name: &str, value: String) -> Result<()> {
        validate_environment_name(name)?;
        validate_environment_value(&value)?;
        let mut values = self.values.write().await;
        let mut next = values.clone();
        next.0.insert(name.to_string(), value);
        if let Some(path) = &self.path {
            write_json(path, &next, true).await?;
        }
        *values = next;
        self.revision.fetch_add(1, Ordering::Release);
        Ok(())
    }

    pub async fn remove(&self, name: &str) -> Result<bool> {
        validate_environment_name(name)?;
        let mut values = self.values.write().await;
        let mut next = values.clone();
        let removed = next.0.remove(name).is_some();
        if removed {
            if let Some(path) = &self.path {
                write_json(path, &next, true).await?;
            }
            *values = next;
            self.revision.fetch_add(1, Ordering::Release);
        }
        Ok(removed)
    }
}

pub fn validate_environment_name(name: &str) -> Result<()> {
    let mut characters = name.chars();
    if !characters
        .next()
        .is_some_and(|character| character.is_ascii_alphabetic() || character == '_')
        || !characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        bail!("environment variable name must match [A-Za-z_][A-Za-z0-9_]*");
    }
    Ok(())
}

fn validate_environment_value(value: &str) -> Result<()> {
    if value.contains('\0') {
        bail!("environment variable value cannot contain NUL");
    }
    Ok(())
}

pub(crate) async fn read_json<T>(path: &Path) -> Result<T>
where
    T: Default + for<'de> Deserialize<'de>,
{
    match fs::read(path).await {
        Ok(content) => serde_json::from_slice(&content)
            .with_context(|| format!("cannot parse {}", display_path(path))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error).with_context(|| format!("cannot read {}", display_path(path))),
    }
}

pub(crate) async fn write_json<T>(path: &Path, value: &T, private: bool) -> Result<()>
where
    T: Serialize,
{
    #[cfg(not(unix))]
    let _ = private;
    let path = resolve_write_path(path)
        .await
        .with_context(|| format!("cannot resolve configuration path {}", display_path(path)))?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("configuration path has no parent: {}", display_path(&path)))?;
    fs::create_dir_all(parent).await?;
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config");
    let temporary = parent.join(format!(".{filename}.{}.tmp", Uuid::now_v7().simple()));
    let mut content = serde_json::to_vec_pretty(value)?;
    content.push(b'\n');

    #[cfg(unix)]
    {
        let mode = if private { 0o600 } else { 0o644 };
        let mut options = tokio::fs::OpenOptions::new();
        options.create_new(true).write(true).mode(mode);
        use tokio::io::AsyncWriteExt;
        let mut file = options.open(&temporary).await?;
        file.write_all(&content).await?;
        file.sync_all().await?;
    }
    #[cfg(not(unix))]
    fs::write(&temporary, content).await?;

    #[cfg(windows)]
    if path.exists() {
        fs::remove_file(&path).await?;
    }
    if let Err(error) = fs::rename(&temporary, &path).await {
        let _ = fs::remove_file(&temporary).await;
        return Err(error).with_context(|| format!("cannot replace {}", display_path(&path)));
    }
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn in_memory_values_survive_reload_and_track_revisions() -> Result<()> {
        let environment = AgentEnvironment::in_memory();
        environment.set("MODE", "local".into()).await?;
        environment.reload().await?;
        assert_eq!(environment.get("MODE").await?.as_deref(), Some("local"));
        assert_eq!(
            environment.snapshot_with_revision().await,
            (BTreeMap::from([("MODE".into(), "local".into())]), 1)
        );
        assert!(environment.remove("MODE").await?);
        assert!(!environment.remove("MODE").await?);
        assert!(environment.snapshot().await.is_empty());
        assert_eq!(environment.revision(), 2);
        Ok(())
    }
}
