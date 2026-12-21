use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use ureq::tls::Certificate;

use super::*;

/// A TLS server on the loopback that answers one request with `answer`, or
/// never does. Sends what it was asked.
struct Server {
    url: String,
    root: Certificate<'static>,
    seen: Receiver<String>,
}

fn serve(answer: Option<Vec<u8>>) -> Server {
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));
    let config = ServerConfig::builder_with_provider(Arc::new(crypto_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], key)
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}/path", listener.local_addr().unwrap());
    let (sender, seen) = channel();
    thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut tls = StreamOwned::new(ServerConnection::new(Arc::new(config)).unwrap(), tcp);
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            match tls.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(n) => request.extend_from_slice(&buffer[..n]),
            }
        }
        let _ = sender.send(String::from_utf8_lossy(&request).into_owned());
        match answer {
            Some(answer) => {
                let _ = tls.write_all(&answer);
                tls.conn.send_close_notify();
                let _ = tls.flush();
            }
            None => thread::sleep(Duration::from_secs(30)),
        }
    });
    Server {
        url,
        root: Certificate::from_der(cert.der().as_ref()).to_owned(),
        seen,
    }
}

fn ok(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn client(server: &Server) -> HttpsClient {
    HttpsClient::with_roots(vec![server.root.clone()], Duration::from_secs(5))
}

#[test]
fn a_verified_server_is_read_with_the_headers_sent() {
    let server = serve(Some(ok("hello")));
    let response = client(&server)
        .get(&server.url, &[("Authorization", "Bearer t0k")], 1024)
        .unwrap();
    assert_eq!(
        (response.status, response.body.as_slice()),
        (200, &b"hello"[..])
    );
    let request = server.seen.recv().unwrap().to_ascii_lowercase();
    assert!(request.starts_with("get /path http/1.1\r\n"), "{request}");
    assert!(
        request.contains("authorization: bearer t0k\r\n"),
        "{request}"
    );
}

#[test]
fn a_certificate_of_an_unknown_ca_is_refused() {
    let server = serve(Some(ok("hello")));
    let other = serve(None);
    let client = HttpsClient::with_roots(vec![other.root.clone()], Duration::from_secs(5));
    let error = client
        .get(&server.url, &[("Authorization", "Bearer t0k")], 1024)
        .unwrap_err();
    assert!(
        error.to_string().to_lowercase().contains("certificate"),
        "{error}"
    );
    // The handshake failed: the server never got the request, or the token.
    assert!(server.seen.recv().is_err());
}

#[test]
fn plain_http_is_refused() {
    let client = client(&serve(None));
    let error = client.get("http://127.0.0.1:1/x", &[], 1024).unwrap_err();
    assert_eq!(error.to_string(), "only HTTPS is allowed");
}

#[test]
fn a_redirect_is_answered_and_not_followed() {
    let target = serve(Some(ok("followed")));
    let server = serve(Some(
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\n\r\n",
            target.url
        )
        .into_bytes(),
    ));
    let response = client(&server)
        .get(&server.url, &[("Authorization", "Bearer t0k")], 1024)
        .unwrap();
    assert_eq!(response.status, 302);
    assert!(target.seen.try_recv().is_err());
}

#[test]
fn an_answer_over_the_bound_is_an_error() {
    let server = serve(Some(ok(&"x".repeat(2000))));
    let error = client(&server).get(&server.url, &[], 1000).unwrap_err();
    assert!(error.to_string().contains("larger than 1000"), "{error}");
}

#[test]
fn a_server_that_does_not_answer_runs_into_the_deadline() {
    let server = serve(None);
    let client = HttpsClient::with_roots(vec![server.root.clone()], Duration::from_millis(500));
    let started = Instant::now();
    assert!(client.get(&server.url, &[], 1024).is_err());
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// Downloads from `server`, answering what was written and how it went.
fn download(server: &Server, max: u64) -> (Vec<u8>, Result<Response, DownloadError>) {
    let mut out = Vec::new();
    let result = client(server).download(&server.url, &[], &mut out, max);
    (out, result)
}

fn chunked(chunks: &[&str], finished: bool) -> Vec<u8> {
    let mut answer =
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_string();
    for chunk in chunks {
        answer.push_str(&format!("{:x}\r\n{chunk}\r\n", chunk.len()));
    }
    if finished {
        answer.push_str("0\r\n\r\n");
    }
    answer.into_bytes()
}

#[test]
fn a_download_is_written_out_whole() {
    let large = "x".repeat(300_000);
    for answer in [ok(&large), chunked(&[&large[..1000], &large[1000..]], true)] {
        let (out, result) = download(&serve(Some(answer)), large.len() as u64);
        let response = result.unwrap();
        assert_eq!((response.status, response.body.len()), (200, 0));
        assert_eq!(out, large.as_bytes());
    }
}

#[test]
fn a_download_over_the_limit_stops_whatever_the_length_says() {
    let large = "x".repeat(200_000);
    let (out, result) = download(&serve(Some(ok(&large))), 100_000);
    assert!(matches!(result, Err(DownloadError::TooLarge)), "{result:?}");
    assert!(out.is_empty());
    // No length is said: only counting what arrives finds it.
    let (out, result) = download(&serve(Some(chunked(&[&large], true))), 100_000);
    assert!(matches!(result, Err(DownloadError::TooLarge)), "{result:?}");
    assert!(out.len() <= 100_000);
}

#[test]
fn a_download_that_ends_early_is_an_error() {
    for answer in [
        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort".to_vec(),
        chunked(&["short"], false),
        b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nshort".to_vec(),
    ] {
        let (_, result) = download(&serve(Some(answer.clone())), 1000);
        assert!(
            matches!(result, Err(DownloadError::Https(_))),
            "{}: {result:?}",
            String::from_utf8_lossy(&answer)
        );
    }
}

#[test]
fn another_status_is_answered_and_not_written() {
    let answer = b"HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnope";
    let (out, result) = download(&serve(Some(answer.to_vec())), 1);
    let response = result.unwrap();
    assert_eq!((response.status, &response.body[..]), (404, &b"nope"[..]));
    assert!(out.is_empty());
}

#[test]
fn a_path_is_sent_as_it_is_written() {
    let server = serve(Some(ok("")));
    let path = "/b//a/./../%20%2B%25%C3%BC/..";
    let url = server.url.replace("/path", path);
    let mut out = Vec::new();
    client(&server).download(&url, &[], &mut out, 1).unwrap();
    let request = server.seen.recv().unwrap();
    assert!(
        request.starts_with(&format!("GET {path} HTTP/1.1\r\n")),
        "{request}"
    );
}
