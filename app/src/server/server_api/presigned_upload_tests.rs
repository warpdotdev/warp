use std::collections::HashMap;
use std::fs;

use futures::executor::block_on;
use mockito::{Matcher, Server};
use tempfile::tempdir;

use super::*;
use crate::server::server_api::ai::{FileArtifactUploadHeaderInfo, FileArtifactUploadTargetInfo};
use crate::server::server_api::harness_support::{UploadField, UploadFieldValue};

/// Drive a future to completion on a fresh Tokio runtime. Required for tests
/// that exercise `FileUploadBody`, which hashes the file via `spawn_blocking`
/// and therefore needs an actual Tokio reactor - `futures::executor::block_on`
/// works for the other tests because they never touch Tokio's blocking pool.
#[cfg(feature = "local_fs")]
fn block_on_tokio<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Runtime::new().unwrap().block_on(fut)
}

#[test]
fn encode_crc32c_base64_matches_spec_example() {
    assert_eq!(encode_crc32c_base64(0x1234_5678), "EjRWeA==");
}

#[test]
fn vec_upload_body_hashes_its_buffer() {
    block_on(async {
        let body: Vec<u8> = b"artifact payload".to_vec();
        let checksum = body.compute_crc32c_base64().await.unwrap();
        assert_eq!(
            checksum,
            encode_crc32c_base64(CRC32C.checksum(b"artifact payload"))
        );
    });
}

#[cfg(feature = "local_fs")]
#[test]
fn file_upload_body_hashes_without_buffering() {
    block_on_tokio(async {
        let tempdir = tempdir().unwrap();
        let path = tempdir.path().join("artifact.bin");
        let payload = b"streamed artifact payload";
        fs::write(&path, payload).unwrap();
        let body = FileUploadBody::new(path);
        let checksum = body.compute_crc32c_base64().await.unwrap();
        assert_eq!(checksum, encode_crc32c_base64(CRC32C.checksum(payload)));
    });
}

#[test]
fn upload_to_target_replays_headers_for_byte_uploads() {
    block_on(async {
        let mut server = Server::new();
        let mock = server
            .mock("POST", "/upload")
            .match_header("x-test-header", "expected-header")
            .match_header("x-warp-os-category", Matcher::Missing)
            .match_header("x-warp-os-name", Matcher::Missing)
            .match_header("x-warp-client-id", Matcher::Missing)
            .match_header("x-warp-client-version", Matcher::Missing)
            .match_header("x-oz-api-source", Matcher::Missing)
            .match_header("authorization", "AWS4-HMAC-SHA256 test-signature")
            .match_header("proxy-authorization", Matcher::Missing)
            .match_query(Matcher::Exact(
                "X-Amz-Signature=test%2Bsignature&x-id=PutObject".into(),
            ))
            .match_body("serialized body")
            .with_status(200)
            .create();

        let client = http_client::Client::new_external();
        let target = UploadTarget {
            url: format!(
                "{}/upload?X-Amz-Signature=test%2Bsignature&x-id=PutObject",
                server.url()
            ),
            method: "POST".to_string(),
            headers: HashMap::from([
                ("x-test-header".to_string(), "expected-header".to_string()),
                (
                    "authorization".to_string(),
                    "AWS4-HMAC-SHA256 test-signature".to_string(),
                ),
            ]),
            fields: Vec::new(),
        };

        upload_to_target(&client, &target, b"serialized body".to_vec())
            .await
            .unwrap();

        mock.assert();
    });
}

#[cfg(feature = "local_fs")]
#[test]
fn upload_file_to_target_replays_headers_sets_content_length_and_returns_checksum() {
    // mockito::Server spins its own Tokio runtime, so we build it here (on the
    // thread's current runtime-less state) and only enter our Tokio runtime
    // when we're ready to drive the async upload.
    let tempdir = tempdir().unwrap();
    let path = tempdir.path().join("artifact.bin");
    let body = b"artifact payload";
    let content_length = body.len().to_string();
    fs::write(&path, body).unwrap();

    let mut server = Server::new();
    let mock = server
        .mock("POST", "/upload")
        .match_header("x-test-header", "expected-header")
        .match_header("content-length", content_length.as_str())
        .match_body(body.to_vec())
        .with_status(200)
        .create();

    let client = http_client::Client::new_for_test();
    let target = FileArtifactUploadTargetInfo {
        url: format!("{}/upload", server.url()),
        method: "POST".to_string(),
        headers: vec![FileArtifactUploadHeaderInfo {
            name: "x-test-header".to_string(),
            value: "expected-header".to_string(),
        }],
        fields: Vec::new(),
    };

    let checksum = block_on_tokio(upload_file_to_target(
        &client,
        &target,
        FileUploadBody::new(path),
    ))
    .unwrap();

    mock.assert();
    assert_eq!(checksum, encode_crc32c_base64(CRC32C.checksum(body)));
}

#[cfg(feature = "local_fs")]
#[test]
fn upload_file_to_target_returns_status_without_storage_response_body() {
    let tempdir = tempdir().unwrap();
    let path = tempdir.path().join("artifact.bin");
    fs::write(&path, b"artifact payload").unwrap();

    let mut server = Server::new();
    let mock = server
        .mock("PUT", "/upload")
        .with_status(403)
        .with_body("denied")
        .create();

    let client = http_client::Client::new_for_test();
    let target = FileArtifactUploadTargetInfo {
        url: format!("{}/upload", server.url()),
        method: "PUT".to_string(),
        headers: Vec::new(),
        fields: Vec::new(),
    };

    let err = block_on_tokio(upload_file_to_target(
        &client,
        &target,
        FileUploadBody::new(path),
    ))
    .unwrap_err();

    mock.assert();
    assert_eq!(
        err.to_string(),
        "Artifact upload failed with status 403 Forbidden"
    );
    let status_error = err.downcast_ref::<HttpStatusError>().unwrap();
    assert_eq!(status_error.status, 403);
    assert!(status_error.body.is_empty());
    assert!(!format!("{err:?}").contains("denied"));
}

#[test]
fn upload_to_target_omits_storage_response_bodies_for_plain_and_multipart_uploads() {
    block_on(async {
        let mut server = Server::new();
        for fields in [
            Vec::new(),
            vec![UploadField {
                name: "file".to_string(),
                value: UploadFieldValue::ContentData,
            }],
        ] {
            let response_body =
                "https://example.com/object?X-Goog-Signature=test-signature; form=test-credential";
            let mock = server
                .mock("POST", "/upload")
                .match_query(Matcher::Any)
                .with_status(403)
                .with_body(response_body)
                .create();
            let target = UploadTarget {
                url: format!("{}/upload?X-Goog-Signature=test-signature", server.url()),
                method: "POST".to_string(),
                headers: HashMap::new(),
                fields,
            };

            let err = upload_to_target(
                &http_client::Client::new_external(),
                &target,
                b"transcript".to_vec(),
            )
            .await
            .unwrap_err();

            mock.assert();
            assert_eq!(err.to_string(), "Upload failed with status 403 Forbidden");
            let status_error = err.downcast_ref::<HttpStatusError>().unwrap();
            assert_eq!(status_error.status, 403);
            assert!(status_error.body.is_empty());
            let diagnostic = format!("{err:?}");
            for sensitive in ["example.com", "test-signature", "test-credential"] {
                assert!(!diagnostic.contains(sensitive), "unredacted upload error");
            }
        }
    });
}

#[test]
fn upload_to_target_transport_errors_do_not_retain_the_signed_url() {
    block_on(async {
        let target = UploadTarget {
            url: "https://example.com/object?X-Goog-Signature=test-signature".to_string(),
            method: "PUT".to_string(),
            headers: HashMap::from([("x-test".to_string(), "\n".to_string())]),
            fields: Vec::new(),
        };

        let err = upload_to_target(
            &http_client::Client::new_external(),
            &target,
            b"transcript".to_vec(),
        )
        .await
        .unwrap_err();

        let request_error = err.downcast_ref::<reqwest::Error>().unwrap();
        assert!(request_error.is_builder());
        assert!(request_error.url().is_none());
        let diagnostic = format!("{err:?}");
        assert!(!diagnostic.contains("example.com"));
        assert!(!diagnostic.contains("test-signature"));
    });
}

/// Mockito matcher that captures the raw request body so individual fields of
/// a multipart payload can be asserted without depending on reqwest's boundary.
fn matches_multipart_field(name: &'static str, expected: &'static str) -> Matcher {
    // mockito matches on the body as a raw byte slice; we look for the form-data
    // disposition header and the expected value within the same part.
    Matcher::Regex(format!(
        "name=\"{name}\"\r\n\r\n{expected}\r\n",
        name = regex::escape(name),
        expected = regex::escape(expected)
    ))
}

#[test]
fn upload_to_target_builds_multipart_post_with_static_crc_and_data_fields() {
    block_on(async {
        let mut server = Server::new();
        let body = b"multipart artifact payload";
        let expected_crc32c = encode_crc32c_base64(CRC32C.checksum(body));
        let expected_crc32c_escaped = expected_crc32c.clone();

        let mock = server
            .mock("POST", "/upload")
            .match_header(
                "content-type",
                Matcher::Regex("^multipart/form-data; boundary=.+".to_string()),
            )
            .match_body(Matcher::AllOf(vec![
                matches_multipart_field("key", "presigned/object/key"),
                matches_multipart_field("Content-Type", "application/octet-stream"),
                Matcher::Regex(format!(
                    r#"name="x-amz-checksum-crc32c"\r\n\r\n{crc}\r\n"#,
                    crc = regex::escape(&expected_crc32c_escaped)
                )),
                Matcher::Regex(r#"name="file"[\s\S]*multipart artifact payload"#.to_string()),
            ]))
            .with_status(204)
            .create();

        let client = http_client::Client::new_for_test();
        let target = UploadTarget {
            url: format!("{}/upload", server.url()),
            method: "POST".to_string(),
            headers: HashMap::new(),
            fields: vec![
                UploadField {
                    name: "key".to_string(),
                    value: UploadFieldValue::Static {
                        value: "presigned/object/key".to_string(),
                    },
                },
                UploadField {
                    name: "Content-Type".to_string(),
                    value: UploadFieldValue::Static {
                        value: "application/octet-stream".to_string(),
                    },
                },
                UploadField {
                    name: "x-amz-checksum-crc32c".to_string(),
                    value: UploadFieldValue::ContentCrc32C,
                },
                UploadField {
                    name: "file".to_string(),
                    value: UploadFieldValue::ContentData,
                },
            ],
        };

        upload_to_target(&client, &target, body.to_vec())
            .await
            .unwrap();

        mock.assert();
    });
}

#[test]
fn multipart_post_sends_only_the_multipart_content_type_header() {
    block_on(async {
        let mut server = Server::new();
        // mockito requires every value of a repeated header to match, so a replayed
        // `Content-Type: image/png` next to the multipart one fails the match.
        let mock = server
            .mock("POST", "/upload")
            .match_header(
                "content-type",
                Matcher::Regex("^multipart/form-data; boundary=.+".to_string()),
            )
            .match_body(matches_multipart_field("Content-Type", "image/png"))
            .with_status(204)
            .create();

        let client = http_client::Client::new_for_test();
        let target = UploadTarget {
            url: format!("{}/upload", server.url()),
            method: "POST".to_string(),
            headers: HashMap::from([("Content-Type".to_string(), "image/png".to_string())]),
            fields: vec![
                UploadField {
                    name: "Content-Type".to_string(),
                    value: UploadFieldValue::Static {
                        value: "image/png".to_string(),
                    },
                },
                UploadField {
                    name: "file".to_string(),
                    value: UploadFieldValue::ContentData,
                },
            ],
        };

        upload_to_target(&client, &target, b"png bytes".to_vec())
            .await
            .unwrap();

        mock.assert();
    });
}

#[test]
fn multipart_post_requires_content_data_field() {
    block_on(async {
        let target = UploadTarget {
            url: "https://example.com/upload".to_string(),
            method: "POST".to_string(),
            headers: HashMap::new(),
            fields: vec![UploadField {
                name: "key".to_string(),
                value: UploadFieldValue::Static {
                    value: "presigned/object/key".to_string(),
                },
            }],
        };
        let normalized = NormalizedUploadTarget::from(&target);

        let err = build_multipart_form(&normalized, b"missing content data".to_vec(), None)
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("Multipart upload must contain exactly one ContentData field")
        );
    });
}

#[cfg(feature = "local_fs")]
#[test]
fn upload_file_to_target_builds_multipart_post_and_returns_computed_crc32c() {
    let tempdir = tempdir().unwrap();
    let path = tempdir.path().join("artifact.bin");
    let body = b"file-backed multipart payload";
    fs::write(&path, body).unwrap();
    let expected_crc32c = encode_crc32c_base64(CRC32C.checksum(body));
    let expected_crc32c_escaped = expected_crc32c.clone();

    let mut server = Server::new();
    let mock = server
        .mock("POST", "/upload")
        .match_header(
            "content-type",
            Matcher::Regex("^multipart/form-data; boundary=.+".to_string()),
        )
        .match_body(Matcher::AllOf(vec![
            matches_multipart_field("key", "artifact/key"),
            Matcher::Regex(format!(
                r#"name="x-amz-checksum-crc32c"\r\n\r\n{crc}\r\n"#,
                crc = regex::escape(&expected_crc32c_escaped)
            )),
            Matcher::Regex(r#"name="file"[\s\S]*file-backed multipart payload"#.to_string()),
        ]))
        .with_status(204)
        .create();

    let client = http_client::Client::new_for_test();
    let target = FileArtifactUploadTargetInfo {
        url: format!("{}/upload", server.url()),
        method: "POST".to_string(),
        headers: Vec::new(),
        fields: vec![
            UploadField {
                name: "key".to_string(),
                value: UploadFieldValue::Static {
                    value: "artifact/key".to_string(),
                },
            },
            UploadField {
                name: "x-amz-checksum-crc32c".to_string(),
                value: UploadFieldValue::ContentCrc32C,
            },
            UploadField {
                name: "file".to_string(),
                value: UploadFieldValue::ContentData,
            },
        ],
    };

    let checksum = block_on_tokio(upload_file_to_target(
        &client,
        &target,
        FileUploadBody::new(path),
    ))
    .unwrap();

    mock.assert();
    assert_eq!(checksum, expected_crc32c);
}
