//! SFTP file browser backend. Uses the same connect/authenticate path as the
//! terminal (jump hosts, agent, prompts), then opens the `sftp` subsystem.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::Mutex;
use russh::client::Handle;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use serde::Serialize;
use tauri::ipc::Channel;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::ssh::{self, Client};
use super::{ConnCmd, ConnManager, Ctx};

const CHUNK: usize = 256 * 1024;

#[derive(Clone, Copy, serde::Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum DownloadMode {
    Check,
    Rename,
    Overwrite,
}

// None asks the caller to resolve a conflict. Never replace a file based
// solely on the existence check made before the transfer.
fn finish_download(mut tmp: tempfile::TempPath, local: &Path, mode: DownloadMode) -> Result<Option<String>> {
    if mode == DownloadMode::Overwrite {
        tmp.persist(local)?;
        return Ok(Some(local.to_string_lossy().into_owned()));
    }
    let mut target = local.to_owned();
    for index in 1..=10000 {
        match tmp.persist_noclobber(&target) {
            Ok(()) => return Ok(Some(target.to_string_lossy().into_owned())),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                if mode == DownloadMode::Check {
                    return Ok(None);
                }
                tmp = e.path;
                let mut name = local.file_stem().context("missing file name")?.to_owned();
                name.push(format!(" ({index})"));
                if let Some(ext) = local.extension() {
                    name.push(".");
                    name.push(ext);
                }
                target.set_file_name(name);
            }
            Err(e) => return Err(e.into()),
        }
    }
    bail!("no free download name for {}", local.display())
}

pub struct SftpConn {
    pub sftp: SftpSession,
    _handle: Arc<Handle<Client>>,
    _hops: Vec<Handle<Client>>,
    /// Running transfers that can be cancelled by id.
    cancel: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub is_link: bool,
    pub size: u64,
    /// Unix seconds.
    pub mtime: u64,
    /// "rwxr-xr-x" style.
    pub mode: String,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Listing {
    pub path: String,
    pub entries: Vec<Entry>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub done: u64,
    pub total: u64,
}

pub(super) async fn run(mut ctx: Ctx, mgr: Arc<ConnManager>, id: String) -> Result<String> {
    let (handle, hops) = ssh::establish(&mut ctx).await?;
    ctx.status("Opening SFTP ...");
    let channel = handle.channel_open_session().await.context("cannot open channel")?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .context("the server does not offer SFTP")?;
    let sftp = SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| anyhow!("SFTP handshake failed: {e}"))?;
    sftp.set_timeout(60);
    mgr.sftp.lock().insert(
        id.clone(),
        Arc::new(SftpConn {
            sftp,
            _handle: handle.clone(),
            _hops: hops,
            cancel: Mutex::new(HashMap::new()),
        }),
    );
    ctx.connected();
    // Keep the connection until the tab closes it or the server goes away.
    loop {
        tokio::select! {
            cmd = ctx.rx.recv() => match cmd {
                Some(ConnCmd::Close) | None => return Ok("Disconnected".into()),
                Some(_) => {}
            },
            _ = tokio::time::sleep(Duration::from_secs(2)) => {
                if handle.is_closed() {
                    bail!("Connection lost (closed by remote host)");
                }
            }
        }
    }
}

fn mode_string(perm: Option<u32>, is_dir: bool, is_link: bool) -> String {
    let Some(p) = perm else {
        return String::new();
    };
    let kind = if is_link {
        'l'
    } else if is_dir {
        'd'
    } else {
        '-'
    };
    let mut s = String::with_capacity(10);
    s.push(kind);
    for shift in [6, 3, 0] {
        let b = (p >> shift) & 7;
        s.push(if b & 4 != 0 { 'r' } else { '-' });
        s.push(if b & 2 != 0 { 'w' } else { '-' });
        s.push(if b & 1 != 0 { 'x' } else { '-' });
    }
    s
}

/// The directory of a remote path.
fn parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) => "/",
        Some(i) => &path[..i],
        None => ".",
    }
}

/// A name for a partial or set-aside file that collides with nothing.
fn unique_name(kind: &str) -> String {
    format!(".sessionhub-{kind}-{}", uuid::Uuid::new_v4().simple())
}

/// Join a remote directory and a name with `/` (SFTP paths are always POSIX).
pub fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

impl SftpConn {
    pub async fn list(&self, path: &str) -> Result<Listing> {
        let path = if path.trim().is_empty() { "." } else { path };
        let canonical = self.sftp.canonicalize(path).await.map_err(|e| anyhow!("{path}: {e}"))?;
        let dir = self
            .sftp
            .read_dir(canonical.clone())
            .await
            .map_err(|e| anyhow!("{canonical}: {e}"))?;
        let mut entries = Vec::new();
        for e in dir {
            let name = e.file_name();
            if name == "." || name == ".." {
                continue;
            }
            let meta = e.metadata();
            let is_link = meta.is_symlink();
            let mut is_dir = meta.is_dir();
            if is_link {
                // Follow links so that linked directories can be opened.
                if let Ok(m) = self.sftp.metadata(join(&canonical, &name)).await {
                    is_dir = m.is_dir();
                }
            }
            entries.push(Entry {
                is_dir,
                is_link,
                size: meta.size.unwrap_or(0),
                mtime: meta.mtime.unwrap_or(0) as u64,
                mode: mode_string(meta.permissions, is_dir, is_link),
                name,
            });
        }
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(Listing {
            path: canonical,
            entries,
        })
    }

    pub async fn mkdir(&self, path: &str) -> Result<()> {
        self.sftp.create_dir(path).await.map_err(|e| anyhow!("{path}: {e}"))
    }

    pub async fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.sftp.rename(from, to).await.map_err(|e| anyhow!("{from}: {e}"))
    }

    /// Delete a file or a directory tree.
    pub async fn remove(&self, path: &str) -> Result<()> {
        let meta = self
            .sftp
            .symlink_metadata(path)
            .await
            .map_err(|e| anyhow!("{path}: {e}"))?;
        if !meta.is_dir() {
            return self.sftp.remove_file(path).await.map_err(|e| anyhow!("{path}: {e}"));
        }
        // Iterative post-order walk: no recursion depth limits.
        let mut stack = vec![(path.to_string(), false)];
        while let Some((dir, visited)) = stack.pop() {
            if visited {
                self.sftp
                    .remove_dir(dir.clone())
                    .await
                    .map_err(|e| anyhow!("{dir}: {e}"))?;
                continue;
            }
            stack.push((dir.clone(), true));
            for e in self
                .sftp
                .read_dir(dir.clone())
                .await
                .map_err(|e| anyhow!("{dir}: {e}"))?
            {
                let name = e.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                let child = join(&dir, &name);
                // Descend only after asking for the entry itself: a server
                // may list a link to a folder as a folder.
                let is_dir = e.metadata().is_dir()
                    && !e.metadata().is_symlink()
                    && self
                        .sftp
                        .symlink_metadata(child.clone())
                        .await
                        .map_err(|e| anyhow!("{child}: {e}"))?
                        .is_dir();
                if is_dir {
                    stack.push((child, false));
                } else {
                    self.sftp
                        .remove_file(child.clone())
                        .await
                        .map_err(|e| anyhow!("{child}: {e}"))?;
                }
            }
        }
        Ok(())
    }

    fn register(&self, transfer: &str) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        self.cancel.lock().insert(transfer.to_string(), flag.clone());
        flag
    }

    pub fn cancel(&self, transfer: &str) {
        if let Some(f) = self.cancel.lock().get(transfer) {
            f.store(true, Ordering::Relaxed);
        }
    }

    pub async fn download(
        &self,
        remote: &str,
        local: &Path,
        mode: DownloadMode,
        transfer: &str,
        progress: &Channel<Progress>,
    ) -> Result<Option<String>> {
        let cancelled = self.register(transfer);
        let result = async {
            if mode == DownloadMode::Check {
                match tokio::fs::symlink_metadata(local).await {
                    Ok(_) => return Ok(None),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
            }
            let total = self.sftp.metadata(remote).await.ok().and_then(|m| m.size).unwrap_or(0);
            let mut src = self.sftp.open(remote).await.map_err(|e| anyhow!("{remote}: {e}"))?;
            let (file, tmp) = tempfile::Builder::new()
                .prefix(".sessionhub-download-")
                .suffix(".part")
                .tempfile_in(local.parent().context("missing download directory")?)?
                .into_parts();
            let mut dst = tokio::fs::File::from_std(file);
            copy_with_progress(&mut src, &mut dst, total, &cancelled, progress).await?;
            drop(dst);
            finish_download(tmp, local, mode)
        }
        .await;
        self.cancel.lock().remove(transfer);
        result
    }

    /// Upload under a temporary name, then put the file in place: a cancelled
    /// or broken upload leaves an existing file as it was.
    pub async fn upload(&self, local: &Path, remote: &str, transfer: &str, progress: &Channel<Progress>) -> Result<()> {
        let cancelled = self.register(transfer);
        let result = async {
            let mut src = tokio::fs::File::open(local)
                .await
                .with_context(|| format!("cannot read {}", local.display()))?;
            let total = src.metadata().await.map(|m| m.len()).unwrap_or(0);
            let (target, old) = self.upload_target(remote).await?;
            let tmp = join(parent(&target), &format!("{}.part", unique_name("upload")));
            // Replacing a file: nobody else may read the data before the
            // permissions of the old file are on the new one.
            let attributes = FileAttributes {
                permissions: old.is_some().then_some(0o600),
                ..FileAttributes::default()
            };
            let flags = OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE;
            let mut dst = self
                .sftp
                .open_with_flags_and_attributes(tmp.clone(), flags, attributes)
                .await
                .map_err(|e| anyhow!("{tmp}: {e}"))?;
            let copied = copy_with_progress(&mut src, &mut dst, total, &cancelled, progress).await;
            // The server may only report a failed write when the file is closed.
            let closed = dst.shutdown().await.context("write failed");
            match copied.and(closed) {
                Ok(()) => self.put_in_place(&tmp, &target, old.as_ref()).await,
                Err(e) => {
                    let _ = self.sftp.remove_file(tmp).await;
                    Err(e)
                }
            }
        }
        .await;
        self.cancel.lock().remove(transfer);
        result
    }

    /// Where an upload to `remote` ends up: links are followed, so that the
    /// link stays and the file it points to is replaced. Also returns the
    /// attributes of the file that is there now.
    async fn upload_target(&self, remote: &str) -> Result<(String, Option<FileAttributes>)> {
        let mut path = remote.to_string();
        for _ in 0..16 {
            match self.sftp.symlink_metadata(path.clone()).await {
                Ok(meta) if meta.is_symlink() => {
                    let to = self
                        .sftp
                        .read_link(path.clone())
                        .await
                        .map_err(|e| anyhow!("{path}: {e}"))?;
                    path = if to.starts_with('/') {
                        to
                    } else {
                        join(parent(&path), &to)
                    };
                }
                Ok(meta) => {
                    if meta.is_dir() {
                        bail!("{path}: is a directory");
                    }
                    return Ok((path, Some(meta)));
                }
                Err(SftpError::Status(s)) if s.status_code == StatusCode::NoSuchFile => return Ok((path, None)),
                Err(e) => bail!("{path}: {e}"),
            }
        }
        bail!("{remote}: too many symbolic links")
    }

    /// Move the finished upload `tmp` to `target`.
    async fn put_in_place(&self, tmp: &str, target: &str, old: Option<&FileAttributes>) -> Result<()> {
        if let Some(old) = old {
            // As far as the server allows it: the new file looks like the old
            // one. Changing the owner usually needs root.
            let owner = FileAttributes {
                uid: old.uid,
                gid: old.gid,
                ..FileAttributes::default()
            };
            let _ = self.sftp.set_metadata(tmp, owner).await;
            let mode = FileAttributes {
                permissions: old.permissions.map(|p| p & 0o7777),
                ..FileAttributes::default()
            };
            let _ = self.sftp.set_metadata(tmp, mode).await;
        }
        let Err(first) = self.sftp.rename(tmp, target).await else {
            return Ok(());
        };
        // SFTP's rename does not replace a file: move the old one aside and
        // keep it until the new one has its name.
        let backup = join(parent(target), &format!("{}.bak", unique_name("replaced")));
        if old.is_none() || self.sftp.rename(target, backup.clone()).await.is_err() {
            let _ = self.sftp.remove_file(tmp).await;
            bail!("{target}: {first}");
        }
        if let Err(e) = self.sftp.rename(tmp, target).await {
            if self.sftp.rename(backup.clone(), target).await.is_err() {
                bail!("{target}: {e} - the previous file is now {backup}, the uploaded one {tmp}");
            }
            let _ = self.sftp.remove_file(tmp).await;
            bail!("{target}: {e}");
        }
        let _ = self.sftp.remove_file(backup).await;
        Ok(())
    }
}

async fn copy_with_progress<R, W>(
    src: &mut R,
    dst: &mut W,
    total: u64,
    cancelled: &AtomicBool,
    progress: &Channel<Progress>,
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; CHUNK];
    let mut done = 0u64;
    let mut last = Instant::now();
    let _ = progress.send(Progress { done, total });
    loop {
        if cancelled.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let n = src.read(&mut buf).await.context("read failed")?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n]).await.context("write failed")?;
        done += n as u64;
        if last.elapsed() > Duration::from_millis(150) {
            last = Instant::now();
            let _ = progress.send(Progress { done, total });
        }
    }
    dst.flush().await.context("write failed")?;
    let _ = progress.send(Progress {
        done,
        total: total.max(done),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_conflict_at_commit() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("report.txt");
        let download = || {
            let tmp = tempfile::NamedTempFile::new_in(dir.path()).unwrap().into_temp_path();
            std::fs::write(&tmp, "new").unwrap();
            tmp
        };
        let pending = download();
        std::fs::write(&target, "old").unwrap();
        assert_eq!(finish_download(pending, &target, DownloadMode::Check).unwrap(), None);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        std::fs::write(dir.path().join("report (1).txt"), "other").unwrap();
        let renamed = finish_download(download(), &target, DownloadMode::Rename)
            .unwrap()
            .unwrap();
        assert_eq!(Path::new(&renamed), dir.path().join("report (2).txt"));
        assert_eq!(std::fs::read_to_string(renamed).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
        finish_download(download(), &target, DownloadMode::Overwrite).unwrap();
        assert_eq!(std::fs::read_to_string(target).unwrap(), "new");
    }

    #[test]
    fn modes_and_join() {
        assert_eq!(mode_string(Some(0o755), true, false), "drwxr-xr-x");
        assert_eq!(mode_string(Some(0o640), false, false), "-rw-r-----");
        assert_eq!(mode_string(None, false, false), "");
        assert_eq!(join("/", "etc"), "/etc");
        assert_eq!(join("/home/u", "x"), "/home/u/x");
        assert_eq!(parent("/home/u/x"), "/home/u");
        assert_eq!(parent("/x"), "/");
        assert_eq!(parent("x"), ".");
    }
}
