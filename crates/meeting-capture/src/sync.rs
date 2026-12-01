//! inv.audio-local: meeting audio never leaves the machine; only Markdown exports are uploaded.
//!
//! Every upload goes through `ensure_exportable`, which accepts nothing but a
//! `.md` file, so no code path can hand audio or the database to the
//! uploader. Uploads run on a background thread and never block capture.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};

use crate::store::Store;

pub trait Uploader: Send + Sync {
    fn upload(&self, path: &Path) -> Result<()>;
}

/// Only Markdown exports may be uploaded (inv.audio-local).
pub fn ensure_exportable(path: &Path) -> Result<()> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("md") => Ok(()),
        _ => bail!("refusing to upload {}: only Markdown exports leave this machine", path.display()),
    }
}

/// Upload every exported, not yet synced meeting. Returns how many were
/// uploaded; failures stay pending for the next attempt.
pub fn sync_pending(store: &Store, uploader: &dyn Uploader) -> usize {
    // One run at a time: two overlapping runs would both see a meeting as
    // pending and upload it twice.
    static RUN: Mutex<()> = Mutex::new(());
    let _run = RUN.lock().unwrap_or_else(|e| e.into_inner());
    let pending = match store.pending_sync() {
        Ok(p) => p,
        Err(e) => {
            log::warn!("cannot read pending uploads: {e:#}");
            return 0;
        }
    };
    let mut done = 0;
    for m in pending {
        let Some(path) = m.export_path.as_deref().map(Path::new) else { continue };
        let res = ensure_exportable(path).and_then(|_| uploader.upload(path));
        match res {
            Ok(()) => match store.mark_synced(&m.id, m.export_rev) {
                Ok(true) => done += 1,
                Ok(false) => log::info!("{} changed during its upload; it stays pending", path.display()),
                Err(e) => log::warn!("uploaded {} but could not mark it synced: {e:#}", path.display()),
            },
            Err(e) => log::warn!("upload of {} failed, will retry on the next start: {e:#}", path.display()),
        }
    }
    done
}

/// Run `sync_pending` on a background thread.
pub fn sync_in_background(store: Arc<Store>, uploader: Arc<dyn Uploader>) -> std::thread::JoinHandle<usize> {
    std::thread::spawn(move || sync_pending(&store, uploader.as_ref()))
}

/// Lock shared by every process that uploads from this export folder
/// (voice-runtime, `voxkite-meeting mcp`, the CLI). The `RUN` mutex in
/// `sync_pending` covers one process only; without this lock two processes
/// could both find no file on Drive and both create it. Released when the
/// returned file is dropped, or by the OS if the process dies.
fn lock_exports(export: &Path) -> Result<std::fs::File> {
    let dir = export.parent().context("export path has no folder")?;
    let lock = dir.join(".drive-sync.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock)
        .with_context(|| format!("cannot open {}", lock.display()))?;
    file.lock().with_context(|| format!("cannot lock {}", lock.display()))?;
    Ok(file)
}

/// Google Drive through the `gws` CLI: uploads into a folder (default
/// "VoxKite") of the account in `VOXKITE_DRIVE_ACCOUNT`, or gws's default.
pub struct GwsDrive {
    pub account: Option<String>,
    pub folder: String,
}

impl GwsDrive {
    pub fn from_env() -> Self {
        Self {
            account: std::env::var("VOXKITE_DRIVE_ACCOUNT").ok().filter(|s| !s.is_empty()),
            folder: std::env::var("VOXKITE_DRIVE_FOLDER").unwrap_or_else(|_| "VoxKite".into()),
        }
    }

    fn gws(&self, args: &[&str]) -> Result<serde_json::Value> {
        let mut cmd = Command::new("gws");
        cmd.args(args);
        if let Some(a) = &self.account {
            cmd.env("GOOGLE_WORKSPACE_CLI_ACCOUNT", a);
        }
        let out = cmd.output().context("cannot run gws (Google Workspace CLI)")?;
        if !out.status.success() {
            bail!("gws {} failed: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim());
        }
        serde_json::from_slice(&out.stdout).context("gws returned non-JSON output")
    }

    fn folder_id(&self) -> Result<String> {
        let name = self.folder.replace('\'', "\\'");
        let q = format!("name = '{name}' and mimeType = 'application/vnd.google-apps.folder' and trashed = false and 'root' in parents");
        let params = serde_json::json!({ "q": q, "fields": "files(id)" }).to_string();
        let found = self.gws(&["drive", "files", "list", "--params", &params])?;
        if let Some(id) = found["files"][0]["id"].as_str() {
            return Ok(id.to_string());
        }
        let body = serde_json::json!({ "name": self.folder, "mimeType": "application/vnd.google-apps.folder" }).to_string();
        let created = self.gws(&["drive", "files", "create", "--json", &body])?;
        created["id"].as_str().map(str::to_string).context("gws did not return the new folder id")
    }
}

impl Uploader for GwsDrive {
    fn upload(&self, path: &Path) -> Result<()> {
        ensure_exportable(path)?;
        let parent = self.folder_id()?;
        let p = path.to_str().context("export path is not UTF-8")?;
        // Held until this upload returns: the lookup and the create below are
        // two requests, and another process must not run them in between.
        let _exports = lock_exports(path)?;
        // Upsert by name. Export names are unique locally, so a file of the same
        // name in the folder is this export: either uploaded by a run that died
        // before marking it synced, or an older version (the summary was
        // remade). Its content is replaced; a second copy is never created.
        let name = path.file_name().and_then(|n| n.to_str()).context("export path has no file name")?;
        let q = format!("name = '{}' and '{parent}' in parents and trashed = false", name.replace('\'', "\\'"));
        let params = serde_json::json!({ "q": q, "fields": "files(id)" }).to_string();
        if let Some(id) = self.gws(&["drive", "files", "list", "--params", &params])?["files"][0]["id"].as_str() {
            let params = serde_json::json!({ "fileId": id }).to_string();
            self.gws(&["drive", "files", "update", "--params", &params, "--upload", p])?;
            return Ok(());
        }
        self.gws(&["drive", "+upload", p, "--parent", &parent])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_uploader_waits_for_the_export_folder_lock() {
        let dir = tempfile::tempdir().unwrap();
        let export = dir.path().join("2026-12-01 Sync.md");
        let held = lock_exports(&export).unwrap();
        // What another process does: open the same lock file on its own.
        let other = std::fs::File::open(dir.path().join(".drive-sync.lock")).unwrap();
        assert!(other.try_lock().is_err(), "the lock must exclude a second holder");
        drop(held);
        assert!(other.try_lock().is_ok(), "the lock must be free once the upload ends");
    }

    #[test]
    fn audio_and_database_files_are_refused() {
        for p in ["/tmp/a.wav", "/tmp/meetings.db", "/tmp/noext"] {
            assert!(ensure_exportable(Path::new(p)).is_err(), "{p} must be refused");
        }
        assert!(ensure_exportable(Path::new("/tmp/2026-11-29 Sync.md")).is_ok());
    }
}
