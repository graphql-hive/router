//! SigV4 verifier for tests, written from the AWS specification independently of `aws-sigv4`
//! (<https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_sigv-create-signed-request.html>).
//! It doesn't normalize paths, and double-encodes them as every service but S3.

#[cfg(feature = "aws-lc-rs")]
use aws_lc_rs::{digest, hmac};
use http::Request;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
#[cfg(not(feature = "aws-lc-rs"))]
use ring::{digest, hmac};

const AWS_UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
const AWS_PATH: &AsciiSet = &AWS_UNRESERVED.remove(b'/');

pub fn verify(request: &Request<impl AsRef<[u8]>>, secret_access_key: &str) -> Result<(), String> {
    let authorization = header_text(request, "authorization")?;
    let rest = authorization
        .strip_prefix("AWS4-HMAC-SHA256 Credential=")
        .ok_or("not a SigV4 authorization header")?;
    let (credential, rest) = rest
        .split_once(", SignedHeaders=")
        .ok_or("no SignedHeaders")?;
    let (signed_headers, signature) = rest.split_once(", Signature=").ok_or("no Signature")?;
    let (_access_key_id, scope) = credential.split_once('/').ok_or("no credential scope")?;
    let date = scope.split('/').next().ok_or("no date in scope")?;
    let amz_date = header_text(request, "x-amz-date")?;
    if !amz_date.starts_with(date) {
        return Err(format!("x-amz-date {amz_date} outside the scope {scope}"));
    }

    let body_hash = sha256_hex(request.body().as_ref());
    let payload_hash = match request.headers().get("x-amz-content-sha256") {
        Some(value) => {
            let value = value.to_str().map_err(|error| error.to_string())?;
            if value != "UNSIGNED-PAYLOAD" && value != body_hash {
                return Err("x-amz-content-sha256 does not match the body".into());
            }
            value.to_owned()
        }
        None => body_hash,
    };

    let mut canonical_headers = String::new();
    for name in signed_headers.split(';') {
        let values = request.headers().get_all(name);
        let value = if name == "host" && values.iter().next().is_none() {
            // not on the request: the client sends the URI authority
            request.uri().authority().ok_or("no host")?.to_string()
        } else {
            values
                .iter()
                .map(|value| {
                    let value = std::str::from_utf8(value.as_bytes())
                        .map_err(|_| format!("{name} is not UTF-8 but is signed"))?;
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

    let mut parts = scope.split('/');
    let mut key = format!("AWS4{secret_access_key}").into_bytes();
    for part in [
        parts.next(),
        parts.next(),
        parts.next(),
        Some("aws4_request"),
    ] {
        key = hmac_sha256(&key, part.ok_or("incomplete scope")?.as_bytes());
    }
    let expected = hex(&hmac_sha256(&key, string_to_sign.as_bytes()));

    if expected == signature {
        Ok(())
    } else {
        Err(format!(
            "signature mismatch, canonical request:\n{canonical_request}"
        ))
    }
}

fn header_text<'a>(request: &'a Request<impl AsRef<[u8]>>, name: &str) -> Result<&'a str, String> {
    request
        .headers()
        .get(name)
        .ok_or(format!("missing {name}"))?
        .to_str()
        .map_err(|error| error.to_string())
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
