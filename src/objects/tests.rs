//! Fetching against a stand-in metadata service and S3, with content and
//! credentials that are easy to spot wherever they must not be.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::Mutex;

use super::*;
use crate::https::HttpsError;
use crate::metadata::http::{Method, Request, Response};

const CONTENT: &[u8] = b"OBJECT-CONTENT-5a0c-do-not-print";
const KEY_ID: &str = "ACCESSKEYID-77d1-do-not-print";
const SECRET_KEY: &str = "SECRETACCESSKEY-b3e9-do-not-print";
const TOKEN: &str = "S3TOKEN-04af-do-not-print";

const PATH: &str = "/latest/meta-data/iam/security-credentials/";

/// Answers the credentials' `GET`s with `answers`, in order, and then with
/// the service account's id and credentials.
#[derive(Default)]
struct Metadata {
    answers: Mutex<VecDeque<(u16, Vec<u8>)>>,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Metadata {
    fn answering(answers: &[(u16, &str)]) -> Self {
        Metadata {
            answers: Mutex::new(
                answers
                    .iter()
                    .map(|(status, body)| (*status, body.as_bytes().to_vec()))
                    .collect(),
            ),
            ..Metadata::default()
        }
    }
}

impl Transport for Metadata {
    fn send(&self, request: &Request) -> io::Result<Response> {
        if request.method == Method::Put {
            return Ok(Response {
                status: 200,
                body: b"session".to_vec(),
            });
        }
        self.asked.lock().unwrap().push(request.path.to_string());
        let (status, body) = self.answers.lock().unwrap().pop_front().unwrap_or_else(|| {
            let body = if request.path == PATH {
                "sa-1\n".to_string()
            } else {
                assert_eq!(request.path, format!("{PATH}sa-1"));
                format!(
                    r#"{{"Code":"Success","AccessKeyId":"{KEY_ID}","SecretAccessKey":"{SECRET_KEY}","Token":"{TOKEN}","Expiration":"2026-12-22T12:00:00Z"}}"#
                )
            };
            (200, body.into_bytes())
        });
        Ok(Response { status, body })
    }
}

/// What S3 does with one request: writes to the file and answers.
type Answer = Box<dyn Fn(&mut dyn Write) -> Result<Response, DownloadError> + Send + Sync>;

/// The URL and the headers of a request.
type Asked = (String, Vec<(String, String)>);

/// Records what is asked and answers each request with the next answer, the
/// last one for ever.
struct S3 {
    answers: Mutex<VecDeque<Answer>>,
    asked: Mutex<Vec<Asked>>,
}

impl S3 {
    fn new(answers: Vec<Answer>) -> Arc<Self> {
        Arc::new(S3 {
            answers: Mutex::new(answers.into()),
            asked: Mutex::default(),
        })
    }
}

impl Download for S3 {
    fn download(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        out: &mut dyn Write,
        max_body: u64,
    ) -> Result<Response, DownloadError> {
        assert_eq!(max_body, 64 * 1024 * 1024);
        self.asked.lock().unwrap().push((
            url.to_string(),
            headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
        ));
        let mut answers = self.answers.lock().unwrap();
        let answer = answers.pop_front().expect("an answer");
        let result = answer(out);
        if answers.is_empty() {
            answers.push_back(answer);
        }
        result
    }
}

fn found(content: &'static [u8]) -> Answer {
    Box::new(move |out| {
        out.write_all(content).map_err(DownloadError::Write)?;
        Ok(Response {
            status: 200,
            body: Vec::new(),
        })
    })
}

fn refused(status: u16, code: &'static str, message: String) -> Answer {
    Box::new(move |_| {
        let body = format!(
            "<?xml version=\"1.0\"?><Error><Code>{code}</Code><Message>{message}</Message>\
             <Token-0>{TOKEN}</Token-0><RequestId>req-7</RequestId></Error>"
        );
        Ok(Response {
            status,
            body: body.into_bytes(),
        })
    })
}

/// Writes some content and then fails.
fn broken(error: fn() -> DownloadError) -> Answer {
    Box::new(move |out| {
        out.write_all(CONTENT).map_err(DownloadError::Write)?;
        Err(error())
    })
}

fn object(path: &str, key: &str) -> File {
    let bucket =
        "//objectstorage.origincloudapis.eu/projects/p/regions/eu-central1/buckets/my.bucket";
    File {
        path: path.to_string(),
        mode: 0o400,
        source: FileSource::Object(ObjectRef::new(bucket, key).unwrap()),
    }
}

fn inline(path: &str) -> File {
    File {
        path: path.to_string(),
        mode: 0o400,
        source: FileSource::Content("x".to_string()),
    }
}

/// Fetches `files`, which must fail; checks that the failure says nothing it
/// must not and left no file behind.
fn failure(metadata: Metadata, s3: &Arc<S3>, files: &[File]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let error = ObjectFetcher::new(Box::new(metadata), s3.clone())
        .fetch(files, dir.path())
        .unwrap_err();
    let said = format!("{error} {error:?}");
    for secret in [
        std::str::from_utf8(CONTENT).unwrap(),
        KEY_ID,
        SECRET_KEY,
        TOKEN,
    ] {
        assert!(!said.contains(secret), "{said}");
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    error.to_string()
}

#[test]
fn every_object_is_fetched_with_a_signed_request_at_every_fetch() {
    let s3 = S3::new(vec![found(CONTENT)]);
    let metadata = Metadata::default();
    let asked = metadata.asked.clone();
    let fetcher = ObjectFetcher::new(Box::new(metadata), s3.clone());
    let files = [
        inline("/inline"),
        object("/a", "dir//../a b+%ü"),
        object("/b", "b"),
    ];

    for _ in 0..2 {
        let dir = tempfile::tempdir().unwrap();
        fetcher.fetch(&files, dir.path()).unwrap();
        for index in [1, 2] {
            assert_eq!(fs::read(file_path(dir.path(), index)).unwrap(), CONTENT);
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
    // One set of credentials per fetch, and no earlier one is used again.
    assert_eq!(asked.lock().unwrap()[..2], [PATH, &format!("{PATH}sa-1")]);
    assert_eq!(asked.lock().unwrap().len(), 4);

    let asked = s3.asked.lock().unwrap();
    assert_eq!(asked.len(), 4);
    let (url, headers) = &asked[0];
    assert_eq!(
        url,
        "https://objectstorage.eu-central1.origincloud.zone/my.bucket/dir//../a%20b%2B%25%C3%BC"
    );
    let header = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, value)| value.as_str())
            .unwrap()
    };
    assert_eq!(header("x-amz-security-token"), TOKEN);
    assert_eq!(header("x-amz-content-sha256"), sha256_hex(b""));
    let date = header("x-amz-date");
    let authorization = header("authorization");
    assert!(
        authorization.starts_with(&format!(
            "AWS4-HMAC-SHA256 Credential={KEY_ID}/{}/eu-central1/s3/aws4_request, \
             SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token, Signature=",
            &date[..8]
        )),
        "{authorization}"
    );
}

#[test]
fn a_block_without_objects_asks_nobody() {
    let s3 = S3::new(vec![]);
    let metadata = Metadata::default();
    let asked = metadata.asked.clone();
    let files = [inline("/a")];
    assert!(!names_objects(&files));
    let dir = tempfile::tempdir().unwrap();
    ObjectFetcher::new(Box::new(metadata), s3)
        .fetch(&files, dir.path())
        .unwrap();
    assert!(asked.lock().unwrap().is_empty());
}

#[test]
fn s3s_error_names_the_field_code_message_and_request_id() {
    for (status, code) in [(404, "NoSuchKey"), (403, "AccessDenied")] {
        let message = format!("no &amp; no\nfor {KEY_ID} {SECRET_KEY} {TOKEN}");
        let s3 = S3::new(vec![found(CONTENT), refused(status, code, message)]);
        let dir = tempfile::tempdir().unwrap();
        let files = [object("/a", "a"), object("/b", "b")];
        let said = ObjectFetcher::new(Box::new(Metadata::default()), s3)
            .fetch(&files, dir.path())
            .unwrap_err()
            .to_string();
        assert_eq!(
            said,
            format!(
                "files[1].object: cannot fetch the object: S3 answers {status} {code}: no & no \
                 for <redacted> <redacted> <redacted> (request id req-7)"
            )
        );
        assert!(!file_path(dir.path(), 1).exists());
    }
}

#[test]
fn expired_credentials_are_replaced_at_the_next_fetch() {
    let s3 = S3::new(vec![
        refused(400, "ExpiredToken", "expired".to_string()),
        found(CONTENT),
    ]);
    let metadata = Metadata::default();
    let asked = metadata.asked.clone();
    let fetcher = ObjectFetcher::new(Box::new(metadata), s3);
    let files = [object("/a", "a")];
    let dir = tempfile::tempdir().unwrap();
    let said = fetcher.fetch(&files, dir.path()).unwrap_err().to_string();
    assert!(said.contains("400 ExpiredToken: expired"), "{said}");
    fetcher.fetch(&files, dir.path()).unwrap();
    assert_eq!(asked.lock().unwrap().len(), 4);
}

#[test]
fn an_answer_without_s3s_error_is_never_repeated() {
    let s3 = S3::new(vec![Box::new(|_| {
        Ok(Response {
            status: 503,
            body: CONTENT.to_vec(),
        })
    })]);
    let said = failure(Metadata::default(), &s3, &[object("/a", "a")]);
    assert!(said.ends_with("S3 answers 503"), "{said}");
}

#[test]
fn a_download_that_fails_leaves_nothing_behind() {
    type Failing = fn() -> DownloadError;
    let cases: [(Failing, &str); 3] = [
        (
            || DownloadError::Https(HttpsError::new("the download broke off")),
            "no complete answer from S3: the download broke off",
        ),
        (
            || DownloadError::TooLarge,
            "the object is larger than 64 MiB",
        ),
        (
            || DownloadError::Write(io::Error::from_raw_os_error(libc::ENOSPC)),
            "the tmpfs under /run is too small for all the files",
        ),
    ];
    for (error, expected) in cases {
        let s3 = S3::new(vec![broken(error)]);
        let said = failure(Metadata::default(), &s3, &[object("/a", "a")]);
        assert!(said.starts_with("files[0].object: "), "{said}");
        assert!(said.contains(expected), "{said}");
    }
}

#[test]
fn without_credentials_nothing_is_asked_of_s3() {
    let credentials = format!(r#"{{"AccessKeyId":"{KEY_ID}","SecretAccessKey":"{SECRET_KEY}"}}"#);
    let cases: [(&[(u16, &str)], &str); 7] = [
        (&[(404, "")], "runs as no service account"),
        (&[(429, "")], "answers 429"),
        (&[(200, "sa-1"), (503, "")], "answers 503"),
        (&[(200, "../token")], "cannot be used"),
        (&[(200, "a\r\nb")], "cannot be used"),
        (&[(200, "sa-1"), (200, &credentials)], "cannot be used"),
        (&[(401, ""), (401, "")], "answers 401"),
    ];
    for (answers, expected) in cases {
        let s3 = S3::new(vec![]);
        let said = failure(Metadata::answering(answers), &s3, &[object("/a", "a")]);
        assert!(said.contains(expected), "{said}");
    }
}

#[test]
fn a_refused_session_token_is_renewed_once() {
    let s3 = S3::new(vec![found(CONTENT)]);
    let dir = tempfile::tempdir().unwrap();
    ObjectFetcher::new(Box::new(Metadata::answering(&[(401, "")])), s3)
        .fetch(&[object("/a", "a")], dir.path())
        .unwrap();
}
