//! A minimal HTTP/1.1 client for the metadata service.
//!
//! The service is plain HTTP on a link-local address and the supervisor
//! makes two kinds of request, so a few dozen lines over `TcpStream` do
//! instead of an HTTP stack in the image.

use std::borrow::Cow;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// The metadata service.
pub const METADATA_ADDR: &str = "169.254.169.254:80";

const MAX_RESPONSE: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Put,
}

#[derive(Clone)]
pub struct Request {
    pub method: Method,
    pub path: Cow<'static, str>,
    pub headers: Vec<(&'static str, String)>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Header values and bodies carry tokens and secrets: neither is printed.
impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(name, _)| *name).collect();
        write!(f, "{:?} {} {names:?}", self.method, self.path)
    }
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (<{} bytes>)", self.status, self.body.len())
    }
}

/// Sends one request and reads its answer.
pub trait Transport {
    fn send(&self, request: &Request) -> io::Result<Response>;
}

/// [`Transport`] over a fresh TCP connection per request.
pub struct HttpTransport {
    addr: SocketAddr,
    host: String,
    timeout: Duration,
}

impl HttpTransport {
    pub fn new(addr: SocketAddr, timeout: Duration) -> Self {
        HttpTransport {
            host: addr.ip().to_string(),
            addr,
            timeout,
        }
    }

    pub fn metadata_service() -> Self {
        let addr = METADATA_ADDR.parse().expect("a socket address");
        Self::new(addr, Duration::from_secs(5))
    }
}

impl Transport for HttpTransport {
    fn send(&self, request: &Request) -> io::Result<Response> {
        let mut stream = TcpStream::connect_timeout(&self.addr, self.timeout)?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;

        let method = match request.method {
            Method::Get => "GET",
            Method::Put => "PUT",
        };
        let mut head = format!(
            "{method} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: application/json\r\n",
            request.path, self.host
        );
        if request.method == Method::Put {
            head.push_str("Content-Length: 0\r\n");
        }
        for (name, value) in &request.headers {
            // A header value never carries a line break.
            if value.contains(['\r', '\n']) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "bad header value",
                ));
            }
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes())?;

        let mut raw = Vec::new();
        stream.take(MAX_RESPONSE + 1).read_to_end(&mut raw)?;
        if raw.len() as u64 > MAX_RESPONSE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "response too large",
            ));
        }
        parse_response(&raw)
    }
}

fn bad(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Parses a complete response read until the connection closed.
pub fn parse_response(raw: &[u8]) -> io::Result<Response> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| bad("truncated response head"))?;
    let head = std::str::from_utf8(&raw[..split]).map_err(|_| bad("response head is not UTF-8"))?;
    let body = &raw[split + 4..];

    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| {
            let mut parts = line.split(' ');
            parts.next().filter(|v| v.starts_with("HTTP/1."))?;
            parts.next()?.parse::<u16>().ok()
        })
        .ok_or_else(|| bad("bad status line"))?;

    let mut chunked = false;
    let mut length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") && value.eq_ignore_ascii_case("chunked") {
            chunked = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            length = value.parse::<usize>().ok();
        }
    }

    let body = if chunked {
        decode_chunked(body)?
    } else if let Some(length) = length {
        // The connection may close early; a short body is a failed request.
        body.get(..length)
            .ok_or_else(|| bad("truncated response body"))?
            .to_vec()
    } else {
        body.to_vec()
    };
    Ok(Response { status, body })
}

fn decode_chunked(mut data: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = data
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| bad("truncated chunk"))?;
        let size = std::str::from_utf8(&data[..eol])
            .ok()
            .and_then(|line| line.split(';').next())
            .and_then(|hex| usize::from_str_radix(hex.trim(), 16).ok())
            .ok_or_else(|| bad("bad chunk size"))?;
        data = &data[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        let chunk = data.get(..size).ok_or_else(|| bad("truncated chunk"))?;
        out.extend_from_slice(chunk);
        data = data.get(size + 2..).ok_or_else(|| bad("truncated chunk"))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn parses_a_response_with_content_length() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhelloEXTRA";
        let r = parse_response(raw).unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, b"hello".as_slice()));
    }

    #[test]
    fn parses_a_chunked_response() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n";
        assert_eq!(parse_response(raw).unwrap().body, b"abcde");
    }

    #[test]
    fn a_body_until_close_is_read_whole() {
        let raw = b"HTTP/1.0 404 Not Found\r\n\r\nnope";
        let r = parse_response(raw).unwrap();
        assert_eq!((r.status, r.body.as_slice()), (404, b"nope".as_slice()));
    }

    #[test]
    fn truncated_or_malformed_responses_are_errors() {
        for raw in [
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort".as_slice(),
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab".as_slice(),
            b"HTTP/1.1 200 OK".as_slice(),
            b"garbage\r\n\r\n".as_slice(),
            b"".as_slice(),
        ] {
            assert!(parse_response(raw).is_err(), "{raw:?}");
        }
    }

    #[test]
    fn talks_to_a_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for answer in ["tok", "{}"] {
                let (mut conn, _) = listener.accept().unwrap();
                let mut buf = [0u8; 2048];
                let n = conn.read(&mut buf).unwrap();
                seen.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                write!(
                    conn,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{answer}",
                    answer.len()
                )
                .unwrap();
            }
            seen
        });

        let transport = HttpTransport::new(addr, Duration::from_secs(5));
        let put = Request {
            method: Method::Put,
            path: "/latest/api/token".into(),
            headers: vec![("X-Origincloud-Metadata-Token-TTL-Seconds", "60".into())],
        };
        let get = Request {
            method: Method::Get,
            path: "/origin/v1/image-config".into(),
            headers: vec![("X-Origincloud-Metadata-Token", "tok".into())],
        };
        assert_eq!(transport.send(&put).unwrap().body, b"tok");
        assert_eq!(transport.send(&get).unwrap().body, b"{}");

        let seen = server.join().unwrap();
        assert!(seen[0].starts_with("PUT /latest/api/token HTTP/1.1\r\n"));
        assert!(seen[0].contains("Content-Length: 0\r\n"));
        assert!(seen[0].contains("X-Origincloud-Metadata-Token-TTL-Seconds: 60\r\n"));
        assert!(seen[1].starts_with("GET /origin/v1/image-config HTTP/1.1\r\n"));
        assert!(seen[1].contains("X-Origincloud-Metadata-Token: tok\r\n"));
    }

    #[test]
    fn a_refused_connection_is_an_error() {
        let addr = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let transport = HttpTransport::new(addr, Duration::from_secs(1));
        let get = Request {
            method: Method::Get,
            path: "/".into(),
            headers: vec![],
        };
        assert!(transport.send(&get).is_err());
    }
}
