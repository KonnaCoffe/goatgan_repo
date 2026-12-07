//! The HTTP client that talks to upstreams: where it follows redirects and how
//! much of an answer it reads into memory.

use std::net::IpAddr;
use std::time::Duration;

use reqwest::redirect::{Action, Attempt, Policy};
use reqwest::Url;

/// Redirects one upstream request follows.
const MAX_REDIRECTS: usize = 10;

/// The most an upstream answer read whole into memory (a search result, a
/// registry token, a Cargo `config.json`) may hold.
pub const MAX_DOCUMENT: usize = 16 << 20;

pub fn client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(60))
        .redirect(Policy::custom(redirect))
        .build()
}

fn redirect(a: Attempt) -> Action {
    // `previous` starts with the URL first asked for.
    let (Some(first), Some(last)) = (a.previous().first(), a.previous().last()) else {
        return a.follow();
    };
    if a.previous().len() > MAX_REDIRECTS {
        return a.error("too many redirects");
    }
    match refused(first, last, a.url()) {
        Some(why) => {
            let msg = format!("refused redirect to {}: {why}", a.url());
            a.error(msg)
        }
        None => a.follow(),
    }
}

/// Why a redirect from `last` to `next`, on a request first sent to `first`,
/// is not followed.
fn refused(first: &Url, last: &Url, next: &Url) -> Option<&'static str> {
    if last.scheme() == "https" && next.scheme() == "http" {
        return Some("it leaves https");
    }
    if local(next) && !local(first) {
        return Some("a local address");
    }
    None
}

/// Whether `u` names this machine or a link-local address (where cloud
/// metadata services answer). An upstream elsewhere may not send the server
/// there; one configured there may.
fn local(u: &Url) -> bool {
    let Some(host) = u.host_str() else {
        return false;
    };
    let ip = match host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        Ok(IpAddr::V6(v6)) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        Ok(ip) => ip,
        Err(_) => {
            let d = host.trim_end_matches('.').to_ascii_lowercase();
            return d == "localhost" || d.ends_with(".localhost");
        }
    };
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_link_local() || v4.is_unspecified(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Reads an upstream answer that is parsed whole, refusing one larger than `max`.
pub async fn read_limited(mut resp: reqwest::Response, max: usize) -> anyhow::Result<Vec<u8>> {
    let from = resp.url().clone();
    let too_big = || anyhow::anyhow!("upstream answer from {from} is larger than {max} bytes");
    if resp.content_length().is_some_and(|n| n > max as u64) {
        return Err(too_big());
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if out.len() + chunk.len() > max {
            return Err(too_big());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn answers_are_read_up_to_a_limit() {
        let resp = |n: usize| reqwest::Response::from(axum::http::Response::new(vec![b'x'; n]));
        assert_eq!(read_limited(resp(8), 8).await.unwrap().len(), 8);
        assert!(read_limited(resp(9), 8).await.is_err());
    }

    #[test]
    fn redirects() {
        let u = |s: &str| Url::parse(s).unwrap();
        let public = u("https://repo.example/maven2/a.jar");
        assert_eq!(
            refused(&public, &public, &u("https://cdn.example/a.jar")),
            None
        );
        assert!(refused(&public, &public, &u("http://cdn.example/a.jar")).is_some());
        assert!(refused(&public, &public, &u("https://169.254.169.254/latest/")).is_some());
        assert!(refused(&public, &public, &u("https://localhost:8080/admin")).is_some());
        // An upstream on this machine may move within it.
        let here = u("http://127.0.0.1:8081/repo/a.jar");
        assert_eq!(
            refused(&here, &here, &u("http://localhost:8082/a.jar")),
            None
        );
        // Internal upstreams are allowed, so private ranges are too.
        assert_eq!(
            refused(&public, &public, &u("https://10.0.0.5/a.jar")),
            None
        );
    }

    #[test]
    fn local_addresses() {
        for u in [
            "http://127.0.0.1/",
            "http://127.9.9.9:8080/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[fe80::1]/",
            "http://0.0.0.0/",
            "http://localhost:9/",
            "http://a.LOCALHOST./",
        ] {
            assert!(local(&Url::parse(u).unwrap()), "{u}");
        }
        for u in [
            "https://repo1.maven.org/maven2/",
            "http://10.0.0.5/",
            "http://192.168.1.1/",
            "http://[fd00::1]/",
            "http://localhost.example.com/",
        ] {
            assert!(!local(&Url::parse(u).unwrap()), "{u}");
        }
    }
}
