//! HTTPS requests to the release feed: where its latest release page sends to, and
//! downloads with size limits on what is read.

use std::time::Duration;

use ureq::Agent;

const TIMEOUT: Duration = Duration::from_mins(2);

/// HTTPS only, redirects followed or not. Plain HTTP is accepted only for a feed on
/// this machine (`WINDOWS_LINK_UPDATE_URL` pointing at a local test server).
fn agent(url: &str, redirects: u32) -> Agent {
    Agent::config_builder()
        .https_only(!is_loopback(url))
        .max_redirects(redirects)
        .timeout_global(Some(TIMEOUT))
        .user_agent(concat!("windows-link/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn is_loopback(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = match host.find(']') {
        Some(end) => &host[..=end],
        None => host.rsplit_once(':').map_or(host, |(name, _port)| name),
    };
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// Where `url` sends to: the `Location` of its redirect, or `None` when the server
/// answers `404` (for example Forgejo when no release is published yet).
pub fn fetch_location(url: &str) -> Result<Option<String>, String> {
    let response = match agent(url, 0).get(url).call() {
        Ok(response) => response,
        Err(ureq::Error::StatusCode(404)) => return Ok(None),
        Err(err) => return Err(format!("GET {url}: {err}")),
    };
    if !response.status().is_redirection() {
        return Err(format!(
            "GET {url}: {} instead of a redirect",
            response.status()
        ));
    }
    response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .map(|value| Some(value.to_owned()))
        .ok_or_else(|| format!("GET {url}: a redirect without a location"))
}

pub fn fetch_bytes(url: &str, limit: u64) -> Result<Vec<u8>, String> {
    let mut response = agent(url, 10)
        .get(url)
        .call()
        .map_err(|err| format!("GET {url}: {err}"))?;
    response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|err| format!("GET {url}: {err}"))
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    use super::{fetch_location, is_loopback};

    fn serve_once(response: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(response.as_bytes());
        });
        format!("http://{addr}/miyabisun/windows-link/releases/latest")
    }

    #[test]
    fn plain_http_is_only_for_this_machine() {
        assert!(
            is_loopback("http://127.0.0.1:4799/latest"),
            "IPv4 loopback should be allowed"
        );
        assert!(
            is_loopback("http://localhost/latest"),
            "localhost should be allowed"
        );
        assert!(
            is_loopback("http://[::1]:80/x"),
            "IPv6 loopback with port should be allowed"
        );
        assert!(
            is_loopback("http://[::1]/x"),
            "IPv6 loopback should be allowed"
        );
        assert!(
            !is_loopback("http://192.168.1.100/latest"),
            "LAN address must require HTTPS"
        );
        assert!(
            !is_loopback("http://127.0.0.1.example.com/latest"),
            "spoofed loopback host must require HTTPS"
        );
        assert!(
            !is_loopback("https://git.sis.jp/x/y/releases/latest"),
            "HTTPS URL is not plain HTTP loopback"
        );
    }

    #[test]
    fn fetch_location_treats_404_as_unpublished_and_reads_redirect_location() {
        let missing = serve_once("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(
            fetch_location(&missing),
            Ok(None),
            "404 should mean no release is published"
        );

        let redirect = serve_once(
            "HTTP/1.1 303 See Other\r\nLocation: /miyabisun/windows-link/releases/tag/v0.1.62\r\nContent-Length: 0\r\n\r\n",
        );
        assert_eq!(
            fetch_location(&redirect),
            Ok(Some(
                "/miyabisun/windows-link/releases/tag/v0.1.62".to_owned()
            )),
            "303 redirect should return its Location header"
        );

        let server_err =
            serve_once("HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n");
        assert!(
            fetch_location(&server_err).is_err(),
            "500 should fail update check"
        );

        let ok_page = serve_once("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        assert!(
            fetch_location(&ok_page).is_err(),
            "200 without redirect should fail"
        );

        let no_location = serve_once("HTTP/1.1 303 See Other\r\nContent-Length: 0\r\n\r\n");
        assert!(
            fetch_location(&no_location).is_err(),
            "redirect without Location header should fail"
        );
    }
}
