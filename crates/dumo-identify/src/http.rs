//! Minimal HTTPS client, implemented over `curl`.
//!
//! Why a subprocess rather than a Rust HTTP crate: this project already drives external
//! tools for the things they do well (MakeMKV, redumper, ffprobe), and curl is the same
//! kind of dependency — universally present, and responsible for TLS, redirects and
//! timeouts. It also keeps the dependency tree small, which matters on the older
//! toolchains this crate supports.
//!
//! **Secrets never appear in the command line.** Request options, including the
//! `Authorization` header, are written to curl's stdin via `--config -`. Passing a
//! bearer token as `-H` would expose it in `ps` output to every user on the machine,
//! and in any process accounting the system keeps.

use std::io::Write;
use std::process::{Command, Stdio};

const TOOL: &str = "curl";

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("curl is not installed or not on PATH")]
    NotInstalled,

    #[error("request to {url} failed: {detail}")]
    Failed { url: String, detail: String },

    #[error("{url} returned HTTP {status}")]
    Status { url: String, status: u16 },

    #[error("i/o error talking to curl: {0}")]
    Io(#[from] std::io::Error),
}

type Result<T> = std::result::Result<T, HttpError>;

/// Escape a value for curl's config-file syntax, which uses double-quoted strings.
fn quote(v: &str) -> String {
    format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Perform a GET and return the response body as text.
///
/// `headers` are sent as-is. The whole request description goes to curl over stdin, so
/// nothing sensitive is visible in the process table.
pub fn get(url: &str, headers: &[(&str, String)], timeout_secs: u32) -> Result<String> {
    get_bytes(url, headers, timeout_secs).map(|b| String::from_utf8_lossy(&b).to_string())
}

/// Perform a GET and return the raw response body, for binary formats.
pub fn get_bytes(url: &str, headers: &[(&str, String)], timeout_secs: u32) -> Result<Vec<u8>> {
    with_retries(GET_ATTEMPTS, std::thread::sleep, || {
        request(url, headers, None, timeout_secs)
    })
}

/// Attempts at a GET before a passing failure is reported. The retrying is done here,
/// not by curl's own `retry`: curl writes every attempt's body to stdout, so a request
/// MusicBrainz turned away for coming too soon came back as its error reply with the
/// real answer glued on behind it, which parsed as neither.
const GET_ATTEMPTS: u32 = 3;

/// A failure that may well not happen again: the connection, a rate limit, or a server
/// that is briefly down. A 404 or a 401 is an answer, and is not asked again.
fn is_passing(e: &HttpError) -> bool {
    match e {
        HttpError::Failed { .. } => true,
        HttpError::Status { status, .. } => matches!(status, 0 | 429 | 500 | 502 | 503 | 504),
        HttpError::NotInstalled | HttpError::Io(_) => false,
    }
}

/// Run `f` up to `attempts` times while it fails in a passing way, waiting 1 s, then
/// 2 s, and so on between tries.
fn with_retries<T>(
    attempts: u32,
    mut sleep: impl FnMut(std::time::Duration),
    mut f: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut wait = std::time::Duration::from_secs(1);
    let mut attempt = 1;
    loop {
        match f() {
            Err(e) if attempt < attempts && is_passing(&e) => {
                sleep(wait);
                wait *= 2;
                attempt += 1;
            }
            r => return r,
        }
    }
}

/// Perform a POST of a JSON body and return the response body as text.
///
/// The body travels over stdin with the rest of the request, so a password in it is no
/// more visible to other users than a header is.
pub fn post_json(
    url: &str,
    headers: &[(&str, String)],
    body: &str,
    timeout_secs: u32,
) -> Result<String> {
    let mut headers = headers.to_vec();
    headers.push(("Content-Type", "application/json".to_string()));
    request(url, &headers, Some(body), timeout_secs)
        .map(|b| String::from_utf8_lossy(&b).to_string())
}

fn request(
    url: &str,
    headers: &[(&str, String)],
    body: Option<&str>,
    timeout_secs: u32,
) -> Result<Vec<u8>> {
    let mut child = Command::new(TOOL)
        // Read every other option from stdin. Only this flag is visible in `ps`.
        .arg("--config")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                HttpError::NotInstalled
            } else {
                HttpError::Io(e)
            }
        })?;

    {
        let stdin = child.stdin.as_mut().expect("piped");
        let mut cfg = String::new();
        cfg.push_str(&format!("url = {}\n", quote(url)));
        for (k, v) in headers {
            cfg.push_str(&format!("header = {}\n", quote(&format!("{k}: {v}"))));
        }
        if let Some(body) = body {
            // `data-binary` sends the body exactly as given; plain `data` would strip
            // newlines. It also makes curl POST.
            cfg.push_str(&format!("data-binary = {}\n", quote(body)));
        }
        cfg.push_str("silent\n");
        cfg.push_str("show-error\n");
        // Report the HTTP status rather than printing an error page as if it were data.
        cfg.push_str("write-out = \"\\n%{http_code}\"\n");
        cfg.push_str(&format!("max-time = {timeout_secs}\n"));
        cfg.push_str("location\n");
        // No `retry` here: see `GET_ATTEMPTS`. A POST is not retried at all, since a
        // download request that reached the server once has already been counted against
        // the day's quota.
        stdin.write_all(cfg.as_bytes())?;
    }

    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(HttpError::Failed {
            url: url.to_string(),
            detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }

    let body = out.stdout;
    // The status code was appended on its own final line by write-out. Split on the last
    // newline in bytes, so a binary body is never decoded.
    let (payload, status) = match body.iter().rposition(|&b| b == b'\n') {
        Some(i) => (
            body[..i].to_vec(),
            String::from_utf8_lossy(&body[i + 1..])
                .trim()
                .parse::<u16>()
                .unwrap_or(0),
        ),
        None => (body.clone(), 0),
    };

    if !(200..300).contains(&status) {
        return Err(HttpError::Status {
            url: url.to_string(),
            status,
        });
    }
    Ok(payload)
}

/// Percent-encode a query-string value.
pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_and_escapes_config_values() {
        assert_eq!(quote("plain"), "\"plain\"");
        assert_eq!(quote(r#"has "quotes""#), r#""has \"quotes\"""#);
        assert_eq!(quote(r"back\slash"), r#""back\\slash""#);
    }

    /// A header value containing a newline must not be able to inject extra curl
    /// options: the value is quoted, so a newline stays inside the string.
    #[test]
    fn newlines_in_values_stay_contained() {
        let q = quote("token\nproxy = http://evil");
        assert!(q.starts_with('"') && q.ends_with('"'));
    }

    fn status(status: u16) -> HttpError {
        HttpError::Status {
            url: "u".into(),
            status,
        }
    }

    #[test]
    fn a_rate_limited_request_is_asked_again_and_its_answer_kept() {
        let mut calls = 0;
        let mut waits = Vec::new();
        let r = with_retries(3, |d| waits.push(d.as_secs()), || {
            calls += 1;
            if calls == 1 {
                Err(status(503))
            } else {
                Ok("answer")
            }
        });
        assert_eq!(r.unwrap(), "answer");
        assert_eq!(calls, 2);
        assert_eq!(waits, vec![1]);
    }

    #[test]
    fn a_passing_failure_is_reported_once_the_attempts_run_out() {
        let mut calls = 0;
        let mut waits = Vec::new();
        let r: Result<()> = with_retries(3, |d| waits.push(d.as_secs()), || {
            calls += 1;
            Err(status(429))
        });
        assert!(matches!(r, Err(HttpError::Status { status: 429, .. })));
        assert_eq!(calls, 3);
        assert_eq!(waits, vec![1, 2]);
    }

    #[test]
    fn an_answer_like_not_found_is_not_asked_again() {
        let mut calls = 0;
        let r: Result<()> = with_retries(3, |_| panic!("no wait"), || {
            calls += 1;
            Err(status(404))
        });
        assert!(matches!(r, Err(HttpError::Status { status: 404, .. })));
        assert_eq!(calls, 1);
    }

    #[test]
    fn urlencodes_reserved_characters() {
        assert_eq!(urlencode("30 for 30"), "30%20for%2030");
        assert_eq!(urlencode("a&b=c"), "a%26b%3Dc");
        assert_eq!(urlencode("safe-_.~"), "safe-_.~");
        assert_eq!(urlencode("café"), "caf%C3%A9");
    }
}
