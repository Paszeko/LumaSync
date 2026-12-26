//! Synchronous HTTP transport trait with native platform implementations:
//! - Windows: Win32 `WinHTTP` (Schannel TLS + OS proxy, zero extra crates)
//! - Linux / macOS: `curl` (with `wget` fallback, OS TLS + CA store, zero extra crates)

use std::fmt;

/// Upper bound on downloaded HTTP response size (4 MiB) to protect RAM budget.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const USER_AGENT: &str = concat!("LumaSync/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum HttpError {
    InvalidUrl(String),
    OsError(&'static str, u32),
    HttpStatus(u32),
    ResponseTooLarge,
    InvalidUtf8,
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(msg) => write!(f, "invalid URL: {msg}"),
            Self::OsError(op, code) => write!(f, "HTTP {op} failed (code {code})"),
            Self::HttpStatus(code) => write!(f, "unexpected HTTP status {code}"),
            Self::ResponseTooLarge => write!(f, "HTTP response exceeded 4 MiB safety limit"),
            Self::InvalidUtf8 => write!(f, "HTTP response was not valid UTF-8"),
        }
    }
}

impl std::error::Error for HttpError {}

/// Synchronous HTTP GET abstraction so weather providers can be unit-tested offline.
pub trait HttpClient: Send + Sync {
    fn get(&self, url: &str, timeout_ms: u32) -> Result<String, HttpError>;
}

#[cfg(windows)]
pub type PlatformHttpClient = WinHttpClient;

#[cfg(unix)]
pub type PlatformHttpClient = UnixHttpClient;

#[cfg(windows)]
mod win_impl {
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Networking::WinHttp::{
        URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
        WINHTTP_INTERNET_SCHEME_HTTPS, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
        WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest,
        WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
        WinHttpSendRequest, WinHttpSetTimeouts,
    };

    use super::{HttpClient, HttpError, MAX_RESPONSE_BYTES, USER_AGENT};

    struct WinHttpHandle(*mut c_void);

    impl Drop for WinHttpHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a valid HINTERNET returned by WinHttp* and closed once on Drop.
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    /// Native Win32 WinHTTP client inheriting Windows Schannel TLS & system proxy settings.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct WinHttpClient;

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_slice_to_string(buf: &[u16], len: u32) -> String {
        let take = (len as usize).min(buf.len());
        String::from_utf16_lossy(&buf[..take])
    }

    impl HttpClient for WinHttpClient {
        fn get(&self, url: &str, timeout_ms: u32) -> Result<String, HttpError> {
            let url_wide = to_wide_null(url);
            let url_char_len = url_wide.len().saturating_sub(1) as u32;

            let mut host_buf = vec![0u16; 256];
            let mut path_buf = vec![0u16; 2048];
            let mut extra_buf = vec![0u16; 1024];

            let mut parts = URL_COMPONENTS {
                dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
                lpszHostName: host_buf.as_mut_ptr(),
                dwHostNameLength: host_buf.len() as u32,
                lpszUrlPath: path_buf.as_mut_ptr(),
                dwUrlPathLength: path_buf.len() as u32,
                lpszExtraInfo: extra_buf.as_mut_ptr(),
                dwExtraInfoLength: extra_buf.len() as u32,
                ..Default::default()
            };

            // SAFETY: `url_wide` is null-terminated and buffers in `parts` have valid lengths.
            let cracked =
                unsafe { WinHttpCrackUrl(url_wide.as_ptr(), url_char_len, 0, &mut parts) };
            if cracked == 0 {
                return Err(HttpError::InvalidUrl(url.to_string()));
            }

            let host = wide_slice_to_string(&host_buf, parts.dwHostNameLength);
            if host.is_empty() {
                return Err(HttpError::InvalidUrl("missing host".to_string()));
            }
            let path_part = wide_slice_to_string(&path_buf, parts.dwUrlPathLength);
            let extra_part = wide_slice_to_string(&extra_buf, parts.dwExtraInfoLength);
            let full_path = if path_part.is_empty() {
                format!("/{extra_part}")
            } else {
                format!("{path_part}{extra_part}")
            };

            let agent = to_wide_null(USER_AGENT);
            // SAFETY: Valid null-terminated user-agent string.
            let session_raw = unsafe {
                WinHttpOpen(
                    agent.as_ptr(),
                    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                )
            };
            if session_raw.is_null() {
                // SAFETY: Win32 thread-local last error.
                return Err(HttpError::OsError("WinHttpOpen", unsafe { GetLastError() }));
            }
            let session = WinHttpHandle(session_raw);

            let timeout_i32 = i32::try_from(timeout_ms)
                .unwrap_or(10_000)
                .clamp(500, 60_000);
            // SAFETY: `session.0` is an open WinHTTP session handle.
            let _ = unsafe {
                WinHttpSetTimeouts(
                    session.0,
                    timeout_i32,
                    timeout_i32,
                    timeout_i32,
                    timeout_i32,
                )
            };

            let host_wide = to_wide_null(&host);
            // SAFETY: `session.0` is valid and `host_wide` is null-terminated.
            let conn_raw = unsafe { WinHttpConnect(session.0, host_wide.as_ptr(), parts.nPort, 0) };
            if conn_raw.is_null() {
                // SAFETY: Win32 thread-local last error.
                return Err(HttpError::OsError("WinHttpConnect", unsafe {
                    GetLastError()
                }));
            }
            let conn = WinHttpHandle(conn_raw);

            let verb = to_wide_null("GET");
            let path_wide = to_wide_null(&full_path);
            let flags = if parts.nScheme == WINHTTP_INTERNET_SCHEME_HTTPS {
                WINHTTP_FLAG_SECURE
            } else {
                0
            };

            // SAFETY: `conn.0` is valid; verb and object path are null-terminated UTF-16.
            let req_raw = unsafe {
                WinHttpOpenRequest(
                    conn.0,
                    verb.as_ptr(),
                    path_wide.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    flags,
                )
            };
            if req_raw.is_null() {
                // SAFETY: Win32 thread-local last error.
                return Err(HttpError::OsError("WinHttpOpenRequest", unsafe {
                    GetLastError()
                }));
            }
            let req = WinHttpHandle(req_raw);

            // SAFETY: `req.0` is valid, no extra headers or optional body.
            let sent = unsafe {
                WinHttpSendRequest(req.0, std::ptr::null(), 0, std::ptr::null(), 0, 0, 0)
            };
            if sent == 0 {
                // SAFETY: Win32 thread-local last error.
                return Err(HttpError::OsError("WinHttpSendRequest", unsafe {
                    GetLastError()
                }));
            }

            // SAFETY: `req.0` was sent successfully.
            let recvd = unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) };
            if recvd == 0 {
                // SAFETY: Win32 thread-local last error.
                return Err(HttpError::OsError("WinHttpReceiveResponse", unsafe {
                    GetLastError()
                }));
            }

            let mut status_code: u32 = 0;
            let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
            // SAFETY: `status_code` is a valid u32 buffer matching `status_len`.
            let got_status = unsafe {
                WinHttpQueryHeaders(
                    req.0,
                    WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                    std::ptr::null(),
                    (&mut status_code as *mut u32).cast::<c_void>(),
                    &mut status_len,
                    std::ptr::null_mut(),
                )
            };
            if got_status == 0 {
                // SAFETY: Win32 thread-local last error.
                return Err(HttpError::OsError("WinHttpQueryHeaders", unsafe {
                    GetLastError()
                }));
            }
            if !(200..300).contains(&status_code) {
                return Err(HttpError::HttpStatus(status_code));
            }

            let mut body = Vec::with_capacity(8192);
            loop {
                let mut avail: u32 = 0;
                // SAFETY: `req.0` has received response headers.
                let ok_avail = unsafe { WinHttpQueryDataAvailable(req.0, &mut avail) };
                if ok_avail == 0 {
                    // SAFETY: Win32 thread-local last error.
                    return Err(HttpError::OsError("WinHttpQueryDataAvailable", unsafe {
                        GetLastError()
                    }));
                }
                if avail == 0 {
                    break;
                }
                let chunk_len = (avail as usize).min(65_536);
                if body.len().saturating_add(chunk_len) > MAX_RESPONSE_BYTES {
                    return Err(HttpError::ResponseTooLarge);
                }
                let start = body.len();
                body.resize(start + chunk_len, 0);
                let mut read_bytes: u32 = 0;
                // SAFETY: Target slice has `chunk_len` allocated bytes.
                let ok_read = unsafe {
                    WinHttpReadData(
                        req.0,
                        body[start..].as_mut_ptr().cast::<c_void>(),
                        chunk_len as u32,
                        &mut read_bytes,
                    )
                };
                if ok_read == 0 {
                    // SAFETY: Win32 thread-local last error.
                    return Err(HttpError::OsError("WinHttpReadData", unsafe {
                        GetLastError()
                    }));
                }
                body.truncate(start + read_bytes as usize);
                if read_bytes == 0 {
                    break;
                }
            }

            String::from_utf8(body).map_err(|_| HttpError::InvalidUtf8)
        }
    }
}

#[cfg(windows)]
pub use win_impl::WinHttpClient;

#[cfg(unix)]
mod unix_impl {
    use std::process::Command;

    use super::{HttpClient, HttpError, MAX_RESPONSE_BYTES, USER_AGENT};

    /// Zero-dependency Unix HTTP client using OS `curl` (with `wget` fallback).
    #[derive(Debug, Default, Clone, Copy)]
    pub struct UnixHttpClient;

    impl HttpClient for UnixHttpClient {
        fn get(&self, url: &str, timeout_ms: u32) -> Result<String, HttpError> {
            let secs = timeout_ms.div_ceil(1000).clamp(2, 60).to_string();

            let curl_res = Command::new("curl")
                .args(["-fsSL", "--max-time", &secs, "-A", USER_AGENT, url])
                .output();

            let output = match curl_res {
                Ok(out) => out,
                Err(_) => Command::new("wget")
                    .args(["-qO-", &format!("--timeout={secs}"), url])
                    .output()
                    .map_err(|_| HttpError::OsError("curl/wget", 127))?,
            };

            if !output.status.success() {
                let code = output.status.code().unwrap_or(1) as u32;
                return Err(HttpError::OsError("curl", code));
            }
            if output.stdout.len() > MAX_RESPONSE_BYTES {
                return Err(HttpError::ResponseTooLarge);
            }
            String::from_utf8(output.stdout).map_err(|_| HttpError::InvalidUtf8)
        }
    }
}

#[cfg(unix)]
pub use unix_impl::UnixHttpClient;
