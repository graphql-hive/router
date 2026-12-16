//! SigV4 verifier for tests, written from the AWS specification independently of `aws-sigv4`
//! (<https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_sigv-create-signed-request.html>).
//! It doesn't normalize paths, and double-encodes them as every service but S3.

use aws_credential_types::Credentials;
#[cfg(feature = "aws-lc-rs")]
use aws_lc_rs::{digest, hmac};
use chrono::NaiveDateTime;
use http::Request;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
#[cfg(not(feature = "aws-lc-rs"))]
use ring::{digest, hmac};

use crate::config::traffic_shaping::AwsSigV4PayloadSigning;

const AWS_UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
const AWS_PATH: &AsciiSet = &AWS_UNRESERVED.remove(b'/');

pub fn verify(
    request: &Request<impl AsRef<[u8]>>,
    credentials: &Credentials,
    region: &str,
    service: &str,
    payload: AwsSigV4PayloadSigning,
) -> Result<(), String> {
    let authorization = header_text(request, "authorization")?;
    let rest = authorization
        .strip_prefix("AWS4-HMAC-SHA256 Credential=")
        .ok_or("not a SigV4 authorization header")?;
    let (credential, rest) = rest
        .split_once(", SignedHeaders=")
        .ok_or("no SignedHeaders")?;
    let (signed_headers, signature) = rest.split_once(", Signature=").ok_or("no Signature")?;
    let (access_key_id, scope) = credential.split_once('/').ok_or("no credential scope")?;
    if access_key_id.is_empty() || access_key_id != credentials.access_key_id() {
        return Err("unexpected access key ID".into());
    }
    let amz_date = header_text(request, "x-amz-date")?;
    if amz_date.len() != 16
        || !amz_date.is_ascii()
        || NaiveDateTime::parse_from_str(amz_date, "%Y%m%dT%H%M%SZ").is_err()
    {
        return Err("invalid x-amz-date".into());
    }
    let date = &amz_date[..8];
    if scope != format!("{date}/{region}/{service}/aws4_request") {
        return Err("unexpected credential scope".into());
    }
    let headers = request.headers();
    let token = headers
        .get("x-amz-security-token")
        .map(|_| header_text(request, "x-amz-security-token"))
        .transpose()?;
    if token != credentials.session_token() {
        return Err("unexpected session token".into());
    }
    let payload_hash = match payload {
        AwsSigV4PayloadSigning::Signed => {
            if headers.contains_key("x-amz-content-sha256") {
                return Err("unexpected payload header".into());
            }
            sha256_hex(request.body().as_ref())
        }
        AwsSigV4PayloadSigning::Unsigned => {
            if header_text(request, "x-amz-content-sha256")? != "UNSIGNED-PAYLOAD" {
                return Err("expected unsigned payload".into());
            }
            "UNSIGNED-PAYLOAD".to_owned()
        }
    };

    let names: Vec<_> = signed_headers.split(';').collect();
    if !names.windows(2).all(|pair| pair[0] < pair[1])
        || !names.contains(&"host")
        || headers.keys().any(|name| {
            (name == "content-type" || name.as_str().starts_with("x-amz-"))
                && !names.contains(&name.as_str())
        })
    {
        return Err("invalid or incomplete SignedHeaders".into());
    }
    let mut canonical_headers = String::new();
    for name in names {
        let values = request.headers().get_all(name);
        let value = if name == "host" {
            // HTTP/1 sends Host, HTTP/2 sends :authority. Before dispatch only the URI is set.
            if headers.contains_key("host") {
                header_text(request, "host")?.to_owned()
            } else {
                request.uri().authority().ok_or("no host")?.to_string()
            }
        } else {
            if !headers.contains_key(name) {
                return Err("missing signed header".into());
            }
            values
                .iter()
                .map(|value| {
                    let value = std::str::from_utf8(value.as_bytes())
                        .map_err(|_| "signed header is not UTF-8".to_owned())?;
                    Ok(value.split_whitespace().collect::<Vec<_>>().join(" "))
                })
                .collect::<Result<Vec<_>, String>>()?
                .join(",")
        };
        canonical_headers.push_str(&format!("{name}:{value}\n"));
    }

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        request.method(),
        utf8_percent_encode(request.uri().path(), AWS_PATH),
        canonical_query(request.uri().query().unwrap_or_default())?,
        canonical_headers,
        signed_headers,
        payload_hash,
    );
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );

    let mut key = format!("AWS4{}", credentials.secret_access_key()).into_bytes();
    for part in [date, region, service, "aws4_request"] {
        key = hmac_sha256(&key, part.as_bytes());
    }
    let expected = hex(&hmac_sha256(&key, string_to_sign.as_bytes()));

    if expected == signature {
        Ok(())
    } else {
        Err("signature mismatch".into())
    }
}

fn header_text<'a>(request: &'a Request<impl AsRef<[u8]>>, name: &str) -> Result<&'a str, String> {
    let mut values = request.headers().get_all(name).iter();
    let value = values.next().ok_or_else(|| format!("missing {name}"))?;
    if values.next().is_some() {
        return Err(format!("duplicate {name}"));
    }
    value.to_str().map_err(|_| format!("invalid {name}"))
}

fn canonical_query(query: &str) -> Result<String, String> {
    let mut pairs = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let encode = |part: &str| -> Result<String, String> {
                // In query parameters a literal '+' is a space, while %2B is a plus.
                let part = part.replace('+', " ");
                let decoded = percent_decode_str(&part)
                    .decode_utf8()
                    .map_err(|error| error.to_string())?;
                Ok(utf8_percent_encode(&decoded, AWS_UNRESERVED).to_string())
            };
            Ok((encode(name)?, encode(value)?))
        })
        .collect::<Result<Vec<_>, String>>()?;
    pairs.sort();
    Ok(pairs
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&"))
}

fn sha256_hex(data: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, data).as_ref())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data)
        .as_ref()
        .to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
