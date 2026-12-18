use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// When a signed link stops working, read from its query string: S3/R2 and GCS v4
/// (`X-Amz-Date` + `X-Amz-Expires`), Azure SAS (`se`), and the plain `Expires=<unix>` of
/// CloudFront and GCS v2.
pub fn link_expiry_ms(url: &str) -> Option<u64> {
    let u = url::Url::parse(url).ok()?;
    let q: std::collections::HashMap<String, String> = u.query_pairs().map(|(k, v)| (k.to_ascii_lowercase(), v.into_owned())).collect();
    for (date, ttl) in [("x-amz-date", "x-amz-expires"), ("x-goog-date", "x-goog-expires")] {
        if let (Some(d), Some(t)) = (q.get(date), q.get(ttl)) {
            return Some((parse_compact_utc(d)? + t.parse::<u64>().ok()?) * 1000);
        }
    }
    if let Some(se) = q.get("se") {
        return parse_compact_utc(&se.replace(['-', ':'], "")).map(|t| t * 1000);
    }
    let secs: u64 = q.get("expires")?.parse().ok()?;
    // Ten digits is a Unix time; anything else is some other scheme's idea of "expires".
    (1_000_000_000..10_000_000_000).contains(&secs).then_some(secs * 1000)
}

/// `20261218T101500Z` to Unix seconds.
fn parse_compact_utc(s: &str) -> Option<u64> {
    let s = s.trim_end_matches('Z');
    let (date, time) = s.split_once('T')?;
    if date.len() != 8 || time.len() < 6 {
        return None;
    }
    let n = |r: std::ops::Range<usize>, src: &str| src.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4, date)?, n(4..6, date)?, n(6..8, date)?);
    let (hh, mm, ss) = (n(0..2, time)?, n(2..4, time)?, n(4..6, time)?);
    // Days from civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(days * 86400 + hh * 3600 + mm * 60 + ss).ok()
}

#[cfg(unix)]
pub fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(unix)]
pub fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
pub fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(windows)]
pub fn write_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "write returned 0"));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').to_string();
    if cleaned.is_empty() { "download".into() } else { cleaned }
}

/// Parses `filename*=UTF-8''...` (RFC 5987) or `filename="..."` from Content-Disposition.
pub fn filename_from_disposition(value: &str) -> Option<String> {
    let mut plain = None;
    for part in value.split(';') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix("filename*=") {
            let v = v.trim_matches('"');
            let encoded = v.splitn(3, '\'').nth(2).unwrap_or(v);
            let decoded = percent_encoding::percent_decode_str(encoded).decode_utf8_lossy();
            return Some(decoded.into_owned());
        }
        if let Some(v) = part.strip_prefix("filename=") {
            plain = Some(v.trim_matches('"').to_string());
        }
    }
    plain
}

pub fn filename_from_url(url: &url::Url) -> Option<String> {
    let seg = url.path_segments()?.filter(|s| !s.is_empty()).next_back()?;
    let decoded = percent_encoding::percent_decode_str(seg).decode_utf8_lossy().into_owned();
    if decoded.is_empty() { None } else { Some(decoded) }
}

/// True for links that point at a file (`.../setup.dmg`), not a web page, so copying
/// ordinary page URLs doesn't pop a notification every time.
pub fn looks_like_file(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    let Some(name) = filename_from_url(&u) else { return false };
    let ext = Path::new(&name).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    !ext.is_empty()
        && ext.len() <= 8
        && !matches!(ext.as_str(), "html" | "htm" | "php" | "asp" | "aspx" | "jsp" | "cgi" | "shtml" | "xhtml")
}

pub fn category_for(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "m4v" | "wmv" | "flv" | "ts" => "Video",
        "mp3" | "flac" | "wav" | "m4a" | "aac" | "ogg" | "opus" | "wma" => "Audio",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "tgz" | "zst" | "dmg" | "iso" => "Archives",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "epub" | "csv" | "md" | "rtf" => "Documents",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "svg" | "heic" | "bmp" | "tiff" | "avif" => "Images",
        "exe" | "msi" | "pkg" | "app" | "deb" | "rpm" | "appimage" | "apk" => "Programs",
        _ => "Other",
    }
}

/// Picks a name in `dir` that collides with neither a finished file nor an in-progress `.part`.
pub fn unique_name(dir: &Path, name: &str, taken: &[String]) -> String {
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name).to_string();
    let ext = p.extension().and_then(|e| e.to_str()).map(|e| format!(".{e}")).unwrap_or_default();
    let free = |n: &str| {
        !dir.join(n).exists() && !dir.join(format!("{n}.part")).exists() && !taken.iter().any(|t| t == n)
    };
    if free(name) {
        return name.to_string();
    }
    (1..)
        .map(|i| format!("{stem} ({i}){ext}"))
        .find(|n| free(n))
        .unwrap()
}

pub fn part_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.part"))
}

/// `spec` is `algo:hexdigest`, e.g. `sha256:ab12...`. Returns Ok(None) on match, Ok(Some(actual)) on mismatch.
pub fn verify_checksum(path: &Path, spec: &str) -> Result<Option<String>, String> {
    let (algo, expected) = spec
        .split_once(':')
        .ok_or_else(|| "checksum must look like sha256:<hex>".to_string())?;
    let expected = expected.trim().to_ascii_lowercase();
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let actual = match algo.trim().to_ascii_lowercase().as_str() {
        "md5" => hash_with::<Md5>(&mut f),
        "sha1" => hash_with::<Sha1>(&mut f),
        "sha256" => hash_with::<Sha256>(&mut f),
        "sha512" => hash_with::<Sha512>(&mut f),
        other => return Err(format!("unsupported checksum algorithm: {other}")),
    }
    .map_err(|e| e.to_string())?;
    Ok(if actual == expected { None } else { Some(actual) })
}

fn hash_with<D: Digest>(f: &mut File) -> io::Result<String> {
    use std::io::Read;
    let mut hasher = D::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[i]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_link_expiry() {
        let s3 = "https://b.r2.cloudflarestorage.com/f.mkv?X-Amz-Algorithm=AWS4&X-Amz-Date=20261218T101500Z&X-Amz-Expires=3600&X-Amz-Signature=x";
        assert_eq!(link_expiry_ms(s3), Some((1_797_588_900 + 3600) * 1000));
        assert_eq!(link_expiry_ms("https://x.blob.core.windows.net/c/f?se=2026-12-18T10:15:00Z&sig=y"), Some(1_797_588_900_000));
        assert_eq!(link_expiry_ms("https://d.cloudfront.net/f?Expires=1797588900&Signature=z"), Some(1_797_588_900_000));
        assert_eq!(link_expiry_ms("https://example.com/f.zip?expires=soon"), None);
        assert_eq!(link_expiry_ms("https://example.com/f.zip"), None);
    }

    #[test]
    fn disposition_parsing() {
        assert_eq!(filename_from_disposition("attachment; filename=\"a b.zip\"").as_deref(), Some("a b.zip"));
        assert_eq!(
            filename_from_disposition("attachment; filename=x.zip; filename*=UTF-8''na%C3%AFve.zip").as_deref(),
            Some("naïve.zip")
        );
    }

    #[test]
    fn file_links() {
        assert!(looks_like_file("https://x.com/pub/setup-2.1.dmg"));
        assert!(looks_like_file("https://x.com/a/b.tar.gz?token=abc"));
        assert!(!looks_like_file("https://github.com/rust-lang/rust"));
        assert!(!looks_like_file("https://x.com/index.html"));
        assert!(!looks_like_file("https://x.com/"));
    }

    #[test]
    fn sanitizes() {
        assert_eq!(sanitize_filename("../a/b:c"), "_a_b_c");
        assert_eq!(sanitize_filename("  "), "download");
    }
}
