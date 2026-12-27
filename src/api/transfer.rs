use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{
    Method, StatusCode,
    header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_RANGE, CONTENT_TYPE, HeaderMap, RANGE},
};
use sha2::{Digest, Sha256};

use super::{Client, Node};

const UPLOAD_CHUNK: u64 = 1024 * 1024;
const DOWNLOAD_BUFFER: u64 = 128 * 1024;
const PREVIEW_LIMIT: u64 = 256 * 1024;

fn integer(headers: &HeaderMap, name: &'static str) -> Result<u64> {
    let mut values = headers.get_all(name).iter();
    values
        .next()
        .filter(|_| values.next().is_none())
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .with_context(|| format!("Missing or invalid {name} header"))
}

fn check_download(status: StatusCode, headers: &HeaderMap, start: u64, size: u64) -> Result<()> {
    check_content(status, headers, size, (start != 0).then_some(start..size))
}

fn check_content(
    status: StatusCode,
    headers: &HeaderMap,
    size: u64,
    range: Option<std::ops::Range<u64>>,
) -> Result<()> {
    let length = range.as_ref().map_or(size, |r| r.end - r.start);
    ensure!(
        !headers.contains_key(reqwest::header::TRANSFER_ENCODING)
            && integer(headers, "content-length")? == length,
        "The server returned an unexpected file length"
    );
    ensure!(
        headers
            .get_all(CONTENT_ENCODING)
            .iter()
            .all(|v| v == "identity"),
        "The server changed the download encoding"
    );
    if let Some(range) = range {
        let expected = format!("bytes {}-{}/{size}", range.start, range.end - 1);
        let mut ranges = headers.get_all(CONTENT_RANGE).iter();
        ensure!(
            status == StatusCode::PARTIAL_CONTENT
                && ranges.next().is_some_and(|v| v == expected.as_str())
                && ranges.next().is_none(),
            "The server did not return the requested byte range"
        );
    } else {
        ensure!(
            status == StatusCode::OK && !headers.contains_key(CONTENT_RANGE),
            "The server did not return the whole file"
        );
    }
    Ok(())
}

fn read_preview(
    status: StatusCode,
    headers: &HeaderMap,
    size: u64,
    mut body: impl Read,
) -> Result<(String, bool)> {
    let count = size.min(PREVIEW_LIMIT);
    let partial = status == StatusCode::PARTIAL_CONTENT || count < size;
    check_content(status, headers, size, partial.then_some(0..count))
        .context("Preview interrupted. The server returned an unexpected response")?;

    // Read exactly the validated prefix, never an unbounded response body.
    let mut bytes = vec![0; count as usize];
    body.read_exact(&mut bytes)
        .context("Preview interrupted. Try again")?;
    let unsupported = "Preview unsupported. This file is not UTF-8 text.";
    let mut text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            let utf8 = error.utf8_error();
            ensure!(count < size && utf8.error_len().is_none(), unsupported);
            let mut prefix = error.into_bytes();
            let end = utf8.valid_up_to();
            let width = prefix[end].leading_ones() as u64;
            ensure!(size - end as u64 >= width, unsupported);
            prefix.truncate(end);
            String::from_utf8(prefix).expect("valid_up_to identifies the UTF-8 prefix")
        }
    };
    if text.starts_with('\u{feff}') {
        text.remove(0);
    }
    ensure!(
        !text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t' | '\x0c')),
        unsupported
    );
    Ok((text, count < size))
}

impl Client {
    fn content_request(&self, id: &str) -> reqwest::blocking::RequestBuilder {
        self.request(Method::GET, &["files", id, "content"])
            .header(ACCEPT_ENCODING, "identity")
    }

    fn preview_request(&self, id: &str) -> reqwest::blocking::RequestBuilder {
        self.content_request(id)
            .header(RANGE, format!("bytes=0-{}", PREVIEW_LIMIT - 1))
    }

    pub fn preview(&mut self, node: &Node) -> Result<(String, bool)> {
        ensure!(
            node.complete && node.kind == "file",
            "Preview unavailable. Choose a completed file."
        );
        let size = node
            .size
            .context("Preview unavailable. Missing file size.")?;
        if size == 0 {
            return Ok((String::new(), false));
        }
        let mut response = self.send(self.preview_request(&node.id)).map_err(|error| {
            if Self::status(&error).is_some() {
                anyhow::anyhow!("Preview unavailable. Refresh the list and check your access.")
            } else {
                anyhow::anyhow!("Preview interrupted. Check your connection and try again.")
            }
        })?;
        let headers = std::mem::take(response.headers_mut());
        read_preview(response.status(), &headers, size, response)
    }

    fn upload_position(&mut self, id: &str) -> Result<(u64, u64)> {
        let response = self.send(self.request(Method::HEAD, &["files", id, "content"]))?;
        let offset = integer(response.headers(), "upload-offset")?;
        let size = integer(response.headers(), "upload-length")?;
        ensure!(
            offset <= size,
            "The server reported an invalid upload offset"
        );
        Ok((offset, size))
    }

    pub fn offset(&mut self, id: &str) -> Result<u64> {
        Ok(self.upload_position(id)?.0)
    }

    pub fn upload(
        &mut self,
        node: &Node,
        path: &Path,
        mut progress: impl FnMut(u64, u64) -> bool,
    ) -> Result<bool> {
        let size = node.size.context("Choose a file to upload")?;
        let mut file = File::open(path).context("Cannot open the selected file")?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() == size,
            "Select the original file. Its size must be {size} bytes"
        );
        let (mut offset, remote_size) = self.upload_position(&node.id)?;
        ensure!(
            remote_size == size,
            "The server expects a different file size"
        );
        if offset != 0 {
            file.seek(SeekFrom::Start(offset))?;
        }
        loop {
            if !progress(offset, size) {
                return Ok(false);
            }
            // File creation already finalizes a zero-byte upload.
            if offset == size {
                return Ok(true);
            }
            let count = (size - offset).min(UPLOAD_CHUNK);
            let mut chunk = vec![0; count as usize];
            file.read_exact(&mut chunk)
                .context("Cannot read the selected file")?;
            if offset + count == size {
                ensure!(
                    file.metadata()?.len() == size,
                    "The file size changed during upload"
                );
            }
            let mut checksum = String::with_capacity(51);
            checksum.push_str("sha256 ");
            STANDARD.encode_string(Sha256::digest(&chunk), &mut checksum);
            let request = self
                .request(Method::PATCH, &["files", &node.id, "content"])
                .header(CONTENT_TYPE, "application/octet-stream")
                .header("upload-offset", offset)
                .header("upload-checksum", checksum)
                .body(chunk);
            let response = self.send(request)?;
            let next = integer(response.headers(), "upload-offset")?;
            ensure!(
                next == offset + count,
                "The server acknowledged an unexpected byte count"
            );
            offset = next;
        }
    }

    pub fn download(
        &mut self,
        node: &Node,
        path: &Path,
        mut progress: impl FnMut(u64, u64) -> bool,
    ) -> Result<bool> {
        let size = node.size.context("Choose a file to download")?;
        ensure!(node.complete, "Wait for the upload to finish");
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .context("Cannot open the temporary download file")?;
        let mut offset = file.metadata()?.len();
        ensure!(
            offset <= size,
            "The partial download is larger than the file"
        );
        if !progress(offset, size) {
            return Ok(false);
        }
        if offset == size && size != 0 {
            return Ok(true);
        }
        let mut request = self.content_request(&node.id);
        if offset != 0 {
            request = request.header(RANGE, format!("bytes={offset}-"));
        }
        let mut response = self.send(request)?;
        // Never append to the existing prefix before validating the entire range.
        check_download(response.status(), response.headers(), offset, size)?;
        let mut buffer = vec![0; (size - offset).min(DOWNLOAD_BUFFER) as usize];
        while offset < size {
            let count = (size - offset).min(DOWNLOAD_BUFFER) as usize;
            response
                .read_exact(&mut buffer[..count])
                .context("Download interrupted before the file was complete")?;
            file.write_all(&buffer[..count])
                .context("Cannot save the download")?;
            offset += count as u64;
            if !progress(offset, size) {
                return Ok(false);
            }
        }
        file.sync_data()
            .context("Cannot finish saving the download")?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_rejects_ignored_ambiguous_and_shifted_ranges() {
        let mut headers = HeaderMap::new();
        headers.insert("content-length", "4".parse().unwrap());
        headers.insert(CONTENT_RANGE, "bytes 6-9/10".parse().unwrap());
        let partial = StatusCode::PARTIAL_CONTENT;
        check_download(partial, &headers, 6, 10).unwrap();
        assert!(check_download(StatusCode::OK, &headers, 6, 10).is_err());
        headers.append(CONTENT_RANGE, "bytes 6-9/10".parse().unwrap());
        assert!(check_download(partial, &headers, 6, 10).is_err());
        for range in ["bytes 5-8/10", "bytes 6-9/11", "bytes 6-8/10"] {
            headers.insert(CONTENT_RANGE, range.parse().unwrap());
            assert!(check_download(partial, &headers, 6, 10).is_err());
        }
        headers.insert(CONTENT_RANGE, "bytes 6-9/10".parse().unwrap());
        headers.insert("content-length", "3".parse().unwrap());
        assert!(check_download(partial, &headers, 6, 10).is_err());
    }

    #[test]
    fn preview_uses_bounded_content_request_and_skips_empty_files() {
        let mut client = Client::new("http://127.0.0.1").unwrap();
        let request = client.preview_request("shared").build().unwrap();
        assert_eq!(request.method(), Method::GET);
        assert_eq!(request.url().path(), "/files/shared/content");
        assert_eq!(request.headers()[RANGE], "bytes=0-262143");
        assert_eq!(request.headers()[ACCEPT_ENCODING], "identity");

        // No session: an accidental network request fails before being sent.
        let mut node = Node {
            id: "shared".into(),
            name: "notes.txt".into(),
            owner_id: "other".into(),
            kind: "file".into(),
            size: Some(0),
            complete: true,
            parent_id: None,
            created_at: String::new(),
            index_status: String::new(),
            index_method: None,
            index_error: None,
        };
        assert_eq!(client.preview(&node).unwrap(), (String::new(), false));
        node.complete = false;
        assert!(client.preview(&node).is_err());
    }

    #[test]
    fn preview_accepts_only_complete_small_or_exact_clamped_ranges() {
        let mut headers = HeaderMap::new();
        headers.insert("content-length", "4".parse().unwrap());
        let partial = StatusCode::PARTIAL_CONTENT;
        let ok = StatusCode::OK;
        let body = &b"test"[..];
        assert_eq!(
            read_preview(ok, &headers, 4, body).unwrap(),
            ("test".to_owned(), false)
        );
        assert!(read_preview(partial, &headers, 4, body).is_err());
        headers.insert(CONTENT_RANGE, "bytes 0-3/4".parse().unwrap());
        assert_eq!(read_preview(partial, &headers, 4, body).unwrap().0, "test");
        assert!(read_preview(ok, &headers, 4, body).is_err());
        assert!(
            read_preview(partial, &headers, 4, &body[..3])
                .unwrap_err()
                .to_string()
                .contains("interrupted")
        );
        for range in ["bytes 1-4/5", "bytes 0-3/5", "bytes 0-4/4"] {
            headers.insert(CONTENT_RANGE, range.parse().unwrap());
            assert!(read_preview(partial, &headers, 4, body).is_err());
        }
    }

    #[test]
    fn preview_strips_bom_and_rejects_malformed_or_binary_content() {
        for (body, expected) in [
            (
                "\u{feff}Notes \u{1d11e}\r\n".as_bytes(),
                Some("Notes \u{1d11e}\r\n"),
            ),
            (&b"hi\0there"[..], None),
            (&b"hi\xff"[..], None),
            (&b"hi\xf0\x9f"[..], None),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("content-length", body.len().into());
            let preview = read_preview(StatusCode::OK, &headers, body.len() as u64, body);
            assert_eq!(preview.as_ref().ok().map(|p| p.0.as_str()), expected);
        }
    }

    #[test]
    fn preview_caps_reads_and_only_discards_a_possible_split_character() {
        let size = PREVIEW_LIMIT + 2;
        let mut headers = HeaderMap::new();
        headers.insert("content-length", size.into());
        let mut data = vec![b'a'; size as usize];
        let split = PREVIEW_LIMIT as usize - 2;
        data[split..].copy_from_slice("\u{1d11e}".as_bytes());
        let mut body = &data[..];
        assert!(read_preview(StatusCode::OK, &headers, size, &mut body).is_err());
        assert_eq!(body.len(), size as usize);
        headers.insert("content-length", PREVIEW_LIMIT.into());
        headers.insert(CONTENT_RANGE, "bytes 0-262143/262146".parse().unwrap());
        assert!(read_preview(StatusCode::OK, &headers, size, &mut body).is_err());
        let partial = StatusCode::PARTIAL_CONTENT;
        let (text, truncated) = read_preview(partial, &headers, size, &mut body).unwrap();
        assert!(truncated);
        assert_eq!(text.as_bytes(), &data[..split]);
        assert_eq!(body.len(), 2);
        data[split + 1] = b'x';
        assert!(read_preview(partial, &headers, size, &data[..]).is_err());
    }

    #[test]
    fn zero_length_download_requires_empty_full_response() {
        let mut headers = HeaderMap::new();
        headers.insert("content-length", "0".parse().unwrap());
        check_download(StatusCode::OK, &headers, 0, 0).unwrap();
        headers.insert(CONTENT_RANGE, "bytes */0".parse().unwrap());
        assert!(check_download(StatusCode::OK, &headers, 0, 0).is_err());
    }
}
