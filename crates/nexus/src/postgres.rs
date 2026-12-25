use crate::Socket;
use crate::protocol::MAX_REQUEST;
use crate::server::{Config, HANDSHAKE, IDLE, Role, execute};
use nexus_engine::{Database, Response, Value};
use std::io;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const V3: u32 = 196608;
const SSL: u32 = 80877103;
const GSS: u32 = 80877104;
const TEXT_OID: u32 = 25;

pub(crate) async fn connection(stream: TcpStream, db: Database, config: &Config) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let (mut stream, role) = timeout(HANDSHAKE, startup(stream, config))
        .await
        .map_err(io::Error::other)??;
    let mut session = db.session();
    loop {
        let (tag, bytes) = timeout(IDLE, read_message(&mut stream))
            .await
            .map_err(io::Error::other)??;
        match tag {
            b'X' if bytes.is_empty() => return Ok(()),
            b'Q' => {
                let query = cstring(&bytes)?;
                if query
                    .trim_matches(|ch: char| ch.is_whitespace() || ch == ';')
                    .is_empty()
                {
                    timeout(HANDSHAKE, send(&mut stream, b'I', &[]))
                        .await
                        .map_err(io::Error::other)??;
                } else {
                    let query = query.to_owned();
                    let (returned, response) = tokio::task::spawn_blocking(move || {
                        let response = execute(&mut session, role, &query, &[]);
                        (session, response)
                    })
                    .await
                    .map_err(io::Error::other)?;
                    session = returned;
                    timeout(HANDSHAKE, async {
                        match response {
                            Ok(response) => write_response(&mut stream, response).await,
                            Err((code, message)) => error(&mut stream, code, &message, false).await,
                        }
                    })
                    .await
                    .map_err(io::Error::other)??;
                }
                timeout(HANDSHAKE, ready(&mut stream, session.in_transaction()))
                    .await
                    .map_err(io::Error::other)??;
            }
            _ => {
                timeout(
                    HANDSHAKE,
                    error(
                        &mut stream,
                        "0A000",
                        "NexusDB accepts only PostgreSQL simple-query messages",
                        true,
                    ),
                )
                .await
                .map_err(io::Error::other)??;
                return Ok(());
            }
        }
    }
}

async fn startup(stream: TcpStream, config: &Config) -> io::Result<(Box<dyn Socket>, Role)> {
    let mut socket: Box<dyn Socket> = Box::new(stream);
    let mut tls = false;
    let mut gss = false;
    let mut startup = read_body(&mut socket, 8192).await?;
    if startup == GSS.to_be_bytes() {
        socket.write_all(b"N").await?;
        gss = true;
        startup = read_body(&mut socket, 8192).await?;
    }
    if startup == SSL.to_be_bytes() {
        socket
            .write_all(if config.tls.is_some() { b"S" } else { b"N" })
            .await?;
        if let Some(acceptor) = &config.tls {
            socket = Box::new(acceptor.accept(socket).await?);
            tls = true;
        }
        startup = read_body(&mut socket, 8192).await?;
    }
    if !gss && !tls && startup == GSS.to_be_bytes() {
        socket.write_all(b"N").await?;
        startup = read_body(&mut socket, 8192).await?;
    }
    if config.tls.is_some() && !tls {
        return reject(&mut socket, "28000", "TLS is required").await;
    }
    if startup.len() < 5 || !startup.starts_with(&V3.to_be_bytes()) || !startup.ends_with(&[0]) {
        return reject(
            &mut socket,
            "0A000",
            "only PostgreSQL protocol version 3.0 is supported",
        )
        .await;
    }
    let parts: Vec<_> = startup[4..startup.len() - 1]
        .split(|&byte| byte == 0)
        .collect();
    let (parameters, ending) = parts.split_at(parts.len().saturating_sub(1));
    if ending != [b"".as_slice()] || !parameters.len().is_multiple_of(2) {
        return reject(&mut socket, "08P01", "invalid startup parameters").await;
    }
    for pair in parameters.as_chunks::<2>().0 {
        match pair {
            [b"database", name] if *name != b"nexus" => {
                return reject(
                    &mut socket,
                    "3D000",
                    "use database name nexus for this listener",
                )
                .await;
            }
            [b"client_encoding", encoding] if !encoding.eq_ignore_ascii_case(b"UTF8") => {
                return reject(&mut socket, "0A000", "only UTF8 is supported").await;
            }
            [b"options", options] if !options.is_empty() => {
                return reject(&mut socket, "0A000", "startup SQL options are unsupported").await;
            }
            _ => {}
        }
    }
    let role = if config.auth.required() {
        send(&mut socket, b'R', &3_u32.to_be_bytes()).await?;
        let (kind, password) = read_message(&mut socket).await?;
        if kind != b'p' {
            return reject(&mut socket, "08P01", "expected a password message").await;
        }
        config.auth.role(Some(cstring(&password)?))
    } else {
        config.auth.role(None)
    };
    let Some(role) = role else {
        return reject(&mut socket, "28P01", "authentication failed").await;
    };
    send(&mut socket, b'R', &0_u32.to_be_bytes()).await?;
    for status in [
        b"server_version\x0016.0 (NexusDB)\0".as_slice(),
        b"client_encoding\0UTF8\0",
        b"server_encoding\0UTF8\0",
        b"DateStyle\0ISO, MDY\0",
        b"standard_conforming_strings\0on\0",
    ] {
        send(&mut socket, b'S', status).await?;
    }
    ready(&mut socket, false).await?;
    Ok((socket, role))
}

async fn reject<T>(socket: &mut Box<dyn Socket>, code: &str, message: &str) -> io::Result<T> {
    error(socket, code, message, true).await?;
    Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
}

async fn read_message(socket: &mut Box<dyn Socket>) -> io::Result<(u8, Vec<u8>)> {
    let tag = socket.read_u8().await?;
    Ok((tag, read_body(socket, MAX_REQUEST).await?))
}

async fn read_body(socket: &mut Box<dyn Socket>, max: usize) -> io::Result<Vec<u8>> {
    let length = socket.read_u32().await? as usize;
    if !(4..=max).contains(&length) {
        return Err(invalid("invalid PostgreSQL message length"));
    }
    let mut bytes = vec![0; length - 4];
    socket.read_exact(&mut bytes).await?;
    Ok(bytes)
}

fn cstring(bytes: &[u8]) -> io::Result<&str> {
    let text = bytes
        .strip_suffix(&[0])
        .filter(|bytes| !bytes.contains(&0))
        .ok_or_else(|| invalid("invalid PostgreSQL string"))?;
    std::str::from_utf8(text).map_err(|_| invalid("invalid UTF8 in PostgreSQL string"))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

async fn send(socket: &mut Box<dyn Socket>, kind: u8, data: &[u8]) -> io::Result<()> {
    let mut header = [kind, 0, 0, 0, 0];
    header[1..].copy_from_slice(&(4 + data.len() as u32).to_be_bytes());
    socket.write_all(&header).await?;
    socket.write_all(data).await?;
    socket.flush().await
}

async fn ready(socket: &mut Box<dyn Socket>, active: bool) -> io::Result<()> {
    send(socket, b'Z', if active { b"T" } else { b"I" }).await
}

async fn error(
    socket: &mut Box<dyn Socket>,
    code: &str,
    message: &str,
    fatal: bool,
) -> io::Result<()> {
    let severity = if fatal { "FATAL" } else { "ERROR" };
    send(
        socket,
        b'E',
        format!(
            "S{severity}\0V{severity}\0C{code}\0M{}\0\0",
            message.replace('\0', "\\0")
        )
        .as_bytes(),
    )
    .await
}

async fn write_response(socket: &mut Box<dyn Socket>, response: Response) -> io::Result<()> {
    if response
        .rows
        .iter()
        .flatten()
        .any(|value| matches!(value, Value::Text(text) if text.contains('\0')))
    {
        return error(
            socket,
            "22021",
            "text containing NUL is unavailable through the PostgreSQL adapter",
            false,
        )
        .await;
    }
    if !response.columns.is_empty() {
        let mut description = (response.columns.len() as u16).to_be_bytes().to_vec();
        for column in &response.columns {
            description.extend_from_slice(column.replace('\0', "\\0").as_bytes());
            description.push(0);
            description.extend_from_slice(&[0; 6]);
            description.extend_from_slice(&TEXT_OID.to_be_bytes());
            description.extend_from_slice(&(-1_i16).to_be_bytes());
            description.extend_from_slice(&(-1_i32).to_be_bytes());
            description.extend_from_slice(&0_i16.to_be_bytes());
        }
        send(socket, b'T', &description).await?;
        for row in response.rows {
            let mut bytes = (row.len() as u16).to_be_bytes().to_vec();
            for value in row {
                if value == Value::Null {
                    bytes.extend_from_slice(&(-1_i32).to_be_bytes());
                } else {
                    let rendered = if matches!(value, Value::Blob(_)) {
                        format!("\\x{value}")
                    } else {
                        value.to_string()
                    };
                    bytes.extend_from_slice(&(rendered.len() as i32).to_be_bytes());
                    bytes.extend_from_slice(rendered.as_bytes());
                }
            }
            send(socket, b'D', &bytes).await?;
        }
    }
    let tag = match response.command.as_str() {
        "INSERT" => format!("INSERT 0 {}\0", response.affected),
        "SELECT" | "UPDATE" | "DELETE" => format!("{} {}\0", response.command, response.affected),
        command => format!("{command}\0"),
    };
    send(socket, b'C', tag.as_bytes()).await
}
