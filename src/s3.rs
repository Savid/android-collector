//! Stores files in an S3-compatible bucket: one signed PUT per file, addressed by path.
//!
//! An object is named after the SHA-256 of its content and never replaced, so a login that
//! may only add objects is enough, and a repeated upload is harmless.
use ring::hmac;
use std::{fs::File, path::Path};

use crate::http;

#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Store {
    pub endpoint: String,
    pub bucket: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default = "region")]
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    /// Larger files are reported but not stored.
    #[serde(default = "max_mb")]
    pub max_mb: u64,
    /// Also transfer files over mobile data and other metered connections.
    #[serde(default)]
    pub metered: bool,
}
// The configuration can end up in a message or a panic. The secret must not.
impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Store({}/{})", self.endpoint, self.bucket)
    }
}
fn region() -> String {
    "us-east-1".into()
}
fn max_mb() -> u64 {
    500
}

impl Store {
    pub fn validate(&self) -> Result<(), String> {
        let uri = http::endpoint(&self.endpoint)?;
        if !matches!(uri.path_and_query().map(|p| p.as_str()), None | Some("/")) {
            return Err("files.endpoint must not contain a path".into());
        }
        // Nothing here needs URL encoding, so the signed path is the one sent.
        let plain = |s: &str, extra: &str| {
            s.chars()
                .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
        };
        if self.bucket.is_empty() || !plain(&self.bucket, ".-") {
            return Err("files.bucket is not a bucket name".into());
        }
        if !plain(&self.prefix, "/._-") || self.prefix.starts_with('/') {
            return Err(
                "files.prefix takes letters, digits and / . _ -, not starting with /".into(),
            );
        }
        if self.access_key_id.is_empty()
            || self.secret_access_key.is_empty()
            || !plain(&self.region, "-")
            || !(1..=5000).contains(&self.max_mb)
        {
            return Err(
                "files needs access_key_id and secret_access_key, and max_mb from 1 to 5000".into(),
            );
        }
        Ok(())
    }

    pub fn key(&self, sha256: &str) -> String {
        format!("{}{sha256}", self.prefix)
    }

    /// An object of the same name counts as stored: only the same bytes have that name.
    pub fn put(&self, file: &Path, sha256: &str, content_type: &str) -> Result<(), String> {
        let mut file = File::open(file).map_err(|e| e.to_string())?;
        let length = file.metadata().map_err(|e| e.to_string())?.len();
        let endpoint = self.endpoint.trim_end_matches('/');
        let path = format!("/{}/{}", self.bucket, self.key(sha256));
        let host = http::endpoint(endpoint)?.authority().unwrap().to_string();
        // The signature covers single spaces only.
        let content_type = content_type
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let date = crate::stamp().replace(['-', ':'], "");
        let mut headers = vec![
            ("content-type", content_type.as_str()),
            ("host", &host),
            ("if-none-match", "*"),
            ("x-amz-content-sha256", sha256),
            ("x-amz-date", &date),
        ];
        headers.retain(|(_, v)| !v.is_empty());
        let authorization = self.authorization("PUT", &path, &headers, sha256, &date);
        headers.retain(|(k, _)| *k != "host"); // sent with every request
        headers.push(("authorization", &authorization));
        let headers: Vec<_> = headers
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let answer = http::request(
            "PUT",
            &format!("{endpoint}{path}"),
            &headers,
            &mut file,
            length,
        )
        .and_then(http::Reply::finish)
        .map_err(|e| format!("file store unreachable: {e}"))?;
        match answer.status {
            200..=299 | 412 => Ok(()),
            status => {
                let body = String::from_utf8_lossy(&answer.body);
                let code = body
                    .split_once("<Code>")
                    .and_then(|(_, rest)| rest.split_once("</Code>"))
                    .map_or("", |(code, _)| code);
                Err(format!("file store answered {status} {code}"))
            }
        }
    }

    /// AWS Signature Version 4. `headers` are all signed ones, sorted, in lower case.
    fn authorization(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        payload: &str,
        date: &str,
    ) -> String {
        let listed: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
        let names: Vec<_> = headers.iter().map(|(k, _)| *k).collect();
        let names = names.join(";");
        let request = format!("{method}\n{path}\n\n{listed}\n{names}\n{payload}");
        let day = &date[..8];
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let text = format!(
            "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
            crate::sha256(request)
        );
        let sign = |key: &[u8], data: &str| {
            hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes())
        };
        let mut key = sign(format!("AWS4{}", self.secret_access_key).as_bytes(), day);
        for part in [&self.region, "s3", "aws4_request"] {
            key = sign(key.as_ref(), part);
        }
        let signature = crate::hex(sign(key.as_ref(), &text));
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={names},Signature={signature}",
            self.access_key_id
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(changes: &str) -> Store {
        let mut all: toml::Table = "endpoint='https://s3.example.org'\nbucket='chat'\naccess_key_id='AKIAIOSFODNN7EXAMPLE'\nsecret_access_key='wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY'"
            .parse()
            .unwrap();
        all.extend(changes.parse::<toml::Table>().unwrap());
        all.try_into().unwrap()
    }

    #[test]
    fn signature_matches_the_example_in_the_s3_documentation() {
        let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let headers = [
            ("host", "examplebucket.s3.amazonaws.com"),
            ("range", "bytes=0-9"),
            ("x-amz-content-sha256", empty),
            ("x-amz-date", "20130524T000000Z"),
        ];
        let result =
            store("").authorization("GET", "/test.txt", &headers, empty, "20130524T000000Z");
        assert_eq!(
            result,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,SignedHeaders=host;range;x-amz-content-sha256;x-amz-date,Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn settings_that_would_break_the_signed_path_are_refused() {
        assert!(store("prefix='files/2026_a-b.c/'").validate().is_ok());
        for bad in [
            "endpoint='https://s3.example.org/path'",
            "endpoint='s3.example.org'",
            "bucket='a/b'",
            "bucket=''",
            "prefix='/files'",
            "prefix='a b'",
            "secret_access_key=''",
            "max_mb=0",
        ] {
            assert!(store(bad).validate().is_err(), "{bad}");
        }
    }
}
