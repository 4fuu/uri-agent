use anyhow::{Context, Result, ensure};
use serde_json::Value;
#[cfg(any(unix, test))]
use std::fs;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uat_core::environment::display_path;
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
        check_private(&data, None)?;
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
        let data = self.data.clone();
        let tool = self.tool.clone();
        let mut args = arguments.clone();
        tokio::spawn(async move {
            #[cfg(target_os = "linux")]
            let pin = platform::open_checked(&path, &data)?;
            #[cfg(target_os = "linux")]
            let pinned = format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&pin));
            #[cfg(any(target_os = "macos", windows))]
            let pin = {
                let source = path.clone();
                tokio::task::spawn_blocking(move || Snapshot::create(&source, &data)).await??
            };
            #[cfg(any(target_os = "macos", windows))]
            let pinned = pin.path.to_str().context("invalid data path")?.to_owned();
            args["path"] = Value::String(pinned.clone());
            let result = tool.execute(&args).await;
            #[cfg(any(target_os = "macos", windows))]
            let result = result.map_err(|e| {
                anyhow::anyhow!(
                    e.to_string()
                        .replace(&display_path(&pin.path), &display_path(&path))
                )
            });
            let (text, images) = result?.into_parts();
            Ok(ModelToolOutput::with_images(
                text.replacen(&display_path(Path::new(&pinned)), &display_path(&path), 1),
                images,
            ))
        })
        .await?
    }
}

fn check_private(data: &Path, target: Option<platform::Identity>) -> Result<()> {
    for name in PRIVATE_FILES {
        let Some((identity, links)) = platform::private_file(&data.join(name))? else {
            continue;
        };
        if let Some(target) = target {
            ensure!(identity != target, "private session file");
        } else {
            ensure!(links == 1, "linked session file");
        }
    }
    Ok(())
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    pub(super) type Identity = (u64, u64);

    pub(super) fn private_file(path: &Path) -> Result<Option<(Identity, u64)>> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        ensure!(meta.is_file(), "linked session file");
        Ok(Some(((meta.dev(), meta.ino()), meta.nlink())))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn open_checked(path: &Path, data: &Path) -> Result<File> {
        // O_PATH pins the inode without opening it for I/O or dropping locks.
        let pin = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(path)?;
        let meta = pin.metadata()?;
        check_private(data, Some((meta.dev(), meta.ino())))?;
        Ok(pin)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn open_checked(path: &Path, data: &Path) -> Result<File> {
        use std::sync::Mutex;

        // Darwin has no O_PATH. Reject aliases before open, then verify the
        // actual descriptor in case the caller changed a path component.
        let before = fs::metadata(path)?;
        ensure!(before.is_file(), "expected regular file");
        check_private(data, Some((before.dev(), before.ino())))?;

        // Even closing an unread descriptor can release SQLite's POSIX locks.
        // On an ambiguous or private open retain it until worker exit and
        // disable further opens, bounding this exceptional case to one fd.
        static QUARANTINE: Mutex<Option<File>> = Mutex::new(None);
        let mut slot = QUARANTINE
            .lock()
            .map_err(|_| anyhow::anyhow!("read disabled"))?;
        ensure!(slot.is_none(), "read disabled");
        let file = slot.insert(
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
                .open(path)?,
        );
        let after = file.metadata()?;
        check_private(data, Some((after.dev(), after.ino())))?;
        ensure!(
            (before.dev(), before.ino()) == (after.dev(), after.ino()),
            "read target changed"
        );
        let file = slot.take().expect("descriptor inserted above");
        ensure!(after.is_file(), "expected regular file");
        Ok(file)
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::*;

    pub(super) type Identity = (u64, [u8; 16]);

    fn identity(file: &File) -> Result<Identity> {
        let handle = file.as_raw_handle();
        // A redirector can assign different IDs to a loopback share. Require
        // a local volume GUID on both resolved handles, including through links.
        // SAFETY: a null buffer and zero length request only the required size.
        let local =
            unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, VOLUME_NAME_GUID) };
        ensure!(local != 0, "expected local volume");
        let mut id = FILE_ID_INFO::default();
        // SAFETY: file owns the live handle and FileIdInfo writes FILE_ID_INFO.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&raw mut id).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok((id.VolumeSerialNumber, id.FileId.Identifier))
    }

    pub(super) fn private_file(path: &Path) -> Result<Option<(Identity, u64)>> {
        let file = match OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "linked session file"
        );
        let mut info = FILE_STANDARD_INFO::default();
        // SAFETY: file owns the live handle and FileStandardInfo writes FILE_STANDARD_INFO.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileStandardInfo,
                (&raw mut info).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Some((identity(&file)?, info.NumberOfLinks.into())))
    }

    pub(super) fn open_checked(path: &Path, data: &Path) -> Result<File> {
        let file = File::open(path)?;
        ensure!(file.metadata()?.is_file(), "expected regular file");
        check_private(data, Some(identity(&file)?))?;
        Ok(file)
    }
}

// The core reader requires a regular file path. Only reopen a fresh snapshot
// in the worker's trusted data directory, never the caller-controlled path.
#[cfg(any(target_os = "macos", windows))]
struct Snapshot {
    path: PathBuf,
    file: File,
}

#[cfg(any(target_os = "macos", windows))]
impl Snapshot {
    fn create(path: &Path, data: &Path) -> Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut source = platform::open_checked(path, data)?;
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = data.join(format!(".uat-read-{}-{id}", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_DELETE_ON_CLOSE, FILE_SHARE_READ,
            };
            options
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                .share_mode(FILE_SHARE_READ);
        }
        let file = options.open(&path)?;
        let mut snapshot = Self { path, file };
        std::io::copy(&mut source, &mut snapshot.file)?;
        Ok(snapshot)
    }
}

#[cfg(target_os = "macos")]
impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn checked_read_refuses_private_aliases_and_preserves_paging() -> Result<()> {
        let cwd = std::env::temp_dir().join(format!("uat-read-test-{}", std::process::id()));
        fs::create_dir(&cwd)?;
        let data = cwd.join("data");
        fs::create_dir(&data)?;
        let tool = SessionRead::new(cwd.clone(), data.clone())?;
        for name in PRIVATE_FILES {
            let private = data.join(name);
            fs::write(&private, "secret")?;
            let alias = cwd.join("alias");
            fs::hard_link(&private, &alias)?;
            assert!(SessionRead::new(cwd.clone(), data.clone()).is_err());
            for path in [&private, &alias] {
                let error = tool.execute(&json!({"path": path})).await.unwrap_err();
                assert_eq!(error.to_string(), "private session file");
            }
            fs::remove_file(&alias)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&private, &alias)?;
            #[cfg(windows)]
            if let Err(error) = std::os::windows::fs::symlink_file(&private, &alias) {
                if error.raw_os_error() == Some(1314) {
                    // Windows may require developer mode to create symlinks.
                    continue;
                }
                return Err(error.into());
            }
            let error = tool.execute(&json!({"path": alias})).await.unwrap_err();
            assert_eq!(error.to_string(), "private session file");
            fs::remove_file(&alias)?;
        }
        fs::write(cwd.join("proof.txt"), "one\ntwo\n")?;
        let result = tool
            .execute(&json!({"path":"proof.txt", "offset":2, "limit":1}))
            .await?;
        assert!(result.text().ends_with("proof.txt (lines 2-2 of 2)\ntwo\n"));
        assert_eq!(fs::read_dir(&data)?.count(), PRIVATE_FILES.len());
        fs::remove_dir_all(cwd)?;
        Ok(())
    }
}
