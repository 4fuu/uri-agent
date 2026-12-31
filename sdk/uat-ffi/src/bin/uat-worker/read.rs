use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::Arc;
use uat_core::prelude::{ModelTool, ModelToolDescriptor, ModelToolOutput, Plugin, PluginHost};
use uat_core::tools::standard_tool_registry;

const PRIVATE_FILES: [&str; 5] = [
    "sessions.key",
    "sessions.db",
    "sessions.db-shm",
    "sessions.db-wal",
    "sessions.db-journal",
];

#[derive(Clone)]
pub struct SessionRead {
    cwd: PathBuf,
    data: PathBuf,
    tool: Arc<dyn ModelTool>,
}

impl SessionRead {
    pub fn new(cwd: PathBuf, data: PathBuf) -> Result<Self> {
        // SQLite resolves database symlinks before deriving the WAL filenames.
        for name in PRIVATE_FILES {
            match fs::symlink_metadata(data.join(name)) {
                Ok(meta) => ensure!(meta.is_file() && meta.nlink() == 1, "linked session file"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        let tool = standard_tool_registry(&cwd)?
            .tool("read")
            .context("missing read tool")?;
        Ok(Self { cwd, data, tool })
    }
}

impl Plugin for SessionRead {
    fn model_tool_descriptors(&self) -> Vec<ModelToolDescriptor> {
        vec![self.descriptor()]
    }

    fn register(&self, host: &mut PluginHost<'_>) -> Result<()> {
        host.model_tools.register(self.clone())
    }
}

#[async_trait::async_trait]
impl ModelTool for SessionRead {
    fn descriptor(&self) -> ModelToolDescriptor {
        self.tool.descriptor()
    }

    async fn execute(&self, arguments: &Value) -> Result<ModelToolOutput> {
        let target = arguments["path"].as_str().context("missing read path")?;
        let path = match target.strip_prefix("~/") {
            Some(relative) => std::env::home_dir()
                .context("missing home directory")?
                .join(relative),
            None => self.cwd.join(target),
        };
        // Closing even a read-only fd drops process locks. O_PATH pins the inode
        // without opening it for I/O, including through symlinks and hard links.
        let pin = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(&path)?;
        let file = pin.metadata()?;
        for name in PRIVATE_FILES {
            match fs::symlink_metadata(self.data.join(name)) {
                Ok(meta) => ensure!(
                    meta.is_file() && (file.dev(), file.ino()) != (meta.dev(), meta.ino()),
                    "private session file"
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        let tool = self.tool.clone();
        let mut args = arguments.clone();
        tokio::spawn(async move {
            let pinned = format!("/proc/self/fd/{}", pin.as_raw_fd());
            args["path"] = Value::String(pinned.clone());
            let (text, images) = tool.execute(&args).await?.into_parts();
            Ok(ModelToolOutput::with_images(
                text.replacen(&pinned, &path.to_string_lossy(), 1),
                images,
            ))
        })
        .await?
    }
}
