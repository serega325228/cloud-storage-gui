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
    ensure!(
        integer(headers, "content-length")? == size - start,
        "The server returned an unexpected file length"
    );
    ensure!(
        headers
            .get(CONTENT_ENCODING)
            .is_none_or(|v| v == "identity"),
        "The server changed the download encoding"
    );
    if start == 0 {
        ensure!(
            status == StatusCode::OK && !headers.contains_key(CONTENT_RANGE),
            "The server did not return the whole file"
        );
    } else {
        let expected = format!("bytes {start}-{}/{size}", size - 1);
        let mut ranges = headers.get_all(CONTENT_RANGE).iter();
        ensure!(
            status == StatusCode::PARTIAL_CONTENT
                && ranges.next().is_some_and(|v| v == expected.as_str())
                && ranges.next().is_none(),
            "The server did not return the requested byte range"
        );
    }
    Ok(())
}

impl Client {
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
        let mut request = self
            .request(Method::GET, &["files", &node.id, "content"])
            .header(ACCEPT_ENCODING, "identity");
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
    fn zero_length_download_requires_empty_full_response() {
        let mut headers = HeaderMap::new();
        headers.insert("content-length", "0".parse().unwrap());
        check_download(StatusCode::OK, &headers, 0, 0).unwrap();
        headers.insert(CONTENT_RANGE, "bytes */0".parse().unwrap());
        assert!(check_download(StatusCode::OK, &headers, 0, 0).is_err());
    }
}
