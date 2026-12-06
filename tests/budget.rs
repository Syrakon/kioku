//! Presupuesto de RAM entre bases (`docs/diseno-vectorial.md` §3,
//! `collection/budget.rs`): orden de desalojo, qué nunca se vacía, salida
//! del registro al cerrar, resultados idénticos tras vaciar y búsquedas
//! concurrentes bajo un presupuesto pequeño.
#![cfg(feature = "std")]

use kioku::storage::MemStorage;
use kioku::{search, Budget, Chunk, Collection, CollectionOpts, Metric, SearchOpts, SourceRef};

const DIM: usize = 64;
const N: usize = 400;

/// Vectores reproducibles: un LCG, igual en cada base que los pida con la
/// misma semilla.
fn vectors(seed: u64, n: usize) -> Vec<Vec<f32>> {
    let mut s = seed | 1;
    (0..n)
        .map(|_| {
            (0..DIM)
                .map(|_| {
                    s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    ((s >> 40) as f32 / (1u64 << 24) as f32) - 0.5
                })
                .collect()
        })
        .collect()
}

/// Una base plana con los mismos `N` vectores que todas las demás, para que
/// todas retengan lo mismo tras buscar. Sin presupuesto y con las cachés
/// vacías.
fn base() -> Collection {
    let c = Collection::create(Box::new(MemStorage::new()), CollectionOpts::new("m", DIM as u32, Metric::Cosine)).unwrap();
    let vs = vectors(7, N);
    let texts: Vec<String> = (0..N).map(|i| format!("t{i}")).collect();
    let chunks: Vec<Chunk<'_>> = vs
        .iter()
        .zip(&texts)
        .map(|(v, t)| Chunk { embedding: v, text: t, span: (0, 1) })
        .collect();
    let src = SourceRef { uri: "doc", content_hash: [0; 32], indexed_at: 0 };
    c.insert(&src, &chunks).unwrap();
    c.drop_caches();
    assert_eq!(c.ram_bytes(), 0);
    c
}

fn query(i: u64) -> Vec<f32> {
    vectors(1000 + i, 1).remove(0)
}

fn ids(c: &Collection, q: &[f32]) -> Vec<(u64, f32)> {
    c.search(q, &SearchOpts { k: 10, ..SearchOpts::default() }).unwrap().into_iter().map(|h| (h.id, h.score)).collect()
}

/// Lo que retiene una base tras una búsqueda, medido sin presupuesto.
fn retained_after_search() -> usize {
    let c = base();
    ids(&c, &query(0));
    let r = c.ram_bytes();
    assert!(r > 0);
    r
}

/// Con sitio para dos bases y media, la tercera búsqueda vacía la base
/// menos reciente, no otra; y volver a ella vacía la siguiente más vieja.
#[test]
fn the_least_recently_used_idle_base_is_emptied() {
    let r = retained_after_search();
    let budget = Budget::new(r * 5 / 2);
    let [a, b, c] = [base(), base(), base()].map(|x| x.with_budget(&budget));
    assert_eq!(budget.bases(), 3);
    let q = query(1);

    ids(&a, &q);
    ids(&b, &q);
    assert!(a.ram_bytes() > 0 && b.ram_bytes() > 0);
    assert_eq!(budget.used(), a.ram_bytes() + b.ram_bytes());

    ids(&c, &q);
    assert_eq!(a.ram_bytes(), 0, "a era la menos reciente");
    assert!(b.ram_bytes() > 0 && c.ram_bytes() > 0);
    assert!(budget.used() <= budget.limit());

    ids(&a, &q);
    assert_eq!(b.ram_bytes(), 0, "ahora la menos reciente es b");
    assert!(a.ram_bytes() > 0 && c.ram_bytes() > 0);
    assert!(budget.used() <= budget.limit());
}

/// Las bases de una misma búsqueda nunca se vacían entre sí, aunque solas
/// ya pasen del límite: el límite es blando. La siguiente búsqueda, en
/// otra base, sí las vacía.
#[test]
fn a_search_never_empties_its_own_bases() {
    let budget = Budget::new(1);
    let [a, b, c] = [base(), base(), base()].map(|x| x.with_budget(&budget));
    let q = query(2);

    search(&[&a, &b], &q, &SearchOpts::default()).unwrap();
    assert!(a.ram_bytes() > 0 && b.ram_bytes() > 0, "las dos de la búsqueda se quedan");
    assert!(budget.used() > budget.limit());

    ids(&c, &q);
    assert_eq!((a.ram_bytes(), b.ram_bytes()), (0, 0));
    assert!(c.ram_bytes() > 0, "la que acaba de buscar se queda");
}

/// Escribir también cuenta como uso: una inserción en una base protege
/// esa base y puede vaciar las ociosas.
#[test]
fn writes_report_and_settle_too() {
    let budget = Budget::new(1);
    let [a, b] = [base(), base()].map(|x| x.with_budget(&budget));
    ids(&a, &query(3));
    assert!(a.ram_bytes() > 0);

    let v = query(4);
    let src = SourceRef { uri: "otro", content_hash: [1; 32], indexed_at: 0 };
    b.insert(&src, &[Chunk { embedding: &v, text: "x", span: (0, 1) }]).unwrap();
    assert_eq!(a.ram_bytes(), 0);
    assert!(b.ram_bytes() > 0);
}

/// Cerrar una base la saca del registro, y lo que retenía deja de contar.
/// Unirla a otro presupuesto la saca del primero.
#[test]
fn closing_or_moving_a_base_leaves_the_registry() {
    let budget = Budget::new(usize::MAX);
    let a = base().with_budget(&budget);
    let b = base().with_budget(&budget);
    ids(&a, &query(5));
    ids(&b, &query(5));
    let only_a = a.ram_bytes();
    drop(b);
    assert_eq!(budget.bases(), 1);
    assert_eq!(budget.used(), only_a);

    let other = Budget::new(usize::MAX);
    let a = a.with_budget(&other);
    assert_eq!((budget.bases(), other.bases()), (0, 1));
    assert_eq!(a.budget().map(Budget::bases), Some(1));
    assert_eq!(other.used(), a.ram_bytes());
}

/// Vaciar no cambia ningún resultado: ni con `drop_caches` a mano, ni por
/// desalojo del presupuesto, plano o con IVF.
#[test]
fn results_are_identical_after_emptying() {
    let a = base();
    let qs: Vec<Vec<f32>> = (0..8).map(query).collect();
    let before: Vec<_> = qs.iter().map(|q| ids(&a, q)).collect();
    a.drop_caches();
    let after: Vec<_> = qs.iter().map(|q| ids(&a, q)).collect();
    assert_eq!(before, after, "plano");

    a.train(&kioku::TrainOpts { nlist: Some(8), ..kioku::TrainOpts::default() }).unwrap();
    let budget = Budget::new(1);
    let a = a.with_budget(&budget);
    let b = base().with_budget(&budget);
    for q in &qs {
        let want = ids(&a, q);
        ids(&b, q);
        assert_eq!(a.ram_bytes(), 0, "b vacía a a");
        assert_eq!(ids(&a, q), want, "IVF tras desalojo");
    }
}

/// Varios hilos buscando en bases distintas de un mismo presupuesto
/// pequeño, que se vacían unas a otras sin parar: ningún resultado cambia
/// y nada se bloquea.
#[test]
fn concurrent_searches_under_a_small_budget() {
    let r = retained_after_search();
    let budget = Budget::new(r * 3 / 2);
    let bases: Vec<Collection> = (0..6).map(|_| base().with_budget(&budget)).collect();
    let qs: Vec<Vec<f32>> = (0..4).map(|i| query(100 + i)).collect();
    let want: Vec<_> = {
        let reference = base();
        qs.iter().map(|q| ids(&reference, q)).collect()
    };
    std::thread::scope(|s| {
        for t in 0..6 {
            let (bases, qs, want) = (&bases, &qs, &want);
            s.spawn(move || {
                for round in 0..40 {
                    let i = (t + round) % bases.len();
                    let j = round % qs.len();
                    assert_eq!(ids(&bases[i], &qs[j]), want[j], "hilo {t}, ronda {round}");
                    if round % 7 == 0 {
                        let k = (i + 1) % bases.len();
                        let got: Vec<_> = search(&[&bases[i], &bases[k]], &qs[j], &SearchOpts { k: 10, ..SearchOpts::default() })
                            .unwrap()
                            .into_iter()
                            .map(|h| (h.id, h.score))
                            .collect();
                        // Las dos bases tienen los mismos vectores: cada id
                        // sale dos veces, y los diez mejores son los cinco
                        // primeros repetidos.
                        let mut expect: Vec<_> = want[j][..5].iter().flat_map(|&x| [x, x]).collect();
                        expect.sort_by(|a, b| b.1.total_cmp(&a.1));
                        assert_eq!(got, expect, "hilo {t}, ronda {round}, dos bases");
                    }
                }
            });
        }
    });
    assert_eq!(budget.bases(), bases.len());
}
