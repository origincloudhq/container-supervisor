//! AWS Signature Version 4, as far as reading an object needs it: a request
//! without a query, signed in its `Authorization` header.

use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

/// Whose signature it is, and for what.
pub struct Scope<'a> {
    pub access_key_id: &'a str,
    pub secret_access_key: &'a str,
    pub region: &'a str,
    pub service: &'a str,
    /// The time of the request, [`amz_date`]; `x-amz-date` says the same.
    pub date: &'a str,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        // Writing to a `String` cannot fail.
        let _ = write!(out, "{byte:02x}");
        out
    })
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hmac(key: &[u8], message: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(message.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// An object's key as a URL's path has it, which is also its canonical form
/// for S3: every byte but the unreserved ones and `/` is percent-encoded,
/// once, and nothing is normalised.
pub fn encode_key(key: &str) -> String {
    key.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
        out
    })
}

/// `YYYYMMDDTHHMMSSZ`, in UTC.
pub fn amz_date(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // The civil date of a day count, in eras of 400 years that begin on a
    // 1 March (Howard Hinnant's `civil_from_days`).
    let day = days + 719_468;
    let (era, of_era) = (day / 146_097, day % 146_097);
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * of_year + 2) / 153;
    let day = of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// The `Authorization` header of a request for `path`, already encoded, with
/// no query. `headers` are all the signed ones, `host` among them, their
/// names in lower case; `payload_hash` is the body's SHA-256 in hex.
pub fn authorization(
    scope: &Scope,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    payload_hash: &str,
) -> String {
    let mut headers = headers.to_vec();
    headers.sort_unstable_by_key(|(name, _)| *name);
    let signed = headers
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(";");
    let mut request = format!("{method}\n{path}\n\n");
    for (name, value) in &headers {
        let _ = writeln!(request, "{name}:{}", value.trim());
    }
    let _ = write!(request, "\n{signed}\n{payload_hash}");

    let day = &scope.date[..8];
    let credential_scope = format!("{day}/{}/{}/aws4_request", scope.region, scope.service);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{credential_scope}\n{}",
        scope.date,
        sha256_hex(request.as_bytes())
    );
    let mut key = format!("AWS4{}", scope.secret_access_key).into_bytes();
    for part in [day, scope.region, scope.service, "aws4_request"] {
        key = hmac(&key, part);
    }
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed}, Signature={}",
        scope.access_key_id,
        hex(&hmac(&key, &to_sign))
    )
}

#[cfg(test)]
mod tests {
    //! Against published vectors: AWS's SigV4 test suite
    //! (`awslabs/aws-c-auth`, `tests/aws-signing-test-suite/v4`) and the
    //! `GET Object` example of the S3 API reference, "Signature Calculations
    //! for the Authorization Header".

    use std::time::Duration;

    use super::*;

    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    /// The suite's `header-signed-request.txt`.
    fn suite(path: &str, token: Option<&str>) -> String {
        let scope = Scope {
            access_key_id: "AKIDEXAMPLE",
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            region: "us-east-1",
            service: "service",
            date: "20150830T123600Z",
        };
        let mut headers = vec![
            ("x-amz-date", "20150830T123600Z"),
            ("host", "example.amazonaws.com"),
        ];
        headers.extend(token.map(|token| ("x-amz-security-token", token)));
        authorization(&scope, "GET", path, &headers, EMPTY)
    }

    fn signed(headers: &str, signature: &str) -> String {
        format!(
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
             SignedHeaders={headers}, Signature={signature}"
        )
    }

    #[test]
    fn the_test_suite() {
        // The suite's case, the path its request line names, and the signature.
        for (case, key, signature) in [
            (
                "get-vanilla",
                "",
                "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31",
            ),
            (
                "get-utf8",
                "\u{1234}",
                "8318018e0b0f223aa2bbf98705b62bb787dc9c0e678f255a891fd03141be5d85",
            ),
            (
                "get-space-unnormalized",
                "example space/",
                "652487583200325589f1fba4c7e578f72c47cb61beeca81406b39ddec1366741",
            ),
            (
                "get-slash-unnormalized",
                "/",
                "c88bcd3d312d75078c0cd961d6deae3f4c754924b01669efcfcb439fd5e5b76e",
            ),
            (
                "get-relative-relative-unnormalized",
                "example1/example2/../..",
                "dc33e0856fd4baca4d7aa2146c38958283844764f38c74252a333df5e613003b",
            ),
        ] {
            assert_eq!(
                suite(&format!("/{}", encode_key(key)), None),
                signed("host;x-amz-date", signature),
                "{case}"
            );
        }
        assert_eq!(
            suite(
                "/",
                Some("6e86291e8372ff2a2260956d9b8aae1d763fbf315fa00fa31553b73ebf194267")
            ),
            signed(
                "host;x-amz-date;x-amz-security-token",
                "07ec1639c89043aa0e3e2de82b96708f198cceab042d4a97044c66dd9f74e7f8"
            ),
            "get-vanilla-with-session-token"
        );
    }

    #[test]
    fn the_s3_get_object_example() {
        let scope = Scope {
            access_key_id: "AKIAIOSFODNN7EXAMPLE",
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            region: "us-east-1",
            service: "s3",
            date: "20130524T000000Z",
        };
        let headers = [
            ("host", "examplebucket.s3.amazonaws.com"),
            ("range", "bytes=0-9"),
            ("x-amz-content-sha256", EMPTY),
            ("x-amz-date", "20130524T000000Z"),
        ];
        assert!(
            authorization(&scope, "GET", "/test.txt", &headers, EMPTY).ends_with(
                "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
            )
        );
        assert_eq!(sha256_hex(b""), EMPTY);
    }

    #[test]
    fn keys_are_encoded_once_and_not_normalised() {
        assert_eq!(
            encode_key("/a b+c%20//./../ü~-_.=&?#"),
            "/a%20b%2Bc%2520//./../%C3%BC~-_.%3D%26%3F%23"
        );
    }

    #[test]
    fn the_date_of_a_request() {
        for (seconds, date) in [
            (0, "19700101T000000Z"),
            (951_827_696, "20000229T123456Z"),
            (1_440_938_160, "20150830T123600Z"),
            (1_798_761_599, "20261231T235959Z"),
            (4_107_542_400, "21000301T000000Z"),
        ] {
            assert_eq!(amz_date(UNIX_EPOCH + Duration::from_secs(seconds)), date);
        }
    }
}
