//! `Range` reads of blobs.

use axum::body::Body as AxumBody;
use tokio_util::io::ReaderStream;

use super::Ctx;
use crate::service::{Body, Served};

/// A single `Range: bytes=...` against a blob of `size` bytes: `None` when the
/// header is not one to honor (another unit, several ranges: the whole blob
/// is sent), `Err` when it cannot be satisfied (416), else the inclusive range.
pub(super) fn parse_range(h: &str, size: u64) -> Option<Result<(u64, u64), ()>> {
    let (unit, spec) = h.trim().split_once('=')?;
    if !unit.trim().eq_ignore_ascii_case("bytes") || spec.contains(',') {
        return None;
    }
    let (a, b) = match spec.trim().split_once('-') {
        Some(ab) => ab,
        None => return Some(Err(())),
    };
    let num = |s: &str| s.trim().parse::<u64>().map_err(|_| ());
    let r = (|| match (a.trim(), b.trim()) {
        ("", "") => Err(()),
        ("", n) => {
            let n = num(n)?;
            if n == 0 || size == 0 {
                return Err(());
            }
            Ok((size.saturating_sub(n), size - 1))
        }
        (s, "") => {
            let s = num(s)?;
            if s >= size {
                return Err(());
            }
            Ok((s, size - 1))
        }
        (s, e) => {
            let (s, e) = (num(s)?, num(e)?);
            if s > e || s >= size {
                return Err(());
            }
            Ok((s, e.min(size - 1)))
        }
    })();
    Some(r)
}

/// `len` bytes from `start` of a served blob: a ranged read from the store
/// when possible, else by skipping through the body.
pub(super) async fn slice(
    ctx: &Ctx<'_>,
    served: Served,
    start: u64,
    len: u64,
) -> anyhow::Result<AxumBody> {
    use tokio::io::AsyncReadExt;
    let mut r = match served.body {
        Body::Bytes(b) => {
            return Ok(AxumBody::from(
                b.slice(start as usize..(start + len) as usize),
            ));
        }
        Body::Blob(r) => r,
    };
    if let Some(sha) = &served.sha256 {
        match ctx.st.svc.blobs.open_range(sha, start, len).await {
            Ok(part) => return Ok(AxumBody::from_stream(ReaderStream::new(part))),
            Err(e) => tracing::debug!(%sha, err = %e, "ranged read failed; skipping instead"),
        }
    }
    tokio::io::copy(&mut (&mut r).take(start), &mut tokio::io::sink()).await?;
    Ok(AxumBody::from_stream(ReaderStream::new(r.take(len))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        let ok = |h, size| parse_range(h, size).map(|r| r.ok());
        assert_eq!(ok("bytes=0-3", 10), Some(Some((0, 3))));
        assert_eq!(ok("bytes=5-", 10), Some(Some((5, 9))));
        assert_eq!(ok("bytes=-4", 10), Some(Some((6, 9))));
        assert_eq!(ok("bytes=-40", 10), Some(Some((0, 9))));
        assert_eq!(ok("bytes=8-100", 10), Some(Some((8, 9))));
        assert_eq!(ok("Bytes = 1-1", 10), Some(Some((1, 1))));
        for bad in [
            "bytes=10-",
            "bytes=4-3",
            "bytes=-0",
            "bytes=x-1",
            "bytes=-",
            "bytes=5",
        ] {
            assert_eq!(ok(bad, 10), Some(None), "{bad}");
        }
        assert_eq!(ok("bytes=0-", 0), Some(None));
        assert_eq!(ok("items=0-1", 10), None);
        assert_eq!(ok("bytes=0-1,4-5", 10), None);
    }
}
