use crate::storage::{BLOB, CATALOG};
use crate::{Database, Error, Options, blob, btree, heap};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::process::Command;

#[test]
fn snapshots_and_page_reuse() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.nexus");
    let db = Database::open(
        &path,
        Options {
            cache_pages: 1,
            page_size: 4096,
            ..Options::default()
        },
    )
    .unwrap();
    assert!(matches!(
        Database::open(&path, Options::default()),
        Err(Error::Locked)
    ));
    let mut writer = db.begin_pages().unwrap();
    let root = heap::create(&mut writer).unwrap();
    let row = heap::insert(&mut writer, root, b"old".to_vec()).unwrap();
    writer.commit().unwrap();
    let reader = db.begin_pages().unwrap();
    let mut writer = db.begin_pages().unwrap();
    heap::truncate(&mut writer, root).unwrap();
    let new_row = heap::insert(&mut writer, root, b"new".to_vec()).unwrap();
    assert_eq!(row, new_row);
    writer.commit().unwrap();
    assert_eq!(heap::get(&reader, row).unwrap(), b"old");
    assert_eq!(heap::get(&db.begin_pages().unwrap(), row).unwrap(), b"new");
    let mut reader = reader;
    heap::delete(&mut reader, root, row).unwrap();
    assert!(matches!(reader.commit(), Err(Error::Conflict)));
    db.checkpoint().unwrap();
    drop(db);
    let db = Database::open(path, Options::default()).unwrap();
    assert_eq!(db.page_size().unwrap(), 4096);
    assert_eq!(heap::get(&db.begin_pages().unwrap(), row).unwrap(), b"new");
}

#[test]
fn randomized_btree_matches_ordered_model() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.nexus");
    let db = Database::open(&path, Options::default()).unwrap();
    let mut pages = db.begin_pages().unwrap();
    let root = btree::create(&mut pages).unwrap();
    let mut model = BTreeSet::new();
    let mut rng = 72_u32;
    for step in 0..5000 {
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        let key = ((rng >> 8) % 1200).to_be_bytes().to_vec();
        if model.insert(key.clone()) {
            btree::insert(&mut pages, root, key).unwrap();
        } else {
            model.remove(&key);
            btree::delete(&mut pages, root, &key).unwrap();
        }
        if step % 50 == 0 {
            assert_eq!(btree::validate(&pages, root).unwrap(), model.len());
            let lower = 200_u32.to_be_bytes();
            let upper = 900_u32.to_be_bytes();
            let mut actual = Vec::new();
            btree::visit(&pages, root, &lower, Some(&upper), |key| {
                actual.push(key.to_vec());
                Ok(true)
            })
            .unwrap();
            assert_eq!(
                actual,
                model
                    .range(lower.to_vec()..upper.to_vec())
                    .cloned()
                    .collect::<Vec<_>>()
            );
        }
    }
    pages.commit().unwrap();
    drop(db);
    let reopened = Database::open(path, Options::default()).unwrap();
    let mut pages = reopened.begin_pages().unwrap();
    assert_eq!(btree::validate(&pages, root).unwrap(), model.len());
    for key in model {
        btree::delete(&mut pages, root, &key).unwrap();
    }
    assert_eq!(btree::validate(&pages, root).unwrap(), 0);
    pages.commit().unwrap();
}

#[test]
fn crash_child() {
    let Some(path) = std::env::var_os("NEXUS_TEST_CRASH_PATH") else {
        return;
    };
    let db = Database::open(path, Options::default()).unwrap();
    let mut pages = db.begin_pages().unwrap();
    blob::write(&mut pages, CATALOG, b"committed").unwrap();
    let index = btree::create(&mut pages).unwrap();
    assert_eq!(index, 3);
    btree::insert(&mut pages, index, vec![42]).unwrap();
    pages.commit().unwrap();
    if std::env::var_os("NEXUS_TEST_CRASH_STAGE").is_some() {
        db.checkpoint().unwrap();
    }
    let mut uncommitted = db.begin_pages().unwrap();
    blob::write(&mut uncommitted, CATALOG, b"uncommitted").unwrap();
    std::process::exit(23);
}

#[test]
fn recovery_replays_pages_and_ignores_uncommitted_and_incomplete_tail() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.nexus");
    drop(Database::open(&path, Options::default()).unwrap());
    let mut old = fs::read(&path).unwrap();
    let exit = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "storage_tests::crash_child"])
        .env("NEXUS_TEST_CRASH_PATH", &path)
        .output()
        .unwrap();
    assert_eq!(
        exit.status.code(),
        Some(23),
        "{}",
        String::from_utf8_lossy(&exit.stderr)
    );
    old[8192 + 17] ^= 1;
    fs::write(&path, old).unwrap();
    let mut wal = OpenOptions::new()
        .append(true)
        .open(path.with_extension("nexus.wal"))
        .unwrap();
    wal.write_all(b"NXTX").unwrap();
    drop(wal);
    let db = Database::open(&path, Options::default()).unwrap();
    let pages = db.begin_pages().unwrap();
    assert_eq!(pages.read(CATALOG).unwrap().kind, BLOB);
    assert_eq!(blob::read(&pages, CATALOG).unwrap(), b"committed");
    assert_eq!(btree::validate(&pages, 3).unwrap(), 1);
    drop(pages);
    drop(db);
    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(2 * 8192 + 17)).unwrap();
    file.write_all(&[7]).unwrap();
    drop(file);
    let db = Database::open(path, Options::default()).unwrap();
    assert!(matches!(db.inspect(), Err(Error::Corrupt(_))));
}

#[test]
fn process_exit_after_wal_sync_during_page_flush_and_during_checkpoint() {
    for stage in ["wal-synced", "partial-data-flush", "checkpoint-data-synced"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.nexus");
        drop(Database::open(&path, Options::default()).unwrap());
        let exit = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "storage_tests::crash_child"])
            .env("NEXUS_TEST_CRASH_PATH", &path)
            .env("NEXUS_TEST_CRASH_STAGE", stage)
            .output()
            .unwrap();
        assert_eq!(
            exit.status.code(),
            Some(24),
            "{stage}: {}",
            String::from_utf8_lossy(&exit.stderr)
        );
        let db = Database::open(&path, Options::default()).unwrap();
        let pages = db.begin_pages().unwrap();
        assert_eq!(blob::read(&pages, CATALOG).unwrap(), b"committed");
        assert_eq!(btree::validate(&pages, 3).unwrap(), 1);
    }
}
