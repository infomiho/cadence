use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use url::Url;

const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(180);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HEADER_BYTES: usize = 8 * 1024;

pub(crate) struct OAuthCallback {
    stream: TcpStream,
    url: Url,
}

impl OAuthCallback {
    pub(crate) fn url(&self) -> &Url {
        &self.url
    }

    pub(crate) async fn respond_html(&mut self, body: &str) -> Result<()> {
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        self.stream.write_all(response.as_bytes()).await?;
        Ok(())
    }
}

pub(crate) async fn receive_callback(
    listener: &TcpListener,
    expected_path: &str,
) -> Result<OAuthCallback> {
    timeout(AUTHORIZATION_TIMEOUT, async {
        loop {
            let (mut stream, _) = listener.accept().await?;
            let Ok(Ok(Some(url))) = timeout(
                REQUEST_TIMEOUT,
                read_callback_url(&mut stream, expected_path),
            )
            .await
            else {
                continue;
            };
            return Ok(OAuthCallback { stream, url });
        }
    })
    .await
    .context("OAuth callback timed out")?
}

async fn read_callback_url(
    reader: &mut (impl AsyncRead + Unpin),
    expected_path: &str,
) -> Result<Option<Url>> {
    let target = read_request_target(reader).await?;
    let url = Url::parse(&format!("http://127.0.0.1{target}"))?;
    Ok((url.path() == expected_path).then_some(url))
}

async fn read_request_target(reader: &mut (impl AsyncRead + Unpin)) -> Result<String> {
    let mut request = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            bail!("OAuth callback connection closed before sending headers");
        }
        if request.len().saturating_add(read) > MAX_HEADER_BYTES {
            bail!("OAuth callback headers exceed {MAX_HEADER_BYTES} bytes");
        }
        request.extend_from_slice(&chunk[..read]);
        if request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            break;
        }
    }

    let request = std::str::from_utf8(&request).context("OAuth callback headers are not UTF-8")?;
    let mut parts = request
        .lines()
        .next()
        .context("OAuth callback omitted the request line")?
        .split_whitespace();
    let method = parts.next();
    let target = parts.next();
    let version = parts.next();
    if method != Some("GET")
        || !matches!(version, Some("HTTP/1.0" | "HTTP/1.1"))
        || parts.next().is_some()
    {
        bail!("OAuth callback request line is invalid");
    }
    let Some(target) = target else {
        bail!("OAuth callback omitted the request target");
    };
    if !target.starts_with('/') {
        bail!("OAuth callback request target is invalid");
    }
    Ok(target.to_owned())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        pin::Pin,
        task::{Context, Poll},
    };

    use tokio::io::ReadBuf;

    use super::*;

    struct ChunkedReader {
        chunks: VecDeque<Vec<u8>>,
    }

    impl ChunkedReader {
        fn new(chunks: impl IntoIterator<Item = Vec<u8>>) -> Self {
            Self {
                chunks: chunks.into_iter().collect(),
            }
        }
    }

    impl AsyncRead for ChunkedReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let Some(front) = self.chunks.front_mut() else {
                return Poll::Ready(Ok(()));
            };
            let count = front.len().min(buf.remaining());
            buf.put_slice(&front[..count]);
            if count == front.len() {
                self.chunks.pop_front();
            } else {
                front.drain(..count);
            }
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn receives_fragmented_callback_requests() {
        let mut reader = ChunkedReader::new([
            b"GET /call".to_vec(),
            b"back?code=secret HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
        ]);

        let url = read_callback_url(&mut reader, "/callback")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(url.path(), "/callback");
        assert_eq!(url.query(), Some("code=secret"));
    }

    #[tokio::test]
    async fn ignores_requests_for_other_paths() {
        let mut reader = ChunkedReader::new([b"GET /favicon.ico HTTP/1.1\r\n\r\n".to_vec()]);

        assert!(
            read_callback_url(&mut reader, "/callback")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn rejects_oversized_callback_headers() {
        let mut reader = ChunkedReader::new([vec![b'a'; MAX_HEADER_BYTES + 1]]);

        assert!(read_request_target(&mut reader).await.is_err());
    }
}
