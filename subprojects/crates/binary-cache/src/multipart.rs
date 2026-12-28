//! Presigned S3 multipart uploads.
//!
//! A presigned `PUT` is capped at 5 GiB, so builders upload NARs in parts.
//! The queue runner creates the upload, presigns `UploadPart` URLs for the
//! builder with [`Signer::signed_url_opts`], and completes it from the `ETag`s
//! the builder reports.
//!
//! The queue runner sends completion and cross-bucket copy requests itself,
//! because `object_store` can't complete with `If-None-Match` or copy between
//! buckets.
//!
//! [`Signer::signed_url_opts`]: object_store::signer::Signer::signed_url_opts

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use harmonia_utils_hash::{Algorithm, Context, Hash, fmt::Base16};
use object_store::aws::AmazonS3;
use object_store::multipart::MultipartStore as _;
use object_store::path::Path;
use object_store::signer::{HeaderName, HeaderValue, Method, SignedUrlOptions, Signer as _, Url};
use object_store::{Attribute, Attributes, PutMultipartOptions};
use reqwest::header::IF_NONE_MATCH;

use crate::CacheError;

const MIN_PART_SIZE: u64 = 10 * 1024 * 1024;
const MAX_PART_SIZE: u64 = 5 * 1024 * 1024 * 1024;
/// Largest object a single server-side `CopyObject` may cover.
/// Larger objects are copied with multipart `UploadPartCopy`.
const MAX_COPY_OBJECT_SIZE: u64 = 5 * 1024 * 1024 * 1024;
/// Source range covered by one `UploadPartCopy` request.
const COPY_PART_SIZE: u64 = 1024 * 1024 * 1024;
/// S3 allows at most 10 000 parts. Aim for 9000 so an incompressible NAR that
/// zstd grows slightly still fits the presigned part count without a refill.
const TARGET_MAX_PARTS: u64 = 9000;
pub const S3_MAX_PARTS: u32 = 10_000;
/// Expiry of URLs for requests the queue runner sends itself.
const SERVER_REQUEST_EXPIRY: Duration = Duration::from_mins(15);
const COPY_SOURCE: HeaderName = HeaderName::from_static("x-amz-copy-source");
const COPY_SOURCE_RANGE: HeaderName = HeaderName::from_static("x-amz-copy-source-range");

/// Part size for a NAR of `nar_size` uncompressed bytes. The compressed size is
/// unknown up front, but the uncompressed size is a safe upper bound; rounding
/// to 16 MiB steps (like minio-go) keeps the part count under [`TARGET_MAX_PARTS`].
#[must_use]
pub fn part_size_for_nar(nar_size: u64) -> u64 {
    const STEP: u64 = 16 * 1024 * 1024;
    let size = nar_size.div_ceil(TARGET_MAX_PARTS);
    if size <= MIN_PART_SIZE {
        return MIN_PART_SIZE;
    }
    size.div_ceil(STEP).saturating_mul(STEP).min(MAX_PART_SIZE)
}

/// A presigned `UploadPart` URL. Part numbers are 1-based.
#[derive(Debug, Clone)]
pub struct PresignedPart {
    pub part_number: u32,
    pub url: String,
}

/// An in-progress multipart upload handed to the builder.
#[derive(Debug, Clone)]
pub struct PresignedMultipart {
    pub key: String,
    pub upload_id: String,
    pub part_size: u64,
    pub parts: Vec<PresignedPart>,
}

/// One finished part, reported by the builder for completion.
#[derive(Debug, Clone)]
pub struct CompletedPart {
    pub part_number: u32,
    pub etag: String,
}

/// What a write-once object holds after finalising an upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    /// This upload's bytes.
    Created,
    /// An existing object, maybe with a different compression.
    AlreadyExists,
}

/// What the builder reports back so the server can finalise the upload.
#[derive(Debug, Clone)]
pub struct MultipartCompletion {
    pub key: String,
    pub upload_id: String,
    pub parts: Vec<CompletedPart>,
}

/// Batch size when the builder runs out of presigned part URLs mid-upload.
pub const MORE_PARTS_BATCH: u32 = 100;

/// Source of additional presigned part URLs, implemented by the builder over
/// its gRPC channel. Needed because the compressed size is unknown up front, so
/// the server's initial part estimate may (rarely) fall short.
pub trait MorePartsSource: Send + Sync {
    fn more_parts<'a>(
        &'a self,
        upload_id: &'a str,
        start_part: u32,
        count: u32,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<PresignedPart>, CacheError>> + Send + 'a>>;
}

/// Signs with the cache's `object_store` client, so any credential source it
/// supports works.
#[derive(Debug, Clone)]
pub(crate) struct MultipartPresigner {
    s3: AmazonS3,
    http_client: reqwest::Client,
}

impl MultipartPresigner {
    pub(crate) fn new(s3: AmazonS3) -> Self {
        Self {
            s3,
            http_client: reqwest::Client::new(),
        }
    }

    async fn presign(
        &self,
        method: Method,
        key: &str,
        options: &SignedUrlOptions,
        expires: Duration,
    ) -> Result<Url, CacheError> {
        self.s3
            .signed_url_opts(method, &Path::from(key), expires, options)
            .await
            .map_err(|e| presign_err(key, e))
    }

    /// Builds a request to a short-lived presigned URL and sets the signed headers on it.
    async fn signed_request(
        &self,
        method: Method,
        key: &str,
        options: SignedUrlOptions,
    ) -> Result<reqwest::RequestBuilder, CacheError> {
        let url = self
            .presign(method.clone(), key, &options, SERVER_REQUEST_EXPIRY)
            .await?;
        Ok(self
            .http_client
            .request(method, url)
            .headers(options.signed_headers))
    }

    async fn send_signed(
        &self,
        method: Method,
        key: &str,
        options: SignedUrlOptions,
    ) -> Result<String, CacheError> {
        let body = self
            .signed_request(method, key, options)
            .await?
            .send()
            .await
            .map_err(|e| presign_err(key, e))?
            .error_for_status()
            .map_err(|e| presign_err(key, e))?
            .text()
            .await
            .map_err(|e| presign_err(key, e))?;
        // Copy operations may return 200 OK with an <Error> element in the body.
        if let Ok(error) = quick_xml::de::from_str::<S3ErrorResponse>(&body) {
            return Err(CacheError::Other(format!(
                "S3 request for {key} failed: {} ({})",
                error.message, error.code
            )));
        }
        Ok(body)
    }

    /// Server-side copy of `key` from `source_bucket` (same endpoint) into this
    /// bucket: `CopyObject`, or `UploadPartCopy` above the single-copy limit.
    /// `CopyObject` keeps the source's metadata; multipart copies get `attributes`.
    #[tracing::instrument(skip(self, attributes), err)]
    pub(crate) async fn copy_object_from(
        &self,
        source_bucket: &str,
        key: &str,
        size: u64,
        attributes: Attributes,
    ) -> Result<(), CacheError> {
        let copy_source = HeaderValue::try_from(format!("/{source_bucket}/{key}"))
            .map_err(|e| presign_err(key, e))?;
        let options = SignedUrlOptions::default().with_signed_header(COPY_SOURCE, copy_source);

        if size <= MAX_COPY_OBJECT_SIZE {
            self.send_signed(Method::PUT, key, options).await?;
            return Ok(());
        }

        let upload_id = self.initiate_upload(key, attributes).await?;
        let mut parts = Vec::new();
        let mut start = 0u64;
        let mut part_number = 1u32;
        while start < size {
            let end = start.saturating_add(COPY_PART_SIZE).min(size) - 1;
            let part_options = options
                .clone()
                .with_query([
                    ("partNumber", part_number.to_string()),
                    ("uploadId", upload_id.clone()),
                ])
                .with_signed_header(
                    COPY_SOURCE_RANGE,
                    HeaderValue::try_from(format!("bytes={start}-{end}"))
                        .map_err(|e| presign_err(key, e))?,
                );
            let body = self.send_signed(Method::PUT, key, part_options).await?;
            let result: CopyResult = quick_xml::de::from_str(&body).map_err(|e| {
                CacheError::Other(format!("invalid UploadPartCopy response for {key}: {e}"))
            })?;
            parts.push(CompletedPart {
                part_number,
                etag: result.etag,
            });
            start = end + 1;
            part_number += 1;
        }
        self.complete(key, &upload_id, &parts).await?;
        Ok(())
    }

    /// Initiate a multipart upload and presign the part URLs the builder needs.
    #[tracing::instrument(skip(self), err)]
    pub(crate) async fn create(
        &self,
        key: &str,
        content_type: &str,
        nar_size: u64,
        expires: Duration,
    ) -> Result<PresignedMultipart, CacheError> {
        // NARs get no Content-Encoding, because their compression is in the URL and narinfo.
        let attributes = Attributes::from_iter([(Attribute::ContentType, content_type.to_owned())]);
        let upload_id = self.initiate_upload(key, attributes).await?;

        let part_size = part_size_for_nar(nar_size);
        let part_count = estimated_part_count(nar_size, part_size);
        let parts = self
            .presign_parts(key, &upload_id, 1..=part_count, expires)
            .await?;

        Ok(PresignedMultipart {
            key: key.to_owned(),
            upload_id,
            part_size,
            parts,
        })
    }

    /// Presign additional `UploadPart` URLs for an in-progress upload.
    pub(crate) async fn presign_parts(
        &self,
        key: &str,
        upload_id: &str,
        part_numbers: std::ops::RangeInclusive<u32>,
        expires: Duration,
    ) -> Result<Vec<PresignedPart>, CacheError> {
        let mut parts = Vec::new();
        for part_number in part_numbers {
            // S3 rejects UploadPart unless partNumber and uploadId are signed.
            let options = SignedUrlOptions::default().with_query([
                ("partNumber", part_number.to_string()),
                ("uploadId", upload_id.to_owned()),
            ]);
            let url = self.presign(Method::PUT, key, &options, expires).await?;
            parts.push(PresignedPart {
                part_number,
                url: url.into(),
            });
        }
        Ok(parts)
    }

    /// Finalise the upload from its sorted `parts`. `If-None-Match: *` keeps
    /// `nar/<hash>` write-once, so it can't diverge from Fastly's cached copy.
    /// A 412 counts as success, since the stored NAR has the same `NarHash`.
    #[tracing::instrument(skip(self, parts), err)]
    pub(crate) async fn complete(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[CompletedPart],
    ) -> Result<WriteOutcome, CacheError> {
        let body = complete_multipart_xml(parts);

        let options = SignedUrlOptions::default()
            .with_query([("uploadId", upload_id)])
            .with_signed_header(IF_NONE_MATCH, HeaderValue::from_static("*"));
        let response = self
            .signed_request(Method::POST, key, options)
            .await?
            .header("Content-Type", "application/xml")
            .body(body)
            .send()
            .await
            .map_err(|e| presign_err(key, e))?;
        if response.status() == reqwest::StatusCode::PRECONDITION_FAILED {
            return Ok(WriteOutcome::AlreadyExists);
        }
        response
            .error_for_status()
            .map_err(|e| presign_err(key, e))?;
        Ok(WriteOutcome::Created)
    }

    /// Execute `CreateMultipartUpload` and return the `UploadId`.
    ///
    /// If the client has a checksum algorithm or SSE-C configured, for example
    /// through `AWS_CHECKSUM_ALGORITHM`, this sends the matching headers. S3
    /// then rejects the builders' part `PUT`s, because they don't send them.
    async fn initiate_upload(
        &self,
        key: &str,
        attributes: Attributes,
    ) -> Result<String, CacheError> {
        self.s3
            .create_multipart_opts(
                &Path::from(key),
                PutMultipartOptions {
                    attributes,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| presign_err(key, e))
    }
}

/// `CopyObjectResult` / `CopyPartResult` response body.
#[derive(Debug, serde::Deserialize)]
struct CopyResult {
    #[serde(rename = "ETag")]
    etag: String,
}

/// S3 `<Error>` body, which copy operations may return with a 200 status.
#[derive(Debug, serde::Deserialize)]
struct S3ErrorResponse {
    #[serde(rename = "Code")]
    code: String,
    #[serde(rename = "Message", default)]
    message: String,
}

fn presign_err(path: &str, e: impl std::fmt::Display) -> CacheError {
    CacheError::PresignedUrlError {
        path: path.to_owned(),
        reason: e.to_string(),
    }
}

/// Parts to presign for `nar_size`, with headroom for slight `zstd` expansion
/// of incompressible data; the builder asks for more if it still runs out.
fn estimated_part_count(nar_size: u64, part_size: u64) -> u32 {
    let parts = nar_size.div_ceil(part_size.max(1)).max(1);
    let with_headroom = parts.saturating_add(parts.div_ceil(10)).saturating_add(1);
    u32::try_from(with_headroom)
        .unwrap_or(S3_MAX_PARTS)
        .min(S3_MAX_PARTS)
}

/// `CompleteMultipartUpload` body. Parts must be ascending; `ETag`s are quoted.
fn complete_multipart_xml(parts: &[CompletedPart]) -> String {
    use std::fmt::Write as _;
    let mut xml = String::from("<CompleteMultipartUpload>");
    for part in parts {
        let etag = part.etag.trim_matches('"');
        let _ = write!(
            xml,
            "<Part><PartNumber>{}</PartNumber><ETag>\"{}\"</ETag></Part>",
            part.part_number, etag
        );
    }
    xml.push_str("</CompleteMultipartUpload>");
    xml
}

/// `ETag` S3 gives the assembled object, or `None` if a part's isn't an md5.
pub(crate) fn multipart_etag(parts: &[CompletedPart]) -> Option<String> {
    let mut md5 = Context::new(Algorithm::MD5);
    for part in parts {
        md5.update(Base16::<Hash>::parse(Algorithm::MD5, part.etag.trim_matches('"')).ok()?);
    }
    Some(format!("\"{:#x}-{}\"", md5.finish(), parts.len()))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;
    use crate::{
        S3BinaryCacheClient, S3CacheConfig, S3ClientConfig, S3CredentialsConfig, S3Scheme,
    };

    #[test]
    fn part_size_clamps_to_bounds() {
        assert_eq!(part_size_for_nar(0), MIN_PART_SIZE);
        assert_eq!(part_size_for_nar(1024), MIN_PART_SIZE);
        // ~6.9 GiB envoy-deps NAR that triggered the S3 400s: small parts.
        assert_eq!(part_size_for_nar(7_332_485_232), MIN_PART_SIZE);
        // Huge NAR pushes the part size up in 16 MiB steps, under the cap.
        let big = part_size_for_nar(200 * 1024 * 1024 * 1024);
        assert!(big > MIN_PART_SIZE && big <= MAX_PART_SIZE);
        assert_eq!(big % (16 * 1024 * 1024), 0);
        assert_eq!(part_size_for_nar(u64::MAX), MAX_PART_SIZE);
    }

    #[test]
    fn parses_copy_result() {
        let xml = r"<CopyObjectResult><LastModified>t</LastModified><ETag>&quot;abc&quot;</ETag></CopyObjectResult>";
        let result: CopyResult = quick_xml::de::from_str(xml).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(result.etag, "\"abc\"");
        assert!(quick_xml::de::from_str::<CopyResult>("<nope/>").is_err());
    }

    #[test]
    fn parses_error_response() {
        let xml = r"<Error><Code>AccessDenied</Code><Message>nope</Message></Error>";
        let error: S3ErrorResponse = quick_xml::de::from_str(xml).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(error.code, "AccessDenied");
        assert_eq!(error.message, "nope");
        // Copy results must not be mistaken for errors.
        assert!(
            quick_xml::de::from_str::<S3ErrorResponse>(
                r"<CopyPartResult><ETag>x</ETag></CopyPartResult>"
            )
            .is_err()
        );
    }

    /// Answers completions with `status`, and already stores an object with `etag`.
    async fn serve_existing_object(listener: &tokio::net::TcpListener, status: &str, etag: &str) {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !(request.ends_with(b"</CompleteMultipartUpload>")
                || request.starts_with(b"HEAD") && request.ends_with(b"\r\n\r\n"))
            {
                assert_ne!(stream.read_buf(&mut request).await.unwrap(), 0);
            }
            let request = String::from_utf8(request).unwrap();
            let head = if request.starts_with("HEAD") {
                format!("200 OK\r\nContent-Length: 1\r\nETag: \"{etag}-2\"")
            } else {
                assert!(request.contains("if-none-match: *"), "{request}");
                format!("{status}\r\nContent-Length: 0")
            };
            let response = format!("HTTP/1.1 {head}\r\nConnection: close\r\n\r\n");
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    }

    #[tokio::test]
    async fn existing_object_is_ours_only_if_etag_matches() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let client_config = S3ClientConfig::new("cache".into())
            .with_scheme(Some(S3Scheme::HTTP))
            .with_endpoint(Some(&endpoint))
            .with_credentials(Some(S3CredentialsConfig {
                access_key_id: "id".into(),
                secret_access_key: "secret".into(),
            }));
        let client = S3BinaryCacheClient::new(
            S3CacheConfig::new(client_config)
                .with_presence_cache(dir.path().join("presence.db"), Duration::ZERO),
        )
        .await
        .unwrap();
        // md5 of "b" and "a", out of order.
        let parts = [
            (2, "92eb5ffee6ae2fec3ad71c777531578f"),
            (1, "\"0cc175b9c0f1b6a831c399e269772661\""),
        ]
        .map(|(part_number, etag)| CompletedPart {
            part_number,
            etag: etag.into(),
        });

        // A retry gets a 404 if the first attempt already finished the upload.
        for status in ["412 Precondition Failed", "404 Not Found"] {
            for (etag, expected) in [
                ("96e024ba2074fe77e8e965ba43a704be", WriteOutcome::Created),
                (
                    "00000000000000000000000000000000",
                    WriteOutcome::AlreadyExists,
                ),
            ] {
                let outcome = tokio::select! {
                    outcome = client.complete_multipart_upload("nar/x.nar", "id", parts.to_vec()) => outcome,
                    () = serve_existing_object(&listener, status, etag) => unreachable!(),
                };
                assert_eq!(outcome.unwrap(), expected, "{status}, {etag}");
            }
        }
    }

    #[test]
    fn completion_xml_is_sorted_and_quoted() {
        let xml = complete_multipart_xml(&[
            CompletedPart {
                part_number: 1,
                etag: "\"aaa\"".into(),
            },
            CompletedPart {
                part_number: 2,
                etag: "bbb".into(),
            },
        ]);
        assert_eq!(
            xml,
            "<CompleteMultipartUpload>\
             <Part><PartNumber>1</PartNumber><ETag>\"aaa\"</ETag></Part>\
             <Part><PartNumber>2</PartNumber><ETag>\"bbb\"</ETag></Part>\
             </CompleteMultipartUpload>"
        );
    }
}
