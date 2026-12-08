//! Streaming scan of an `npm publish` document.
//!
//! The document carries each tarball as a base64 string in
//! `_attachments.<file>.data`. Parsing it whole would hold the document, the
//! string and the decoded bytes in memory at once (about 4x the package).
//! [`scan_publish`] instead streams over it: everything is copied into a small
//! "skeleton" except those data strings, which are only located. The tarball is
//! later decoded straight from the file ([`open_attachment`]).

use std::collections::HashMap;
use std::io::{self, BufRead, Read, Seek, SeekFrom};

use base64::engine::general_purpose::STANDARD;
use base64::read::DecoderReader;

/// The raw (still base64) bytes of one attachment inside the body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub off: u64,
    pub n: u64,
    /// The data contained `\/` sequences that must be removed.
    pub escaped: bool,
}

const MAX_SKELETON: usize = 64 << 20; // everything except attachment data
const MAX_KEY: usize = 64 << 10;
/// Objects and arrays open at once; serde_json refuses deeper documents anyway.
const MAX_DEPTH: usize = 128;

struct Frame {
    obj: bool,
    /// Objects: 0 expecting a key, 1 expecting ':', 2 in a value.
    state: u8,
    key: String,
}

struct Scanner<R> {
    r: R,
    pos: u64,
    out: Vec<u8>,
    stack: Vec<Frame>,
    spans: HashMap<String, Span>,
}

type Res<T> = Result<T, String>;

/// Returns the document with attachment data blanked out and the location of
/// each attachment's data, keyed by attachment file name.
pub fn scan_publish<R: Read>(r: R) -> Res<(Vec<u8>, HashMap<String, Span>)> {
    let mut s = Scanner {
        r: io::BufReader::with_capacity(256 << 10, r),
        pos: 0,
        out: Vec::new(),
        stack: Vec::new(),
        spans: HashMap::new(),
    };
    s.run()?;
    Ok((s.out, s.spans))
}

impl<R: BufRead> Scanner<R> {
    fn read_byte(&mut self) -> Res<Option<u8>> {
        let buf = self.r.fill_buf().map_err(|e| e.to_string())?;
        let Some(&b) = buf.first() else {
            return Ok(None);
        };
        self.r.consume(1);
        self.pos += 1;
        Ok(Some(b))
    }

    fn need_byte(&mut self, what: &str) -> Res<u8> {
        self.read_byte()?
            .ok_or_else(|| format!("invalid JSON: {what}"))
    }

    fn emit(&mut self, b: &[u8]) -> Res<()> {
        self.out.extend_from_slice(b);
        if self.out.len() > MAX_SKELETON {
            return Err("publish document is too large outside its attachments".into());
        }
        Ok(())
    }

    fn run(&mut self) -> Res<()> {
        while let Some(b) = self.read_byte()? {
            match b {
                b'{' | b'[' => {
                    if self.stack.len() == MAX_DEPTH {
                        return Err(format!(
                            "invalid JSON: nests deeper than {MAX_DEPTH} levels"
                        ));
                    }
                    self.stack.push(Frame {
                        obj: b == b'{',
                        state: 0,
                        key: String::new(),
                    })
                }
                b'}' | b']' => {
                    if self.stack.pop().is_none() {
                        return Err("invalid JSON: unbalanced brackets".into());
                    }
                }
                b':' => {
                    if let Some(t) = self.stack.last_mut().filter(|t| t.obj) {
                        t.state = 2;
                    }
                }
                b',' => {
                    if let Some(t) = self.stack.last_mut().filter(|t| t.obj) {
                        t.state = 0;
                    }
                }
                b'"' => {
                    self.string()?;
                    continue; // string() wrote its own output
                }
                _ => {}
            }
            self.emit(&[b])?;
        }
        Ok(())
    }

    /// Handles a string whose opening quote was just consumed.
    fn string(&mut self) -> Res<()> {
        let depth = self.stack.len();
        let is_key = self.stack.last().is_some_and(|t| t.obj && t.state == 0);
        if is_key {
            let raw = self.raw_string(MAX_KEY)?;
            let mut quoted = Vec::with_capacity(raw.len() + 2);
            quoted.push(b'"');
            quoted.extend_from_slice(&raw);
            quoted.push(b'"');
            let key: String =
                serde_json::from_slice(&quoted).map_err(|e| format!("invalid JSON key: {e}"))?;
            let t = self.stack.last_mut().expect("checked above");
            t.key = key;
            t.state = 1;
            return self.emit(&quoted);
        }
        // _attachments (top-level member) -> <file> -> data
        if depth == 3
            && self.stack[2].obj
            && self.stack[2].key == "data"
            && self.stack[1].obj
            && self.stack[0].key == "_attachments"
        {
            let sp = self.skip_data()?;
            let name = self.stack[1].key.clone();
            if self.spans.insert(name.clone(), sp).is_some() {
                return Err(format!("attachment {name:?} appears twice"));
            }
            return self.emit(b"\"\"");
        }
        let raw = self.raw_string(MAX_SKELETON)?;
        self.emit(b"\"")?;
        self.emit(&raw)?;
        self.emit(b"\"")
    }

    /// Reads up to the closing quote; returns the bytes between the quotes as written.
    fn raw_string(&mut self, limit: usize) -> Res<Vec<u8>> {
        let mut buf = Vec::new();
        loop {
            match self.need_byte("unterminated string")? {
                b'"' => return Ok(buf),
                b'\\' => {
                    let n = self.need_byte("unterminated string")?;
                    buf.extend_from_slice(&[b'\\', n]);
                }
                b => buf.push(b),
            }
            if buf.len() > limit {
                return Err("string too large".into());
            }
        }
    }

    /// Consumes an attachment's data string without storing it.
    fn skip_data(&mut self) -> Res<Span> {
        let mut sp = Span {
            off: self.pos,
            n: 0,
            escaped: false,
        };
        loop {
            let buf = self.r.fill_buf().map_err(|e| e.to_string())?;
            if buf.is_empty() {
                return Err("invalid JSON: unterminated attachment data".into());
            }
            let q = buf.iter().position(|&c| c == b'"');
            let bs = buf.iter().position(|&c| c == b'\\');
            let len = buf.len();
            match (q, bs) {
                (_, Some(bs)) if q.is_none_or(|q| bs < q) => {
                    // only "\/" is plausible inside base64; anything else is not data
                    self.advance(bs, &mut sp);
                    self.need_byte("unterminated attachment data")?;
                    if self.need_byte("unterminated attachment data")? != b'/' {
                        return Err("unsupported escape sequence in attachment data".into());
                    }
                    sp.n += 2;
                    sp.escaped = true;
                }
                (Some(q), _) => {
                    self.advance(q, &mut sp);
                    self.need_byte("unterminated attachment data")?; // closing quote
                    return Ok(sp);
                }
                _ => self.advance(len, &mut sp),
            }
        }
    }

    fn advance(&mut self, n: usize, sp: &mut Span) {
        self.r.consume(n);
        self.pos += n as u64;
        sp.n += n as u64;
    }
}

/// Removes the backslash of every `\/`.
struct StripSlashEscapes<R> {
    r: R,
    pending: bool,
}

impl<R: Read> Read for StripSlashEscapes<R> {
    fn read(&mut self, p: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.r.read(p)?;
            if n == 0 {
                return Ok(0);
            }
            let mut w = 0;
            for i in 0..n {
                let c = p[i];
                if c == b'\\' && !self.pending {
                    self.pending = true;
                    continue;
                }
                self.pending = false;
                p[w] = c;
                w += 1;
            }
            if w > 0 {
                return Ok(w); // a read of only backslashes must not look like EOF
            }
        }
    }
}

/// A reader that decodes the attachment's base64 data from the body as it is read.
/// Invalid base64 surfaces as an `InvalidData` error.
pub fn open_attachment<F: Read + Seek + 'static>(mut f: F, sp: Span) -> io::Result<Box<dyn Read>> {
    f.seek(SeekFrom::Start(sp.off))?;
    let raw = f.take(sp.n);
    let raw: Box<dyn Read> = if sp.escaped {
        Box::new(StripSlashEscapes {
            r: raw,
            pending: false,
        })
    } else {
        Box::new(raw)
    };
    Ok(Box::new(DecoderReader::new(raw, &STANDARD)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use std::io::Cursor;

    fn decode(body: &[u8], sp: Span) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        open_attachment(Cursor::new(body.to_vec()), sp)?.read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn skeleton_and_spans() {
        let tgz = vec![7u8; 300_000];
        let data = STANDARD.encode(&tgz);
        let body = format!(
            r#"{{"name":"@s/p","versions":{{"1.0.0":{{"data":"not an attachment","x":[1,"a\"b"]}}}},"_attachments":{{"@s/p-1.0.0.tgz":{{"content_type":"application/octet-stream","data":"{data}","length":300000}}}}}}"#
        );
        let (skel, spans) = scan_publish(body.as_bytes()).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&skel).unwrap();
        assert_eq!(v["_attachments"]["@s/p-1.0.0.tgz"]["data"], "");
        assert_eq!(v["_attachments"]["@s/p-1.0.0.tgz"]["length"], 300000);
        assert_eq!(v["versions"]["1.0.0"]["data"], "not an attachment");
        assert_eq!(v["versions"]["1.0.0"]["x"][1], "a\"b");
        assert_eq!(spans.len(), 1);
        assert_eq!(
            decode(body.as_bytes(), spans["@s/p-1.0.0.tgz"]).unwrap(),
            tgz
        );
    }

    #[test]
    fn escaped_slashes_are_removed() {
        let tgz: Vec<u8> = (0..=255u8).cycle().take(3000).collect();
        let data = STANDARD.encode(&tgz).replace('/', "\\/");
        assert!(data.contains("\\/"));
        let body = format!(r#"{{"_attachments":{{"a.tgz":{{"data":"{data}"}}}}}}"#);
        let (_, spans) = scan_publish(body.as_bytes()).unwrap();
        let sp = spans["a.tgz"];
        assert!(sp.escaped);
        assert_eq!(decode(body.as_bytes(), sp).unwrap(), tgz);
    }

    #[test]
    fn rejects_bad_documents() {
        for bad in [
            r#"{"a":"unterminated"#,
            r#"{"a":1}}"#,
            r#"{"_attachments":{"a.tgz":{"data":"AA\nAA"}}}"#,
            r#"{"_attachments":{"a.tgz":{"data":"QQ=="},"a.tgz":{"data":"QQ=="}}}"#,
        ] {
            assert!(scan_publish(bad.as_bytes()).is_err(), "{bad}");
        }
        let nested = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        assert!(scan_publish(nested(MAX_DEPTH).as_bytes()).is_ok());
        let err = scan_publish(nested(MAX_DEPTH + 1).as_bytes()).unwrap_err();
        assert!(err.contains("deeper"), "{err}");
        assert!(scan_publish("[".repeat(1 << 20).as_bytes()).is_err());

        let body = r#"{"_attachments":{"a.tgz":{"data":"!!!not-base64!!!"}}}"#;
        let (_, spans) = scan_publish(body.as_bytes()).unwrap();
        let err = decode(body.as_bytes(), spans["a.tgz"]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
