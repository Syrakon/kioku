//! What the `ojime` layer costs against the same work written by hand.
//!
//! The workload is the one of `tests/size.rs`: synthetic request-log rows
//! with the real column distribution, keyed by `(ts u64, shard u16)`,
//! written in batches of 1000 to a file with 4 KB pages. Each measurement
//! runs the hand-written version against the raw API and the `ojime` version
//! of the same operation, on their own files, and prints both.
//!
//! - Bytes per row on disk, after writing everything.
//! - Write time per row.
//! - Point `get` of random keys, reading one column.
//! - Range scans of 1000 consecutive rows, reading one column of each.
//! - A scan of 100 000 rows keeping the ones that match a predicate.
//! - Pruning the oldest half with `delete_range`.
//! - Secondary index on `path_id`: the core's `IndexDef` against an index
//!   declared in the schema; file size, write time and a lookup of every
//!   row with one `path_id`.
//! - Prepare cost of one statement.
//!
//! Times are the best of three runs (one for the index writes and the
//! prune, which change the file), in `--release`:
//!
//! ```text
//! cargo test --release --features ojime --test ojime_bench -- --ignored --nocapture
//! ```
//!
//! `INRO_OJIME_N` changes the row count (default 1 000 000).
#![cfg(feature = "ojime")]

use kioku::ojime::{Schema, Value};
use kioku::storage::FileStorage;
use kioku::{Db, IndexDef, Options, Sync};
use std::hint::black_box;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const SCHEMA: &str = "
table req ns 1 key (ts u64, shard u16) {
    method u8, status u8, latency u32, bytes_sent u32, bytes_received u32,
    client_ip u32, country u8, query str, path_id u32, user_agent_id u32,
    referer_id u32, city_id u32, tenant_user_id u32, client_user_id u32
}
table req_ix ns 2 key (ts u64, shard u16) {
    method u8, status u8, latency u32, bytes_sent u32, bytes_received u32,
    client_ip u32, country u8, query str, path_id u32, user_agent_id u32,
    referer_id u32, city_id u32, tenant_user_id u32, client_user_id u32
    index by_path ns 3 (path_id)
}
";

fn ts_of(i: u32) -> u64 {
    1_760_000_000_000u64 + i as u64 * 520
}

fn push_varint(buf: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            buf.push(byte);
            return;
        }
        buf.push(byte | 0x80);
    }
}

fn read_varint(b: &[u8]) -> (u64, usize) {
    let mut v = 0u64;
    for (i, &c) in b.iter().enumerate() {
        v |= ((c & 0x7f) as u64) << (7 * i);
        if c & 0x80 == 0 {
            return (v, i + 1);
        }
    }
    panic!("unterminated varint");
}

/// The hand-written row of `tests/size.rs`, unchanged.
fn hand_row(i: u32) -> (Vec<u8>, Vec<u8>) {
    let mut key = Vec::with_capacity(10);
    key.extend_from_slice(&ts_of(i).to_be_bytes());
    key.extend_from_slice(&((i % 8) as u16).to_be_bytes());
    let mut v = Vec::with_capacity(32);
    v.push(if i.is_multiple_of(7) { 1 } else { 0 });
    v.push(if i.is_multiple_of(97) { 2 } else { 0 });
    push_varint(&mut v, (i % 400) as u64);
    push_varint(&mut v, 500 + (i % 9000) as u64);
    push_varint(&mut v, 100 + (i % 900) as u64);
    v.extend_from_slice(&((192u32 << 24) | (i % 65_536)).to_le_bytes());
    v.push((i % 40) as u8);
    v.push(0);
    push_varint(&mut v, (i % 200) as u64);
    push_varint(&mut v, (i % 5_000) as u64);
    push_varint(&mut v, (i % 300) as u64);
    push_varint(&mut v, (i % 1_200) as u64);
    push_varint(&mut v, (i % 10_000) as u64);
    push_varint(&mut v, (i % 10_000) as u64);
    (key, v)
}

/// The same row as `ojime` parameters.
fn ql_row(i: u32) -> [Value<'static>; 16] {
    [
        Value::Uint(ts_of(i)),
        Value::Uint((i % 8) as u64),
        Value::Uint(if i.is_multiple_of(7) { 1 } else { 0 }),
        Value::Uint(if i.is_multiple_of(97) { 2 } else { 0 }),
        Value::Uint((i % 400) as u64),
        Value::Uint(500 + (i % 9000) as u64),
        Value::Uint(100 + (i % 900) as u64),
        Value::Uint(((192u32 << 24) | (i % 65_536)) as u64),
        Value::Uint((i % 40) as u64),
        Value::from(""),
        Value::Uint((i % 200) as u64),
        Value::Uint((i % 5_000) as u64),
        Value::Uint((i % 300) as u64),
        Value::Uint((i % 1_200) as u64),
        Value::Uint((i % 10_000) as u64),
        Value::Uint((i % 10_000) as u64),
    ]
}

/// Offset of `path_id` in a hand-written value.
fn hand_path_id(v: &[u8]) -> u64 {
    let mut off = 2;
    for _ in 0..3 {
        off += read_varint(&v[off..]).1;
    }
    off += 4 + 1; // client_ip, country
    let (qlen, n) = read_varint(&v[off..]);
    off += n + qlen as usize;
    read_varint(&v[off..]).0
}

fn path_extract(_key: &[u8], value: &[u8]) -> Vec<Vec<u8>> {
    vec![(hand_path_id(value) as u32).to_be_bytes().to_vec()]
}

const PATH_INDEX: IndexDef = IndexDef {
    id: 0,
    name: "by_path",
    version: 1,
    ns: 1,
    unique: false,
    extract: path_extract,
};

struct Bench {
    n: u32,
    dir: PathBuf,
}

impl Bench {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("kioku-ojime-bench-{name}.kioku"))
    }

    fn create(&self, name: &str) -> Db {
        let p = self.path(name);
        if p.exists() {
            std::fs::remove_file(&p).unwrap();
        }
        Db::create(
            Box::new(FileStorage::open(&p).unwrap()),
            Options { page_size: 4096, sync: Sync::Never, ..Options::default() },
        )
        .unwrap()
    }

    fn size(&self, name: &str) -> u64 {
        std::fs::metadata(self.path(name)).unwrap().len()
    }

    fn cleanup(&self) {
        for name in ["hand", "ojime", "ojime-raw", "hand-ix", "ojime-ix", "prune"] {
            let p = self.path(name);
            if p.exists() {
                std::fs::remove_file(&p).unwrap();
            }
        }
    }
}

/// Best of three runs of `f`, which may rebuild its own state.
fn best<T>(mut f: impl FnMut() -> T) -> Duration {
    (0..3)
        .map(|_| {
            let t = Instant::now();
            black_box(f());
            t.elapsed()
        })
        .min()
        .unwrap()
}

fn line(what: &str, unit: &str, hand: f64, ojime: f64) {
    let delta = (ojime / hand - 1.0) * 100.0;
    println!("| {what} | {hand:.2} {unit} | {ojime:.2} {unit} | {delta:+.1}% |");
}

fn ns_per(d: Duration, n: u64) -> f64 {
    d.as_nanos() as f64 / n as f64
}

#[test]
#[ignore]
fn ojime_against_the_raw_api() {
    let n: u32 = std::env::var("INRO_OJIME_N").ok().and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
    let b = Bench { n, dir: std::env::temp_dir() };
    let sc = Schema::parse(SCHEMA).unwrap();
    let ins = sc.prepare(&format!("insert req ({})", (1..=16).map(|i| format!("${i}")).collect::<Vec<_>>().join(", "))).unwrap();
    let ins_ix = sc.prepare(&format!("insert req_ix ({})", (1..=16).map(|i| format!("${i}")).collect::<Vec<_>>().join(", "))).unwrap();

    println!("\nql vs raw API, {} rows, 4 KB pages, best of 3\n", b.n);
    println!("| operation | raw API | ojime | ojime vs raw |");
    println!("|---|---|---|---|");

    // ---- write and size -------------------------------------------------
    let write_hand = |db: &Db, ns: u8| {
        for chunk in (0..b.n).collect::<Vec<_>>().chunks(1000) {
            let mut tx = db.begin_write().unwrap();
            for &i in chunk {
                let (k, v) = hand_row(i);
                tx.put(ns, &k, &v).unwrap();
            }
            tx.commit().unwrap();
        }
    };
    let write_ql = |db: &Db, st: &kioku::ojime::Statement| {
        sc.attach(db).unwrap();
        for chunk in (0..b.n).collect::<Vec<_>>().chunks(1000) {
            let mut tx = db.begin_write().unwrap();
            for &i in chunk {
                st.execute(&mut tx, &ql_row(i)).unwrap();
            }
            tx.commit().unwrap();
        }
    };
    let t_hand = best(|| write_hand(&b.create("hand"), 1));
    let t_ql = best(|| write_ql(&b.create("ojime"), &ins));
    line("write, per row", "ns", ns_per(t_hand, b.n as u64), ns_per(t_ql, b.n as u64));
    let (s_hand, s_ql) = (b.size("hand"), b.size("ojime"));
    line("file size, per row", "B", s_hand as f64 / b.n as f64, s_ql as f64 / b.n as f64);

    let open = |name: &str| {
        Db::open(
            Box::new(FileStorage::open(&b.path(name)).unwrap()),
            Options { page_size: 4096, sync: Sync::Never, ..Options::default() },
        )
        .unwrap()
    };
    let (db_hand, db_ql) = (open("hand"), open("ojime"));
    sc.attach(&db_ql).unwrap();

    // ---- point get ------------------------------------------------------
    const GETS: u32 = 100_000;
    let keys: Vec<u32> = (0..GETS).map(|j| (j.wrapping_mul(2_654_435_761)) % b.n).collect();
    let t_hand = best(|| {
        let r = db_hand.begin_read();
        let mut sum = 0u64;
        for &i in &keys {
            let (k, _) = hand_row(i);
            let v = r.get(1, &k).unwrap().unwrap();
            sum += read_varint(&v[2..]).0;
        }
        sum
    });
    let get = sc.prepare("from req where ts = $1 and shard = $2").unwrap();
    let lat = get.column("latency").unwrap();
    let t_ql = best(|| {
        let r = db_ql.begin_read();
        let mut sum = 0u64;
        for &i in &keys {
            let p = [Value::Uint(ts_of(i)), Value::Uint((i % 8) as u64)];
            let row = get.query(&r, &p).unwrap().next().unwrap().unwrap();
            sum += row.u64(lat).unwrap();
        }
        sum
    });
    line("point get + 1 column", "ns", ns_per(t_hand, GETS as u64), ns_per(t_ql, GETS as u64));

    // ---- range scans of 1000 rows -----------------------------------------
    const SCANS: u32 = 1000;
    let starts: Vec<u32> = (0..SCANS).map(|j| (j.wrapping_mul(2_654_435_761)) % (b.n - 1000)).collect();
    let t_hand = best(|| {
        let r = db_hand.begin_read();
        let mut sum = 0u64;
        for &s in &starts {
            let from = ts_of(s).to_be_bytes();
            let to = ts_of(s + 1000).to_be_bytes();
            let mut c = r.scan(1, &from, &to).unwrap();
            while let Some((_, v)) = c.next().unwrap() {
                sum += read_varint(&v[2..]).0;
            }
        }
        sum
    });
    let range = sc.prepare("from req where ts in $1..$2").unwrap();
    let t_ql = best(|| {
        let r = db_ql.begin_read();
        let mut sum = 0u64;
        for &s in &starts {
            let p = [Value::Uint(ts_of(s)), Value::Uint(ts_of(s + 1000))];
            for row in range.query(&r, &p).unwrap() {
                sum += row.unwrap().u64(lat).unwrap();
            }
        }
        sum
    });
    let t_each = best(|| {
        let r = db_ql.begin_read();
        let mut sum = 0u64;
        for &s in &starts {
            let p = [Value::Uint(ts_of(s)), Value::Uint(ts_of(s + 1000))];
            range
                .for_each(&r, &p, |row| {
                    sum += row.u64(lat)?;
                    Ok(())
                })
                .unwrap();
        }
        sum
    });
    let rows = SCANS as u64 * 1000;
    line("range scan, per row read", "ns", ns_per(t_hand, rows), ns_per(t_ql, rows));
    line("range scan with for_each, per row read", "ns", ns_per(t_hand, rows), ns_per(t_each, rows));

    // ---- predicate over 100 000 rows --------------------------------------
    let span = 100_000.min(b.n);
    let t_hand = best(|| {
        let r = db_hand.begin_read();
        let mut c = r.scan(1, &ts_of(0).to_be_bytes(), &ts_of(span).to_be_bytes()).unwrap();
        let mut hits = 0u64;
        while let Some((_, v)) = c.next().unwrap() {
            hits += (v[1] == 2) as u64;
        }
        hits
    });
    let filt = sc.prepare("from req where ts < $1 filter status = 2").unwrap();
    let t_ql = best(|| {
        let r = db_ql.begin_read();
        filt.query(&r, &[Value::Uint(ts_of(span))]).unwrap().count()
    });
    line("scan + filter, per row scanned", "ns", ns_per(t_hand, span as u64), ns_per(t_ql, span as u64));

    // ---- prepare ----------------------------------------------------------
    const PREPARES: u32 = 10_000;
    let t = best(|| {
        for _ in 0..PREPARES {
            black_box(sc.prepare("from req where ts >= $1 and ts < $2 filter status = 2 or latency > 300 limit 100").unwrap());
        }
    });
    println!("| prepare one statement | — | {:.2} µs | — |", t.as_nanos() as f64 / PREPARES as f64 / 1000.0);
    drop((db_hand, db_ql));

    // ---- prune the oldest half -------------------------------------------
    // Each run prunes a fresh copy of the file, and only the delete and its
    // commit are timed.
    let half = b.n / 2;
    let del = sc.prepare("delete req where ts < $1").unwrap();
    let prune = |src: &str, ojime: bool| {
        (0..3)
            .map(|_| {
                std::fs::copy(b.path(src), b.path("prune")).unwrap();
                let db = open("prune");
                if ojime {
                    sc.attach(&db).unwrap();
                }
                let t = Instant::now();
                let mut tx = db.begin_write().unwrap();
                if ojime {
                    del.execute(&mut tx, &[Value::Uint(ts_of(half))]).unwrap();
                } else {
                    tx.delete_range(1, &ts_of(0).to_be_bytes(), &ts_of(half).to_be_bytes()).unwrap();
                }
                tx.commit().unwrap();
                t.elapsed()
            })
            .min()
            .unwrap()
    };
    let t_hand = prune("hand", false);
    let t_ql = prune("ojime", true);
    line("prune half (delete_range), total", "µs", t_hand.as_nanos() as f64 / 1e3, t_ql.as_nanos() as f64 / 1e3);
    // The two files differ in shape (the ojime one stores `client_ip` as a
    // varint), so the raw call is also timed on a raw copy of the ojime rows,
    // written in the same order and batches: that separates what the layer
    // costs from what the tree shape costs. The raw call cannot run on the
    // ojime file itself, which refuses raw writes.
    {
        let src = open("ojime");
        let dst = b.create("ojime-raw");
        let r = src.begin_read();
        let mut c = r.scan(1, &[], &[0xFF; 11]).unwrap();
        let mut done = false;
        while !done {
            let mut tx = dst.begin_write().unwrap();
            for _ in 0..1000 {
                let Some((k, v)) = c.next().unwrap() else {
                    done = true;
                    break;
                };
                tx.put(1, &k, &v).unwrap();
            }
            tx.commit().unwrap();
        }
    }
    let t_same = prune("ojime-raw", false);
    line("prune half, raw on a copy of the ojime rows, total", "µs", t_same.as_nanos() as f64 / 1e3, t_ql.as_nanos() as f64 / 1e3);

    // ---- secondary index -------------------------------------------------
    // One run each: writing with an index is several times slower than
    // without, and three runs of it would dominate the whole benchmark.
    let once = |f: &mut dyn FnMut()| {
        let t = Instant::now();
        f();
        t.elapsed()
    };
    let t_hand = once(&mut || {
        let db = b.create("hand-ix");
        db.define_index(PATH_INDEX).unwrap();
        write_hand(&db, 1);
    });
    let t_ql = once(&mut || write_ql(&b.create("ojime-ix"), &ins_ix));
    line("write with 1 index, per row", "ns", ns_per(t_hand, b.n as u64), ns_per(t_ql, b.n as u64));
    line(
        "file size with 1 index, per row",
        "B",
        b.size("hand-ix") as f64 / b.n as f64,
        b.size("ojime-ix") as f64 / b.n as f64,
    );

    let db_hand = open("hand-ix");
    db_hand.define_index(PATH_INDEX).unwrap();
    let db_ql = open("ojime-ix");
    sc.attach(&db_ql).unwrap();
    let lookups: Vec<u32> = (0..50).collect();
    let t_hand = best(|| {
        let r = db_hand.begin_read();
        let mut sum = 0u64;
        for &p in &lookups {
            let pks = r.scan_index(0, &p.to_be_bytes(), &(p + 1).to_be_bytes()).unwrap();
            for pk in pks {
                let v = r.get(1, &pk).unwrap().unwrap();
                sum += read_varint(&v[2..]).0;
            }
        }
        sum
    });
    let by_path = sc.prepare("from req_ix.by_path where path_id = $1").unwrap();
    let t_ql = best(|| {
        let r = db_ql.begin_read();
        let mut sum = 0u64;
        for &p in &lookups {
            for row in by_path.query(&r, &[Value::Uint(p as u64)]).unwrap() {
                sum += row.unwrap().u64(lat).unwrap();
            }
        }
        sum
    });
    let found = lookups.len() as u64 * (b.n as u64 / 200);
    line("index lookup, per row found", "ns", ns_per(t_hand, found), ns_per(t_ql, found));

    drop((db_hand, db_ql));
    b.cleanup();
}

/// Profiling aid, not a measurement: scans one file over and over with the
/// raw API (`INRO_OJIME_PROFILE=hand`) or with `ojime` (`INRO_OJIME_PROFILE=ojime`), so
/// `perf record` sees nothing but the scan loop.
#[test]
#[ignore]
fn scan_loop_for_profiling() {
    let Ok(mode) = std::env::var("INRO_OJIME_PROFILE") else { return };
    let b = Bench { n: 200_000, dir: std::env::temp_dir() };
    let sc = Schema::parse(SCHEMA).unwrap();
    let db = b.create("profile");
    sc.attach(&db).unwrap();
    let ins = sc.prepare(&format!("insert req ({})", (1..=16).map(|i| format!("${i}")).collect::<Vec<_>>().join(", "))).unwrap();
    for chunk in (0..b.n).collect::<Vec<_>>().chunks(1000) {
        let mut tx = db.begin_write().unwrap();
        for &i in chunk {
            ins.execute(&mut tx, &ql_row(i)).unwrap();
        }
        tx.commit().unwrap();
    }
    let range = sc.prepare("from req where ts in $1..$2").unwrap();
    let lat = range.column("latency").unwrap();
    let r = db.begin_read();
    let t = Instant::now();
    let mut sum = 0u64;
    for _ in 0..50 {
        if mode == "hand" {
            let mut c = r.scan(1, &ts_of(0).to_be_bytes(), &ts_of(b.n).to_be_bytes()).unwrap();
            while let Some((_, v)) = c.next().unwrap() {
                sum += read_varint(&v[2..]).0;
            }
        } else if mode == "count" {
            let p = [Value::Uint(ts_of(0)), Value::Uint(ts_of(b.n))];
            range
                .for_each(&r, &p, |row| {
                    sum += row.value()[2] as u64;
                    Ok(())
                })
                .unwrap();
        } else if mode == "handcount" {
            let mut c = r.scan(1, &ts_of(0).to_be_bytes(), &ts_of(b.n).to_be_bytes()).unwrap();
            while let Some((_, v)) = c.next().unwrap() {
                sum += v[2] as u64;
            }
        } else if mode == "each" {
            let p = [Value::Uint(ts_of(0)), Value::Uint(ts_of(b.n))];
            range
                .for_each(&r, &p, |row| {
                    sum += row.u64(lat)?;
                    Ok(())
                })
                .unwrap();
        } else {
            let p = [Value::Uint(ts_of(0)), Value::Uint(ts_of(b.n))];
            for row in range.query(&r, &p).unwrap() {
                sum += row.unwrap().u64(lat).unwrap();
            }
        }
    }
    println!("{mode}: {:.1} ns/row (sum {sum})", ns_per(t.elapsed(), 50 * b.n as u64));
    drop(r);
    drop(db);
    std::fs::remove_file(b.path("profile")).unwrap();
}
