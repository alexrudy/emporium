//! Timeouts for upload requests, which allow for the time their bodies take to send.

use std::time::Duration;

use api_client::ApiClient;
use hyperdriver::Body;
use tokio::time::Instant;

use crate::application::B2Authorization;

use super::*;

/// The client timeout used by the uploads in these tests.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(1);

/// The time allowed for an upload of `1 MiB`, with the client timeout above:
/// 1 second for the client, and 8 seconds for 1 MiB at the minimum rate.
const ONE_MIB_ALLOWANCE: Duration = Duration::from_secs(9);

/// An uploader whose server takes `delay` to answer every request.
fn uploader(delay: Duration) -> B2Uploader {
    let service = tower::service_fn(move |_req: http::Request<Body>| async move {
        tokio::time::sleep(delay).await;
        Ok::<_, hyperdriver::client::Error>(http::Response::new(
            r#"{"action":"upload"}"#.to_owned().into(),
        ))
    });
    let client = ApiClient::new_with_inner_service(
        "https://upload.backblaze.test/".parse().unwrap(),
        B2Authorization::test(),
        service,
    );
    client.set_timeout(CLIENT_TIMEOUT);

    B2Uploader {
        client,
        info: BucketUploadInfo {
            upload_url: "https://upload.backblaze.test/upload".parse().unwrap(),
            authorization_token: Secret::from("upload-token"),
        },
    }
}

async fn upload_file(uploader: &B2Uploader, content_length: usize) -> Result<(), B2RequestError> {
    uploader
        .b2_upload_file(Body::empty(), "file".into(), None, content_length, &[0; 20])
        .await
}

async fn upload_part(uploader: &B2Uploader, content_length: usize) -> Result<(), B2RequestError> {
    uploader
        .b2_upload_part(Body::empty(), 1, content_length, &[0; 20])
        .await
}

#[test]
fn upload_timeout_is_the_client_timeout_for_an_empty_body() {
    let timeout = upload_timeout(CLIENT_TIMEOUT, 0);

    assert_eq!(timeout, RequestTimeout(CLIENT_TIMEOUT));
}

#[test]
fn upload_timeout_allows_the_body_at_the_minimum_rate() {
    assert_eq!(
        upload_timeout(CLIENT_TIMEOUT, 1024 * 1024),
        RequestTimeout(ONE_MIB_ALLOWANCE)
    );

    // 5 GB at 128 KiB per second is 38147 seconds, rounded up.
    assert_eq!(
        upload_timeout(CLIENT_TIMEOUT, 5_000_000_000),
        RequestTimeout(CLIENT_TIMEOUT + Duration::from_secs(38147))
    );
}

#[test]
fn upload_timeout_does_not_overflow() {
    let largest = upload_timeout(CLIENT_TIMEOUT, usize::MAX);

    assert!(largest.0 > upload_timeout(CLIENT_TIMEOUT, 5_000_000_000).0);
    assert_eq!(
        upload_timeout(Duration::MAX, usize::MAX),
        RequestTimeout(Duration::MAX)
    );
}

#[tokio::test(start_paused = true)]
async fn upload_is_allowed_longer_than_the_client_timeout_for_its_size() {
    let uploader = uploader(Duration::from_secs(5));

    upload_file(&uploader, 1024 * 1024).await.unwrap();
    upload_part(&uploader, 1024 * 1024).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn upload_fails_once_it_is_past_its_allowance() {
    let uploader = uploader(ONE_MIB_ALLOWANCE + Duration::from_secs(1));

    let start = Instant::now();
    upload_file(&uploader, 1024 * 1024).await.unwrap_err();
    assert_eq!(start.elapsed(), ONE_MIB_ALLOWANCE);

    let start = Instant::now();
    upload_part(&uploader, 1024 * 1024).await.unwrap_err();
    assert_eq!(start.elapsed(), ONE_MIB_ALLOWANCE);
}

#[tokio::test(start_paused = true)]
async fn ordinary_requests_still_time_out_at_the_client_timeout() {
    let uploader = uploader(Duration::from_secs(5));

    let start = Instant::now();
    uploader.client.get("").send().await.unwrap_err();

    assert_eq!(start.elapsed(), CLIENT_TIMEOUT);
}
