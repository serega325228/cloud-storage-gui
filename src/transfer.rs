use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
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
    identity: Option<(u64, u64)>,
    dropped: bool,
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
        check_parents(&path)?;
        let mut source = Self::from_selection(path)?;
        source.dropped = true;
        Ok(source)
    }

    fn from_selection(path: PathBuf) -> Result<Self> {
        let mut source = Self {
            path,
            name: String::new(),
            size: 0,
            modified: None,
            identity: None,
            dropped: false,
        };
        source.name = basename(&source.path)
            .context(
                "Unsupported name. Use UTF-8, at most 255 bytes, without separators or controls.",
            )?
            .to_owned();
        let (file, meta) = readable_file(&source.path)
            .map_err(|error| anyhow::anyhow!("{}: {error}", source.name))?;
        ensure!(
            i64::try_from(meta.len()).is_ok(),
            "{}: File is too large.",
            source.name
        );
        source.size = meta.len();
        source.identity = Some(identity(&file, &meta)?);
        source.modified = meta.modified().ok();
        Ok(source)
    }

    pub(crate) fn recheck(&self) -> Result<fs::File> {
        if self.dropped {
            check_parents(&self.path)?;
        }
        let (file, meta) = readable_file(&self.path)?;
        ensure!(
            Some(identity(&file, &meta)?) == self.identity
                && meta.len() == self.size
                && meta.modified().ok() == self.modified,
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

#[cfg(unix)]
fn identity(_: &fs::File, meta: &fs::Metadata) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn identity(file: &fs::File, _: &fs::Metadata) -> Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the file owns a live handle and info is writable throughout.
    ensure!(
        unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0,
        "Cannot verify the selected item."
    );
    Ok((
        info.dwVolumeSerialNumber.into(),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

fn reject_link(meta: &fs::Metadata) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "Links and reparse points cannot be uploaded."
        );
    }
    ensure!(
        !meta.is_symlink(),
        "Links, including broken links, cannot be uploaded."
    );
    Ok(())
}

fn inspect(path: &Path) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path).context("Item is missing or inaccessible.")?;
    reject_link(&meta)?;
    Ok(meta)
}

fn check_parents(path: &Path) -> Result<()> {
    use std::path::Component;
    ensure!(
        path.is_absolute(),
        "Only absolute local selections are supported."
    );
    let mut current = PathBuf::new();
    for component in path
        .parent()
        .context("Choose an item, not a drive.")?
        .components()
    {
        ensure!(
            !matches!(component, Component::ParentDir),
            "Invalid path component."
        );
        current.push(component);
        if matches!(component, Component::Normal(_)) {
            inspect(&current)?;
        }
    }
    Ok(())
}

fn readable_file(path: &Path) -> Result<(fs::File, fs::Metadata)> {
    let meta = inspect(path)?;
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
    reject_link(&opened)?;
    ensure!(opened.is_file(), "Choose a regular file.");
    Ok((file, opened))
}

pub(crate) enum Local {
    File(Source),
    Folder { path: PathBuf, id: (u64, u64) },
}

impl Local {
    pub fn name(&self) -> &str {
        match self {
            Self::File(source) => &source.name,
            Self::Folder { path, .. } => basename(path).expect("validated folder"),
        }
    }

    pub fn recheck(&self) -> Result<()> {
        match self {
            Self::File(source) => {
                source.recheck()?;
            }
            Self::Folder { path, id } => {
                check_parents(path)?;
                ensure!(
                    folder_identity(path)? == *id,
                    "Folder changed. Drop it again."
                );
            }
        }
        Ok(())
    }
}

fn folder_identity(path: &Path) -> Result<(u64, u64)> {
    ensure!(inspect(path)?.is_dir(), "Folder changed.");
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x02200000); // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
    }
    let file = options.open(path).context("Cannot open folder.")?;
    let meta = file.metadata().context("Cannot inspect folder.")?;
    reject_link(&meta)?;
    ensure!(meta.is_dir(), "Folder changed.");
    identity(&file, &meta)
}

pub(crate) struct TreeEntry {
    pub parent: Option<usize>,
    pub local: Local,
}

#[derive(Default)]
pub(crate) struct Tree {
    pub entries: Vec<TreeEntry>,
    pub rejected: Vec<String>,
    visited: usize,
}

impl Tree {
    pub fn single(source: Source) -> Self {
        Self {
            entries: vec![TreeEntry {
                parent: None,
                local: Local::File(source),
            }],
            ..Self::default()
        }
    }

    fn visit(
        &mut self,
        path: PathBuf,
        parent: Option<usize>,
        depth: usize,
        stop: &AtomicBool,
    ) -> Result<()> {
        ensure!(!stop.load(Ordering::Relaxed), "Upload review canceled.");
        self.visited += 1;
        ensure!(
            self.visited <= 10_000 && depth <= 64 && path.as_os_str().len() <= 8192,
            "Drop smaller groups of up to 10,000 items with shorter paths and at most 64 levels."
        );
        let name = basename(&path);
        let prepare = || -> Result<_> {
            name.context(
                "Unsupported name. Use UTF-8, at most 255 bytes, without separators or controls.",
            )?;
            check_parents(&path)?;
            if inspect(&path)?.is_dir() {
                let id = folder_identity(&path)?;
                let children = fs::read_dir(&path).context("Cannot read folder.")?;
                Ok(Some((id, children)))
            } else {
                Ok(None)
            }
        };
        match prepare() {
            Ok(Some((id, children))) => {
                let index = self.entries.len();
                self.entries.push(TreeEntry {
                    parent,
                    local: Local::Folder { path, id },
                });
                for child in children {
                    match child {
                        Ok(child) => self.visit(child.path(), Some(index), depth + 1, stop)?,
                        Err(_) => {
                            self.rejected.push(format!(
                                "{}: Cannot read all entries.",
                                self.entries[index].local.name()
                            ));
                            break;
                        }
                    }
                }
                self.entries[index].local.recheck()?;
            }
            Ok(None) => match Source::dropped(path) {
                Ok(source) => self.entries.push(TreeEntry {
                    parent,
                    local: Local::File(source),
                }),
                Err(error) => self.rejected.push(error.to_string()),
            },
            Err(error) => self
                .rejected
                .push(format!("{}: {error}", name.unwrap_or("Dropped item"))),
        }
        Ok(())
    }
}

pub(crate) fn validate_drop(paths: Vec<PathBuf>, stop: &AtomicBool) -> Result<Tree> {
    use std::collections::HashSet;
    ensure!(paths.len() <= 10_000, "Drop up to 10,000 items at a time.");
    let mut roots = HashSet::with_capacity(paths.len());
    let mut unique = Vec::with_capacity(paths.len());
    let mut tree = Tree::default();
    for path in &paths {
        ensure!(!stop.load(Ordering::Relaxed), "Upload review canceled.");
        if roots.insert(path.as_path()) {
            unique.push(path);
        } else {
            tree.rejected.push(format!(
                "{}: Duplicate path.",
                basename(path).unwrap_or("Dropped item")
            ));
        }
    }
    // Visit each selected root once, regardless of which order the OS used.
    for path in unique {
        if !path.ancestors().skip(1).any(|p| roots.contains(p)) {
            tree.visit(path.clone(), None, 1, stop)?;
        }
    }
    Ok(tree)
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
        fs::create_dir(folder.join("empty"))?;
        let tree = validate_drop(
            vec![
                first.clone(),
                first.clone(),
                second.clone(),
                folder,
                root.join("missing"),
            ],
            &AtomicBool::new(false),
        )?;
        assert_eq!(tree.entries.len(), 4);
        assert!(matches!(&tree.entries[0].local, Local::File(source) if source.size == 0));
        assert_eq!(tree.entries[1].local.name(), "folder");
        assert!(tree.entries[2..].iter().all(|e| e.parent == Some(1)));
        assert!(tree.entries.iter().any(|e| e.local.name() == "empty"));
        assert!(tree.entries.iter().any(
            |e| matches!(&e.local, Local::File(s) if s.size == 3 && s.name == "two words ü.txt")
        ));
        assert_eq!(tree.rejected.len(), 2);
        assert!(tree.rejected[0].contains("Duplicate"));
        assert!(tree.rejected[1].starts_with("missing:"));
        assert!(
            !tree
                .rejected
                .join("")
                .contains(root.to_string_lossy().as_ref())
        );
        drop(tree);
        assert_eq!(fs::metadata(first)?.len(), 0);
        assert_eq!(fs::read(second)?, b"abc");
        Ok(())
    }

    #[test]
    fn empty_roots_are_distinct_and_scan_can_be_canceled() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let roots = vec![dir.path().join("one/data"), dir.path().join("two/data")];
        for path in &roots {
            fs::create_dir_all(path)?;
        }
        let tree = validate_drop(roots.clone(), &AtomicBool::new(false))?;
        assert_eq!(tree.entries.len(), 2);
        assert!(
            tree.entries
                .iter()
                .all(|e| e.parent.is_none() && e.local.name() == "data")
        );
        assert!(validate_drop(roots, &AtomicBool::new(true)).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn skips_directory_loops_and_rejects_replaced_ancestors() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("data");
        fs::create_dir(&folder)?;
        fs::write(folder.join("file"), b"a")?;
        symlink(&folder, folder.join("loop"))?;
        let tree = validate_drop(vec![folder.clone()], &AtomicBool::new(false))?;
        assert_eq!(tree.entries.len(), 2);
        assert_eq!(tree.rejected.len(), 1);
        let moved = dir.path().join("moved");
        fs::rename(&folder, &moved)?;
        symlink(&moved, &folder)?;
        assert!(tree.entries.iter().all(|e| e.local.recheck().is_err()));
        Ok(())
    }

    #[test]
    fn same_length_and_timestamp_do_not_hide_replacement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("file");
        fs::write(&path, b"abc")?;
        let source = Source::dropped(path.clone())?;
        let modified = fs::metadata(&path)?.modified()?;
        fs::rename(&path, dir.path().join("previous"))?;
        fs::write(&path, b"xyz")?;
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(modified)?;
        assert!(source.recheck().is_err());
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

    #[cfg(windows)]
    #[test]
    fn junction_does_not_import_its_target() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("outside");
        let root = dir.path().join("selected");
        fs::create_dir(&target)?;
        fs::create_dir(&root)?;
        fs::write(target.join("private"), b"outside")?;
        let link = root.join("junction");
        let status = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .status()?;
        assert!(status.success());
        let tree = validate_drop(vec![root], &AtomicBool::new(false))?;
        assert_eq!(tree.entries.len(), 1);
        assert!(tree.rejected[0].contains("reparse"));
        fs::remove_dir(link)?;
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
        let tree = validate_drop(
            vec![link, file, broken, socket, invalid, control],
            &AtomicBool::new(false),
        )?;
        assert_eq!(tree.entries.len(), 1);
        assert_eq!(tree.entries[0].local.name(), "file");
        let errors = tree.rejected;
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
