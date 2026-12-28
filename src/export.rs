//! Delayed Explorer downloads. Only the authenticated worker touches the API;
//! shell objects retain the private spool independently of the drag loop.
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, ensure};
use uuid::Uuid;

use crate::api::Node;
#[cfg(windows)]
use crate::{Display, Entry, api::Client, presentation::size};
#[cfg(windows)]
use std::{
    sync::{Arc, atomic::Ordering},
    time::Instant,
};

const CHANGED: &str = "The selection changed. Refresh and drag again.";
#[cfg(windows)]
const CANCELLED: &str = "Export cancelled";
#[cfg(windows)]
const SPACE: &str = "Not enough local space to prepare the export";
const LIMIT: usize = 100_000;

#[cfg(windows)]
pub(crate) struct Staged {
    pub paths: Vec<PathBuf>,
    _spool: Arc<Spool>,
}

#[cfg(windows)]
struct Selected {
    id: String,
    parent: String,
    name: String,
    folder: bool,
    owned: bool,
    complete: bool,
    bytes: Option<u64>,
}

#[cfg(windows)]
pub(crate) struct Export {
    user: String,
    selected: Vec<Selected>,
    prepared: Option<(Tree, Arc<Spool>)>,
    started: SystemTime,
    verified: bool,
    failed: bool,
}

#[cfg(windows)]
impl Export {
    pub(crate) fn new(user: String, items: Vec<Entry>) -> Self {
        let selected = items
            .into_iter()
            .map(|item| Selected {
                id: item.id.to_string(),
                parent: item.parent_id.to_string(),
                name: item.name.to_string(),
                folder: item.folder,
                owned: item.owned,
                complete: item.complete,
                bytes: item.byte_size.parse().ok(),
            })
            .collect();
        Self {
            user,
            selected,
            prepared: None,
            started: SystemTime::now(),
            verified: false,
            failed: false,
        }
    }

    pub(crate) fn fetch(
        &mut self,
        api: &mut Client,
        user: &str,
        index: Option<usize>,
        display: &Display,
    ) -> Result<Arc<Staged>> {
        ensure!(!self.failed, "Export stopped. Drag again to retry.");
        // A failed request (including a cancelled partial download) invalidates
        // the entire batch, even if the shell subsequently asks for more data.
        self.failed = true;
        let result = self.stage(api, user, index, display).map_err(export_error);
        self.failed = result.is_err();
        if self.failed {
            self.prepared = None;
        }
        result
    }

    fn stage(
        &mut self,
        api: &mut Client,
        user: &str,
        index: Option<usize>,
        display: &Display,
    ) -> Result<Arc<Staged>> {
        ensure!(!user.is_empty() && user == self.user, CHANGED);
        let active = || ensure_active(display);
        active()?;
        if self.prepared.is_none() {
            display.message("Checking the selected files and folders…");
            let mut tree = Tree::read(api, user, &self.selected, active)?;
            let spool = Arc::new(Spool::new().context("Cannot create a private export folder")?);
            tree.layout(&spool.data())?;
            self.prepared = Some((tree, spool));
        }
        let (tree, spool) = self.prepared.as_mut().unwrap();
        let roots = match index {
            Some(i) => std::slice::from_ref(tree.selection.get(i).context(CHANGED)?),
            None => &tree.roots,
        };
        let paths = roots.iter().map(|&i| tree.items[i].path.clone()).collect();
        let mut order = roots.to_vec();
        let mut total = 0u64;
        let mut cursor = 0;
        while cursor < order.len() {
            let item = &tree.items[order[cursor]];
            order.extend_from_slice(&item.children);
            if !item.staged {
                total = total
                    .checked_add(item.node.size.unwrap_or(0))
                    .context(SPACE)?;
            }
            cursor += 1;
        }
        if order.iter().any(|&i| !tree.items[i].staged) {
            // An indexed request can refer to an explicitly marked descendant.
            // Create its ancestors, but do not download its siblings.
            if let Some(&first) = roots.first() {
                let mut ancestors = Vec::new();
                let mut parent = tree.items[first].parent;
                while let Some(i) = parent {
                    ancestors.push(i);
                    parent = tree.items[i].parent;
                }
                for i in ancestors.into_iter().rev() {
                    tree.items[i].directory()?;
                }
            }
            ensure!(platform::available(&spool.data())? >= total, SPACE);
            let mut done = 0;
            let mut last = None::<Instant>;
            for &i in &order {
                active()?;
                let item = &mut tree.items[i];
                if item.staged {
                    continue;
                }
                if let Some(bytes) = item.node.size {
                    // Never let download's resume mode reuse another file (e.g.
                    // an NTFS 8.3 alias that also names an earlier sibling).
                    File::create_new(&item.path)
                        .context("Cannot create a unique local file for the export")?;
                    let complete = api.download(&item.node, &item.path, |offset, _| {
                        if last.is_none_or(|t| t.elapsed() >= Duration::from_millis(150)) {
                            display.message(format!(
                                "Preparing export: {} of {}",
                                size(done + offset),
                                size(total)
                            ));
                            last = Some(Instant::now());
                        }
                        !display.paused.load(Ordering::Relaxed)
                    })?;
                    ensure!(complete, CANCELLED);
                    done += bytes;
                    item.staged = true;
                } else {
                    item.directory()?;
                }
            }
            tree.check(api, roots, &order, active)?;
        }
        active()?;
        Ok(Arc::new(Staged {
            paths,
            _spool: Arc::clone(spool),
        }))
    }

    pub(crate) fn removable(&self) -> bool {
        !self.failed
            && self.prepared.as_ref().is_some_and(|(tree, _)| {
                tree.items
                    .iter()
                    .all(|item| item.staged && item.node.owner_id == self.user)
            })
    }

    pub(crate) fn verify_destination(&mut self, destination: &Path) -> Result<()> {
        let (tree, spool) = self.prepared.as_ref().context(CHANGED)?;
        tree.verify_copies(&spool.data(), destination, self.started)
            .map_err(|_| anyhow::anyhow!("Could not verify every new copy. Check for skipped, renamed or incomplete items. Cloud originals kept."))?;
        self.verified = true;
        Ok(())
    }

    pub(crate) fn remove(&mut self, api: &mut Client, user: &str) -> Result<()> {
        ensure!(
            self.verified && self.removable() && self.user == user,
            "This export is copy-only"
        );
        self.failed = true;
        let (tree, _) = self.prepared.take().unwrap();
        // Check the whole snapshot before the first write. Never expand the
        // deletion set with the results of a fresh listing. The server rejects
        // nonempty folders, including children added after this check.
        tree.check(api, &tree.roots, &tree.order, || Ok(()))
            .map_err(export_error)?;
        for &i in tree.order.iter().rev() {
            let old = &tree.items[i].node;
            let current = api.details(&old.id).map_err(export_error)?;
            ensure!(same(old, &current) && current.owner_id == user, CHANGED);
            api.delete(&old.id)
                .context("Removal stopped. Refresh to see which originals remain.")?;
        }
        Ok(())
    }
}

#[cfg(windows)]
fn ensure_active(display: &Display) -> Result<()> {
    ensure!(!display.paused.load(Ordering::Relaxed), CANCELLED);
    Ok(())
}

#[cfg(windows)]
fn export_error(error: anyhow::Error) -> anyhow::Error {
    if Client::status(&error).is_some_and(|s| matches!(s.as_u16(), 403 | 404)) {
        error.context("An item was removed or you no longer have access to it")
    } else if error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::StorageFull)
    {
        error.context(SPACE)
    } else {
        error
    }
}

// A completed file's content is immutable on this API. Names and parents
// can change. Index state, owner display names and folder totals are derived.
fn same(a: &Node, b: &Node) -> bool {
    a.id == b.id
        && a.owner_id == b.owner_id
        && a.parent_id == b.parent_id
        && a.name == b.name
        && a.kind == b.kind
        && a.complete == b.complete
        && a.size == b.size
        && a.created_at == b.created_at
}

struct Item {
    node: Node,
    parent: Option<usize>,
    children: Vec<usize>,
    path: PathBuf,
    #[cfg(windows)]
    staged: bool,
}

#[cfg(windows)]
impl Item {
    fn directory(&mut self) -> Result<()> {
        if !self.staged {
            fs::create_dir(&self.path)
                .context("Cannot create a unique local folder for the export")?;
            self.staged = true;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Tree {
    items: Vec<Item>,
    ids: HashMap<String, usize>,
    #[cfg(windows)]
    selection: Vec<usize>,
    roots: Vec<usize>,
    order: Vec<usize>,
}

impl Tree {
    #[cfg(windows)]
    fn read(
        api: &mut Client,
        user: &str,
        selected: &[Selected],
        active: impl Fn() -> Result<()>,
    ) -> Result<Self> {
        ensure!(
            !selected.is_empty() && selected.len() <= LIMIT,
            "Choose between 1 and 100,000 items"
        );
        let mut tree = Self::default();
        for item in selected {
            active()?;
            ensure!(item.complete, "Wait for the selected uploads to finish");
            let node = api.details(&item.id)?;
            ensure!(
                node.id == item.id
                    && node.name == item.name
                    && (node.owner_id == user) == item.owned
                    && node.parent_id.as_deref().unwrap_or_default() == item.parent
                    && (node.kind == "folder") == item.folder
                    && node.size == item.bytes,
                CHANGED
            );
            let i = tree.insert(node)?;
            tree.selection.push(i);
        }
        let mut i = 0;
        while i < tree.items.len() {
            if tree.items[i].node.kind == "folder" {
                active()?;
                let children = api.list(Some(&tree.items[i].node.id))?;
                tree.attach(i, children)?;
            }
            i += 1;
        }
        Ok(tree)
    }

    fn insert(&mut self, node: Node) -> Result<usize> {
        if let Some(&i) = self.ids.get(&node.id) {
            ensure!(same(&self.items[i].node, &node), CHANGED);
            return Ok(i);
        }
        ensure!(
            node.complete,
            "A file is still uploading. Wait for it to finish."
        );
        ensure!(
            !node.id.is_empty()
                && !node.owner_id.is_empty()
                && matches!(
                    (node.kind.as_str(), node.size),
                    ("folder", None) | ("file", Some(_))
                ),
            CHANGED
        );
        let i = self.items.len();
        ensure!(
            i < LIMIT,
            "Choose a smaller folder or fewer items to export"
        );
        self.ids.insert(node.id.clone(), i);
        self.items.push(Item {
            node,
            parent: None,
            children: Vec::new(),
            path: PathBuf::new(),
            #[cfg(windows)]
            staged: false,
        });
        Ok(i)
    }

    fn attach(&mut self, parent: usize, children: Vec<Node>) -> Result<()> {
        for node in children {
            let folder = &self.items[parent].node;
            ensure!(
                node.parent_id.as_ref() == Some(&folder.id) && node.owner_id == folder.owner_id,
                CHANGED
            );
            let child = self.insert(node)?;
            ensure!(self.items[child].parent.replace(parent).is_none(), CHANGED);
            self.items[parent].children.push(child);
        }
        Ok(())
    }

    fn layout(&mut self, base: &Path) -> Result<()> {
        for (i, item) in self.items.iter().enumerate() {
            if item.parent.is_none() {
                ensure!(
                    !item
                        .node
                        .parent_id
                        .as_ref()
                        .is_some_and(|id| self.ids.contains_key(id)),
                    CHANGED
                );
                self.roots.push(i);
            }
        }
        validate_names(self.roots.iter().map(|&i| self.items[i].node.name.as_str()))?;
        self.order.extend_from_slice(&self.roots);
        let mut cursor = 0;
        while cursor < self.order.len() {
            let i = self.order[cursor];
            let item = &self.items[i];
            let parent = item.parent.map_or(base, |p| self.items[p].path.as_path());
            let path = parent.join(&item.node.name);
            // Legacy shell paths include a terminating NUL. CreateDirectoryW
            // also reserves room for an appended 8.3 file name.
            let limit = if item.node.size.is_none() { 248 } else { 260 };
            ensure!(
                path.to_str()
                    .context("Invalid staging path")?
                    .encode_utf16()
                    .count()
                    < limit,
                "A path is too long for Explorer. Shorten a name or export a smaller subtree."
            );
            validate_names(
                item.children
                    .iter()
                    .map(|&c| self.items[c].node.name.as_str()),
            )?;
            self.order.extend_from_slice(&item.children);
            self.items[i].path = path;
            cursor += 1;
        }
        ensure!(self.order.len() == self.items.len(), CHANGED);
        Ok(())
    }

    #[cfg(windows)]
    fn check(
        &self,
        api: &mut Client,
        roots: &[usize],
        order: &[usize],
        active: impl Fn() -> Result<()>,
    ) -> Result<()> {
        for &i in roots {
            active()?;
            let old = &self.items[i].node;
            ensure!(same(old, &api.details(&old.id)?), CHANGED);
        }
        for &i in order {
            let folder = &self.items[i];
            if folder.node.kind == "folder" {
                active()?;
                let children = api.list(Some(&folder.node.id))?;
                self.check_children(i, &children)?;
            }
        }
        Ok(())
    }

    // Explorer can report COPY/S_OK despite skipping conflicts. Require a
    // separate, newly created tree with matching bytes; fail closed on volumes
    // without reliable creation times. Never follow links within the copy.
    fn verify_copies(&self, base: &Path, destination: &Path, started: SystemTime) -> Result<()> {
        use io::Read;
        let destination = destination.canonicalize()?;
        ensure!(!destination.starts_with(base.canonicalize()?), CHANGED);
        let mut left = vec![0; 64 * 1024];
        let mut right = vec![0; left.len()];
        for &i in &self.order {
            let item = &self.items[i];
            let path = destination.join(item.path.strip_prefix(base)?);
            let folder = item.node.kind == "folder";
            ensure!(plain(&path, folder), CHANGED);
            let metadata = path.metadata()?;
            ensure!(metadata.created()? >= started, CHANGED);
            if folder {
                let mut entries = fs::read_dir(&path)?;
                for _ in &item.children {
                    entries.next().context(CHANGED)??;
                }
                ensure!(entries.next().is_none(), CHANGED);
            } else {
                let mut source = File::open(&item.path)?;
                let mut copy = File::open(path)?;
                let mut remaining = item.node.size.context(CHANGED)?;
                ensure!(
                    metadata.len() == remaining && source.metadata()?.len() == remaining,
                    CHANGED
                );
                while remaining > 0 {
                    let count = remaining.min(left.len() as u64) as usize;
                    source.read_exact(&mut left[..count])?;
                    copy.read_exact(&mut right[..count])?;
                    ensure!(left[..count] == right[..count], CHANGED);
                    remaining -= count as u64;
                }
            }
        }
        Ok(())
    }

    fn check_children(&self, parent: usize, children: &[Node]) -> Result<()> {
        ensure!(self.items[parent].children.len() == children.len(), CHANGED);
        let mut seen = HashSet::with_capacity(children.len());
        for node in children {
            let &i = self.ids.get(&node.id).context(CHANGED)?;
            ensure!(
                seen.insert(i)
                    && self.items[i].parent == Some(parent)
                    && same(&self.items[i].node, node),
                CHANGED
            );
        }
        Ok(())
    }
}

pub(crate) fn validate_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<()> {
    let mut keys = HashSet::new();
    for name in names {
        let invalid = "A name cannot be used in Explorer. Rename it before exporting.";
        ensure!(
            !name.is_empty()
                && !name.ends_with([' ', '.'])
                && name.encode_utf16().count() <= 255
                && !name.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
                && !name.chars().any(char::is_control),
            invalid
        );
        let key = name.to_uppercase();
        let stem = key.split('.').next().unwrap().trim_end_matches(' ');
        let device = matches!(
            stem,
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
        ) || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|s| {
                matches!(
                    s,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            });
        ensure!(!device, invalid);
        ensure!(
            keys.insert(key),
            "Two names conflict in Explorer. Rename an item or export them separately."
        );
    }
    Ok(())
}

const PREFIX: &str = "CloudStorage-export-";

// The lease is outside the returned tree so no cloud name can shadow it.
// A process crash releases the lock, not the marker. Never reclaim a live drag.
struct Spool {
    root: PathBuf,
    lease: Option<File>,
}

impl Spool {
    #[cfg(windows)]
    fn new() -> io::Result<Self> {
        let root = platform::base()?.join(format!("{PREFIX}{}", Uuid::new_v4().simple()));
        platform::private_dir(&root)?;
        let mut spool = Self { root, lease: None };
        let file = File::create_new(spool.root.join("lease"))?;
        file.try_lock()?;
        spool.lease = Some(file);
        fs::create_dir(spool.data())?;
        Ok(spool)
    }

    fn data(&self) -> PathBuf {
        self.root.join("data")
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        if self.lease.is_some() {
            if let Err(e) = fs::remove_dir_all(self.data())
                && e.kind() != io::ErrorKind::NotFound
            {
                return; // A target may still hold an open file. Retry next launch.
            }
            drop(self.lease.take());
            let _ = fs::remove_file(self.root.join("lease"));
        }
        let _ = fs::remove_dir(&self.root);
    }
}

#[cfg(windows)]
pub(crate) fn cleanup() {
    if let Ok(base) = platform::base() {
        reclaim(&base);
    }
}

fn reclaim(base: &Path) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|s| s.strip_prefix(PREFIX)) else {
            continue;
        };
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let root = entry.path();
        let marker = root.join("lease");
        if !plain(&root, true) || !plain(&marker, false) || !plain(&root.join("data"), true) {
            continue;
        }
        let Ok(file) = File::options().read(true).write(true).open(marker) else {
            continue;
        };
        if file.try_lock().is_ok() {
            drop(Spool {
                root,
                lease: Some(file),
            });
        }
    }
}

fn plain(path: &Path, directory: bool) -> bool {
    let Ok(meta) = path.symlink_metadata() else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
        {
            return false;
        }
    }
    if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        ffi::OsString,
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            fs::OpenOptionsExt,
            io::AsRawHandle,
        },
        ptr::null_mut,
    };
    use windows_sys::{
        Win32::{
            Foundation::LocalFree,
            Security::{
                Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                },
                SECURITY_ATTRIBUTES,
            },
            Storage::FileSystem::{
                CreateDirectoryW, FILE_FLAG_BACKUP_SEMANTICS, GetDiskFreeSpaceExW,
                GetVolumeInformationByHandleW,
            },
            System::{Com::CoTaskMemFree, SystemServices::FILE_PERSISTENT_ACLS},
            UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath},
        },
        core::w,
    };

    pub(super) fn base() -> io::Result<PathBuf> {
        // Use the OS user's profile, not an inherited TEMP environment value.
        let mut raw = null_mut();
        unsafe {
            let hr = SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, null_mut(), &mut raw);
            let result = if hr < 0 {
                Err(io::Error::other("Local application data unavailable"))
            } else {
                let mut len = 0;
                while *raw.add(len) != 0 {
                    len += 1;
                }
                Ok(PathBuf::from(OsString::from_wide(
                    std::slice::from_raw_parts(raw, len),
                )))
            };
            CoTaskMemFree(raw.cast());
            result
        }
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain([0]).collect()
    }

    pub(super) fn private_dir(path: &Path) -> io::Result<()> {
        let parent = File::options()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path.parent().unwrap())?;
        let mut flags = 0;
        let mut descriptor = null_mut();
        let path = wide(path);
        unsafe {
            if GetVolumeInformationByHandleW(
                parent.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                &mut flags,
                null_mut(),
                0,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            if flags & FILE_PERSISTENT_ACLS == 0 {
                return Err(io::Error::other(
                    "Local storage does not support private folders",
                ));
            }
            // Protected DACL: owner-only full access, inherited by files and folders.
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:P(A;OICI;FA;;;OW)"),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let attrs = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            };
            let created = CreateDirectoryW(path.as_ptr(), &attrs);
            let error = (created == 0).then(io::Error::last_os_error);
            LocalFree(descriptor);
            error.map_or(Ok(()), Err)
        }
    }

    pub(super) fn available(path: &Path) -> io::Result<u64> {
        let mut bytes = 0;
        if unsafe { GetDiskFreeSpaceExW(wide(path).as_ptr(), &mut bytes, null_mut(), null_mut()) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, parent: Option<&str>, name: &str, size: Option<u64>) -> Node {
        Node {
            id: id.into(),
            parent_id: parent.map(str::to_owned),
            name: name.into(),
            size,
            owner_id: "owner".into(),
            owner_username: None,
            kind: if size.is_some() { "file" } else { "folder" }.into(),
            folder_size_bytes: None,
            complete: true,
            created_at: "2026-01-02T03:04:05Z".into(),
            index_status: "disabled".into(),
            index_method: None,
            index_error: None,
        }
    }

    #[test]
    fn rejects_windows_aliases_and_escape_components() {
        for name in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "c:relative",
            "a:b",
            "a\0b",
            "a\nb",
            "*",
            "x.",
            "x ",
            "CON.txt",
            "NUL .txt",
            "Aux",
            "lPt².png",
            "com9",
            "conout$",
        ] {
            assert!(validate_names([name]).is_err(), "{name:?}");
        }
        assert!(validate_names(["Résumé.doc", "RÉSUMÉ.DOC"]).is_err());
        assert!(validate_names([format!("{}a", "文".repeat(255)).as_str()]).is_err());
        validate_names([".gitignore", "auxiliary", "com10", "文.txt"]).unwrap();
    }

    #[test]
    fn overlapping_selection_keeps_empty_folders_and_distinct_paths() {
        let mut tree = Tree::default();
        let file = node("f", Some("d"), "file", Some(0));
        let f = tree.insert(file.clone()).unwrap();
        let root = tree.insert(node("r", None, "root", None)).unwrap();
        tree.attach(
            root,
            vec![
                node("d", Some("r"), "dir", None),
                node("e", Some("r"), "empty", None),
                node("s", Some("r"), "file", Some(7)),
            ],
        )
        .unwrap();
        tree.attach(tree.ids["d"], vec![file]).unwrap();
        let base = Path::new("base");
        tree.layout(base).unwrap();
        assert_eq!(tree.roots, [root]);
        assert_eq!(tree.items[f].path, base.join("root/dir/file"));
        assert_eq!(tree.items[tree.ids["e"]].path, base.join("root/empty"));
        assert_eq!(tree.items[tree.ids["s"]].path, base.join("root/file"));
        assert_eq!(tree.order.last(), Some(&f));
    }

    #[test]
    fn removal_requires_new_complete_local_files_and_empty_folders() -> Result<()> {
        let stage = tempfile::tempdir()?;
        let dest = tempfile::tempdir()?;
        let mut tree = Tree::default();
        let root = tree.insert(node("r", None, "reports", None))?;
        tree.attach(
            root,
            vec![
                node("f", Some("r"), "note", Some(3)),
                node("e", Some("r"), "empty", None),
            ],
        )?;
        tree.layout(stage.path())?;
        for dir in [stage.path(), dest.path()] {
            fs::create_dir(dir.join("reports"))?;
            fs::write(dir.join("reports/note"), b"abc")?;
        }
        let verify = |dir: &Path, since| tree.verify_copies(stage.path(), dir, since);
        let beginning = SystemTime::UNIX_EPOCH;
        assert!(verify(dest.path(), beginning).is_err());
        fs::create_dir(dest.path().join("reports/empty"))?;
        assert!(verify(stage.path(), beginning).is_err());
        assert!(verify(dest.path(), SystemTime::now() + Duration::from_secs(60)).is_err());
        if dest.path().metadata()?.created().is_ok() {
            verify(dest.path(), beginning)?;
        }
        fs::write(dest.path().join("reports/note"), b"abd")?;
        assert!(verify(dest.path(), beginning).is_err());
        Ok(())
    }

    #[test]
    fn snapshot_rejects_replacement_duplicates_moves_and_new_children() {
        let mut tree = Tree::default();
        let parent = tree.insert(node("r", None, "root", None)).unwrap();
        let a = node("a", Some("r"), "a", Some(0));
        let b = node("b", Some("r"), "b", Some(0));
        tree.attach(parent, vec![a.clone(), b.clone()]).unwrap();
        tree.check_children(parent, &[b.clone(), a.clone()])
            .unwrap();
        assert!(
            tree.check_children(parent, &[b.clone(), b.clone()])
                .is_err()
        );
        let replacement = node("c", Some("r"), "a", Some(0));
        assert!(
            tree.check_children(parent, &[replacement.clone(), b.clone()])
                .is_err()
        );
        assert!(
            tree.check_children(parent, &[a.clone(), b.clone(), replacement])
                .is_err()
        );
        let mut moved = a.clone();
        moved.parent_id = None;
        assert!(tree.check_children(parent, &[moved, b.clone()]).is_err());
        let mut changed = a;
        changed.owner_id = "another".into();
        assert!(tree.check_children(parent, &[changed, b]).is_err());
    }

    #[test]
    fn rejects_incomplete_cyclic_and_long_trees_before_staging() {
        let mut tree = Tree::default();
        let mut pending = node("p", None, "partial", Some(2));
        pending.complete = false;
        assert!(tree.insert(pending).is_err());
        let cycle = node("r", Some("r"), "cycle", None);
        let root = tree.insert(cycle.clone()).unwrap();
        tree.attach(root, vec![cycle]).unwrap();
        assert!(tree.layout(Path::new("base")).is_err());
        let mut tree = Tree::default();
        tree.insert(node("r", None, &"a".repeat(255), Some(1)))
            .unwrap();
        assert!(tree.layout(Path::new("base")).is_err());
    }

    #[test]
    fn restart_reclaims_only_abandoned_spools() {
        let base = tempfile::tempdir().unwrap();
        let root = base
            .path()
            .join(format!("{PREFIX}{}", Uuid::new_v4().simple()));
        fs::create_dir(&root).unwrap();
        let lease = File::create_new(root.join("lease")).unwrap();
        lease.try_lock().unwrap();
        fs::create_dir(root.join("data")).unwrap();
        let private = root.join("data/private");
        fs::write(&private, b"content").unwrap();
        let other = base.path().join(format!("{PREFIX}unrelated"));
        fs::create_dir(&other).unwrap();
        reclaim(base.path());
        assert!(private.exists());
        drop(lease);
        reclaim(base.path());
        assert!(!root.exists());
        assert!(other.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_does_not_follow_links() {
        let base = tempfile::tempdir().unwrap();
        let real = base.path().join("unrelated");
        fs::create_dir_all(real.join("data")).unwrap();
        File::create_new(real.join("lease")).unwrap();
        let link = base
            .path()
            .join(format!("{PREFIX}{}", Uuid::new_v4().simple()));
        std::os::unix::fs::symlink(&real, link).unwrap();
        reclaim(base.path());
        assert!(real.join("data").is_dir());
    }
}
