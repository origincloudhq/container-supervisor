//! Fetching against a stand-in metadata service and Secret Manager, with a
//! payload that is easy to spot wherever it must not be.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::sync::Mutex;

use serde_json::json;

use super::*;
use crate::config::model::{File, ImageRef, RestartPolicy};
use crate::https::HttpsError;
use crate::metadata::http::{Method, Request, Response};

const PAYLOAD: &[u8] = b"PAYLOAD-7f3a-do-not-print";
const TOKEN: &str = "ACCESS-TOKEN-91c2-do-not-print";

fn reference(name: &str) -> String {
    format!(
        "//secretmanager.origincloudapis.eu/projects/p/regions/r/secrets/{name}/versions/latest"
    )
}

fn config(env: &[&str], files: &[&str]) -> ContainerConfig {
    ContainerConfig {
        image: ImageRef {
            registry: "docker.io".into(),
            repository: "library/busybox".into(),
            tag: None,
            digest: None,
        },
        command: None,
        args: None,
        env: env
            .iter()
            .map(|name| {
                (
                    name.to_string(),
                    EnvValue::Secret(SecretRef::new(reference(name))),
                )
            })
            .collect::<BTreeMap<_, _>>(),
        files: files
            .iter()
            .map(|name| File {
                path: format!("/{name}"),
                mode: 0o400,
                source: FileSource::Secret(SecretRef::new(reference(name))),
            })
            .collect(),
        volume_mounts: vec![],
        working_dir: None,
        user: None,
        restart_policy: RestartPolicy::Always,
        registry_credentials: None,
    }
}

/// Answers `GET`s of the service account token with `answers`, in order, and
/// then with a token.
#[derive(Default)]
struct Metadata {
    answers: Mutex<VecDeque<(u16, Vec<u8>)>>,
    token_requests: Arc<Mutex<u32>>,
}

impl Transport for Metadata {
    fn send(&self, request: &Request) -> io::Result<Response> {
        let (status, body) = if request.method == Method::Put {
            (200, b"session".to_vec())
        } else {
            assert_eq!(request.path, "/latest/meta-data/service-account/token");
            *self.token_requests.lock().unwrap() += 1;
            self.answers.lock().unwrap().pop_front().unwrap_or_else(|| {
                let token = json!({
                    "access_token": TOKEN,
                    "token_type": "Bearer",
                    "expires_at": "2026-12-21T00:05:00Z",
                });
                (200, token.to_string().into_bytes())
            })
        };
        Ok(Response { status, body })
    }
}

type Answer = Result<(u16, String), HttpsError>;

/// Records the URLs asked for and answers each with `answer`.
struct Api {
    answer: Box<dyn Fn(&str) -> Answer + Send + Sync>,
    asked: Mutex<Vec<String>>,
}

impl Api {
    fn new(answer: impl Fn(&str) -> Answer + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Api {
            answer: Box::new(answer),
            asked: Mutex::default(),
        })
    }
}

impl Https for Api {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        _max_body: u64,
    ) -> Result<Response, HttpsError> {
        assert_eq!(
            headers,
            [("Authorization", format!("Bearer {TOKEN}").as_str())]
        );
        self.asked.lock().unwrap().push(url.to_string());
        (self.answer)(url).map(|(status, body)| Response {
            status,
            body: body.into_bytes(),
        })
    }
}

fn found(payload: &[u8]) -> Answer {
    let body = json!({
        "secretVersion": "projects/p/regions/r/secrets/s/versions/3",
        "payload": { "data": STANDARD.encode(payload) },
    });
    Ok((200, body.to_string()))
}

fn fetcher(metadata: Metadata, api: &Arc<Api>) -> SecretFetcher {
    SecretFetcher::new(Box::new(metadata), api.clone())
}

/// What a failed fetch says, checked for what it must not say.
fn failure(metadata: Metadata, api: &Arc<Api>, config: &ContainerConfig) -> String {
    let error = fetcher(metadata, api).fetch(config).unwrap_err();
    let said = format!("{error} {error:?}");
    let encoded = STANDARD.encode(PAYLOAD);
    for secret in [std::str::from_utf8(PAYLOAD).unwrap(), &encoded, TOKEN] {
        assert!(!said.contains(secret), "{said}");
    }
    error.to_string()
}

#[test]
fn every_reference_is_accessed_with_one_token_at_every_fetch() {
    let api = Api::new(|_| found(PAYLOAD));
    let metadata = Metadata::default();
    let tokens = metadata.token_requests.clone();
    let fetcher = fetcher(metadata, &api);
    let config = config(&["DB"], &["key"]);

    let secrets = fetcher.fetch(&config).unwrap();
    assert_eq!(
        secrets.env,
        [("DB".to_string(), Payload::new(PAYLOAD.to_vec()))]
    );
    assert_eq!(secrets.files, [(0, Payload::new(PAYLOAD.to_vec()))]);
    assert_eq!(*tokens.lock().unwrap(), 1);
    assert!(!format!("{secrets:?}").contains("PAYLOAD"));

    fetcher.fetch(&config).unwrap();
    assert_eq!(*tokens.lock().unwrap(), 2);
    assert_eq!(
        api.asked.lock().unwrap()[..],
        ["DB", "key", "DB", "key"].map(|name| format!(
            "https://secretmanager.origincloudapis.eu/v1beta1/projects/p/regions/r/secrets/\
             {name}/versions/latest:access"
        ))
    );
}

#[test]
fn a_block_without_secrets_asks_nobody() {
    let api = Api::new(|_| panic!("asked"));
    let metadata = Metadata::default();
    let tokens = metadata.token_requests.clone();
    let config = config(&[], &[]);
    assert!(!names_secrets(&config));
    fetcher(metadata, &api).fetch(&config).unwrap();
    assert_eq!(*tokens.lock().unwrap(), 0);
}

#[test]
fn any_bytes_and_none_are_payloads() {
    let api = Api::new(|url| {
        if url.contains("/empty/") {
            Ok((200, r#"{"payload":{}}"#.to_string()))
        } else {
            found(b"\0\xff\n")
        }
    });
    let secrets = fetcher(Metadata::default(), &api)
        .fetch(&config(&[], &["bytes", "empty"]))
        .unwrap();
    assert_eq!(secrets.files[0].1.expose(), b"\0\xff\n");
    assert_eq!(secrets.files[1].1.expose(), b"");
}

#[test]
fn a_payload_with_a_nul_byte_is_not_an_environment_variable() {
    let api = Api::new(|_| found(&[PAYLOAD, b"\0"].concat()));
    let said = failure(Metadata::default(), &api, &config(&["DB_PASSWORD"], &[]));
    assert!(said.starts_with("env.DB_PASSWORD: "), "{said}");
    assert!(said.contains("NUL"), "{said}");
}

#[test]
fn the_api_error_names_the_field_reason_message_and_request_id() {
    let api = Api::new(|url| {
        if url.contains("/one/") {
            return found(PAYLOAD);
        }
        let body = json!({ "error": {
            "code": 403,
            "status": "PERMISSION_DENIED",
            "message": format!("may not access\nwith {TOKEN}"),
            "details": [
                { "@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "FORBIDDEN" },
                { "@type": "type.googleapis.com/google.rpc.RequestInfo", "requestId": "req-42" },
            ],
        }});
        Ok((403, body.to_string()))
    });
    let said = failure(
        Metadata::default(),
        &api,
        &config(&[], &["one", "one", "two"]),
    );
    assert_eq!(
        said,
        "files[2].secret: cannot fetch the secret: Secret Manager answers 403 FORBIDDEN: \
         may not access with <redacted> (request id req-42)"
    );
}

#[test]
fn an_answer_that_cannot_be_used_is_never_repeated() {
    let encoded = STANDARD.encode(PAYLOAD);
    let too_large = STANDARD.encode(vec![b'a'; MAX_PAYLOAD + 1]);
    for (status, body) in [
        (200, format!("not json {encoded}")),
        (200, format!(r#"{{"payload":{{"data":"{encoded}"}}"#)),
        (200, format!(r#"{{"payload":{{"data":"{encoded}!!"}}}}"#)),
        (200, format!(r#"{{"payload":"{encoded}"}}"#)),
        (200, format!(r#"{{"data":"{encoded}"}}"#)),
        (200, format!(r#"{{"payload":{{"data":"{too_large}"}}}}"#)),
        (500, format!("<html>{encoded}</html>")),
        (302, encoded.clone()),
    ] {
        let api = Api::new(move |_| Ok((status, body.clone())));
        let said = failure(Metadata::default(), &api, &config(&["A"], &[]));
        assert!(said.starts_with("env.A: "), "{said}");
    }
}

#[test]
fn a_broken_connection_says_what_went_wrong() {
    let api = Api::new(|_| Err(HttpsError::new("timeout: global")));
    let said = failure(Metadata::default(), &api, &config(&["A"], &[]));
    assert!(
        said.ends_with("no answer from Secret Manager: timeout: global"),
        "{said}"
    );
}

#[test]
fn without_a_token_nothing_is_asked_of_the_api() {
    let cases: [(&[(u16, &str)], &str); 3] = [
        (&[(404, "")], "runs as no service account"),
        (&[(503, "")], "answers 503"),
        (&[(200, "{}")], "cannot be used"),
    ];
    for (answers, expected) in cases {
        let metadata = Metadata {
            answers: Mutex::new(
                answers
                    .iter()
                    .map(|(status, body)| (*status, body.as_bytes().to_vec()))
                    .collect(),
            ),
            ..Metadata::default()
        };
        let api = Api::new(|_| panic!("asked"));
        let said = failure(metadata, &api, &config(&["A"], &[]));
        assert!(said.contains(expected), "{said}");
    }
}

#[test]
fn a_refused_session_token_is_renewed_once() {
    let api = Api::new(|_| found(PAYLOAD));
    let refused = |times: usize| Metadata {
        answers: Mutex::new(vec![(401, Vec::new()); times].into()),
        ..Metadata::default()
    };
    assert!(
        fetcher(refused(1), &api)
            .fetch(&config(&["A"], &[]))
            .is_ok()
    );
    let said = failure(refused(2), &api, &config(&["A"], &[]));
    assert!(said.contains("401"), "{said}");
}
