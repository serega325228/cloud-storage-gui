use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use tempfile::TempDir;

#[cfg(target_os = "android")]
use crate::android as mobile;
#[cfg(target_os = "ios")]
use crate::ios as mobile;
use crate::{
    Display, Panel,
    api::{Client, Node},
    presentation::size,
};

pub struct Source {
    path: PathBuf,
    pub name: String,
    pub size: u64,
}

#[cfg(any(target_os = "android", target_os = "ios"))]
impl Drop for Source {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        if let Some(dir) = self.path.parent() {
            let _ = fs::remove_dir(dir);
        }
    }
}

impl Source {
    pub fn pick(path: String) -> Result<Option<Self>> {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let selection = if path.is_empty() {
            rfd::FileDialog::new()
                .set_title("Choose a file to upload")
                .pick_file()
        } else {
            Some(PathBuf::from(path))
        };
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let selection = {
            drop(path);
            mobile::pick()?
        };
        let Some(path) = selection else {
            return Ok(None);
        };
        let mut source = Self {
            path,
            name: String::new(),
            size: 0,
        };
        let meta = fs::metadata(&source.path).context("Cannot open this file")?;
        ensure!(meta.is_file(), "Choose a regular file, not a folder.");
        source.size = meta.len();
        source.name = source
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .context("Choose a file with a valid UTF-8 name.")?
            .to_owned();
        Ok(Some(source))
    }
}

pub enum Transfer {
    Upload(Node, Source),
    Download {
        node: Node,
        directory: TempDir,
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        destination: PathBuf,
    },
}

impl Transfer {
    pub fn download(node: &Node, path: String) -> Result<Option<Self>> {
        let name = &node.name;
        ensure!(
            Path::new(name)
                .file_name()
                .is_some_and(|s| s == name.as_str())
                && !name.contains(['/', '\\']),
            "Invalid remote file name."
        );
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let (directory, destination) = {
            let dest = if path.is_empty() {
                let Some(dest) = rfd::FileDialog::new()
                    .set_title("Save a copy")
                    .set_file_name(name)
                    .save_file()
                else {
                    return Ok(None);
                };
                dest
            } else {
                let p = PathBuf::from(path);
                if p.is_dir() { p.join(name) } else { p }
            };
            ensure!(
                !dest.try_exists()?,
                "A file with this name exists. Choose a new name."
            );
            let folder = dest
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let temp =
                tempfile::tempdir_in(folder).context("Cannot write to the destination folder")?;
            (temp, dest)
        };
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let directory = {
            drop(path);
            tempfile::tempdir_in(mobile::cache_dir()?)?
        };
        Ok(Some(Self::Download {
            node: node.clone(),
            directory,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            destination,
        }))
    }

    pub fn run(&mut self, api: &mut Client, display: &Display) -> Result<bool> {
        let title = match self {
            Self::Upload(node, _) => format!("Uploading {}", node.name),
            Self::Download { node, .. } => format!("Downloading {}", node.name),
        };
        display.update(move |ui| {
            ui.set_transfer_title(title.into());
            ui.set_progress(0.0);
            ui.set_progress_label("Preparing transfer…".into());
            ui.set_panel(Panel::Transfer);
        });
        let mut last = None::<Instant>;
        let progress = |done: u64, total: u64| {
            if last.is_none_or(|t| t.elapsed() > Duration::from_millis(100)) || done == total {
                last = Some(Instant::now());
                display.update(move |ui| {
                    ui.set_progress(if total == 0 {
                        1.0
                    } else {
                        done as f32 / total as f32
                    });
                    ui.set_progress_label(format!("{} of {}", size(done), size(total)).into());
                });
            }
            !display.paused.load(Ordering::Relaxed)
        };
        match self {
            Self::Upload(node, source) => api.upload(node, &source.path, progress),
            Self::Download {
                node,
                directory,
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                destination,
            } => {
                let path = directory.path().join(&node.name);
                if !api.download(node, &path, progress)? {
                    return Ok(false);
                }
                #[cfg(any(target_os = "android", target_os = "ios"))]
                {
                    mobile::export(&path)
                }
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                {
                    // Publish only after a complete response. Never replace a file
                    // that appeared while this download was in flight.
                    let temp = tempfile::TempPath::try_from_path(path)?;
                    if let Err(error) = temp.persist_noclobber(destination) {
                        let _ = error.path.keep();
                        return Err(error.error)
                            .context("Cannot publish download. Check for an existing file");
                    }
                    Ok(true)
                }
            }
        }
    }
}
