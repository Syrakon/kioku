//! Tests of the `ojime` layer.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::{Affected, Error, Schema, Statement, Value};
use crate::storage::MemStorage;
use crate::{Db, Options};

const SCHEMA: &str = r#"
    # Request log, shaped like the size benchmark.
    table req ns 1 key (ts u64, shard u16) {
        status u8
        lat    u32
        path   str
    }

    table users ns 3 key (tenant u32, name str) {
        age   u8
        score i64
        admin bool
        blob  bytes
        index by_age ns 4 (age)
        index by_score ns 5 (score, admin)
    }
"#;

fn bare_db() -> Db {
    Db::create(Box::new(MemStorage::new()), Options::default()).unwrap()
}

/// A new database with `sc` attached.
fn db(sc: &Schema) -> Db {
    let db = bare_db();
    sc.attach(&db).unwrap();
    db
}

fn schema() -> Schema {
    Schema::parse(SCHEMA).unwrap()
}

fn u(n: u64) -> Value<'static> {
    Value::Uint(n)
}

fn s(x: &str) -> Value<'_> {
    Value::from(x)
}

fn run(db: &Db, st: &Statement, params: &[Value<'_>]) -> Vec<Vec<Value<'static>>> {
    let r = db.begin_read();
    st.query(&r, params)
        .unwrap()
        .map(|row| {
            let row = row.unwrap();
            (0..st.table().columns.len()).map(|i| row.get(i).unwrap().into_owned()).collect()
        })
        .collect()
}

fn insert_req(db: &Db, sc: &Schema, rows: impl IntoIterator<Item = (u64, u64, u64, u64, &'static str)>) {
    let ins = sc.prepare("insert req ($1, $2, $3, $4, $5)").unwrap();
    let mut tx = db.begin_write().unwrap();
    for (ts, shard, status, lat, path) in rows {
        ins.execute(&mut tx, &[u(ts), u(shard), u(status), u(lat), s(path)]).unwrap();
    }
    tx.commit().unwrap();
}

fn invalid(sc: &Schema, q: &str) -> String {
    match sc.prepare(q) {
        Err(Error::Invalid(m)) => m,
        other => panic!("expected Invalid for {q:?}, got {other:?}"),
    }
}

#[test]
fn the_encoding_matches_the_hand_written_one() {
    // Key: ts u64 BE, shard u16 BE. Value: status raw byte, lat varint,
    // path length-prefixed. The same bytes a caller would write by hand.
    let sc = schema();
    let db = db(&sc);
    insert_req(&db, &sc, [(0x0102, 7, 2, 300, "/a")]);
    let r = db.begin_read();
    let mut key = 0x0102u64.to_be_bytes().to_vec();
    key.extend_from_slice(&7u16.to_be_bytes());
    let v = r.get(1, &key).unwrap().unwrap();
    assert_eq!(v, vec![2, 0xAC, 0x02, 2, b'/', b'a']);
}

#[test]
fn a_full_key_is_a_get_and_returns_the_row() {
    let sc = schema();
    let db = db(&sc);
    insert_req(&db, &sc, [(10, 1, 0, 5, "/x"), (10, 2, 2, 6, "/y")]);
    let q = sc.prepare("from req where ts = $1 and shard = 2").unwrap();
    assert_eq!(q.explain(), "get ns 1");
    assert_eq!(run(&db, &q, &[u(10)]), vec![vec![u(10), u(2), u(2), u(6), s("/y").into_owned()]]);
    assert!(run(&db, &q, &[u(11)]).is_empty());
}

#[test]
fn ranges_on_the_key_return_exactly_the_rows_inside() {
    let sc = schema();
    let db = db(&sc);
    let rows: Vec<_> = (0..50u64).map(|i| (i * 10, i % 3, 0, i, "/")).collect();
    insert_req(&db, &sc, rows.clone());
    let ts = |q: &str, p: &[Value<'_>]| -> Vec<u64> {
        let st = sc.prepare(q).unwrap();
        run(&db, &st, p).iter().map(|r| r[0].as_u64().unwrap()).collect()
    };
    assert_eq!(ts("from req where ts in 100..140", &[]), vec![100, 110, 120, 130]);
    assert_eq!(ts("from req where ts >= 470", &[]), vec![470, 480, 490]);
    assert_eq!(ts("from req where ts > 470", &[]), vec![480, 490]);
    assert_eq!(ts("from req where ts < 20", &[]), vec![0, 10]);
    assert_eq!(ts("from req where ts <= 20", &[]), vec![0, 10, 20]);
    assert_eq!(ts("from req where ts > $1 and ts <= $2", &[u(10), u(30)]), vec![20, 30]);
    assert_eq!(ts("from req where ts in 30..30", &[]), Vec::<u64>::new());
    assert_eq!(ts("from req where ts > 18446744073709551615", &[]), Vec::<u64>::new());
    assert_eq!(ts("from req all limit 3", &[]), vec![0, 10, 20]);
    assert_eq!(ts("from req all", &[]).len(), 50);
    assert_eq!(ts("from req where ts = 30 and shard >= 0", &[]), vec![30]);
}

#[test]
fn filter_tests_each_row_of_the_range() {
    let sc = schema();
    let db = db(&sc);
    insert_req(&db, &sc, (0..20u64).map(|i| (i, 0, i % 4, i * 10, "/p")));
    let q = sc.prepare("from req where ts < 12 filter status = 2 or lat >= 110").unwrap();
    assert_eq!(q.explain(), "scan ns 1, bounded + filter on every row");
    let got: Vec<u64> = run(&db, &q, &[]).iter().map(|r| r[0].as_u64().unwrap()).collect();
    assert_eq!(got, vec![2, 6, 10, 11]);
    let q = sc.prepare("from req all filter not (status = 0) and path != \"/q\" limit 2").unwrap();
    let got: Vec<u64> = run(&db, &q, &[]).iter().map(|r| r[0].as_u64().unwrap()).collect();
    assert_eq!(got, vec![1, 2]);
}

#[test]
fn where_rejects_what_the_key_cannot_serve() {
    let sc = schema();
    assert!(invalid(&sc, "from req where status = 2").contains("move it to `filter`"));
    assert!(invalid(&sc, "from req where shard = 2").contains("`ts` is fixed"));
    assert!(invalid(&sc, "from req where ts > 1 and shard = 2").contains("`ts` is fixed"));
    assert!(invalid(&sc, "from req where ts != 1").contains("filter"));
    assert!(invalid(&sc, "from req where ts = 1 and ts = 2").contains("twice"));
    assert!(invalid(&sc, "from req where ts = 1 and ts > 2").contains("both"));
    assert!(invalid(&sc, "from req where ts = -1").contains("`ts`"));
    assert!(invalid(&sc, "from req where ts = \"a\"").contains("u64"));
    assert!(invalid(&sc, "from nope all").contains("no table"));
    assert!(invalid(&sc, "from req.nope all").contains("no index"));
    assert!(invalid(&sc, "from req where ts = $2").contains("$1 is never used"));
    assert!(invalid(&sc, "from req where ts = $1 filter path = $1").contains("$1 is used both"));
    assert!(invalid(&sc, "insert req (1, 2)").contains("takes 5 values"));
    assert!(invalid(&sc, "delete users where tenant = 1").contains("has indexes"));
    assert!(matches!(sc.prepare("from req"), Err(Error::Syntax { .. })));
    assert!(matches!(sc.prepare("from req all extra"), Err(Error::Syntax { .. })));
    assert!(matches!(sc.prepare("insert req (1, 2, 300, 3, \"x\")"), Err(Error::Invalid(_))));
}

#[test]
fn parameters_are_type_checked_at_run_time() {
    let sc = schema();
    let db = db(&sc);
    let q = sc.prepare("from req where ts = $1 and shard = $2").unwrap();
    let r = db.begin_read();
    let bad = |p: &[Value<'_>]| match q.query(&r, p) {
        Err(Error::Param { index, .. }) => index,
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("accepted {p:?}"),
    };
    assert_eq!(bad(&[u(1)]), 1);
    assert_eq!(bad(&[u(1), u(70_000)]), 1);
    assert_eq!(bad(&[s("x"), u(1)]), 0);
    assert!(q.query(&r, &[Value::Int(1), Value::Int(2)]).is_ok());
}

#[test]
fn string_and_signed_keys_keep_their_order() {
    let sc = schema();
    let db = db(&sc);
    let ins = sc.prepare("insert users ($1, $2, 30, $3, false, x\"00ff\")").unwrap();
    let names = ["", "a", "a\0", "a\0b", "ab", "b", "\0"];
    let mut tx = db.begin_write().unwrap();
    for (i, n) in names.iter().enumerate() {
        ins.execute(&mut tx, &[u(1), s(n), Value::Int(i as i64 - 3)]).unwrap();
    }
    ins.execute(&mut tx, &[u(2), s("zz"), Value::Int(0)]).unwrap();
    tx.commit().unwrap();

    let q = sc.prepare("from users where tenant = 1").unwrap();
    let got: Vec<String> =
        run(&db, &q, &[]).iter().map(|r| String::from(r[1].as_str().unwrap())).collect();
    let mut want: Vec<String> = names.iter().map(|n| String::from(*n)).collect();
    want.sort();
    assert_eq!(got, want);

    let q = sc.prepare("from users where tenant = 1 and name > \"a\" and name <= \"ab\"").unwrap();
    let got: Vec<String> =
        run(&db, &q, &[]).iter().map(|r| String::from(r[1].as_str().unwrap())).collect();
    assert_eq!(got, ["a\0", "a\0b", "ab"]);

    // The score index orders signed values, and the value round-trips.
    let q = sc.prepare("from users.by_score where score >= -1 and score < 2").unwrap();
    assert_eq!(q.explain(), "scan ns 5, bounded (index by_score) + get ns 3 per entry");
    let got: Vec<i64> = run(&db, &q, &[]).iter().map(|r| r[3].as_i64().unwrap()).collect();
    assert_eq!(got, [-1, 0, 0, 1]);
    let row = &run(&db, &q, &[])[0];
    assert_eq!(row[4], Value::Bool(false));
    assert_eq!(row[5].as_bytes().unwrap(), &[0, 0xFF]);
}

#[test]
fn indexes_follow_updates_and_deletes() {
    let sc = schema();
    let db = db(&sc);
    let ins = sc.prepare("insert users ($1, $2, $3, 0, false, x\"\")").unwrap();
    let del = sc.prepare("delete users where tenant = $1 and name = $2").unwrap();
    assert_eq!(del.explain(), "delete ns 3 + get ns 3 + 2 index entr(y/ies)");
    let by_age = sc.prepare("from users.by_age where age = $1").unwrap();
    let names = |age: u64| -> Vec<String> {
        run(&db, &by_age, &[u(age)]).iter().map(|r| String::from(r[1].as_str().unwrap())).collect()
    };

    let mut tx = db.begin_write().unwrap();
    for (n, age) in [("ann", 30), ("bob", 30), ("cy", 40)] {
        ins.execute(&mut tx, &[u(1), s(n), u(age)]).unwrap();
    }
    tx.commit().unwrap();
    assert_eq!(names(30), ["ann", "bob"]);

    // Re-inserting a key moves its index entry instead of duplicating it.
    let mut tx = db.begin_write().unwrap();
    ins.execute(&mut tx, &[u(1), s("bob"), u(40)]).unwrap();
    // A write transaction sees its own writes.
    let got: Vec<_> = by_age.query(&tx, &[u(40)]).unwrap().map(|r| r.unwrap().get(1).unwrap().into_owned()).collect();
    assert_eq!(got.len(), 2);
    assert_eq!(del.execute(&mut tx, &[u(1), s("cy")]).unwrap(), Affected::Rows(1));
    assert_eq!(del.execute(&mut tx, &[u(1), s("cy")]).unwrap(), Affected::Rows(0));
    tx.commit().unwrap();
    assert_eq!(names(30), ["ann"]);
    assert_eq!(names(40), ["bob"]);

    // No index entry is left behind: ns 4 holds one entry per live row.
    let r = db.begin_read();
    let mut c = r.scan(4, &[], &[0xFF; 8]).unwrap();
    let mut n = 0;
    while c.next().unwrap().is_some() {
        n += 1;
    }
    assert_eq!(n, 2);
}

#[test]
fn delete_with_a_range_unlinks_it() {
    let sc = schema();
    let db = db(&sc);
    insert_req(&db, &sc, (0..100u64).map(|i| (i, 0, 0, 0, "")));
    let del = sc.prepare("delete req where ts < $1").unwrap();
    assert_eq!(del.explain(), "delete_range ns 1, bounded");
    let mut tx = db.begin_write().unwrap();
    assert_eq!(del.execute(&mut tx, &[u(60)]).unwrap(), Affected::Range);
    tx.commit().unwrap();
    let all = sc.prepare("from req all").unwrap();
    let left = run(&db, &all, &[]);
    assert_eq!(left.len(), 40);
    assert_eq!(left[0][0], u(60));

    let mut tx = db.begin_write().unwrap();
    sc.prepare("delete req all").unwrap().execute(&mut tx, &[]).unwrap();
    tx.commit().unwrap();
    assert!(run(&db, &all, &[]).is_empty());
}

#[test]
fn reads_and_writes_go_through_the_right_entry_point() {
    let sc = schema();
    let db = db(&sc);
    let r = db.begin_read();
    let ins = sc.prepare("insert req (1, 1, 1, 1, \"\")").unwrap();
    assert!(matches!(ins.query(&r, &[]), Err(Error::Invalid(_))));
    drop(r);
    let mut tx = db.begin_write().unwrap();
    let q = sc.prepare("from req all").unwrap();
    assert!(matches!(q.execute(&mut tx, &[]), Err(Error::Invalid(_))));
}

#[test]
fn a_row_that_does_not_match_the_schema_is_a_decode_error() {
    let sc = schema();
    let db = db(&sc);
    let mut tx = db.begin_write().unwrap();
    let mut key = 5u64.to_be_bytes().to_vec();
    key.extend_from_slice(&0u16.to_be_bytes());
    // The raw `put` refuses a namespace ojime owns; a damaged page is the only
    // way such a row gets there, and `put_owned` stands in for it.
    tx.put_owned(1, &key, &[0, 0x80]).unwrap(); // lat varint never ends
    tx.commit().unwrap();
    let q = sc.prepare("from req all filter lat = 1").unwrap();
    let r = db.begin_read();
    let first = q.query(&r, &[]).unwrap().next().unwrap();
    assert!(matches!(first, Err(Error::Decode(_))));
}

#[test]
fn the_schema_rejects_bad_declarations() {
    let bad = |src: &str| assert!(Schema::parse(src).is_err(), "{src}");
    bad("");
    bad("table t ns 0 key (a u8) {}");
    bad("table t ns 128 key (a u8) {}");
    bad("table t ns 1 key (a u9) {}");
    bad("table t ns 1 key (a u8) { a u8 }");
    bad("table t ns 1 key (a u8) { index i ns 1 (a) }");
    bad("table t ns 1 key (a u8) { index i ns 2 (b) }");
    bad("table t ns 1 key (a u8) {} table t ns 2 key (a u8) {}");
    bad("table t ns 1 key (a u8) {} table u ns 1 key (a u8) {}");
    bad("table t ns 1 key (where u8) {}");
    bad("table t ns 1 key (a u8) {");
    assert!(Schema::parse("table t ns 1 key (a u8) { b str, c bytes -- comment\n }").is_ok());
}

/// Random rows and random `where` clauses against a sorted model. Covers the
/// bound arithmetic on every key encoding: fixed width, sign-flipped,
/// escaped strings in the middle of the key and raw strings at the end.
#[test]
fn random_ranges_match_a_sorted_model() {
    let sc = Schema::parse(
        "table t ns 1 key (a u8, b str, c i64, d bytes) { v u8 }",
    )
    .unwrap();
    let db = db(&sc);
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let alphabet: [&str; 6] = ["", "\0", "a", "a\0", "b", "\u{ff}"];
    let pick_str = |r: &mut dyn FnMut(u64) -> u64| -> String {
        (0..r(3)).map(|_| alphabet[r(6) as usize]).collect()
    };
    let mut model: Vec<(u8, String, i64, Vec<u8>)> = Vec::new();
    let ins = sc.prepare("insert t ($1, $2, $3, $4, 0)").unwrap();
    let mut tx = db.begin_write().unwrap();
    for _ in 0..400 {
        // `a` takes 254, 255 and 0, so prefixes contain 0xFF bytes and the
        // successor arithmetic has to carry.
        let row = (
            ((rnd(3) + 254) % 256) as u8,
            pick_str(&mut rnd),
            rnd(7) as i64 - 3,
            (0..rnd(3)).map(|_| [0u8, 1, 0xFF][rnd(3) as usize]).collect::<Vec<u8>>(),
        );
        ins.execute(
            &mut tx,
            &[u(row.0 as u64), s(&row.1), Value::Int(row.2), Value::from(&row.3[..])],
        )
        .unwrap();
        if !model.contains(&row) {
            model.push(row);
        }
    }
    tx.commit().unwrap();
    model.sort_by(|x, y| {
        (x.0, x.1.as_bytes(), x.2, &x.3).cmp(&(y.0, y.1.as_bytes(), y.2, &y.3))
    });

    let ops = [">", ">=", "<", "<="];
    for _ in 0..600 {
        // Fix 0..=3 leading columns with `=`, then bound the next one.
        let fixed = rnd(4) as usize;
        let probe = &model[rnd(model.len() as u64) as usize];
        let mut conds: Vec<String> = Vec::new();
        let mut params: Vec<Value<'static>> = Vec::new();
        let col_val = |k: usize, r: &mut dyn FnMut(u64) -> u64| -> Value<'static> {
            match k {
                0 => u([254u64, 255, 0, 1][r(4) as usize]),
                1 => Value::from(pick_str(r).as_str()).into_owned(),
                2 => Value::Int(r(9) as i64 - 4),
                _ => Value::from(&[[0u8, 1, 0xFF][r(3) as usize]; 1][..]).into_owned(),
            }
        };
        let names = ["a", "b", "c", "d"];
        let probe_val = |k: usize| -> Value<'static> {
            match k {
                0 => u(probe.0 as u64),
                1 => Value::from(probe.1.as_str()).into_owned(),
                2 => Value::Int(probe.2),
                _ => Value::from(&probe.3[..]).into_owned(),
            }
        };
        for (k, name) in names.iter().enumerate().take(fixed) {
            params.push(probe_val(k));
            conds.push(alloc::format!("{name} = ${}", params.len()));
        }
        let mut bounds: Vec<(usize, &str, Value<'static>)> = Vec::new();
        if fixed < 4 {
            for _ in 0..rnd(3) {
                let op = ops[rnd(4) as usize];
                if bounds.iter().any(|(_, o, _)| o.starts_with(&op[..1])) {
                    continue;
                }
                let v = if rnd(2) == 0 { probe_val(fixed) } else { col_val(fixed, &mut rnd) };
                params.push(v.clone());
                conds.push(alloc::format!("{} {op} ${}", names[fixed], params.len()));
                bounds.push((fixed, op, v));
            }
        }
        let q = if conds.is_empty() {
            String::from("from t all")
        } else {
            alloc::format!("from t where {}", conds.join(" and "))
        };
        let st = sc.prepare(&q).unwrap();
        let got: Vec<Vec<Value<'static>>> = run(&db, &st, &params);

        let as_vals = |r: &(u8, String, i64, Vec<u8>)| -> Vec<Value<'static>> {
            vec![
                u(r.0 as u64),
                Value::from(r.1.as_str()).into_owned(),
                Value::Int(r.2),
                Value::from(&r.3[..]).into_owned(),
                u(0),
            ]
        };
        let ord = |a: &Value<'_>, b: &Value<'_>| super::exec::compare_for_tests(a, b);
        let want: Vec<Vec<Value<'static>>> = model
            .iter()
            .map(as_vals)
            .filter(|r| (0..fixed).all(|k| r[k] == probe_val(k)))
            .filter(|r| {
                bounds.iter().all(|(k, op, v)| {
                    let o = ord(&r[*k], v);
                    match *op {
                        ">" => o.is_gt(),
                        ">=" => o.is_ge(),
                        "<" => o.is_lt(),
                        _ => o.is_le(),
                    }
                })
            })
            .collect();
        assert_eq!(got, want, "{q} with {params:?}");
    }
}

fn schema_error(r: super::Result<()>) -> String {
    match r {
        Err(Error::Schema(m)) => m,
        other => panic!("expected Error::Schema, got {other:?}"),
    }
}

fn is_owned(r: crate::Result<impl core::fmt::Debug>, ns: u8) {
    match r {
        Err(crate::Error::NamespaceOwned { ns: got }) => assert_eq!(got, ns),
        other => panic!("expected NamespaceOwned on ns {ns}, got {other:?}"),
    }
}

#[test]
fn the_raw_api_cannot_write_where_ql_owns_the_namespace() {
    let sc = schema();
    let db = db(&sc);
    let ins = sc.prepare("insert users ($1, $2, $3, $4, $5, $6)").unwrap();
    let mut tx = db.begin_write().unwrap();
    ins.execute(&mut tx, &[u(1), s("ana"), u(30), Value::Int(5), Value::Bool(false), Value::from(&b""[..])])
        .unwrap();
    // A table, one of its indexes, and a table without indexes.
    for ns in [3, 4, 1] {
        is_owned(tx.put(ns, b"k", b"v"), ns);
        is_owned(tx.delete(ns, b"k"), ns);
        is_owned(tx.delete_range(ns, b"", b"\xff"), ns);
    }
    // Namespaces nobody claimed are untouched.
    tx.put(9, b"k", b"v").unwrap();
    tx.commit().unwrap();
    // Raw reads still work.
    let r = db.begin_read();
    for ns in [3, 4] {
        let mut c = r.scan(ns, b"", b"\xff").unwrap();
        assert!(c.next().unwrap().is_some());
        assert!(c.next().unwrap().is_none());
    }
}

#[test]
fn the_claim_survives_reopening_without_attaching() {
    let mem = alloc::sync::Arc::new(MemStorage::new());
    let sc = schema();
    {
        let db = Db::create(Box::new(alloc::sync::Arc::clone(&mem)), Options::default()).unwrap();
        sc.attach(&db).unwrap();
    }
    // A process that never heard of ojime, or that skips `attach`.
    let db = Db::open(Box::new(mem), Options::default()).unwrap();
    let mut tx = db.begin_write().unwrap();
    is_owned(tx.put(1, b"k", b"v"), 1);
    is_owned(tx.delete_range(5, b"", b"\xff"), 5);
}

#[test]
fn attaching_takes_effect_on_a_catalog_already_read() {
    let sc = schema();
    let db = bare_db();
    // The first write reads the catalog, before anything is claimed.
    let mut tx = db.begin_write().unwrap();
    tx.put(9, b"k", b"v").unwrap();
    tx.commit().unwrap();
    sc.attach(&db).unwrap();
    let mut tx = db.begin_write().unwrap();
    is_owned(tx.put(1, b"k", b"v"), 1);
}

#[test]
fn a_statement_needs_its_schema_attached() {
    let sc = schema();
    let db = bare_db();
    let q = sc.prepare("from req all").unwrap();
    let ins = sc.prepare("insert req (1, 2, 3, 4, \"/\")").unwrap();
    let r = db.begin_read();
    assert!(matches!(q.query(&r, &[]), Err(Error::Schema(_))));
    drop(r);
    let mut tx = db.begin_write().unwrap();
    assert!(matches!(ins.execute(&mut tx, &[]), Err(Error::Schema(_))));
}

#[test]
fn attaching_a_different_schema_fails() {
    let sc = schema();
    let db = db(&sc);
    insert_req(&db, &sc, [(1, 1, 2, 3, "/a")]);
    // Same shape, other type: `lat u32` becomes `lat u64`.
    let retyped = Schema::parse(&SCHEMA.replace("lat    u32", "lat    u64")).unwrap();
    let m = schema_error(retyped.attach(&db));
    assert!(m.contains("ns 1") && m.contains("table `req`"), "{m}");
    // A renamed column.
    let renamed = Schema::parse(&SCHEMA.replace("path   str", "route  str")).unwrap();
    schema_error(renamed.attach(&db));
    // A table moved onto an index's namespace.
    let moved = Schema::parse("table other ns 4 key (a u8) {}").unwrap();
    let m = schema_error(moved.attach(&db));
    assert!(m.contains("index `by_age`"), "{m}");
    // A statement of a schema that failed to attach does not run, and the
    // original still does.
    let q = retyped.prepare("from req all").unwrap();
    let r = db.begin_read();
    assert!(matches!(q.query(&r, &[]), Err(Error::Schema(_))));
    assert_eq!(run(&db, &sc.prepare("from req all").unwrap(), &[]).len(), 1);
}

#[test]
fn attaching_again_and_adding_a_table_work() {
    let sc = schema();
    let db = db(&sc);
    sc.attach(&db).unwrap();
    let grown = Schema::parse(&alloc::format!("{SCHEMA} table extra ns 9 key (a u8) {{ b u8 }}")).unwrap();
    grown.attach(&db).unwrap();
    let ins = grown.prepare("insert extra (1, 2)").unwrap();
    let mut tx = db.begin_write().unwrap();
    ins.execute(&mut tx, &[]).unwrap();
    is_owned(tx.put(9, b"k", b"v"), 9);
}

#[test]
fn attaching_refuses_a_namespace_that_already_holds_rows() {
    let sc = schema();
    let db = bare_db();
    let mut tx = db.begin_write().unwrap();
    tx.put(4, b"stray", b"").unwrap(); // in what will be the index `by_age`
    tx.commit().unwrap();
    let m = schema_error(sc.attach(&db));
    assert!(m.contains("ns 4") && m.contains("did not write"), "{m}");
    // Nothing was claimed: the whole attach is one transaction.
    let mut tx = db.begin_write().unwrap();
    tx.put(1, b"k", b"v").unwrap();
}
