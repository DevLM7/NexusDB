use crate::{CliResult, create_parent, invalid};
use nexus_engine::{Database, Options, Prepared, Value};
use serde::Serialize;
use std::fs::OpenOptions;
use std::path::Path;
use std::time::{Duration, Instant};

const BATCH: usize = 100;
const SEED: u64 = 12697;
const VALUE_BYTES: usize = 64;

#[derive(Serialize)]
pub struct Report {
    records: usize,
    seed: u64,
    value_bytes: usize,
    batch_size: usize,
    page_size: usize,
    cache_pages: usize,
    operating_system: &'static str,
    architecture: &'static str,
    available_threads: usize,
    database_bytes: u64,
    metrics: nexus_engine::Metrics,
    workloads: Vec<Workload>,
}

#[derive(Serialize)]
struct Workload {
    workload: &'static str,
    operations: usize,
    seconds: f64,
    operations_per_second: f64,
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    max_us: f64,
}

impl Workload {
    fn measure(
        name: &'static str,
        operations: usize,
        elapsed: Duration,
        mut times: Vec<Duration>,
    ) -> Self {
        times.sort_unstable();
        let percentile = |rank| {
            times[(times.len() * rank as usize)
                .div_ceil(100)
                .saturating_sub(1)]
            .as_secs_f64()
                * 1e6
        };
        Self {
            workload: name,
            operations,
            seconds: elapsed.as_secs_f64(),
            operations_per_second: operations as f64 / elapsed.as_secs_f64(),
            p50_us: percentile(50),
            p95_us: percentile(95),
            p99_us: percentile(99),
            max_us: percentile(100),
        }
    }
}

pub fn run(path: &Path, count: usize) -> CliResult<Report> {
    if !(1..=1_000_000).contains(&count) {
        return Err(invalid("record count must be 1–1000000").into());
    }
    create_parent(path)?;
    OpenOptions::new().create_new(true).write(true).open(path)?;
    let options = Options::default();
    let db = Database::open(path, options.clone())?;
    let mut session = db.session();
    session.execute(
        "CREATE TABLE bench (id BIGINT PRIMARY KEY, payload TEXT NOT NULL)",
        &[],
    )?;
    let insert = Prepared::parse("INSERT INTO bench VALUES ($1, $2)")?;
    let lookup = Prepared::parse("SELECT payload FROM bench WHERE id = $1")?;
    let range = Prepared::parse("SELECT id FROM bench WHERE id BETWEEN $1 AND $2")?;
    let payload = Value::Text("x".repeat(VALUE_BYTES));
    let mut times = Vec::new();
    let start = Instant::now();
    for first in (0..count).step_by(BATCH) {
        let batch = Instant::now();
        session.execute("BEGIN", &[])?;
        for i in first..(first + BATCH).min(count) {
            session.execute_prepared(&insert, &[Value::Integer(i as i64), payload.clone()])?;
        }
        session.execute("COMMIT", &[])?;
        times.push(batch.elapsed());
    }
    let mut workloads = vec![Workload::measure(
        "durable insert transactions (latency per batch)",
        count.div_ceil(BATCH),
        start.elapsed(),
        times,
    )];
    let mut rng = SEED;
    let mut times = Vec::new();
    let start = Instant::now();
    for _ in 0..count {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        let started = Instant::now();
        let rows = session
            .execute_prepared(
                &lookup,
                &[Value::Integer(((rng >> 32) % count as u64) as i64)],
            )?
            .rows;
        if rows.as_slice() != [vec![payload.clone()]] {
            return Err(invalid("point lookup validation failed").into());
        }
        times.push(started.elapsed());
    }
    workloads.push(Workload::measure(
        "random primary-key lookups",
        count,
        start.elapsed(),
        times,
    ));
    let mut times = Vec::new();
    let start = Instant::now();
    for low in (0..count).step_by(17) {
        let high = (low + 31).min(count - 1);
        let started = Instant::now();
        let rows = session
            .execute_prepared(
                &range,
                &[Value::Integer(low as i64), Value::Integer(high as i64)],
            )?
            .rows;
        if rows.len() != high - low + 1 {
            return Err(invalid("range lookup validation failed").into());
        }
        times.push(started.elapsed());
    }
    workloads.push(Workload::measure(
        "primary-key range queries (up to 32 rows)",
        times.len(),
        start.elapsed(),
        times,
    ));
    db.checkpoint()?;
    Ok(Report {
        records: count,
        seed: SEED,
        value_bytes: VALUE_BYTES,
        batch_size: BATCH,
        page_size: db.page_size()?,
        cache_pages: options.cache_pages,
        operating_system: std::env::consts::OS,
        architecture: std::env::consts::ARCH,
        available_threads: std::thread::available_parallelism()?.get(),
        database_bytes: path.metadata()?.len(),
        metrics: db.metrics()?,
        workloads,
    })
}
