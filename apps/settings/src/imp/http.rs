//! Just enough HTTPS for the update check: a GET into memory, a GET into
//! a file with progress, and a SHA-256 of what came down.
//!
//! WinHTTP rather than a Rust HTTP stack: it uses the system's TLS, proxy
//! settings and certificate store, and costs no dependency. Redirects are
//! followed by WinHTTP itself, which release downloads rely on (GitHub
//! answers an asset URL with a redirect to its storage host).

use std::io::Write;
use std::path::Path;

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_QUERY_CONTENT_LENGTH,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

pub(crate) type Result<T> = std::result::Result<T, String>;

const USER_AGENT: &str = concat!("GroveShell/", env!("CARGO_PKG_VERSION"));

/// A WinHTTP handle, closed when dropped.
struct Handle(*mut core::ffi::c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: a handle WinHTTP returned and nothing else closes.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// `https://host/path?query` split into host and path. Anything that is
/// not HTTPS is refused: an update must not travel in the clear.
fn split_url(url: &str) -> Result<(&str, &str)> {
    let rest = url.strip_prefix("https://").ok_or_else(|| format!("not an https URL: {url}"))?;
    Ok(match rest.find('/') {
        Some(slash) => (&rest[..slash], &rest[slash..]),
        None => (rest, "/"),
    })
}

/// An open response: the session, connection and request handles kept
/// alive together, the request already sent and answered with a 200.
struct Response {
    request: Handle,
    _connection: Handle,
    _session: Handle,
}

/// Sends a GET. `Ok(None)` is a 404: for the update check that is an
/// answer ("nothing published yet"), not a failure.
fn get(url: &str, accept: &str) -> Result<Option<Response>> {
    let (host, path) = split_url(url)?;
    // SAFETY: every string passed is a live HSTRING for the duration of
    // its call; each handle is owned by a `Handle` that closes it.
    unsafe {
        let session = Handle(WinHttpOpen(
            &HSTRING::from(USER_AGENT),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ));
        if session.0.is_null() {
            return Err(format!("could not start WinHTTP: {}", windows::core::Error::from_win32()));
        }
        let connection = Handle(WinHttpConnect(session.0, &HSTRING::from(host), 443, 0));
        if connection.0.is_null() {
            return Err(format!("could not reach {host}: {}", windows::core::Error::from_win32()));
        }
        let request = Handle(WinHttpOpenRequest(
            connection.0,
            &HSTRING::from("GET"),
            &HSTRING::from(path),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ));
        if request.0.is_null() {
            return Err(format!("could not open the request: {}", windows::core::Error::from_win32()));
        }
        let headers: Vec<u16> = format!("Accept: {accept}\r\n").encode_utf16().collect();
        WinHttpSendRequest(request.0, Some(&headers), None, 0, 0, 0)
            .map_err(|e| format!("could not reach {host}: {e}"))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(|e| format!("no answer from {host}: {e}"))?;
        let status = query_number(&request, WINHTTP_QUERY_STATUS_CODE).unwrap_or(0);
        match status {
            200 => Ok(Some(Response { request, _connection: connection, _session: session })),
            404 => Ok(None),
            _ => Err(format!("{host} answered {status}")),
        }
    }
}

/// A numeric response header, such as the status code or content length.
fn query_number(request: &Handle, header: u32) -> Option<u64> {
    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: `value` is a live u32 of the size passed.
    unsafe {
        WinHttpQueryHeaders(
            request.0,
            header | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut value as *mut u32 as *mut core::ffi::c_void),
            &mut size,
            std::ptr::null_mut(),
        )
        .ok()?;
    }
    Some(value as u64)
}

impl Response {
    /// Reads the body a chunk at a time, handing each to `sink`.
    fn read(&self, mut sink: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let mut available = 0u32;
            // SAFETY: plain query on a live request.
            unsafe { WinHttpQueryDataAvailable(self.request.0, &mut available) }
                .map_err(|e| format!("the download stopped: {e}"))?;
            if available == 0 {
                return Ok(());
            }
            let wanted = (available as usize).min(buffer.len());
            let mut read = 0u32;
            // SAFETY: `buffer` holds at least `wanted` bytes.
            unsafe { WinHttpReadData(self.request.0, buffer.as_mut_ptr() as *mut _, wanted as u32, &mut read) }
                .map_err(|e| format!("the download stopped: {e}"))?;
            if read == 0 {
                return Ok(());
            }
            sink(&buffer[..read as usize])?;
        }
    }
}

/// GETs `url` into memory; `None` if there is nothing there (404).
pub(crate) fn get_bytes(url: &str, accept: &str) -> Result<Option<Vec<u8>>> {
    let Some(response) = get(url, accept)? else { return Ok(None) };
    let mut body = Vec::new();
    response.read(|chunk| {
        body.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(Some(body))
}

/// GETs `url` into the file at `path`, calling `progress(received, total)`
/// as it goes (`total` is 0 when the server does not say).
pub(crate) fn download(url: &str, path: &Path, mut progress: impl FnMut(u64, u64)) -> Result<()> {
    let response = get(url, "application/octet-stream")?.ok_or_else(|| format!("{url} is gone"))?;
    let total = query_number(&response.request, WINHTTP_QUERY_CONTENT_LENGTH).unwrap_or(0);
    let mut file = std::fs::File::create(path).map_err(|e| format!("could not create {}: {e}", path.display()))?;
    let mut received = 0u64;
    response.read(|chunk| {
        file.write_all(chunk).map_err(|e| format!("could not write {}: {e}", path.display()))?;
        received += chunk.len() as u64;
        progress(received, total);
        Ok(())
    })?;
    file.flush().map_err(|e| format!("could not write {}: {e}", path.display()))
}

/// SHA-256 of `bytes`, as lowercase hex.
pub(crate) fn sha256_hex(bytes: &[u8]) -> Result<String> {
    use windows::Win32::Security::Cryptography::{
        BCryptCloseAlgorithmProvider, BCryptHash, BCryptOpenAlgorithmProvider, BCRYPT_ALG_HANDLE,
        BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS, BCRYPT_SHA256_ALGORITHM,
    };
    let mut digest = [0u8; 32];
    // SAFETY: the provider is closed on every path; `digest` is exactly
    // SHA-256's output size.
    unsafe {
        let mut algorithm = BCRYPT_ALG_HANDLE::default();
        BCryptOpenAlgorithmProvider(&mut algorithm, BCRYPT_SHA256_ALGORITHM, PCWSTR::null(), BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0))
            .ok()
            .map_err(|e| format!("could not start SHA-256: {e}"))?;
        let status = BCryptHash(algorithm, None, bytes, &mut digest);
        let _ = BCryptCloseAlgorithmProvider(algorithm, 0);
        status.ok().map_err(|e| format!("could not hash the download: {e}"))?;
    }
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_split_into_host_and_path() {
        assert_eq!(
            split_url("https://api.github.com/repos/a/b/releases/latest").unwrap(),
            ("api.github.com", "/repos/a/b/releases/latest")
        );
        assert_eq!(split_url("https://example.com").unwrap(), ("example.com", "/"));
    }

    #[test]
    fn plain_http_is_refused() {
        assert!(split_url("http://example.com/setup.exe").is_err());
    }

    /// Talks to the real GitHub API; run by hand with `--ignored`.
    #[test]
    #[ignore = "network"]
    fn a_real_latest_release_comes_back() {
        let body = get_bytes("https://api.github.com/repos/BurntSushi/ripgrep/releases/latest", "application/vnd.github+json")
            .unwrap()
            .expect("ripgrep has releases");
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["tag_name"].is_string(), "{json}");
        assert!(get_bytes("https://api.github.com/repos/rust-lang/this-repo-does-not-exist/releases/latest", "application/json")
            .unwrap()
            .is_none());
    }

    #[test]
    fn sha256_matches_the_known_digest() {
        assert_eq!(sha256_hex(b"abc").unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
