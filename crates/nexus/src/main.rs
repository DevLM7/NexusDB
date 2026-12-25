mod benchmark;

use nexus::{Client, client_tls, server, server_tls};
use nexus_engine::{Database, Options, Response, Value};
use std::env;
use std::error::Error;
use std::io::{self, BufRead, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio_rustls::rustls::pki_types::ServerName;

const HELP: &str = "NexusDB\n\n  nexus server start [DATABASE_FILE]\n  nexus server status\n  nexus connect\n  nexus query SQL [table|json|csv]\n  nexus database create DATABASE_FILE\n  nexus storage inspect DATABASE_FILE\n  nexus index validate DATABASE_FILE\n  nexus backup create DATABASE_FILE NEW_FILE\n  nexus backup verify BACKUP_FILE\n  nexus backup restore BACKUP_FILE NEW_FILE\n  nexus benchmark run NEW_FILE [RECORDS]\n\nEnvironment: NEXUS_DB, NEXUS_BIND, NEXUS_ADDRESS, NEXUS_TOKEN, NEXUS_TLS_CA,\nNEXUS_TLS_NAME, NEXUS_TLS_CERT, NEXUS_TLS_KEY, NEXUS_ADMIN_TOKEN, NEXUS_READ_TOKEN.";

type CliResult<T = ()> = Result<T, Box<dyn Error>>;

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("nexus: {error}");
        std::process::exit(1);
    }
}

async fn run() -> CliResult {
    let args: Vec<_> = env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] | ["--help" | "-h" | "help"] => println!("{HELP}"),
        ["--version"] => println!("nexus {}", env!("CARGO_PKG_VERSION")),
        ["server", "start"] | ["server", "start", _] => {
            let path = args
                .get(2)
                .map(PathBuf::from)
                .or_else(|| env::var_os("NEXUS_DB").map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from(".nexus/main.nexus"));
            start(&path).await?;
        }
        ["server", "status"] => json(&connect().await?.status().await?)?,
        ["connect"] => shell(connect().await?).await?,
        ["query", sql] | ["query", sql, "table"] => {
            print_response(&connect().await?.execute(sql, &[]).await?, "table")?
        }
        ["query", sql, format @ ("json" | "csv")] => {
            print_response(&connect().await?.execute(sql, &[]).await?, format)?
        }
        ["database", "create", path] => {
            let path = Path::new(path);
            create_parent(path)?;
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(path)?;
            Database::open(path, Options::default())?;
            println!("Created {}", path.display());
        }
        ["storage", "inspect", path] => json(&open_existing(path)?.inspect()?)?,
        ["index", "validate", path] => json(&open_existing(path)?.validate_indexes()?)?,
        ["backup", "create", path, destination] | ["backup", "restore", path, destination] => {
            let database = open_existing(path)?;
            if args[1] == "restore" {
                database.inspect()?;
                database.validate_indexes()?;
            }
            database.backup(destination)?;
            println!("Wrote {destination}");
        }
        ["backup", "verify", path] => {
            let database = open_existing(path)?;
            let pages = database.inspect()?.len();
            let indexes = database.validate_indexes()?.len();
            json(&serde_json::json!({"pages": pages, "indexes": indexes}))?;
        }
        ["benchmark", "run", path] | ["benchmark", "run", path, _] => {
            let count = args
                .get(3)
                .map(|text| text.parse())
                .transpose()?
                .unwrap_or(1000);
            json(&benchmark::run(Path::new(path), count)?)?;
        }
        _ => return Err(invalid("unrecognized arguments; run nexus --help").into()),
    }
    Ok(())
}

fn invalid(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, text)
}

fn json(value: &impl serde::Serialize) -> CliResult {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn create_parent(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn open_existing(path: &str) -> CliResult<Database> {
    if !Path::new(path).is_file() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "database file does not exist").into());
    }
    Ok(Database::open(path, Options::default())?)
}

async fn start(path: &Path) -> CliResult {
    let address: SocketAddr = env::var("NEXUS_BIND")
        .unwrap_or_else(|_| "127.0.0.1:7432".into())
        .parse()?;
    let tls = match (env::var_os("NEXUS_TLS_CERT"), env::var_os("NEXUS_TLS_KEY")) {
        (Some(cert), Some(key)) => Some(server_tls(cert, key)?),
        (None, None) => None,
        _ => return Err(invalid("configure NEXUS_TLS_CERT and NEXUS_TLS_KEY together").into()),
    };
    let mut config = server::Config::new(
        tls,
        secret("NEXUS_ADMIN_TOKEN")?,
        secret("NEXUS_READ_TOKEN")?,
    )?;
    config.dev_insecure = env::var("NEXUS_DEV_INSECURE").as_deref() == Ok("1");
    if let Some(max) = secret("NEXUS_MAX_CONNECTIONS")? {
        config.max_connections = max.parse()?;
    }
    create_parent(path)?;
    let db = Database::open(path, Options::default())?;
    let listener = TcpListener::bind(address).await?;
    config.validate(listener.local_addr()?)?;
    let pg = if let Some(address) = secret("NEXUS_PG_BIND")? {
        let address: SocketAddr = address.parse()?;
        let listener = TcpListener::bind(address).await?;
        config.validate(listener.local_addr()?)?;
        Some(listener)
    } else {
        None
    };
    eprintln!("NexusDB listening on {}", listener.local_addr()?);
    if let Some(pg) = pg {
        eprintln!(
            "PostgreSQL simple-query adapter listening on {}",
            pg.local_addr()?
        );
        tokio::try_join!(
            server::serve(listener, db.clone(), config.clone(), shutdown()),
            server::serve_postgres(pg, db, config, shutdown())
        )?;
    } else {
        server::serve(listener, db, config, shutdown()).await?;
    }
    Ok(())
}

fn secret(key: &str) -> io::Result<Option<String>> {
    match env::var(key) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(invalid(&format!("{key} must be valid UTF-8"))),
    }
}

async fn shutdown() {
    #[cfg(unix)]
    if let Ok(mut termination) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! { _ = termination.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn connect() -> CliResult<Client> {
    let address = env::var("NEXUS_ADDRESS").unwrap_or_else(|_| "127.0.0.1:7432".into());
    let ca = env::var_os("NEXUS_TLS_CA");
    let tls = if let Some(ca) = ca {
        let host = env::var("NEXUS_TLS_NAME").unwrap_or_else(|_| {
            address
                .rsplit_once(':')
                .map_or(address.as_str(), |(host, _)| host)
                .trim_matches(['[', ']'])
                .to_owned()
        });
        Some((client_tls(ca)?, ServerName::try_from(host)?))
    } else {
        None
    };
    let token = secret("NEXUS_TOKEN")?;
    Ok(Client::connect(&address, token.as_deref(), tls, Duration::from_secs(10)).await?)
}

async fn shell(mut client: Client) -> CliResult {
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    let mut sql = String::new();
    let mut format = "table";
    loop {
        print!("{}", if sql.is_empty() { "nexus> " } else { "    -> " });
        io::stdout().flush()?;
        let Some(line) = lines.next().transpose()? else {
            break;
        };
        match line.trim() {
            ".quit" => break,
            ".cancel" => {
                sql.clear();
                continue;
            }
            ".help" => {
                println!("End a statement with ;. Commands .quit .cancel .table .json .csv");
                continue;
            }
            ".table" => {
                format = "table";
                continue;
            }
            ".json" => {
                format = "json";
                continue;
            }
            ".csv" => {
                format = "csv";
                continue;
            }
            "" if sql.is_empty() => continue,
            _ => {}
        }
        sql.push_str(&line);
        sql.push('\n');
        if !line.trim_end().ends_with(';') {
            continue;
        }
        let start = Instant::now();
        match client.execute(&sql, &[]).await {
            Ok(response) => {
                print_response(&response, format)?;
                eprintln!("{:.2} ms", start.elapsed().as_secs_f64() * 1000.0);
            }
            Err(error @ nexus::ClientError::Remote { .. }) => eprintln!("{error}"),
            Err(error) => return Err(error.into()),
        }
        sql.clear();
    }
    Ok(())
}

fn print_response(response: &Response, format: &str) -> CliResult {
    match format {
        "json" => json(response),
        "csv" if !response.columns.is_empty() => {
            println!(
                "{}",
                response
                    .columns
                    .iter()
                    .map(|value| csv(value))
                    .collect::<Vec<_>>()
                    .join(",")
            );
            for row in &response.rows {
                println!(
                    "{}",
                    row.iter()
                        .map(|value| if *value == Value::Null {
                            String::new()
                        } else {
                            csv(&value.to_string())
                        })
                        .collect::<Vec<_>>()
                        .join(",")
                );
            }
            Ok(())
        }
        _ if response.columns.is_empty() => {
            println!("{} ({})", response.command, response.affected);
            Ok(())
        }
        _ => {
            let clean = |value: &str| {
                value
                    .chars()
                    .flat_map(|ch| {
                        if ch.is_control() {
                            ch.escape_default().collect::<Vec<_>>()
                        } else {
                            vec![ch]
                        }
                    })
                    .collect::<String>()
            };
            let rows: Vec<Vec<String>> =
                std::iter::once(response.columns.iter().map(|value| clean(value)).collect())
                    .chain(
                        response
                            .rows
                            .iter()
                            .map(|row| row.iter().map(|value| clean(&value.to_string())).collect()),
                    )
                    .collect();
            let widths: Vec<_> = (0..response.columns.len())
                .map(|column| {
                    rows.iter()
                        .map(|row| row[column].chars().count())
                        .max()
                        .unwrap_or(1)
                        .min(64)
                })
                .collect();
            for (i, row) in rows.iter().enumerate() {
                println!(
                    "{}",
                    row.iter()
                        .zip(&widths)
                        .map(|(value, &width)| {
                            let rendered: String = if value.chars().count() > width {
                                value.chars().take(width - 1).chain(['…']).collect()
                            } else {
                                value.clone()
                            };
                            format!("{rendered:width$}")
                        })
                        .collect::<Vec<_>>()
                        .join(" | ")
                );
                if i == 0 {
                    println!(
                        "{}",
                        widths
                            .iter()
                            .map(|width| "-".repeat(*width))
                            .collect::<Vec<_>>()
                            .join("-+-")
                    );
                }
            }
            println!("({} rows)", response.rows.len());
            Ok(())
        }
    }
}

fn csv(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}
