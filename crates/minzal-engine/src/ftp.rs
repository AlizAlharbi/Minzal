//! FTP and FTPS. Each segment uses its own session and starts with `REST`.

use crate::error::{Error, Result};
use crate::net::Net;
use crate::source::{Body, Identity, Meta, Opened, RequestOptions};
use crate::{Credentials, naming};
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use suppaftp::tokio::{AsyncRustlsConnector, AsyncRustlsFtpStream};
use suppaftp::types::FileType;
use suppaftp::{FtpError, Status};
use tokio::io::{AsyncRead, ReadBuf};
use url::Url;

const TIMEOUT: Duration = Duration::from_secs(20);

pub struct FtpSource {
    url: Url,
    host: String,
    port: u16,
    path: String,
    credentials: Credentials,
    tls: Option<Arc<rustls::ClientConfig>>,
}

impl FtpSource {
    pub(crate) fn new(net: &Net, url: &Url, options: &RequestOptions) -> Result<Self> {
        let host = url.host_str().ok_or_else(|| Error::BadUrl("no server name".into()))?;
        let text = |s: &str| percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned();
        let path = text(url.path());
        if path.contains(['\r', '\n']) {
            // Would let a link inject FTP commands.
            return Err(Error::BadUrl("line break in the path".into()));
        }
        if path.ends_with('/') {
            return Err(Error::BadUrl("this is a folder, not a file".into()));
        }
        let credentials = options.credentials.clone().unwrap_or_else(|| match url.username() {
            "" => Credentials { user: "anonymous".into(), password: "anonymous@".into() },
            user => Credentials {
                user: text(user),
                password: text(url.password().unwrap_or_default()),
            },
        });
        Ok(Self {
            url: url.clone(),
            host: host.trim_matches(['[', ']']).to_string(),
            port: url.port().unwrap_or(21),
            path,
            credentials,
            tls: (url.scheme() == "ftps").then(|| net.tls.clone()),
        })
    }

    pub(crate) async fn open(&self, range: Option<Range<u64>>) -> Result<Opened> {
        tokio::time::timeout(TIMEOUT, self.open_inner(range))
            .await
            .map_err(|_| Error::Network("timed out".into()))?
    }

    async fn open_inner(&self, range: Option<Range<u64>>) -> Result<Opened> {
        let mut ftp = AsyncRustlsFtpStream::connect((self.host.as_str(), self.port)).await.map_err(convert)?;
        // Many servers behind a router announce an address that is unreachable.
        ftp.set_passive_nat_workaround(true);
        if let Some(tls) = &self.tls {
            let connector = suppaftp::tokio_rustls::TlsConnector::from(tls.clone());
            ftp = ftp
                .into_secure(AsyncRustlsConnector::from(connector), &self.host)
                .await
                .map_err(convert)?;
        }
        ftp.login(&self.credentials.user, &self.credentials.password).await.map_err(convert)?;
        ftp.transfer_type(FileType::Binary).await.map_err(convert)?;
        let size = ftp.size(&self.path).await.ok().map(|s| s as u64);
        let modified = ftp.mdtm(&self.path).await.ok().map(|t| t.to_string());

        let start = range.as_ref().map_or(0, |r| r.start);
        // Asking for a position even at the start reveals whether it works.
        let mut resumable = false;
        if range.is_some() && size.is_some_and(|s| start <= s) {
            resumable = ftp.resume_transfer(start as usize).await.is_ok();
        }
        if start > 0 && !resumable {
            return Err(Error::NoRanges);
        }
        let stream = ftp.retr_as_stream(&self.path).await.map_err(convert)?;

        let got = match (resumable, size) {
            (true, Some(size)) if size > 0 => {
                Some(start..range.map_or(size, |r| r.end.min(size)))
            }
            _ => None,
        };
        Ok(Opened {
            meta: Meta {
                identity: Identity { size, etag: None, last_modified: modified },
                filename: naming::choose(None, &self.url, None),
                content_type: None,
                resumable: got.is_some(),
                final_url: self.url.clone(),
            },
            range: got,
            body: Body::Raw(Box::new(Session { stream, _control: ftp })),
        })
    }
}

/// Keeps the control connection open while data flows.
struct Session<S> {
    stream: S,
    _control: AsyncRustlsFtpStream,
}

impl<S: AsyncRead + Unpin> AsyncRead for Session<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

fn convert(e: FtpError) -> Error {
    match e {
        FtpError::UnexpectedResponse(r) => match r.status {
            Status::NotLoggedIn => Error::AuthRequired,
            Status::NotAvailable => Error::Busy { retry_after: None },
            Status::FileUnavailable => Error::Status(404),
            s if (400..500).contains(&s.code()) => Error::Network(format!("FTP error {}", s.code())),
            s => Error::Protocol(format!("FTP error {}", s.code())),
        },
        other => Error::Network(other.to_string()),
    }
}
