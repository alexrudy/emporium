use api_client::response::{Response, ResponseExt as _};
use api_client::uri::UriExtension as _;
use camino::Utf8Path;
use http::{StatusCode, header};
use hyperdriver::Body;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use crate::{B2Client, B2RequestError, application::b2_api_url, errors::B2ResponseExt};
const B2_FILE_URL_BASE: &str = "file";

/// Bytes which stay as they are in a path segment of a download URL: the RFC 3986
/// unreserved characters. Everything else is percent-encoded, including `?`, `#`
/// and `%`, so that they are not read as URL syntax.
const B2_PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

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
        let url = b2_api_url(
            self.authorization().download_url(),
            "b2_download_file_by_id",
        )
        .append_query(&[("fileId", file_id)])
        .map_err(|error| B2RequestError::Body(error.into()))?;

        let mut request = self.b2_download_request(url);

        // B2 answers a range which covers the whole file with a 200 and no
        // `Content-Range`, so nothing could be checked below. Ask for the file instead.
        if offset == 0 {
            return self.execute(request).await?.handle_errors().await;
        }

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

    /// The URL to download a file by name.
    ///
    /// The bucket and the name are percent-encoded, one `/`-separated segment at a
    /// time, so that the name is taken exactly as B2 stores it. The segments are
    /// split from the raw string, not parsed as paths, so empty, `.` and `..`
    /// segments are kept as they are.
    pub(crate) fn b2_download_file_by_name_url(
        &self,
        bucket: &str,
        filename: &Utf8Path,
    ) -> http::Uri {
        let name = filename
            .as_str()
            .split('/')
            .map(|segment| utf8_percent_encode(segment, B2_PATH_SEGMENT).to_string())
            .collect::<Vec<_>>()
            .join("/");
        let bucket = utf8_percent_encode(bucket, B2_PATH_SEGMENT);
        let path = format!("{B2_FILE_URL_BASE}/{bucket}/{name}");

        let url = self.authorization().download_url().clone();
        url.join(path)
    }
}

#[cfg(test)]
mod test {
    use std::sync::{Arc, Mutex};

    use percent_encoding::percent_decode_str;
    use storage_driver::{Driver as _, StorageError};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use crate::B2ApplicationKey;
    use crate::application::B2Authorization;

    use super::*;

    /// Download from a local server which answers each connection with the next
    /// response and then closes it. Returns the data written and the requests.
    async fn download(
        filename: &str,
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
        authorization.api_info.storage_api.download_url =
            format!("http://{address}").parse().unwrap();
        let client = B2Client::from_client_and_authorization(
            hyperdriver::Client::build_tcp_http().build_service(),
            authorization,
            B2ApplicationKey::test(),
        );

        let mut data = Vec::new();
        let result = client.download("bucket", filename.into(), &mut data).await;
        let requests = requests.lock().unwrap().clone();

        (result, data, requests)
    }

    /// A response which promises 11 bytes, and sends only the first 5.
    const INTERRUPTED: &str = "HTTP/1.1 200 OK\r\nx-bz-file-id: 4_zabc\r\n\
        content-length: 11\r\nconnection: close\r\n\r\nhello";

    #[tokio::test]
    async fn resumes_an_interrupted_download() {
        let (result, data, requests) = download(
            "file.txt",
            &[
                INTERRUPTED,
                "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 5-10/11\r\n\
                 content-length: 6\r\nconnection: close\r\n\r\n world",
            ],
        )
        .await;

        result.unwrap();
        assert_eq!(data, b"hello world");
        assert!(requests[1].starts_with("get /b2api/v4/b2_download_file_by_id?fileid=4_zabc "));
        assert!(requests[1].contains("range: bytes=5-\r\n"));
    }

    #[tokio::test]
    async fn restarts_a_download_interrupted_before_any_data() {
        let (result, data, requests) = download(
            "file.txt",
            &[
                "HTTP/1.1 200 OK\r\nx-bz-file-id: 4_zabc\r\n\
                 content-length: 11\r\nconnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\ncontent-length: 11\r\nconnection: close\r\n\r\nhello world",
            ],
        )
        .await;

        result.unwrap();
        assert_eq!(data, b"hello world");
        assert!(requests[1].starts_with("get /b2api/v4/b2_download_file_by_id?fileid=4_zabc "));
        assert!(!requests[1].contains("range:"));
    }

    #[tokio::test]
    async fn does_not_repeat_data_if_the_range_is_ignored() {
        let (result, data, _) = download(
            "file.txt",
            &[
                INTERRUPTED,
                "HTTP/1.1 200 OK\r\ncontent-length: 11\r\nconnection: close\r\n\r\nhello world",
            ],
        )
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

    /// Names and the exact path they must be requested at.
    const URL_TABLE: &[(&str, &str)] = &[
        ("path/to/my/stuff.txt", "/file/bucket/path/to/my/stuff.txt"),
        ("my-file_1.2~x.txt", "/file/bucket/my-file_1.2~x.txt"),
        ("my file.txt", "/file/bucket/my%20file.txt"),
        ("a?b.txt", "/file/bucket/a%3Fb.txt"),
        ("a#b", "/file/bucket/a%23b"),
        ("a%20b.txt", "/file/bucket/a%2520b.txt"),
        ("a+b", "/file/bucket/a%2Bb"),
        ("a&b=c", "/file/bucket/a%26b%3Dc"),
        ("it's \"quoted\"", "/file/bucket/it%27s%20%22quoted%22"),
        ("café.txt", "/file/bucket/caf%C3%A9.txt"),
        ("🦀/crab.txt", "/file/bucket/%F0%9F%A6%80/crab.txt"),
        ("a//b", "/file/bucket/a//b"),
        ("/leading", "/file/bucket//leading"),
        ("trailing/", "/file/bucket/trailing/"),
        ("a/./b", "/file/bucket/a/./b"),
        ("..", "/file/bucket/.."),
    ];

    #[test]
    fn download_url_encodes_names() {
        let client = B2Client::test();
        for &(name, path) in URL_TABLE {
            let url = client.b2_download_file_by_name_url("bucket", name.into());
            assert_eq!(url.path(), path, "name {name:?}");
            assert_eq!(url.query(), None, "name {name:?}");
            assert_eq!(url.host(), Some("f999.backblazeb2.test"), "name {name:?}");
        }
    }

    #[test]
    fn download_url_decodes_to_the_name() {
        let client = B2Client::test();
        for &(name, _) in URL_TABLE {
            let url = client.b2_download_file_by_name_url("bucket", name.into());
            let encoded = url.path().strip_prefix("/file/bucket/").unwrap();
            let decoded = percent_decode_str(encoded).decode_utf8().unwrap();
            assert_eq!(decoded, name);
        }
    }

    #[test]
    fn download_url_never_panics() {
        let client = B2Client::test();
        let ascii = (0u8..=127).map(char::from);
        let multibyte = ['é', '€', '😀', '\u{FEFF}', '\u{10FFFF}'];
        for c in ascii.chain(multibyte) {
            for name in [c.to_string(), format!("a{c}/b{c}")] {
                let url = client.b2_download_file_by_name_url("bucket", name.as_str().into());
                let encoded = url.path().strip_prefix("/file/bucket/").unwrap();
                let decoded = percent_decode_str(encoded).decode_utf8().unwrap();
                assert_eq!(decoded, name);
            }
        }
    }

    #[tokio::test]
    async fn requests_a_name_with_a_space_encoded() {
        let (result, data, requests) = download(
            "my file.txt",
            &["HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok"],
        )
        .await;

        result.unwrap();
        assert_eq!(data, b"ok");
        // The helper lowercases the request, so hex digits are lowercase here.
        assert!(requests[0].starts_with("get /file/bucket/my%20file.txt http/1.1\r\n"));
    }
}
