use std::{cell::RefCell, collections::HashMap};

use chrono::{DateTime, Local};
use slint::{Model, ModelRc, SharedString, VecModel};

use crate::{
    Entry, FileMatches, Passage,
    api::{Hit, Node},
};

pub fn model<T: Clone + 'static>(items: impl Iterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items.collect::<Vec<_>>()))
}

pub fn size(bytes: u64) -> String {
    for (power, unit) in [(40, "TiB"), (30, "GiB"), (20, "MiB"), (10, "KiB")] {
        let n = 1u64 << power;
        if bytes >= n {
            return format!("{:.1} {unit}", bytes as f64 / n as f64);
        }
    }
    format!("{bytes} B")
}

pub fn timestamp(raw: &str, format: &str) -> SharedString {
    match DateTime::parse_from_rfc3339(raw) {
        Ok(time) => time.with_timezone(&Local).format(format).to_string().into(),
        Err(_) => raw.into(),
    }
}

pub fn can_index(node: &Node) -> bool {
    node.complete
        && node.index_method.is_some()
        && node
            .size
            .is_some_and(|n| (1..=32 * 1024 * 1024).contains(&n))
        && !matches!(
            node.index_status.as_str(),
            "queued" | "processing" | "pending"
        )
}

pub fn can_preview(node: &Node) -> bool {
    if !node.complete || node.kind != "file" || node.size.is_none() {
        return false;
    }
    let extension = node
        .name
        .rsplit_once('.')
        .map_or(node.name.as_str(), |(_, ext)| ext);
    const TEXT: &[&str] = &[
        "txt",
        "md",
        "markdown",
        "mdx",
        "rst",
        "csv",
        "tsv",
        "json",
        "jsonl",
        "ndjson",
        "yaml",
        "yml",
        "toml",
        "xml",
        "html",
        "htm",
        "svg",
        "log",
        "ini",
        "cfg",
        "conf",
        "rs",
        "js",
        "mjs",
        "cjs",
        "ts",
        "tsx",
        "jsx",
        "css",
        "scss",
        "py",
        "go",
        "java",
        "kt",
        "kts",
        "swift",
        "m",
        "mm",
        "c",
        "cc",
        "cpp",
        "cxx",
        "h",
        "hpp",
        "cs",
        "fs",
        "rb",
        "php",
        "sh",
        "bash",
        "zsh",
        "ps1",
        "lua",
        "sql",
        "r",
        "dart",
        "scala",
        "pl",
        "vue",
        "svelte",
        "slint",
        "diff",
        "patch",
        "makefile",
        "dockerfile",
        "readme",
    ];
    TEXT.iter().any(|ext| extension.eq_ignore_ascii_case(ext))
}

pub(crate) fn owner_label(node: &Node, user: &str) -> String {
    if node.owner_id == user {
        "Owner: you".into()
    } else if let Some(name) = node
        .owner_username
        .as_deref()
        .filter(|name| !name.trim().is_empty())
    {
        format!("Owner: {name}")
    } else {
        "Owner unavailable".into()
    }
}

pub fn entry(node: Node, user: &str) -> Entry {
    let folder = node.kind == "folder";
    let bytes = if folder {
        node.folder_size_bytes
    } else {
        node.size
    };
    let owned = node.owner_id == user;
    let extension = node
        .name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    let kind = if folder {
        "folder"
    } else {
        match extension.as_deref().unwrap_or("") {
            "png" | "jpg" | "jpeg" | "tif" | "tiff" | "bmp" | "gif" | "svg" | "webp" | "heic" => {
                "image"
            }
            "pdf" => "pdf",
            "zip" | "rar" | "tar" | "gz" | "7z" => "archive",
            "csv" | "xlsx" | "xls" | "ods" => "sheet",
            "mp4" | "webm" | "mov" | "avi" | "mkv" => "video",
            "mp3" | "ogg" | "wav" | "flac" | "aac" => "audio",
            "json" | "rs" | "js" | "css" | "html" | "py" | "ts" | "toml" | "xml" => "code",
            "txt" | "md" | "markdown" | "doc" | "docx" | "odt" | "rtf" => "text",
            _ => "file",
        }
    };
    let label = if !node.complete {
        "Incomplete"
    } else {
        match node.index_status.as_str() {
            "ready" => "Indexed",
            "queued" | "pending" => "Queued",
            "processing" => "Indexing",
            "failed" => "Failed",
            _ if folder || node.index_method.is_none() => "—",
            _ => "Not indexed",
        }
    };
    Entry {
        can_index: owned && can_index(&node),
        can_preview: can_preview(&node),
        owner: owner_label(&node, user).into(),
        missing_metadata: (folder && bytes.is_none())
            || (!owned
                && node
                    .owner_username
                    .as_deref()
                    .is_none_or(|name| name.trim().is_empty())),
        parent_id: node.parent_id.unwrap_or_default().into(),
        byte_size: node.size.map(|n| n.to_string()).unwrap_or_default().into(),
        id: node.id.into(),
        name: node.name.into(),
        folder,
        owned,
        complete: node.complete,
        kind: kind.into(),
        size: bytes.map_or_else(|| "—".into(), |n| size(n).into()),
        date: timestamp(&node.created_at, "%b %-d, %Y"),
        timestamp: timestamp(&node.created_at, "%b %-d, %Y at %H:%M"),
        index_label: label.into(),
        indexing: node.index_status.into(),
        method: match node.index_method.as_deref() {
            Some("ocr") => "Image OCR",
            Some("text") => "Text",
            _ => "",
        }
        .into(),
        index_error: if label == "Failed" {
            node.index_error.filter(|s| !s.is_empty()).unwrap_or_else(||
                "The file is available, but its search index is not. Retry indexing when available.".into()
            ).into()
        } else {
            Default::default()
        },
        offset: Default::default(),
    }
}

// Keep the index with its UI model: replacing the search releases both, and
// each chat turn owns a separate model. Appends notify only affected rows.
#[derive(Default)]
pub struct Groups {
    files: VecModel<FileMatches>,
    by_id: RefCell<HashMap<SharedString, usize>>,
    first_name: RefCell<HashMap<SharedString, usize>>,
}

impl Model for Groups {
    type Data = FileMatches;

    fn row_count(&self) -> usize {
        self.files.row_count()
    }

    fn row_data(&self, row: usize) -> Option<FileMatches> {
        self.files.row_data(row)
    }

    fn model_tracker(&self) -> &dyn slint::ModelTracker {
        self.files.model_tracker()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Groups {
    pub fn from_hits(hits: Vec<Hit>) -> ModelRc<FileMatches> {
        let groups = Self::default();
        groups.append(hits);
        ModelRc::new(groups)
    }

    pub fn append(&self, hits: Vec<Hit>) {
        let mut ids = self.by_id.borrow_mut();
        let mut names = self.first_name.borrow_mut();
        for (i, hit) in hits.into_iter().enumerate() {
            // Search ranks are global; chat numbers refer to flat response order.
            let rank = if hit.rank == 0 {
                i as u64 + 1
            } else {
                hit.rank
            };
            let passage = Passage {
                rank: rank.to_string().into(),
                excerpt: hit.text.into(),
                score: format!("{:.3}", hit.score).into(),
            };
            let id: SharedString = hit.file_id.into();
            if let Some(&row) = ids.get(&id) {
                let file = self.files.row_data(row).unwrap();
                file.passages
                    .as_any()
                    .downcast_ref::<VecModel<Passage>>()
                    .unwrap()
                    .push(passage);
                continue;
            }

            let name: SharedString = hit.name.into();
            let row = self.files.row_count();
            ids.insert(id.clone(), row);
            let mut identifier = SharedString::default();
            if let Some(&first) = names.get(&name) {
                let mut other = self.files.row_data(first).unwrap();
                if other.identifier.is_empty() {
                    other.identifier = format!("{:.8}", other.id.as_str()).into();
                    self.files.set_row_data(first, other);
                }
                identifier = format!("{:.8}", id.as_str()).into();
            } else {
                names.insert(name.clone(), row);
            }
            self.files.push(FileMatches {
                id,
                name,
                identifier,
                passages: ModelRc::new(VecModel::from(vec![passage])),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;

    #[test]
    fn folder_metadata_distinguishes_empty_from_unknown_and_preserves_ownership() {
        let mut data = serde_json::json!({
            "id": "folder", "owner_id": "id", "name": "Reports", "kind": "folder",
            "complete": true, "created_at": "", "index_status": "disabled"
        });
        let legacy = entry(serde_json::from_value(data.clone()).unwrap(), "reader");
        assert_eq!(legacy.size, "—");
        assert_eq!(legacy.owner, "Owner unavailable");

        data["owner_username"] = "reader".into();
        data["folder_size_bytes"] = 0.into();
        let mut folder: Node = serde_json::from_value(data).unwrap();
        assert_eq!(folder.size, None);
        let shared = entry(folder.clone(), "reader");
        assert_eq!(shared.size, "0 B");
        assert_eq!(shared.owner, "Owner: reader");
        assert!(!shared.missing_metadata);
        folder.owner_username = Some("  ".into());
        assert!(entry(folder.clone(), "reader").missing_metadata);
        folder.owner_username = None;
        assert!(!shared.owned);

        folder.folder_size_bytes = Some(3 << 40);
        let owned = entry(folder, "id");
        assert_eq!(owned.size, "3.0 TiB");
        assert_eq!(owned.owner, "Owner: you");
        assert!(!owned.missing_metadata);
        assert!(owned.owned);
    }

    #[test]
    fn preview_is_independent_of_ownership_indexing_and_size() {
        let mut node = Node {
            id: "n".into(),
            name: "REPORT.Md".into(),
            owner_id: "other".into(),
            owner_username: None,
            folder_size_bytes: None,
            kind: "file".into(),
            size: Some(0),
            complete: true,
            parent_id: None,
            created_at: String::new(),
            index_status: String::new(),
            index_method: None,
            index_error: None,
        };
        let row = entry(node.clone(), "reader");
        assert!(row.can_preview && !row.owned && !row.can_index);
        node.size = Some(2_000_000);
        for name in ["index.HTML", "main.Cpp", "daily.TsV", "readme.txt"] {
            node.name = name.into();
            assert!(can_preview(&node));
        }
        node.complete = false;
        assert!(!can_preview(&node));
        node.complete = true;
        node.kind = "folder".into();
        assert!(!can_preview(&node));
        node.kind = "file".into();
        node.name = "report.md.zip".into();
        assert!(!can_preview(&node));
    }

    #[test]
    fn search_groups_interleaved_passages_by_id_not_filename() {
        let hit = |id: &str, text: &str, score| Hit {
            rank: 0,
            file_id: id.into(),
            name: "notes.txt".into(),
            text: text.into(),
            score,
        };
        let files = Groups::from_hits(vec![
            hit("b", "first", 0.9),
            hit("a", "second", 0.8),
            hit("b", "third", 0.7),
        ]);
        assert_eq!(files.row_count(), 2);
        let first = files.row_data(0).unwrap();
        assert_eq!(first.id, "b");
        assert_eq!(first.passages.row_count(), 2);
        assert_eq!(first.passages.row_data(0).unwrap().excerpt, "first");
        let later = first.passages.row_data(1).unwrap();
        assert_eq!(later.rank, "3");
        assert_eq!(later.excerpt, "third");
        assert_eq!(later.score, "0.700");
        let other = files.row_data(1).unwrap();
        assert_eq!(other.id, "a");
        assert_eq!(other.passages.row_data(0).unwrap().rank, "2");
        assert_ne!(other.identifier, first.identifier);
        assert_eq!(Groups::from_hits(vec![]).row_count(), 0);
    }

    #[test]
    fn later_pages_extend_existing_groups_without_renumbering_or_replacing_passages() {
        let groups = Groups::default();
        let hit = |id: usize, rank| Hit {
            rank,
            file_id: id.to_string(),
            name: "same".into(),
            text: format!("excerpt {rank}"),
            score: 0.8,
        };
        groups.append((1..=20).map(|rank| hit(1, rank)).collect());
        let original = groups.row_data(0).unwrap();
        assert_eq!(groups.row_count(), 1);
        assert!(original.identifier.is_empty());
        groups.append(vec![hit(2, 21), hit(1, 22)]);
        assert_eq!(groups.row_count(), 2);
        assert_eq!(original.passages.row_count(), 21);
        assert_eq!(original.passages.row_data(20).unwrap().rank, "22");
        assert_eq!(groups.row_data(0).unwrap().identifier, "1");
        assert_eq!(groups.row_data(1).unwrap().identifier, "2");
        groups.append(vec![hit(2, 23), hit(1, 24)]);
        assert_eq!(groups.row_count(), 2);
        assert_eq!(original.passages.row_data(21).unwrap().rank, "24");
        let second = groups.row_data(1).unwrap();
        assert_eq!(second.passages.row_data(1).unwrap().rank, "23");
        groups.append((3..=20).map(|id| hit(id, id as u64 + 22)).collect());
        assert_eq!(groups.row_count(), 20);
    }

    #[test]
    fn copied_files_take_index_actions_from_destination_status() {
        let mut node = Node {
            id: "copy".into(),
            name: "notes (1).txt".into(),
            owner_id: "me".into(),
            owner_username: None,
            folder_size_bytes: None,
            kind: "file".into(),
            size: Some(12),
            complete: true,
            parent_id: None,
            created_at: String::new(),
            index_method: Some("text".into()),
            index_status: "ready".into(),
            index_error: None,
        };
        assert_eq!(entry(node.clone(), "me").index_label, "Indexed");
        node.index_status = "failed".into();
        let failed = entry(node.clone(), "me");
        assert!(failed.can_index && !failed.index_error.is_empty());
        node.index_status = "disabled".into();
        let manual = entry(node, "me");
        assert!(manual.can_index && manual.index_error.is_empty());
        assert_eq!(manual.index_label, "Not indexed");
    }
}
