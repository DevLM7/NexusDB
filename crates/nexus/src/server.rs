use crate::Socket;
use crate::protocol::{MAX_REPLY, MAX_REQUEST, Reply, Request, VERSION, read_frame, write_frame};
use nexus_engine::{Database, Error, Prepared};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;

pub(crate) const HANDSHAKE: Duration = Duration::from_secs(10);
pub(crate) const IDLE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Role {
    Admin,
    Reader,
}

#[derive(Clone)]
pub struct Config {
    pub(crate) auth: Tokens,
    pub(crate) tls: Option<TlsAcceptor>,
    pub max_connections: usize,
    pub dev_insecure: bool,
}

#[derive(Clone, Default)]
pub(crate) struct Tokens {
    admin: Option<String>,
    reader: Option<String>,
}

impl Config {
    pub fn new(
        tls: Option<Arc<ServerConfig>>,
        admin: Option<String>,
        reader: Option<String>,
    ) -> io::Result<Self> {
        let auth = Tokens { admin, reader };
        if [&auth.admin, &auth.reader]
            .into_iter()
            .flatten()
            .any(|token| !(32..=256).contains(&token.len()))
            || auth
                .admin
                .as_ref()
                .is_some_and(|admin| auth.reader.as_ref() == Some(admin))
        {
            return Err(invalid(
                "role tokens must be distinct and contain 32–256 bytes",
            ));
        }
        if auth.required() && tls.is_none() {
            return Err(invalid("authentication tokens require TLS"));
        }
        Ok(Self {
            auth,
            tls: tls.map(TlsAcceptor::from),
            max_connections: 64,
            dev_insecure: false,
        })
    }

    pub fn validate(&self, address: SocketAddr) -> io::Result<()> {
        if !(1..=256).contains(&self.max_connections) {
            return Err(invalid("connection limit must be 1–256"));
        }
        if !address.ip().is_loopback()
            && !self.dev_insecure
            && (self.tls.is_none() || !self.auth.required())
        {
            return Err(invalid(
                "a non-loopback listener requires TLS and at least one role token",
            ));
        }
        Ok(())
    }
}

impl Tokens {
    pub fn required(&self) -> bool {
        self.admin.is_some() || self.reader.is_some()
    }

    pub fn role(&self, supplied: Option<&str>) -> Option<Role> {
        if !self.required() {
            return Some(Role::Admin);
        }
        let token = supplied?;
        if self
            .admin
            .as_deref()
            .is_some_and(|secret| bool::from(token.as_bytes().ct_eq(secret.as_bytes())))
        {
            return Some(Role::Admin);
        }
        if self
            .reader
            .as_deref()
            .is_some_and(|secret| bool::from(token.as_bytes().ct_eq(secret.as_bytes())))
        {
            return Some(Role::Reader);
        }
        None
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub async fn serve(
    listener: TcpListener,
    db: Database,
    config: Config,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    listen(listener, db, config, shutdown, false).await
}

pub async fn serve_postgres(
    listener: TcpListener,
    db: Database,
    config: Config,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    listen(listener, db, config, shutdown, true).await
}

async fn listen(
    listener: TcpListener,
    db: Database,
    config: Config,
    shutdown: impl Future<Output = ()>,
    postgres: bool,
) -> io::Result<()> {
    config.validate(listener.local_addr()?)?;
    let slots = Arc::new(Semaphore::new(config.max_connections));
    let config = Arc::new(config);
    let mut tasks = JoinSet::new();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            () = &mut shutdown => break,
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
            result = listener.accept() => {
                let (stream, _) = result?;
                let Ok(permit) = slots.clone().try_acquire_owned() else { continue; };
                let config = config.clone();
                let db = db.clone();
                tasks.spawn(async move {
                    let _permit = permit;
                    let _ = if postgres { crate::postgres::connection(stream, db, &config).await }
                        else { connection(stream, db, &config).await };
                });
            }
        }
    }
    drop(listener);
    if timeout(Duration::from_secs(3), async {
        while tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tasks.shutdown().await;
    }
    db.checkpoint().map_err(io::Error::other)
}

async fn connection(stream: TcpStream, db: Database, config: &Config) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let (mut socket, role) = timeout(HANDSHAKE, async {
        let mut socket: Box<dyn Socket> = match &config.tls {
            Some(tls) => Box::new(tls.accept(stream).await?),
            None => Box::new(stream),
        };
        let hello = read_frame(&mut socket, MAX_REQUEST).await?;
        let role = match hello {
            Request::Hello {
                version: VERSION,
                token,
            } => config.auth.role(token.as_deref()),
            _ => {
                write_frame(
                    &mut socket,
                    &Reply::error("08P01", "expected protocol version 1 hello"),
                    MAX_REPLY,
                )
                .await?;
                return Err(invalid("invalid hello"));
            }
        };
        let Some(role) = role else {
            write_frame(
                &mut socket,
                &Reply::error("28P01", "authentication failed"),
                MAX_REPLY,
            )
            .await?;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "authentication failed",
            ));
        };
        write_frame(&mut socket, &Reply::Ready { version: VERSION }, MAX_REPLY).await?;
        Ok((socket, role))
    })
    .await
    .map_err(io::Error::other)??;
    let mut session = db.session();
    loop {
        let request = timeout(IDLE, read_frame(&mut socket, MAX_REQUEST))
            .await
            .map_err(io::Error::other)??;
        let reply = match request {
            Request::Hello { .. } => Reply::error("08P01", "session already initialized"),
            Request::Status if role == Role::Admin => db
                .metrics()
                .map_or_else(database_error, |metrics| Reply::Status { metrics }),
            Request::Status => Reply::error("42501", "administrator role required"),
            Request::Query { sql, params } => {
                let (returned, reply) = tokio::task::spawn_blocking(move || {
                    let result = execute(&mut session, role, &sql, &params);
                    (
                        session,
                        match result {
                            Ok(response) => Reply::Ok { response },
                            Err((code, message)) => Reply::error(code, message),
                        },
                    )
                })
                .await
                .map_err(io::Error::other)?;
                session = returned;
                reply
            }
        };
        let written = timeout(HANDSHAKE, write_frame(&mut socket, &reply, MAX_REPLY))
            .await
            .map_err(io::Error::other)?;
        if let Err(error) = written {
            if error.kind() != io::ErrorKind::InvalidInput {
                return Err(error);
            }
            timeout(
                HANDSHAKE,
                write_frame(
                    &mut socket,
                    &Reply::error("54000", "response exceeds the wire size limit"),
                    MAX_REPLY,
                ),
            )
            .await
            .map_err(io::Error::other)??;
        }
    }
}

pub(crate) fn execute(
    session: &mut nexus_engine::Session,
    role: Role,
    sql: &str,
    params: &[nexus_engine::Value],
) -> Result<nexus_engine::Response, (&'static str, String)> {
    let result = if role == Role::Admin {
        session.execute(sql, params)
    } else {
        let prepared = Prepared::parse(sql).map_err(error_fields)?;
        if !prepared.is_read_only() {
            return Err(("42501", "reader role cannot execute this statement".into()));
        }
        session.execute_prepared(&prepared, params)
    };
    result.map_err(error_fields)
}

fn database_error(error: Error) -> Reply {
    let (code, message) = error_fields(error);
    Reply::error(code, message)
}

fn error_fields(error: Error) -> (&'static str, String) {
    let message = match error {
        Error::Io(_) | Error::Corrupt(_) => "storage error; inspect the database locally".into(),
        _ => error.to_string(),
    };
    (error.code(), message)
}
