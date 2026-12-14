//! Presupuesto de RAM entre bases (`docs/diseno-vectorial.md` §3,
//! `collection/budget.rs`): orden de desalojo (caché de páginas antes que
//! índice en RAM, de la base menos reciente a la más), qué nunca se vacía, salida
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
    // Textos de unos cientos de bytes, como los fragmentos de verdad: así
    // las páginas de PAYLOAD que lee una búsqueda pesan lo que pesan en una
    // base real. Con textos de dos bytes, volver a una base tras perder sus
    // páginas no recargaba casi nada, y no había desalojo que observar.
    let texts: Vec<String> = (0..N).map(|i| format!("t{i} {}", "x".repeat(600))).collect();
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

/// Lo que retiene una base tras buscar `query(1)`, medido sin presupuesto
/// y separado en índice en RAM y caché de páginas.
fn split_after_search() -> (usize, usize) {
    let c = base();
    ids(&c, &query(1));
    let hot = c.hot_bytes();
    let pages = c.ram_bytes() - hot;
    assert!(hot > 0 && pages > 0);
    (hot, pages)
}

/// Los int8 y los códigos que carga el índice en RAM no se quedan además en
/// la caché de páginas: tras la primera búsqueda solo están las internas del
/// árbol y las de META y los aciertos.
#[test]
fn the_in_ram_index_is_not_cached_twice() {
    let c = Collection::create(Box::new(MemStorage::new()), CollectionOpts::new("m", DIM as u32, Metric::Cosine)).unwrap();
    let vs = vectors(7, 5000);
    let chunks: Vec<Chunk<'_>> = vs.iter().map(|v| Chunk { embedding: v, text: "", span: (0, 0) }).collect();
    c.insert(&SourceRef { uri: "doc", content_hash: [0; 32], indexed_at: 0 }, &chunks).unwrap();
    c.drop_caches();
    ids(&c, &query(0));
    let (hot, pages) = (c.hot_bytes(), c.ram_bytes() - c.hot_bytes());
    assert!(hot > 5000 * DIM, "los int8 están en el índice: {hot}");
    assert!(pages * 4 < hot, "{pages} bytes de páginas junto a {hot} de índice");
}

/// `n` bases ya consultadas con `query(1)` y unidas después, en orden, a
/// `budget`: la primera es la menos reciente. Unirse no desaloja nada.
fn warm_bases<const N: usize>(budget: &Budget) -> [Collection; N] {
    let bases: [Collection; N] = std::array::from_fn(|_| {
        let c = base();
        ids(&c, &query(1));
        c
    });
    bases.map(|c| c.with_budget(budget))
}

/// Un límite cuyo objetivo de desalojo (el 90 %) es `target` o muy poco
/// más.
fn limit_for_target(target: usize) -> usize {
    let limit = target * 10 / 9 + 2;
    assert!(limit - limit / 10 >= target);
    limit
}

/// La base ociosa menos reciente pierde primero su caché de páginas y
/// conserva su índice en RAM; volver a ella se la quita a la siguiente
/// más vieja.
#[test]
fn the_least_recently_used_idle_base_loses_its_pages_first() {
    let (h, p) = split_after_search();
    let r = h + p;
    // Objetivo 3r - p: soltar las páginas de una base basta, y soltar
    // además las de otra no hace falta. Al volver a `a`, lo que recarga
    // (las páginas de PAYLOAD y SOURCES de sus aciertos; los vectores int8
    // siguen en su índice en RAM) pasa del límite, que es ~10 % más que el
    // objetivo, y hay que soltar las páginas de otra.
    let budget = Budget::new(limit_for_target(3 * r - p));
    let [a, b, c] = warm_bases::<3>(&budget);
    assert_eq!(budget.bases(), 3);
    assert_eq!(budget.used(), 3 * r);
    let q = query(1);

    ids(&c, &q);
    assert_eq!((a.ram_bytes(), a.hot_bytes()), (h, h), "a era la menos reciente: solo pierde las páginas");
    assert_eq!((b.ram_bytes(), c.ram_bytes()), (r, r));
    assert!(budget.used() <= budget.limit());

    ids(&a, &q);
    assert_eq!((b.ram_bytes(), b.hot_bytes()), (h, h), "ahora la menos reciente es b");
    assert_eq!(c.ram_bytes(), r);
    // Con el índice aún en RAM, a recarga solo las páginas de sus aciertos:
    // las de códigos e int8 no pasan por la caché (`tx::Bulk`), así que son
    // justo las que soltó.
    assert_eq!(a.hot_bytes(), h);
    assert_eq!(a.ram_bytes(), r);
    assert!(budget.used() <= budget.limit());
}

/// El índice en RAM solo se suelta cuando ya no queda caché de páginas
/// ociosa que soltar, y entonces también de la menos reciente a la más
/// reciente.
#[test]
fn the_in_ram_index_goes_only_after_every_idle_page_cache() {
    let (h, p) = split_after_search();
    let r = h + p;
    // Sin las páginas de las tres ociosas aún sobra; sin el índice de la
    // más vieja, ya no.
    let budget = Budget::new(limit_for_target(4 * r - 3 * p - h / 2));
    let [a, b, c, d] = warm_bases::<4>(&budget);

    ids(&d, &query(1));
    assert_eq!(a.ram_bytes(), 0, "a pierde también el índice");
    assert_eq!((b.ram_bytes(), b.hot_bytes()), (h, h), "b conserva el índice");
    assert_eq!((c.ram_bytes(), c.hot_bytes()), (h, h), "c conserva el índice");
    assert_eq!(d.ram_bytes(), r, "la que busca no se toca");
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
