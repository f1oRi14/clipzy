//! Downloads with the HTTP client of Windows.

use std::ffi::c_void;

use windows::{
    Win32::Networking::WinHttp::{
        URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
        WINHTTP_INTERNET_SCHEME_HTTPS, WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_QUERY_FLAG_NUMBER,
        WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl,
        WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData,
        WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
    },
    core::{HSTRING, PCWSTR, w},
};

const USER_AGENT: &str = concat!("clipzy/", env!("CARGO_PKG_VERSION"));
const TIMEOUT_MS: i32 = 30_000;
const HTTP_OK: u32 = 200;

struct Handle(*mut c_void);

impl Handle {
    fn new(handle: *mut c_void) -> windows::core::Result<Self> {
        if handle.is_null() {
            Err(windows::core::Error::from_thread())
        } else {
            Ok(Self(handle))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// Reads `url`, following redirects. `on_data` receives each part and can stop
/// the download by returning an error.
pub fn get(url: &str, mut on_data: impl FnMut(&[u8]) -> Result<(), String>) -> Result<(), String> {
    let failed = |error: windows::core::Error| format!("Could not read {url}: {error}");
    let address: Vec<u16> = url.encode_utf16().collect();
    let mut parts = URL_COMPONENTS {
        dwStructSize: size_of::<URL_COMPONENTS>() as u32,
        dwHostNameLength: u32::MAX,
        dwUrlPathLength: u32::MAX,
        ..Default::default()
    };
    // SAFETY: `parts` points into `address`, which outlives it. Each handle is
    // closed after the ones that were opened from it.
    unsafe {
        WinHttpCrackUrl(&address, 0, &mut parts).map_err(failed)?;
        let text = |start: windows::core::PWSTR, length: u32| {
            HSTRING::from_wide(std::slice::from_raw_parts(start.0, length as usize))
        };
        let host = text(parts.lpszHostName, parts.dwHostNameLength);
        let path = text(parts.lpszUrlPath, parts.dwUrlPathLength);

        let session = Handle::new(WinHttpOpen(
            &HSTRING::from(USER_AGENT),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))
        .map_err(failed)?;
        WinHttpSetTimeouts(session.0, TIMEOUT_MS, TIMEOUT_MS, TIMEOUT_MS, TIMEOUT_MS)
            .map_err(failed)?;
        let connection =
            Handle::new(WinHttpConnect(session.0, &host, parts.nPort, 0)).map_err(failed)?;
        let flags = if parts.nScheme == WINHTTP_INTERNET_SCHEME_HTTPS {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let request = Handle::new(WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            &path,
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        ))
        .map_err(failed)?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(failed)?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(failed)?;

        let mut status = 0_u32;
        let mut status_size = size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &mut status_size,
            std::ptr::null_mut(),
        )
        .map_err(failed)?;
        if status != HTTP_OK {
            return Err(format!("{url} answered {status}"));
        }

        let mut data = vec![0_u8; 64 * 1024];
        loop {
            let mut read = 0;
            WinHttpReadData(
                request.0,
                data.as_mut_ptr().cast(),
                data.len() as u32,
                &mut read,
            )
            .map_err(failed)?;
            if read == 0 {
                return Ok(());
            }
            on_data(&data[..read as usize])?;
        }
    }
}

#[cfg(test)]
pub mod test_server {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    /// Answers one request per item and returns the address.
    pub fn serve(answers: Vec<(u16, Vec<u8>)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for (status, body) in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
                let head = format!(
                    "HTTP/1.1 {status} Answer\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                let _ = stream.write_all(&body);
            }
        });
        format!("http://{address}/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_arrives_complete_and_an_error_page_does_not() {
        let file: Vec<u8> = (0..300_000_u32).map(|value| value as u8).collect();
        let url = test_server::serve(vec![(200, file.clone()), (404, b"nothing".to_vec())]);

        let mut received = Vec::new();
        get(&url, |data| {
            received.extend_from_slice(data);
            Ok(())
        })
        .unwrap();
        assert!(received == file);

        let error = get(&url, |_| panic!("the error page was read")).unwrap_err();
        assert!(error.ends_with("answered 404"), "{error}");
    }

    #[test]
    fn the_reader_can_stop_the_download() {
        let url = test_server::serve(vec![(200, vec![0; 1_000_000])]);
        assert_eq!(
            get(&url, |_| Err("enough".to_owned())).unwrap_err(),
            "enough"
        );
    }
}
