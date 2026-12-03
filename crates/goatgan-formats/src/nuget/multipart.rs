//! Streams the first part of a `multipart/form-data` body to a file, so a
//! pushed package never has to fit in memory.

use std::io::{Read, Write};

/// The `boundary` parameter of a multipart Content-Type (quotes removed).
pub fn boundary(content_type: &str) -> Option<String> {
    let mut it = content_type.split(';');
    let mime = it.next()?.trim();
    if !mime.eq_ignore_ascii_case("multipart/form-data") {
        return None;
    }
    it.filter_map(|p| p.split_once('='))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("boundary"))
        .map(|(_, v)| v.trim().trim_matches('"').to_string())
        .filter(|b| !b.is_empty() && b.len() <= 200)
}

pub enum Outcome {
    Copied(u64),
    Invalid(&'static str),
    TooLarge,
}

const CHUNK: usize = 64 << 10;
const MAX_HEADERS: usize = 16 << 10;

/// Copies the body of the first part to `dst`, at most `max` bytes.
pub fn copy_first_part(
    mut src: impl Read,
    boundary: &str,
    mut dst: impl Write,
    max: u64,
) -> std::io::Result<Outcome> {
    let mut buf: Vec<u8> = Vec::with_capacity(2 * CHUNK);
    let mut chunk = vec![0u8; CHUNK];
    let mut eof = false;
    let mut fill = |buf: &mut Vec<u8>, eof: &mut bool| -> std::io::Result<()> {
        let n = src.read(&mut chunk)?;
        if n == 0 {
            *eof = true;
        }
        buf.extend_from_slice(&chunk[..n]);
        Ok(())
    };

    // Preamble and the part's headers, up to the blank line.
    let open = format!("--{boundary}");
    let start = loop {
        if let Some(i) = memchr::memmem::find(&buf, open.as_bytes()) {
            if let Some(j) = memchr::memmem::find(&buf[i..], b"\r\n\r\n") {
                break i + j + 4;
            }
        }
        if eof || buf.len() > MAX_HEADERS {
            return Ok(Outcome::Invalid("no package in request"));
        }
        fill(&mut buf, &mut eof)?;
    };
    buf.drain(..start);

    // The body runs up to the next delimiter.
    let delim = format!("\r\n--{boundary}");
    let keep = delim.len() - 1;
    let mut written = 0u64;
    loop {
        if let Some(i) = memchr::memmem::find(&buf, delim.as_bytes()) {
            written += i as u64;
            if written > max {
                return Ok(Outcome::TooLarge);
            }
            dst.write_all(&buf[..i])?;
            return Ok(Outcome::Copied(written));
        }
        if eof {
            return Ok(Outcome::Invalid("invalid multipart body"));
        }
        if buf.len() > keep {
            let n = buf.len() - keep;
            written += n as u64;
            if written > max {
                return Ok(Outcome::TooLarge);
            }
            dst.write_all(&buf[..n])?;
            buf.drain(..n);
        }
        fill(&mut buf, &mut eof)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(b: &str, payload: &[u8]) -> Vec<u8> {
        let mut v = format!("--{b}\r\nContent-Type: application/octet-stream\r\nContent-Disposition: form-data; name=package; filename=package.nupkg; filename*=utf-8''package.nupkg\r\n\r\n").into_bytes();
        v.extend_from_slice(payload);
        v.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
        v
    }

    #[test]
    fn parses_boundary() {
        assert_eq!(
            boundary(r#"multipart/form-data; boundary="abc-1""#).as_deref(),
            Some("abc-1")
        );
        assert_eq!(
            boundary("Multipart/Form-Data;boundary=x").as_deref(),
            Some("x")
        );
        assert_eq!(boundary("application/octet-stream; boundary=x"), None);
        assert_eq!(boundary("multipart/form-data"), None);
    }

    #[test]
    fn copies_large_part_exactly() {
        // Bytes that look like the start of a delimiter must survive chunk edges.
        let payload: Vec<u8> = (0..300_000u32)
            .flat_map(|i| {
                if i % 977 == 0 {
                    b"\r\n--b".to_vec()
                } else {
                    vec![(i % 251) as u8]
                }
            })
            .collect();
        let mut out = Vec::new();
        match copy_first_part(&body("bnd", &payload)[..], "bnd", &mut out, u64::MAX).unwrap() {
            Outcome::Copied(n) => assert_eq!(n as usize, payload.len()),
            _ => panic!("not copied"),
        }
        assert_eq!(out, payload);
    }

    #[test]
    fn rejects_bad_bodies() {
        let mut out = Vec::new();
        assert!(matches!(
            copy_first_part(&b"garbage"[..], "b", &mut out, 10).unwrap(),
            Outcome::Invalid(_)
        ));
        let truncated = &body("b", b"abc")[..60];
        assert!(matches!(
            copy_first_part(truncated, "b", &mut out, 10).unwrap(),
            Outcome::Invalid(_)
        ));
        assert!(matches!(
            copy_first_part(&body("b", &[7u8; 100])[..], "b", &mut out, 10).unwrap(),
            Outcome::TooLarge
        ));
    }
}
