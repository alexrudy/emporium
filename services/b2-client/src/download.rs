use api_client::response::{Response, ResponseExt as _};
use api_client::uri::UriExtension as _;
use camino::{Utf8Path, Utf8PathBuf};
use http::{StatusCode, header};
use hyperdriver::Body;

use crate::{B2Client, B2RequestError, errors::B2ResponseExt};
const B2_FILE_URL_BASE: &str = "file";

impl B2Client {
    #[tracing::instrument(level = "trace", skip(self))]
    pub(crate) async fn b2_download_file_by_name(
        &self,
        bucket: &str,
        filename: &Utf8Path,
    ) -> Result<Response, B2RequestError> {
        let url = self.b2_download_file_by_name_url(bucket, filename);
        let request = self.b2_download_request(url);

        self.execute(request).await?.handle_errors().await
    }

    /// Download the rest of a file, starting at `offset`.
    ///
    /// The file is selected by ID, so that the data comes from the same version of
    /// the file even if a newer one has been uploaded under the same name.
    #[tracing::instrument(level = "trace", skip(self))]
    pub(crate) async fn b2_resume_download(
        &self,
        file_id: &str,
        offset: u64,
    ) -> Result<Response, B2RequestError> {
        let url = self
            .authorization()
            .download_url
            .clone()
            .join("b2api/v2/b2_download_file_by_id")
            .append_query(&[("fileId", file_id)])
            .map_err(|error| B2RequestError::Body(error.into()))?;

        let mut request = self.b2_download_request(url);
        request
            .headers_mut()
            .insert(header::RANGE, format!("bytes={offset}-").parse().unwrap());

        let response = self.execute(request).await?.handle_errors().await?;

        // Appending anything but the requested range would corrupt the download.
        let expected = format!("bytes {offset}-");
        let resumed = response.status() == StatusCode::PARTIAL_CONTENT
            && response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|range| range.starts_with(&expected));

        if !resumed {
            return Err(B2RequestError::Body(
                format!("server did not resume the download at byte {offset}").into(),
            ));
        }

        Ok(response)
    }

    fn b2_download_request(&self, url: http::Uri) -> http::Request<Body> {
        let key = self
            .authorization()
            .authorization_token
            .revealed()
            .to_owned();

        http::Request::builder()
            .method(http::Method::GET)
            .uri(url)
            .header(header::AUTHORIZATION, key)
            .body(Body::empty())
            .unwrap()
    }

    pub(crate) fn b2_download_file_by_name_url(
        &self,
        bucket: &str,
        filename: &Utf8Path,
    ) -> http::Uri {
        let mut path = Utf8PathBuf::from(B2_FILE_URL_BASE);
        path.push(bucket);
        path.extend(filename);

        let url = self.authorization().download_url.clone();
        url.join(path.as_str())
    }
}

#[cfg(test)]
mod test {
    use std::sync::{Arc, Mutex};

    use storage_driver::{Driver as _, StorageError};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use crate::B2ApplicationKey;
    use crate::application::B2Authorization;

    use super::*;

    /// Download from a local server which answers each connection with the next
    /// response and then closes it. Returns the data written and the requests.
    async fn download(
        responses: &'static [&'static str],
    ) -> (Result<(), StorageError>, Vec<u8>, Vec<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();

        tokio::spawn(async move {
            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8(request).unwrap().to_lowercase());
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });

        let mut authorization = B2Authorization::test();
        authorization.download_url = format!("http://{address}").parse().unwrap();
        let client = B2Client::from_client_and_authorization(
            hyperdriver::Client::build_tcp_http().build_service(),
            authorization,
            B2ApplicationKey::test(),
        );

        let mut data = Vec::new();
        let result = client
            .download("bucket", "file.txt".into(), &mut data)
            .await;
        let requests = requests.lock().unwrap().clone();

        (result, data, requests)
    }

    /// A response which promises 11 bytes, and sends only the first 5.
    const INTERRUPTED: &str = "HTTP/1.1 200 OK\r\nx-bz-file-id: 4_zabc\r\n\
        content-length: 11\r\nconnection: close\r\n\r\nhello";

    #[tokio::test]
    async fn resumes_an_interrupted_download() {
        let (result, data, requests) = download(&[
            INTERRUPTED,
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 5-10/11\r\n\
             content-length: 6\r\nconnection: close\r\n\r\n world",
        ])
        .await;

        result.unwrap();
        assert_eq!(data, b"hello world");
        assert!(requests[1].starts_with("get /b2api/v2/b2_download_file_by_id?fileid=4_zabc "));
        assert!(requests[1].contains("range: bytes=5-\r\n"));
    }

    #[tokio::test]
    async fn does_not_repeat_data_if_the_range_is_ignored() {
        let (result, data, _) = download(&[
            INTERRUPTED,
            "HTTP/1.1 200 OK\r\ncontent-length: 11\r\nconnection: close\r\n\r\nhello world",
        ])
        .await;

        result.unwrap_err();
        assert_eq!(data, b"hello");
    }

    #[test]
    fn download_url() {
        let client = B2Client::test();
        let url = client.b2_download_file_by_name_url("bucket", "path/to/my/stuff.txt".into());
        assert_eq!(
            &url.to_string(),
            "https://f999.backblazeb2.test/file/bucket/path/to/my/stuff.txt"
        );
    }
}
