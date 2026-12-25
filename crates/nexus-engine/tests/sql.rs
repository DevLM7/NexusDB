use nexus_engine::{Database, Error, Options, Prepared, Value};

#[test]
fn sql_crud_constraints_planner_and_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.nexus");
    let backup = dir.path().join("backup.nexus");
    let db = Database::open(&path, Options::default()).unwrap();
    let mut session = db.session();
    session.execute("CREATE TABLE people (id INTEGER PRIMARY KEY, name VARCHAR(30) UNIQUE, age SMALLINT DEFAULT 18 CHECK (age >= 0))", &[]).unwrap();
    session
        .execute("CREATE INDEX age_name ON people(age, name)", &[])
        .unwrap();
    let insert = Prepared::parse("INSERT INTO people (id, name, age) VALUES ($1, $2, $3)").unwrap();
    session
        .execute_prepared(
            &insert,
            &[
                Value::Integer(1),
                Value::Text("A'; DROP TABLE people; --".into()),
                Value::Integer(25),
            ],
        )
        .unwrap();
    session
        .execute(
            "INSERT INTO people (id,name) VALUES (2,'Bee'), (3,NULL), (4,NULL)",
            &[],
        )
        .unwrap();
    assert!(matches!(
        session.execute("INSERT INTO people VALUES (5,'Bee',30)", &[]),
        Err(Error::Constraint(_))
    ));
    assert!(matches!(
        session.execute("INSERT INTO people VALUES (5,'Fay',-1)", &[]),
        Err(Error::Constraint(_))
    ));
    assert!(matches!(
        session.execute("INSERT INTO people VALUES (5,'Fay',32768)", &[]),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        session.execute("INSERT INTO people VALUES (NULL,'Fay',33)", &[]),
        Err(Error::Constraint(_))
    ));
    let plan = session
        .execute(
            "EXPLAIN ANALYZE SELECT id FROM people WHERE age BETWEEN 22 AND 26",
            &[],
        )
        .unwrap();
    assert!(
        plan.rows
            .iter()
            .any(|row| row[0].to_string().contains("Index Scan using age_name"))
    );
    assert!(
        plan.rows
            .iter()
            .any(|row| row[0].to_string().contains("Actual rows 1"))
    );
    assert_eq!(
        session
            .execute("UPDATE people SET age = age + 1 WHERE id = 1", &[])
            .unwrap()
            .affected,
        1
    );
    assert_eq!(
        session
            .execute("DELETE FROM people WHERE id >= 4", &[])
            .unwrap()
            .affected,
        1
    );
    assert_eq!(
        session
            .execute(
                "SELECT id FROM people WHERE age >= 18 AND age < 26 ORDER BY id DESC",
                &[]
            )
            .unwrap()
            .rows,
        vec![vec![Value::Integer(3)], vec![Value::Integer(2)]]
    );
    assert_eq!(
        session
            .execute(
                "SELECT age, COUNT(*) AS n FROM people GROUP BY age ORDER BY age",
                &[]
            )
            .unwrap()
            .rows,
        vec![
            vec![Value::Integer(18), Value::Integer(2)],
            vec![Value::Integer(26), Value::Integer(1)]
        ]
    );
    assert_eq!(
        session.execute("SHOW TABLES", &[]).unwrap().rows,
        vec![vec![Value::Text("people".into())]]
    );
    assert_eq!(
        session.execute("DESCRIBE people", &[]).unwrap().rows.len(),
        3
    );
    session.execute("ANALYZE people", &[]).unwrap();
    assert_eq!(db.validate_indexes().unwrap().len(), 3);
    db.backup(&backup).unwrap();
    let restored = Database::open(backup, Options::default()).unwrap();
    assert_eq!(restored.validate_indexes().unwrap().len(), 3);
    assert_eq!(
        restored
            .session()
            .execute("SELECT COUNT(*) FROM people", &[])
            .unwrap()
            .rows,
        vec![vec![Value::Integer(3)]]
    );
    drop(session);
    drop(db);
    let reopened = Database::open(path, Options::default()).unwrap();
    assert_eq!(
        reopened
            .session()
            .execute("SELECT age FROM people WHERE id = 1", &[])
            .unwrap()
            .rows,
        vec![vec![Value::Integer(26)]]
    );
}

#[test]
fn snapshot_visibility_statement_rollback_and_writer_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("test.nexus"), Options::default()).unwrap();
    let mut a = db.session();
    let mut b = db.session();
    a.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, amount INTEGER NOT NULL)",
        &[],
    )
    .unwrap();
    a.execute("INSERT INTO t VALUES (1,10), (2,20)", &[])
        .unwrap();
    a.execute("BEGIN", &[]).unwrap();
    b.execute("BEGIN", &[]).unwrap();
    a.execute("UPDATE t SET amount = 11 WHERE id = 1", &[])
        .unwrap();
    assert_eq!(
        b.execute("SELECT amount FROM t WHERE id=1", &[])
            .unwrap()
            .rows,
        vec![vec![Value::Integer(10)]]
    );
    a.execute("SAVEPOINT s", &[]).unwrap();
    a.execute("INSERT INTO t VALUES (3,30)", &[]).unwrap();
    a.execute("ROLLBACK TO s", &[]).unwrap();
    assert!(
        a.execute("INSERT INTO t VALUES (4,40), (1,100)", &[])
            .is_err()
    );
    assert!(
        a.execute("SELECT id FROM t WHERE id >= 3", &[])
            .unwrap()
            .rows
            .is_empty()
    );
    a.execute("INSERT INTO t VALUES (5,50)", &[]).unwrap();
    a.execute("COMMIT", &[]).unwrap();
    assert!(
        b.execute("SELECT id FROM t WHERE id >= 3", &[])
            .unwrap()
            .rows
            .is_empty()
    );
    assert_eq!(
        b.execute("SELECT amount FROM t WHERE id=1", &[])
            .unwrap()
            .rows,
        vec![vec![Value::Integer(10)]]
    );
    b.execute("UPDATE t SET amount = 21 WHERE id = 2", &[])
        .unwrap();
    assert!(matches!(b.execute("COMMIT", &[]), Err(Error::Conflict)));
    assert!(!b.in_transaction());
    assert_eq!(
        b.execute("SELECT amount FROM t WHERE id=2", &[])
            .unwrap()
            .rows,
        vec![vec![Value::Integer(20)]]
    );
    a.execute("BEGIN", &[]).unwrap();
    a.execute("DROP TABLE t", &[]).unwrap();
    a.execute("ROLLBACK", &[]).unwrap();
    assert_eq!(
        a.execute("SELECT COUNT(*) FROM t", &[]).unwrap().rows,
        vec![vec![Value::Integer(3)]]
    );
}

#[test]
fn relational_operators_and_three_valued_logic() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("test.nexus"), Options::default()).unwrap();
    let mut session = db.session();
    for sql in [
        "CREATE TABLE a (id BIGINT, label TEXT)",
        "CREATE TABLE b (id BIGINT, label TEXT)",
        "INSERT INTO a VALUES (1,'one'), (2,'twoä'), (3,NULL)",
        "INSERT INTO b VALUES (1,'eins'), (4,'vier')",
    ] {
        session.execute(sql, &[]).unwrap();
    }
    let result = session.execute("SELECT a.id AS aid, b.id AS bid FROM a FULL OUTER JOIN b ON a.id=b.id ORDER BY aid, bid", &[]).unwrap();
    assert_eq!(
        result.rows,
        vec![
            vec![Value::Integer(1), Value::Integer(1)],
            vec![Value::Integer(2), Value::Null],
            vec![Value::Integer(3), Value::Null],
            vec![Value::Null, Value::Integer(4)]
        ]
    );
    let result = session
        .execute(
            "SELECT id FROM a UNION SELECT id FROM b ORDER BY id LIMIT 2 OFFSET 1",
            &[],
        )
        .unwrap();
    assert_eq!(
        result.rows,
        vec![vec![Value::Integer(2)], vec![Value::Integer(3)]]
    );
    let result = session.execute("SELECT CASE WHEN NULL OR FALSE THEN 1 WHEN 2 IN (1,NULL) THEN 2 ELSE 3 END, 2 NOT IN (NULL,3), FALSE AND NULL, 9007199254740993 > 9007199254740992.0", &[]).unwrap();
    assert_eq!(
        result.rows,
        vec![vec![
            Value::Integer(3),
            Value::Null,
            Value::Boolean(false),
            Value::Boolean(true)
        ]]
    );
    assert_eq!(
        session
            .execute("SELECT id FROM a WHERE label LIKE 'two_'", &[])
            .unwrap()
            .rows,
        vec![vec![Value::Integer(2)]]
    );
    assert!(matches!(
        session.execute("SELECT nonexistent FROM a WHERE false", &[]),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn concurrent_writers_cannot_both_commit_from_one_snapshot() {
    use std::sync::{Arc, Barrier};

    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("test.nexus"), Options::default()).unwrap();
    let mut setup = db.session();
    setup
        .execute(
            "CREATE TABLE on_call (id INTEGER PRIMARY KEY, available BOOLEAN)",
            &[],
        )
        .unwrap();
    setup
        .execute("INSERT INTO on_call VALUES (1, TRUE), (2, TRUE)", &[])
        .unwrap();
    let started = Arc::new(Barrier::new(2));
    let writers: Vec<_> = [1, 2]
        .into_iter()
        .map(|id| {
            let db = db.clone();
            let started = started.clone();
            std::thread::spawn(move || {
                let mut session = db.session();
                let before_commit = (|| {
                    session.execute("BEGIN", &[])?;
                    let before =
                        session.execute("SELECT COUNT(*) FROM on_call WHERE available", &[])?;
                    session.execute(
                        "UPDATE on_call SET available=FALSE WHERE id=$1",
                        &[Value::Integer(id)],
                    )?;
                    Ok::<_, Error>(before.rows)
                })();
                started.wait();
                assert_eq!(before_commit.unwrap(), vec![vec![Value::Integer(2)]]);
                session.execute("COMMIT", &[])
            })
        })
        .collect();
    let results: Vec<_> = writers
        .into_iter()
        .map(|writer| writer.join().unwrap())
        .collect();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Err(Error::Conflict)))
            .count(),
        1
    );
    assert_eq!(
        setup
            .execute("SELECT COUNT(*) FROM on_call WHERE available", &[])
            .unwrap()
            .rows,
        vec![vec![Value::Integer(1)]]
    );
}
