//! Búsqueda híbrida: vectorial y BM25 fundidas por posición
//! (*Reciprocal Rank Fusion*, `diseno-vectorial.md` §14).
//!
//! Las dos puntuaciones no son comparables (un coseno frente a una suma de
//! pesos BM25 sin escala), así que no se suman: cada lista aporta
//! `peso / (rrf_k + posición)` a cada fragmento que trae, con la posición
//! empezando en 1. Un fragmento que sale en las dos suma ambas
//! aportaciones.
//!
//! Cada lista es la del conjunto de bases, como la de [`search`] y
//! [`search_text`], con `depth` candidatos. Las dos se leen con la misma
//! `ReadTxn` por base, así que dentro de cada base ven la misma instantánea.
//!
//! [`search`]: super::search
//! [`search_text`]: super::search_text

use std::collections::HashMap;
use std::vec::Vec;

use super::{lexical, search, Collection, Hit, SearchOpts};
use crate::profile::Clock;
use crate::Result;

/// Opciones de [`search_hybrid`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HybridOpts {
    pub k: usize,
    /// Candidatos que se piden a cada lista antes de fundir. Se usa
    /// `max(depth, k)`. Más candidatos encarecen sobre todo la lista
    /// vectorial, cuyo re-rank crece con `k` (`diseno-vectorial.md` §14).
    pub depth: usize,
    /// Constante de RRF: cuánto pesa estar arriba frente a estar en la
    /// lista. 60 es la del artículo original (Cormack et al., 2009).
    pub rrf_k: f32,
    /// Peso de la lista vectorial y de la léxica. Con 0 (o menos) la lista
    /// no se calcula ni aporta candidatos.
    pub vector_weight: f32,
    pub text_weight: f32,
    /// Umbral de la lista vectorial, como en [`SearchOpts::min_score`]. No
    /// hay umbral léxico.
    pub min_score: Option<f32>,
    /// Como en [`SearchOpts::nprobe`].
    pub nprobe: Option<u32>,
    /// Candidatos vectoriales re-rankeados como mucho, por base. Cada uno
    /// es una lectura de VECS (~3 µs si la página no está en caché), y sin
    /// tope el re-rank solo para cuando la cota lo dice: ~150 lecturas con
    /// `k` = 8 y ~310 con `k` = 20. Se usa `max(max_rerank, depth)`.
    /// `None`: sin tope, como en [`search`].
    ///
    /// [`search`]: super::search
    pub max_rerank: Option<usize>,
}

impl Default for HybridOpts {
    fn default() -> Self {
        Self { k: 8, depth: 20, rrf_k: 60.0, vector_weight: 1.0, text_weight: 1.0, min_score: None, nprobe: None, max_rerank: Some(80) }
    }
}

impl Collection {
    /// Búsqueda híbrida en esta base sola. Igual que [`search_hybrid`] con
    /// una base.
    pub fn search_hybrid(&self, embedding: &[f32], text: &str, opts: &HybridOpts) -> Result<Vec<Hit>> {
        search_hybrid(&[self], embedding, text, opts)
    }
}

/// Busca a la vez por `embedding` y por `text` (BM25) en varias bases, y
/// funde las dos listas con RRF.
///
/// `Hit::score` es la puntuación RRF, mayor es mejor; solo sirve para
/// ordenar. A igual puntuación gana el que tiene la mejor posición en
/// alguna de las dos listas; luego, la base que va antes y el id menor.
///
/// Las bases tienen que compartir modelo, dimensión y métrica
/// (`ModelMismatch`) y tener índice léxico (`LexicalDisabled`), aunque un
/// peso sea 0. Un texto sin términos útiles (vacío, solo stopwords) deja
/// solo la lista vectorial.
pub fn search_hybrid(bases: &[&Collection], embedding: &[f32], text: &str, opts: &HybridOpts) -> Result<Vec<Hit>> {
    search::check_models(bases)?;
    lexical::check_lexical(bases)?;
    if bases.is_empty() || opts.k == 0 {
        return Ok(Vec::new());
    }
    let stamp = super::budget::tick();
    let _in_use: Vec<_> = bases.iter().filter_map(|b| b.enter_budget(stamp)).collect();
    let readers: Vec<_> = bases.iter().map(|b| b.db.begin_read()).collect();
    let depth = opts.depth.max(opts.k);

    let vector = if opts.vector_weight > 0.0 {
        let o = SearchOpts { k: depth, min_score: opts.min_score, nprobe: opts.nprobe, ef: None };
        search::ranked(bases, &readers, embedding, &o, opts.max_rerank.map(|m| m.max(depth)), &mut Clock::start())?
    } else {
        Vec::new()
    };
    let lexical = if opts.text_weight > 0.0 { lexical::ranked(&readers, text, depth)? } else { Vec::new() };

    let fused = fuse(&[(&vector, opts.vector_weight), (&lexical, opts.text_weight)], opts.rrf_k, opts.k);
    fused.into_iter().map(|(i, id, s)| bases[i].hit(&readers[i], i, id, s)).collect()
}

/// `(base, id, puntuación)`, como lo dan las listas de cada búsqueda.
type Ranked = (usize, u64, f32);

/// RRF de varias listas `(base, id, _)` ya ordenadas, con su peso. Devuelve
/// los `k` mejores como `(base, id, puntuación RRF)`.
fn fuse(lists: &[(&[Ranked], f32)], rrf_k: f32, k: usize) -> Vec<Ranked> {
    // Por fragmento: puntuación y mejor posición (para desempatar).
    let mut acc: HashMap<(usize, u64), (f32, usize)> = HashMap::new();
    for &(list, w) in lists {
        if w <= 0.0 {
            continue;
        }
        for (pos, &(i, id, _)) in list.iter().enumerate() {
            let e = acc.entry((i, id)).or_insert((0.0, usize::MAX));
            e.0 += w / (rrf_k + (pos + 1) as f32);
            e.1 = e.1.min(pos);
        }
    }
    let mut out: Vec<((usize, u64), (f32, usize))> = acc.into_iter().collect();
    out.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0).then(a.1 .1.cmp(&b.1 .1)).then(a.0.cmp(&b.0)));
    out.truncate(k);
    out.into_iter().map(|((i, id), (s, _))| (i, id, s)).collect()
}

#[cfg(test)]
mod tests {
    use super::fuse;

    #[test]
    fn fuse_adds_both_lists_and_breaks_ties_by_best_position() {
        let v = [(0, 1, 0.9), (0, 2, 0.8), (0, 3, 0.7)];
        let t = [(0, 3, 9.0), (1, 7, 5.0)];
        let f = fuse(&[(&v, 1.0), (&t, 1.0)], 60.0, 10);
        let ids: Vec<_> = f.iter().map(|x| (x.0, x.1)).collect();
        // 3 está en las dos. 2 y (1, 7) empatan, segundos de su lista:
        // desempata la base.
        assert_eq!(ids, [(0, 3), (0, 1), (0, 2), (1, 7)]);
        assert_eq!(f[0].2, 1.0 / 63.0 + 1.0 / 61.0);
        // Peso 0: la lista no cuenta, ni siquiera aporta candidatos.
        let f = fuse(&[(&v, 0.0), (&t, 1.0)], 60.0, 10);
        assert_eq!(f.iter().map(|x| x.1).collect::<Vec<_>>(), [3, 7]);
        // A igual posición, el peso decide.
        let f = fuse(&[(&v, 1.0), (&t, 2.0)], 60.0, 10);
        assert_eq!((f[0].1, f[1].1), (3, 7));
    }
}
