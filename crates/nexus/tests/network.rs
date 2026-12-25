use nexus::{Client, server};
use nexus_engine::{Database, Options, Value};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

#[tokio::test]
async fn native_protocol_keeps_session_state_and_limits_frames() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("native.nexus"), Options::default()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(server::serve(
        listener,
        db,
        server::Config::new(None, None, None).unwrap(),
        async {
            let _ = stopped.await;
        },
    ));
    let mut bad = TcpStream::connect(&address).await.unwrap();
    bad.write_u32(u32::MAX).await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(2), bad.read_u8())
        .await
        .unwrap();
    assert!(closed.is_err());
    let mut client = Client::connect(&address, None, None, Duration::from_secs(5))
        .await
        .unwrap();
    client
        .execute("CREATE TABLE t (id BIGINT PRIMARY KEY)", &[])
        .await
        .unwrap();
    client.execute("BEGIN", &[]).await.unwrap();
    client
        .execute("INSERT INTO t VALUES ($1)", &[Value::Integer(i64::MAX)])
        .await
        .unwrap();
    client.execute("COMMIT", &[]).await.unwrap();
    assert_eq!(
        client.execute("SELECT * FROM t", &[]).await.unwrap().rows,
        vec![vec![Value::Integer(i64::MAX)]]
    );
    assert_eq!(client.status().await.unwrap().commits, 2);
    drop(client);
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

async fn message(client: &mut TcpStream) -> (u8, Vec<u8>) {
    let kind = client.read_u8().await.unwrap();
    let len = client.read_u32().await.unwrap() as usize;
    let mut payload = vec![0; len - 4];
    client.read_exact(&mut payload).await.unwrap();
    (kind, payload)
}

async fn pg_query(client: &mut TcpStream, query: &[u8]) -> Vec<(u8, Vec<u8>)> {
    client.write_u8(b'Q').await.unwrap();
    client.write_u32(query.len() as u32 + 5).await.unwrap();
    client.write_all(query).await.unwrap();
    client.write_u8(0).await.unwrap();
    let mut messages = Vec::new();
    loop {
        let message = message(client).await;
        let done = message.0 == b'Z';
        messages.push(message);
        if done {
            return messages;
        }
    }
}

#[tokio::test]
async fn postgres_simple_query_messages() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("pg.nexus"), Options::default()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(server::serve_postgres(
        listener,
        db,
        server::Config::new(None, None, None).unwrap(),
        async {
            let _ = stopped.await;
        },
    ));
    let mut client = TcpStream::connect(address).await.unwrap();
    client.write_u32(8).await.unwrap();
    client.write_u32(80877103).await.unwrap();
    assert_eq!(client.read_u8().await.unwrap(), b'N');
    let settings = b"user\0client\0database\0nexus\0\0";
    client.write_u32(settings.len() as u32 + 8).await.unwrap();
    client.write_u32(196608).await.unwrap();
    client.write_all(settings).await.unwrap();
    assert_eq!(message(&mut client).await, (b'R', vec![0; 4]));
    let mut saw_date_style = false;
    loop {
        let (tag, payload) = message(&mut client).await;
        if tag == b'Z' {
            break;
        }
        assert_eq!(tag, b'S');
        saw_date_style |= payload == b"DateStyle\0ISO, MDY\0";
    }
    assert!(saw_date_style);
    assert_eq!(
        pg_query(&mut client, b"BEGIN").await[1],
        (b'Z', b"T".to_vec())
    );
    let rows = pg_query(&mut client, b"SELECT 42 AS answer, NULL AS missing").await;
    assert_eq!(
        rows.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
        b"TDCZ"
    );
    assert_eq!(rows[1].1, b"\0\x02\0\0\0\x0242\xff\xff\xff\xff");
    let error = pg_query(&mut client, b"SELECT nope").await;
    assert_eq!(error[0].0, b'E');
    assert_eq!(
        pg_query(&mut client, b"ROLLBACK").await[1],
        (b'Z', b"I".to_vec())
    );
    client.write_u8(b'X').await.unwrap();
    client.write_u32(4).await.unwrap();
    drop(client);
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}
