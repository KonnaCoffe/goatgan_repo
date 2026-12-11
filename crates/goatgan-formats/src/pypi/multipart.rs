//! `multipart/form-data` bodies read from a spooled file, for the upload
//! API. Fields are kept in memory (up to [`MAX_FIELD`] each); the one file
//! part is copied to a scratch file, so memory use does not depend on its size.

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

/// Largest text field (the long description is the largest one sent).
const MAX_FIELD: usize = 4 << 20;
/// Largest part header block.
const MAX_HEADERS: usize = 16 << 10;
const CHUNK: usize = 64 << 10;

pub struct Form {
    pub fields: Vec<(String, String)>,
    /// The file part: its `filename` and where its bytes are.
    pub file: Option<(String, tempfile::NamedTempFile)>,
}

impl Form {
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// The boundary of a `multipart/form-data` content type.
pub fn boundary(content_type: &str) -> Option<String> {
    let (kind, params) = content_type.split_once(';')?;
    if !kind.trim().eq_ignore_ascii_case("multipart/form-data") {
        return None;
    }
    params.split(';').find_map(|p| {
        let (k, v) = p.split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case("boundary")
            .then(|| v.trim().trim_matches('"').to_string())
            .filter(|b| !b.is_empty() && b.len() <= 200)
    })
}

struct Buf {
    src: File,
    data: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl Buf {
    /// Makes at least `n` unread bytes available, unless the file ends first.
    fn fill(&mut self, n: usize) -> std::io::Result<()> {
        while self.data.len() - self.pos < n && !self.eof {
            if self.pos > 0 {
                self.data.drain(..self.pos);
                self.pos = 0;
            }
            let start = self.data.len();
            self.data.resize(start + CHUNK, 0);
            let got = self.src.read(&mut self.data[start..])?;
            self.data.truncate(start + got);
            self.eof = got == 0;
        }
        Ok(())
    }

    fn rest(&self) -> &[u8] {
        &self.data[self.pos..]
    }
}

/// Reads a form. `Ok(Err)` = the body is not a valid form.
pub fn read(body: &Path, boundary: &str, tmp_dir: &Path) -> std::io::Result<Result<Form, String>> {
    let mut b = Buf {
        src: File::open(body)?,
        data: Vec::new(),
        pos: 0,
        eof: false,
    };
    let first = format!("--{boundary}");
    let delim = format!("\r\n--{boundary}");
    let mut form = Form {
        fields: Vec::new(),
        file: None,
    };

    // Preamble up to the first boundary.
    loop {
        b.fill(first.len() + 2)?;
        let rest = b.rest();
        if let Some(i) = memchr::memmem::find(rest, first.as_bytes()) {
            b.pos += i + first.len();
            break;
        }
        if b.eof {
            return Ok(Err("no form boundary in the body".into()));
        }
        b.pos += rest.len().saturating_sub(first.len());
    }

    loop {
        // After a boundary: `--` ends the form, CRLF starts a part.
        b.fill(2)?;
        match b.rest().get(..2) {
            Some(b"--") => return Ok(Ok(form)),
            Some(b"\r\n") => b.pos += 2,
            _ => return Ok(Err("malformed form boundary".into())),
        }

        // Part headers, up to an empty line.
        b.fill(MAX_HEADERS + 4)?;
        let Some(end) = memchr::memmem::find(b.rest(), b"\r\n\r\n") else {
            return Ok(Err("form part headers are missing or too long".into()));
        };
        let headers = String::from_utf8_lossy(&b.rest()[..end]).into_owned();
        b.pos += end + 4;
        let Some(disposition) = headers.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-disposition")
                .then(|| v.trim().to_string())
        }) else {
            return Ok(Err("form part without Content-Disposition".into()));
        };
        let param = |name: &str| {
            disposition.split(';').skip(1).find_map(|p| {
                let (k, v) = p.split_once('=')?;
                (k.trim() == name).then(|| v.trim().trim_matches('"').to_string())
            })
        };
        let Some(name) = param("name") else {
            return Ok(Err("form part without a name".into()));
        };

        // The body, up to the next delimiter.
        match param("filename") {
            Some(filename) => {
                if form.file.is_some() {
                    return Ok(Err("more than one file in the form".into()));
                }
                let mut out = tempfile::NamedTempFile::new_in(tmp_dir)?;
                if !copy_until(&mut b, delim.as_bytes(), |chunk| out.write_all(chunk))? {
                    return Ok(Err("form ends inside a part".into()));
                }
                out.flush()?;
                form.file = Some((filename, out));
            }
            None => {
                let mut value = Vec::new();
                let mut too_long = false;
                let ok = copy_until(&mut b, delim.as_bytes(), |chunk| {
                    if value.len() + chunk.len() > MAX_FIELD {
                        too_long = true;
                    } else {
                        value.extend_from_slice(chunk);
                    }
                    Ok(())
                })?;
                if !ok {
                    return Ok(Err("form ends inside a part".into()));
                }
                if too_long {
                    return Ok(Err(format!("form field {name:?} is too long")));
                }
                form.fields
                    .push((name, String::from_utf8_lossy(&value).into_owned()));
            }
        }
    }
}

/// Hands the bytes before `delim` to `sink` and moves past `delim`.
/// `false` = the input ended first.
fn copy_until(
    b: &mut Buf,
    delim: &[u8],
    mut sink: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    loop {
        b.fill(CHUNK)?;
        let rest = b.rest();
        if let Some(i) = memchr::memmem::find(rest, delim) {
            sink(&rest[..i])?;
            b.pos += i + delim.len();
            return Ok(true);
        }
        if b.eof {
            return Ok(false);
        }
        // Keep a tail that could be the start of the delimiter.
        let safe = rest.len().saturating_sub(delim.len() - 1);
        sink(&rest[..safe])?;
        b.pos += safe;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_fields_and_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut body = Vec::new();
        body.extend_from_slice(
            b"--XyZ\r\nContent-Disposition: form-data; name=\":action\"\r\n\r\nfile_upload\r\n",
        );
        body.extend_from_slice(
            b"--XyZ\r\nContent-Disposition: form-data; name=\"name\"\r\n\r\ndemo\r\n",
        );
        body.extend_from_slice(
            b"--XyZ\r\nContent-Disposition: form-data; name=\"content\"; filename=\"demo-1.0.tar.gz\"\r\nContent-Type: application/octet-stream\r\n\r\n",
        );
        body.extend_from_slice(&payload);
        body.extend_from_slice(b"\r\n--XyZ--\r\n");
        let p = dir.path().join("body");
        std::fs::write(&p, &body).unwrap();

        assert_eq!(
            boundary("multipart/form-data; boundary=XyZ").as_deref(),
            Some("XyZ")
        );
        let form = read(&p, "XyZ", dir.path()).unwrap().unwrap();
        assert_eq!(form.field(":action"), Some("file_upload"));
        assert_eq!(form.field("name"), Some("demo"));
        let (name, file) = form.file.unwrap();
        assert_eq!(name, "demo-1.0.tar.gz");
        assert_eq!(std::fs::read(file.path()).unwrap(), payload);

        std::fs::write(
            &p,
            b"--XyZ\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\nunterminated",
        )
        .unwrap();
        assert!(read(&p, "XyZ", dir.path()).unwrap().is_err());
    }
}
