//! Retry settings for transient B2 failures.
//!
//! See <https://www.backblaze.com/docs/cloud-storage-integration-checklist> for the
//! conditions which B2 expects clients to retry.

use std::time::Duration;

use api_client::Backoff;

use crate::B2RequestError;

/// The number of times a B2 request is sent before giving up.
const MAX_ATTEMPTS: u32 = 5;

/// The backoff for B2 requests.
pub(crate) fn backoff() -> Backoff {
    Backoff::with_max_attempts(Duration::from_millis(500), 2, MAX_ATTEMPTS)
}

/// Whether an upload should be attempted again with a new upload URL.
///
/// Upload URLs have their own authorization token, so an expired or bad token is also
/// solved by fetching a new URL.
pub(crate) fn is_retryable_upload(backoff: &Backoff, error: &B2RequestError) -> bool {
    match error {
        B2RequestError::B2(error) => {
            backoff.is_retryable(error.status_code()) || error.kind().needs_new_authorization()
        }
        B2RequestError::Client(_) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::MAX_ATTEMPTS;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use http::StatusCode;
    use hyperdriver::Body;
    use hyperdriver::service::SharedService;

    use crate::application::{AuthenticationErrorKind, B2Authorization};
    use crate::{B2ApplicationKey, B2Client};

    const ATTEMPTS: usize = MAX_ATTEMPTS as usize;
    const BUCKETS: &str =
        r#"{"buckets":[{"bucketId":"b","bucketName":"b","bucketType":"allPrivate"}]}"#;
    const UPLOAD_URL: &str =
        r#"{"uploadUrl":"https://upload.backblaze.test/upload","authorizationToken":"t"}"#;

    const AUTHORIZATION: &str = r#"{"accountId":"a","authorizationToken":"t","apiInfo":{"storageApi":{"apiUrl":"https://api.backblazeb2.test","downloadUrl":"https://f999.backblazeb2.test","recommendedPartSize":100000000}}}"#;
    const BAD_TOKEN: &str = r#"{"status":401,"code":"bad_auth_token","message":"bad"}"#;
    const NO_FILES: &str = r#"{"files":[],"nextFileName":null}"#;

    /// A client which answers requests with the given responses, in order.
    fn client(responses: &'static [(u16, &'static str)]) -> (B2Client, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let service = tower::service_fn(move |_: http::Request<Body>| {
            let (status, body) = responses[counter.fetch_add(1, Ordering::SeqCst)];
            std::future::ready(Ok::<_, hyperdriver::client::Error>(
                http::Response::builder()
                    .status(status)
                    .body(Body::from(bytes::Bytes::from_static(body.as_bytes())))
                    .unwrap(),
            ))
        });
        let client = B2Client::from_client_and_authorization(
            SharedService::new(service),
            B2Authorization::test(),
            B2ApplicationKey::test(),
        );
        (client, calls)
    }

    #[tokio::test(start_paused = true)]
    async fn retries_server_errors() {
        let (client, calls) = client(&[(500, "oops"), (503, "busy"), (200, BUCKETS)]);

        client.get_bucket("b").await.unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_and_keeps_the_status() {
        let (client, calls) = client(&[(502, "<html>"); ATTEMPTS]);

        let error = client.get_bucket("b").await.unwrap_err();

        assert_eq!(error.b2().unwrap().status_code(), StatusCode::BAD_GATEWAY);
        assert_eq!(calls.load(Ordering::SeqCst), ATTEMPTS);
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_retry_client_errors() {
        let (client, calls) = client(&[(400, "bad")]);

        client.get_bucket("b").await.unwrap_err();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn upload_retries_with_a_new_url() {
        let (client, calls) = client(&[
            (200, UPLOAD_URL),
            (500, "oops"),
            (200, UPLOAD_URL),
            (200, r#"{"action":"upload"}"#),
        ]);

        client
            .upload_bytes(
                "b".to_owned().into(),
                bytes::Bytes::from_static(b"data"),
                "file".into(),
                None,
            )
            .await
            .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn upload_with_bad_token_retries_with_a_new_url() {
        let (client, calls) = client(&[
            (200, UPLOAD_URL),
            (401, BAD_TOKEN),
            (200, UPLOAD_URL),
            (200, r#"{"action":"upload"}"#),
        ]);

        client
            .upload_bytes(
                "b".to_owned().into(),
                bytes::Bytes::from_static(b"data"),
                "file".into(),
                None,
            )
            .await
            .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn upload_with_bad_token_gives_up_at_the_attempt_limit() {
        // One upload URL, then each of the attempts is followed by a new URL,
        // except the last, which has no retries left.
        let (client, calls) = client(&[
            (200, UPLOAD_URL),
            (401, BAD_TOKEN),
            (200, UPLOAD_URL),
            (401, BAD_TOKEN),
            (200, UPLOAD_URL),
            (401, BAD_TOKEN),
            (200, UPLOAD_URL),
            (401, BAD_TOKEN),
            (200, UPLOAD_URL),
            (401, BAD_TOKEN),
        ]);

        let error = client
            .upload_bytes(
                "b".to_owned().into(),
                bytes::Bytes::from_static(b"data"),
                "file".into(),
                None,
            )
            .await
            .unwrap_err();

        assert_eq!(error.b2().unwrap().kind().to_string(), "bad_auth_token");
        assert_eq!(calls.load(Ordering::SeqCst), 2 * ATTEMPTS);
    }

    #[tokio::test(start_paused = true)]
    async fn bad_token_authorizes_again_and_retries() {
        use storage_driver::Driver as _;

        let (client, calls) = client(&[
            (401, BAD_TOKEN),
            (200, AUTHORIZATION),
            (200, BUCKETS),
            (200, NO_FILES),
        ]);

        // The retried request finds no versions, so there is no file to delete.
        let error = client.delete("b", "file".into()).await.unwrap_err();

        assert_eq!(error.kind(), storage_driver::StorageErrorKind::NotFound);
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn bad_token_after_reauthorizing_is_permission_denied() {
        use storage_driver::{Driver as _, StorageErrorKind};

        let (client, calls) = client(&[(401, BAD_TOKEN), (200, AUTHORIZATION), (401, BAD_TOKEN)]);

        let error = client.delete("b", "file".into()).await.unwrap_err();

        assert_eq!(error.kind(), StorageErrorKind::PermissionDenied);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn upload_after_reauthorizing_sends_the_data() {
        use storage_driver::Driver as _;

        let lengths = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = lengths.clone();
        let responses = [
            (200, BUCKETS),
            (
                401,
                r#"{"status":401,"code":"expired_auth_token","message":"expired"}"#,
            ),
            (200, AUTHORIZATION),
            (200, UPLOAD_URL),
            (200, r#"{"action":"upload"}"#),
        ];
        let calls = AtomicUsize::new(0);
        let calls = Arc::new(calls);
        let service = tower::service_fn(move |req: http::Request<Body>| {
            if req.uri().path() == "/upload" {
                let length = req.headers()[http::header::CONTENT_LENGTH].clone();
                seen.lock().unwrap().push(length);
            }
            let (status, body) = responses[calls.fetch_add(1, Ordering::SeqCst)];
            std::future::ready(Ok::<_, hyperdriver::client::Error>(
                http::Response::builder()
                    .status(status)
                    .body(Body::from(bytes::Bytes::from_static(body.as_bytes())))
                    .unwrap(),
            ))
        });
        let client = B2Client::from_client_and_authorization(
            SharedService::new(service),
            B2Authorization::test(),
            B2ApplicationKey::test(),
        );

        let mut data: &[u8] = b"data";
        client.upload("b", "file".into(), &mut data).await.unwrap();

        assert_eq!(*lengths.lock().unwrap(), ["4"]);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_part_upload_is_an_error() {
        let (client, _) = client(&[
            (200, UPLOAD_URL),
            (
                400,
                r#"{"status":400,"code":"bad_request","message":"bad part"}"#,
            ),
        ]);

        let uploader = client
            .b2_get_upload_part_url("f".to_owned().into())
            .await
            .unwrap();
        let error = uploader
            .b2_upload_part(bytes::Bytes::from_static(b"data"), 1, 4, &[0; 20])
            .await
            .unwrap_err();

        assert_eq!(error.b2().unwrap().status_code(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_credentials_are_unauthorized() {
        let (client, _) = client(&[(
            401,
            r#"{"status":401,"code":"unauthorized","message":"bad key"}"#,
        )]);

        let error = client.refresh_authorization().await.unwrap_err();

        assert!(matches!(
            error.kind(),
            AuthenticationErrorKind::Unauthorized(_)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn unavailable_authorization_is_an_error() {
        let (client, _) = client(&[(503, "busy"); ATTEMPTS]);

        let error = client.refresh_authorization().await.unwrap_err();

        assert!(matches!(error.kind(), AuthenticationErrorKind::Api(_)));
    }
}
