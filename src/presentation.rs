use chrono::{DateTime, Local};
use slint::{ModelRc, SharedString, VecModel};

use crate::{
    Citation, Entry, FileMatches, Passage,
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

pub fn entry(node: Node, user: &str) -> Entry {
    let folder = node.kind == "folder";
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
        id: node.id.into(),
        name: node.name.into(),
        folder,
        owned,
        owner: if owned {
            "You".into()
        } else {
            node.owner_id.into()
        },
        complete: node.complete,
        kind: kind.into(),
        size: node.size.map_or_else(|| "—".into(), |n| size(n).into()),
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
        index_error: node.index_error.unwrap_or_default().into(),
        offset: Default::default(),
    }
}

pub fn search_results(hits: Vec<Hit>) -> ModelRc<FileMatches> {
    // At most 20 hits. Keep files in first-match order and preserve the
    // original relevance rank even when a file's passages are interleaved.
    let mut files: Vec<(String, String, Vec<Passage>)> = Vec::new();
    for (index, hit) in hits.into_iter().enumerate() {
        let passage = Passage {
            rank: index as i32 + 1,
            excerpt: hit.text.into(),
            score: format!("{:.3}", hit.score).into(),
        };
        if let Some((_, _, passages)) = files.iter_mut().find(|(id, _, _)| *id == hit.file_id) {
            passages.push(passage);
        } else {
            files.push((hit.file_id, hit.name, vec![passage]));
        }
    }
    model(files.into_iter().map(|(id, name, passages)| FileMatches {
        id: id.into(),
        name: name.into(),
        passages: ModelRc::new(VecModel::from(passages)),
    }))
}

pub fn citations(hits: Vec<Hit>) -> ModelRc<Citation> {
    model(hits.into_iter().map(|hit| Citation {
        id: hit.file_id.into(),
        name: hit.name.into(),
        excerpt: hit.text.into(),
        score: format!("{:.3}", hit.score).into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;

    #[test]
    fn search_groups_interleaved_passages_by_id_not_filename() {
        let hit = |id: &str, text: &str, score| Hit {
            file_id: id.into(),
            name: "notes.txt".into(),
            text: text.into(),
            score,
        };
        let files = search_results(vec![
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
        assert_eq!(later.rank, 3);
        assert_eq!(later.excerpt, "third");
        assert_eq!(later.score, "0.700");
        let other = files.row_data(1).unwrap();
        assert_eq!(other.id, "a");
        assert_eq!(other.passages.row_data(0).unwrap().rank, 2);
    }
}
