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
    modified: Option<std::time::SystemTime>,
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
        selection.map(Self::from_selection).transpose()
    }

    pub(crate) fn dropped(path: PathBuf) -> Result<Self> {
        // Mobile Sources own temporary picker copies and delete them on drop.
        ensure!(
            !cfg!(any(target_os = "android", target_os = "ios")),
            "Use the file picker on mobile."
        );
        Self::from_selection(path)
    }

    fn from_selection(path: PathBuf) -> Result<Self> {
        let mut source = Self {
            path,
            name: String::new(),
            size: 0,
            modified: None,
        };
        source.name = basename(&source.path)
            .context(
                "Unsupported name. Use UTF-8, at most 255 bytes, without separators or controls.",
            )?
            .to_owned();
        let (_, meta) = readable_file(&source.path)
            .map_err(|error| anyhow::anyhow!("{}: {error}", source.name))?;
        ensure!(
            i64::try_from(meta.len()).is_ok(),
            "{}: File is too large.",
            source.name
        );
        source.size = meta.len();
        source.modified = meta.modified().ok();
        Ok(source)
    }

    pub(crate) fn recheck(&self) -> Result<fs::File> {
        let (file, meta) = readable_file(&self.path)?;
        ensure!(
            meta.len() == self.size && meta.modified().ok() == self.modified,
            "The selected file changed. Choose it again."
        );
        Ok(file)
    }
}

fn basename(path: &Path) -> Option<&str> {
    path.file_name()?.to_str().filter(|name| {
        !name.trim().is_empty()
            && name.len() <= 255
            && !name.contains(['/', '\\'])
            && !name.chars().any(char::is_control)
    })
}

fn readable_file(path: &Path) -> Result<(fs::File, fs::Metadata)> {
    let meta = fs::symlink_metadata(path).context("File is missing or inaccessible.")?;
    ensure!(
        !meta.is_symlink(),
        "Links, including broken links, cannot be uploaded."
    );
    ensure!(!meta.is_dir(), "Folders cannot be uploaded.");
    ensure!(meta.is_file(), "Special files cannot be uploaded.");
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path).context("Cannot read this file.")?;
    let opened = file.metadata().context("Cannot inspect this file.")?;
    ensure!(opened.is_file(), "Choose a regular file.");
    Ok((file, opened))
}

pub(crate) fn validate_drop(paths: Vec<PathBuf>) -> (Vec<Source>, Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    let mut sources = Vec::new();
    let mut errors = Vec::new();
    for path in paths {
        if !seen.insert(path.clone()) {
            let name = basename(&path).unwrap_or("Dropped item");
            errors.push(format!("{name}: Duplicate path."));
            continue;
        }
        match Source::dropped(path) {
            Ok(source) => sources.push(source),
            Err(error) => errors.push(error.to_string()),
        }
    }
    (sources, errors)
}

#[cfg(all(test, not(any(target_os = "android", target_os = "ios"))))]
mod drop_tests {
    use super::*;

    #[test]
    fn mixed_drop_keeps_distinct_files_and_reports_only_basenames() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let folder = root.join("folder");
        fs::create_dir(&folder)?;
        let first = root.join("two words ü.txt");
        let second = folder.join("two words ü.txt");
        fs::write(&first, [])?;
        fs::write(&second, b"abc")?;
        let (sources, errors) = validate_drop(vec![
            first.clone(),
            first.clone(),
            folder,
            root.join("missing"),
            second.clone(),
        ]);
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].name, "two words ü.txt");
        assert_eq!(sources[0].size, 0);
        assert_eq!(sources[1].size, 3);
        assert_eq!(errors.len(), 3);
        assert!(errors[0].contains("Duplicate"));
        assert!(errors[1].contains("Folders"));
        assert!(errors[2].starts_with("missing:"));
        assert!(!errors.join("").contains(root.to_string_lossy().as_ref()));
        drop(sources);
        assert_eq!(fs::metadata(first)?.len(), 0);
        assert_eq!(fs::read(second)?, b"abc");
        Ok(())
    }

    #[test]
    fn upload_rechecks_size_and_existence() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("file");
        fs::write(&path, b"abc")?;
        let source = Source::dropped(path.clone())?;
        source.recheck()?;
        fs::write(&path, b"abcd")?;
        assert!(source.recheck().is_err());
        fs::remove_file(path)?;
        assert!(source.recheck().is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_special_files_links_and_unsafe_names() -> Result<()> {
        use std::os::unix::{ffi::OsStrExt, fs::symlink, net::UnixListener};

        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let file = root.join("file");
        fs::write(&file, [])?;
        let link = root.join("link");
        symlink(&file, &link)?;
        let broken = root.join("broken");
        symlink(root.join("absent"), &broken)?;
        let socket = root.join("socket");
        let _listener = UnixListener::bind(&socket)?;
        let invalid = root.join(std::ffi::OsStr::from_bytes(b"bad\xff"));
        let control = root.join("bad\nname");
        fs::write(&invalid, [])?;
        fs::write(&control, [])?;
        let (sources, errors) = validate_drop(vec![link, file, broken, socket, invalid, control]);
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].name, "file");
        assert_eq!(errors.len(), 5);
        assert!(errors[0].contains("Links") && errors[1].contains("Links"));
        assert!(errors[2].contains("Special"));
        assert!(!errors.join("").contains('\n'));
        Ok(())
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
            Self::Upload(node, source) => api.upload(node, source.recheck()?, progress),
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
