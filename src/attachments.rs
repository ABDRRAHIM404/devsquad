//! Message attachments (v0.6.0): files live on disk next to the
//! database (`attachments/` beside `devsquad.db`), named by content
//! hash so identical uploads dedupe and no user-supplied name ever
//! becomes a path. The database row keeps the display name, type
//! and size; serving is member-only (portal) / admin-port only.

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 4;
/// Whole multipart request cap: 4 files + form overhead.
pub const MAX_UPLOAD_REQUEST_BYTES: usize = MAX_ATTACHMENT_BYTES * MAX_ATTACHMENTS_PER_MESSAGE + 1024 * 1024;

static ATTACHMENTS_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Point attachments at `<db dir>/attachments`. Called once from main.
pub fn init(db_path: &Path) {
    let dir = db_path
        .parent()
        .map(|parent| parent.join("attachments"))
        .unwrap_or_else(|| PathBuf::from("attachments"));
    let _ = ATTACHMENTS_DIR.set(dir);
}

pub fn dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("DEVSQUAD_ATTACHMENTS_DIR") {
        if !override_dir.trim().is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    ATTACHMENTS_DIR.get().cloned().unwrap_or_else(|| {
        std::env::var("HOME")
            .map(|home| PathBuf::from(home).join(".local/share/devsquad/attachments"))
            .unwrap_or_else(|_| PathBuf::from("attachments"))
    })
}

/// One uploaded file part from a multipart form.
#[derive(Debug, Clone)]
pub struct Upload {
    pub filename: String,
    /// Client-declared type: deliberately never trusted for serving
    /// (see safe_content_type); kept for debugging only.
    #[allow(dead_code)]
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// A file validated and written to disk, ready for a database row.
#[derive(Debug, Clone)]
pub struct StoredAttachment {
    pub filename: String,
    pub content_type: String,
    pub size: i64,
    pub sha256: String,
    pub stored_name: String,
}

/// Display-safe filename: basename only, no controls or quotes.
pub fn sanitize_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("file");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '"' && *c != '<' && *c != '>')
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim();
    let cleaned: String = cleaned.chars().take(120).collect();
    if cleaned.is_empty() {
        "file".to_string()
    } else {
        cleaned
    }
}

fn extension_of(filename: &str) -> String {
    filename
        .rsplit_once('.')
        .map(|(_, ext)| {
            ext.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(10)
                .collect::<String>()
                .to_ascii_lowercase()
        })
        .filter(|ext| !ext.is_empty())
        .unwrap_or_else(|| "bin".to_string())
}

/// Sniff image magic bytes; images are the only type ever served
/// inline, and only when the bytes really are that image type.
fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Safe content type: sniffed images, a small whitelist by
/// extension, everything else octet-stream (downloaded, never
/// rendered — an uploaded .html can never become a page).
pub fn content_type_for(filename: &str, bytes: &[u8]) -> String {
    if let Some(image) = sniff_image(bytes) {
        return image.to_string();
    }
    match extension_of(filename).as_str() {
        "pdf" => "application/pdf",
        "txt" | "md" | "log" => "text/plain; charset=utf-8",
        "json" => "application/json",
        "csv" => "text/csv; charset=utf-8",
        "zip" => "application/zip",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
    .to_string()
}

pub fn is_image(content_type: &str) -> bool {
    matches!(
        content_type,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

/// Validate + write one upload into `dir` (content-hash name,
/// deduped, atomic via temp + rename).
pub fn store_upload(dir: &Path, upload: &Upload) -> Result<StoredAttachment, String> {
    if upload.bytes.is_empty() {
        return Err(format!("attachment {} is empty", sanitize_filename(&upload.filename)));
    }
    if upload.bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "attachment {} is too large (max 10 MB per file)",
            sanitize_filename(&upload.filename)
        ));
    }
    let filename = sanitize_filename(&upload.filename);
    let sha256 = format!("{:x}", Sha256::digest(&upload.bytes));
    let stored_name = format!("{sha256}.{}", extension_of(&filename));
    std::fs::create_dir_all(dir).map_err(|e| format!("could not create attachments folder: {e}"))?;
    let target = dir.join(&stored_name);
    if !target.exists() {
        let temp = dir.join(format!(".{stored_name}.tmp-{}", crate::db::random_hex(6)));
        std::fs::write(&temp, &upload.bytes)
            .map_err(|e| format!("could not save attachment: {e}"))?;
        if let Err(e) = std::fs::rename(&temp, &target) {
            let _ = std::fs::remove_file(&temp);
            if !target.exists() {
                return Err(format!("could not save attachment: {e}"));
            }
        }
    }
    Ok(StoredAttachment {
        content_type: content_type_for(&filename, &upload.bytes),
        size: upload.bytes.len() as i64,
        filename,
        sha256,
        stored_name,
    })
}

/// Validate count, then store every upload.
pub fn store_uploads(uploads: &[Upload]) -> Result<Vec<StoredAttachment>, String> {
    if uploads.len() > MAX_ATTACHMENTS_PER_MESSAGE {
        return Err(format!(
            "too many attachments (max {MAX_ATTACHMENTS_PER_MESSAGE} per message)"
        ));
    }
    let dir = dir();
    uploads.iter().map(|upload| store_upload(&dir, upload)).collect()
}

/// Read a stored file back. `stored_name` comes from our own
/// database, but is still validated as a bare filename.
pub fn read_stored(stored_name: &str) -> Result<Vec<u8>, String> {
    read_stored_from(&dir(), stored_name)
}

/// Same as `read_stored`, from an explicit directory (tests).
pub fn read_stored_from(dir: &Path, stored_name: &str) -> Result<Vec<u8>, String> {
    if stored_name.is_empty()
        || stored_name.contains(['/', '\\'])
        || stored_name.contains("..")
    {
        return Err("bad attachment name".into());
    }
    std::fs::read(dir.join(stored_name)).map_err(|e| format!("attachment file missing: {e}"))
}

// ------------------------------------------------------------ multipart

pub struct MultipartForm {
    pub fields: HashMap<String, String>,
    pub files: Vec<Upload>,
}

fn header_param<'a>(header: &'a str, key: &str) -> Option<String> {
    for part in header.split(';').skip(1) {
        let part = part.trim();
        if let Some((name, value)) = part.split_once('=') {
            if name.trim().eq_ignore_ascii_case(key) {
                let value = value.trim().trim_matches('"');
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Minimal multipart/form-data parser: text fields + file parts.
/// Enough for browser forms; rejects anything malformed.
pub fn parse_multipart(content_type: &str, body: &[u8]) -> Result<MultipartForm, String> {
    let boundary = header_param(content_type, "boundary")
        .filter(|b| !b.is_empty() && b.len() <= 200)
        .ok_or("missing multipart boundary")?;
    let delimiter = format!("--{boundary}").into_bytes();
    let mut fields = HashMap::new();
    let mut files = Vec::new();

    // Split on the delimiter; part 0 is the preamble.
    let mut parts: Vec<&[u8]> = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i + delimiter.len() <= body.len() {
        if &body[i..i + delimiter.len()] == delimiter.as_slice()
            && (i == 0 || &body[i - 2..i] == b"\r\n" || &body[i - 1..i] == b"\n")
        {
            parts.push(&body[start..i]);
            i += delimiter.len();
            start = i;
        } else {
            i += 1;
        }
    }
    parts.push(&body[start..]);

    for part in parts.iter().skip(1) {
        let mut part = *part;
        if part.starts_with(b"--") {
            break; // closing delimiter
        }
        if part.starts_with(b"\r\n") {
            part = &part[2..];
        } else if part.starts_with(b"\n") {
            part = &part[1..];
        }
        if part.ends_with(b"\r\n") {
            part = &part[..part.len() - 2];
        } else if part.ends_with(b"\n") {
            part = &part[..part.len() - 1];
        }
        let Some(header_end) = find_subslice(part, b"\r\n\r\n")
            .map(|pos| (pos, pos + 4))
            .or_else(|| find_subslice(part, b"\n\n").map(|pos| (pos, pos + 2)))
        else {
            continue;
        };
        let (headers, content) = (&part[..header_end.0], &part[header_end.1..]);
        let headers = String::from_utf8_lossy(headers);
        let mut disposition = "";
        let mut part_type = "application/octet-stream".to_string();
        for line in headers.lines() {
            if let Some((name, value)) = line.split_once(':') {
                match name.trim().to_ascii_lowercase().as_str() {
                    "content-disposition" => disposition = value.trim(),
                    "content-type" => part_type = value.trim().to_string(),
                    _ => {}
                }
            }
        }
        let Some(field_name) = header_param(disposition, "name") else {
            continue;
        };
        match header_param(disposition, "filename") {
            Some(filename) => {
                // Browsers send an empty file part when no file was
                // chosen; skip those instead of erroring.
                if filename.is_empty() && content.is_empty() {
                    continue;
                }
                files.push(Upload {
                    filename,
                    content_type: part_type,
                    bytes: content.to_vec(),
                });
            }
            None => {
                fields.insert(
                    field_name,
                    String::from_utf8_lossy(content).into_owned(),
                );
            }
        }
    }
    Ok(MultipartForm { fields, files })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "devsquad-attach-test-{tag}-{}",
            crate::db::random_hex(6)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn store_dedupes_and_sniffs() {
        let dir = temp_dir("store");
        let png = Upload {
            filename: "../../evil/screenshot.png".into(),
            content_type: "application/octet-stream".into(),
            bytes: b"\x89PNG\r\n\x1a\nrest".to_vec(),
        };
        let stored = store_upload(&dir, &png).unwrap();
        assert_eq!(stored.filename, "screenshot.png");
        assert_eq!(stored.content_type, "image/png");
        assert!(is_image(&stored.content_type));
        assert!(!stored.stored_name.contains('/'));
        // Same bytes again: same stored name, one file.
        let again = store_upload(&dir, &png).unwrap();
        assert_eq!(again.stored_name, stored.stored_name);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        // HTML upload is never served as HTML.
        let html = Upload {
            filename: "page.html".into(),
            content_type: "text/html".into(),
            bytes: b"<script>alert(1)</script>".to_vec(),
        };
        let stored = store_upload(&dir, &html).unwrap();
        assert_eq!(stored.content_type, "application/octet-stream");
        assert!(!is_image(&stored.content_type));

        // Fake png (no magic) is not an image.
        let fake = Upload {
            filename: "fake.png".into(),
            content_type: "image/png".into(),
            bytes: b"not a png".to_vec(),
        };
        assert_eq!(store_upload(&dir, &fake).unwrap().content_type, "application/octet-stream");

        // Empty + oversize rejected.
        assert!(store_upload(&dir, &Upload {
            filename: "x.txt".into(), content_type: String::new(), bytes: vec![],
        }).is_err());
        assert!(store_upload(&dir, &Upload {
            filename: "big.bin".into(),
            content_type: String::new(),
            bytes: vec![0u8; MAX_ATTACHMENT_BYTES + 1],
        }).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multipart_fields_and_files() {
        let body = b"--BOUND\r\nContent-Disposition: form-data; name=\"body\"\r\n\r\nhello **squad**\r\n--BOUND\r\nContent-Disposition: form-data; name=\"files\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\n\x89PNG\r\n\x1a\nbinary\r\n--BOUND\r\nContent-Disposition: form-data; name=\"files\"; filename=\"\"\r\n\r\n\r\n--BOUND--\r\n";
        let form = parse_multipart("multipart/form-data; boundary=BOUND", body).unwrap();
        assert_eq!(form.fields["body"], "hello **squad**");
        assert_eq!(form.files.len(), 1);
        assert_eq!(form.files[0].filename, "a.png");
        assert!(form.files[0].bytes.starts_with(b"\x89PNG"));
        assert!(parse_multipart("multipart/form-data", body).is_err());
    }

    #[test]
    fn read_stored_rejects_traversal() {
        assert!(read_stored("../devsquad.db").is_err());
        assert!(read_stored("a/b.png").is_err());
        assert!(read_stored("").is_err());
    }
}
