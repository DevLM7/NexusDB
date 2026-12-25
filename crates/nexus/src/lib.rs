mod postgres;
mod protocol;
mod tls;

pub mod server;

pub use nexus_engine::{Metrics, Response, Value};
pub use tls::{client_tls, server_tls};

use protocol::{MAX_REPLY, MAX_REQUEST, Reply, Request, VERSION, read_frame, write_frame};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::{ClientConfig, pki_types::ServerName};

pub(crate) trait Socket: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Socket for T {}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("connection or request timed out; a submitted write may have committed")]
    Timeout,
    #[error("remote database error {code}: {message}")]
    Remote { code: String, message: String },
    #[error("unexpected protocol response")]
    Protocol,
    #[error("connection is closed")]
    Closed,
}

pub struct Client {
    socket: Option<Box<dyn Socket>>,
    timeout: Duration,
}

impl Client {
    pub async fn connect(
        address: &str,
        token: Option<&str>,
        tls: Option<(Arc<ClientConfig>, ServerName<'static>)>,
        deadline: Duration,
    ) -> Result<Self, ClientError> {
        timeout(deadline, async {
            if token.is_some() && tls.is_none() {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidInput, "a token requires TLS").into(),
                );
            }
            let stream = TcpStream::connect(address).await?;
            stream.set_nodelay(true)?;
            let mut socket: Box<dyn Socket> = match tls {
                Some((config, name)) => {
                    Box::new(TlsConnector::from(config).connect(name, stream).await?)
                }
                None => Box::new(stream),
            };
            write_frame(
                &mut socket,
                &Request::Hello {
                    version: VERSION,
                    token: token.map(str::to_owned),
                },
                MAX_REQUEST,
            )
            .await?;
            match read_frame(&mut socket, MAX_REPLY).await? {
                Reply::Ready { version: VERSION } => Ok(Self {
                    socket: Some(socket),
                    timeout: deadline,
                }),
                Reply::Error { code, message } => Err(ClientError::Remote { code, message }),
                _ => Err(ClientError::Protocol),
            }
        })
        .await
        .map_err(|_| ClientError::Timeout)?
    }

    async fn request(&mut self, request: Request) -> Result<Reply, ClientError> {
        let mut socket = self.socket.take().ok_or(ClientError::Closed)?;
        let result = timeout(self.timeout, async {
            write_frame(&mut socket, &request, MAX_REQUEST).await?;
            read_frame(&mut socket, MAX_REPLY).await
        })
        .await
        .map_err(|_| ClientError::Timeout)??;
        self.socket = Some(socket);
        match result {
            Reply::Error { code, message } => Err(ClientError::Remote { code, message }),
            reply => Ok(reply),
        }
    }

    pub async fn execute(&mut self, sql: &str, params: &[Value]) -> Result<Response, ClientError> {
        match self
            .request(Request::Query {
                sql: sql.into(),
                params: params.to_vec(),
            })
            .await?
        {
            Reply::Ok { response } => Ok(response),
            _ => Err(ClientError::Protocol),
        }
    }

    pub async fn status(&mut self) -> Result<Metrics, ClientError> {
        match self.request(Request::Status).await? {
            Reply::Status { metrics } => Ok(metrics),
            _ => Err(ClientError::Protocol),
        }
    }
}
