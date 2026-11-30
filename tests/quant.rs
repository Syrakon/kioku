//! Fase 1 de `docs/diseno-vectorial.md`: la cuantización vista desde fuera.
//!
//! Tres cosas que las pruebas unitarias de `src/quant/` no cubren:
//!
//! 1. **El criterio de salida de la fase**: el error de RaBitQ con la
//!    rotación estructurada no empeora más de un 10 % frente a una rotación
//!    densa de referencia (Gram-Schmidt sobre una matriz gaussiana). Se mide
//!    con datos **anisótropos** —varianza que decae por coordenada y media
//!    distinta de cero, como los embeddings reales—, porque con datos
//!    gaussianos isótropos cualquier rotación, incluso ninguna, sale bien.
//! 2. **Propiedades sobre dimensiones arbitrarias** (1..=4096): ortogonalidad
//!    de la rotación, longitudes de código, finitud de las estimaciones.
//! 3. **Vectores dorados**: los bytes de un código y de un int8 para una
//!    entrada fija. Esos bytes se guardan en disco; si cambian, las bases ya
//!    creadas dejan de corresponderse con las consultas.

use kioku::quant::rabitq::{self, Code, Query};
use kioku::quant::{dot, int8, Rotation};
use proptest::prelude::*;

/// Generador lineal congruente con Box-Muller: determinista, sin
/// dependencias. `std` sí está aquí (`ln`, `cos`), a diferencia de
/// `src/quant/`.
struct Gen(u64);

impl Gen {
    fn uniform(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }

    fn normal(&mut self) -> f64 {
        let (u1, u2) = (self.uniform(), self.uniform());
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }

    /// Vector «tipo embedding»: varianza decreciente por coordenada y un
    /// desplazamiento común. Sin rotar, casi toda la energía está en las
    /// primeras coordenadas y el signo de las últimas es ruido.
    fn anisotropic(&mut self, dim: usize) -> Vec<f32> {
        (0..dim).map(|i| (0.3 + self.normal() / (1.0 + i as f64 / 8.0)) as f32).collect()
    }
}

/// Rotación densa de referencia: Gram-Schmidt modificado sobre una matriz
/// gaussiana, en `f64`. Filas ortonormales.
fn dense_rotation(dim: usize, g: &mut Gen) -> Vec<Vec<f64>> {
    let mut m: Vec<Vec<f64>> = (0..dim).map(|_| (0..dim).map(|_| g.normal()).collect()).collect();
    for i in 0..dim {
        for j in 0..i {
            let p: f64 = m[i].iter().zip(&m[j]).map(|(a, b)| a * b).sum();
            let (head, tail) = m.split_at_mut(i);
            for (x, y) in tail[0].iter_mut().zip(&head[j]) {
                *x -= p * y;
            }
        }
        let n = m[i].iter().map(|x| x * x).sum::<f64>().sqrt();
        for x in m[i].iter_mut() {
            *x /= n;
        }
    }
    m
}

fn apply_dense(m: &[Vec<f64>], v: &[f32]) -> Vec<f32> {
    m.iter().map(|row| row.iter().zip(v).map(|(a, &b)| a * f64::from(b)).sum::<f64>() as f32).collect()
}

fn norm_sq(v: &[f32]) -> f64 {
    v.iter().map(|&x| f64::from(x) * f64::from(x)).sum()
}

/// Error medio de la estimación normalizado por `‖r‖·‖q‖`, con la rotación
/// que decida `rotate`. Dimensión múltiplo de 64 (sin relleno), para que la
/// rotación densa y la estructurada trabajen en el mismo espacio.
fn mean_error(
    data: &[Vec<f32>],
    queries: &[Vec<f32>],
    rotate: &dyn Fn(&[f32]) -> Vec<f32>,
) -> f64 {
    let codes: Vec<Vec<u8>> =
        data.iter().map(|v| rabitq::encode_rotated(&rotate(v), norm_sq(v).sqrt())).collect();
    let dim = data[0].len();
    let mut total = 0.0;
    let mut n = 0usize;
    for qv in queries {
        let q = Query::from_rotated(rotate(qv), norm_sq(qv));
        let qn = norm_sq(qv).sqrt();
        for (v, code) in data.iter().zip(&codes) {
            let c = Code::parse(code, dim).unwrap();
            let err = f64::from(q.estimate_exact(&c) - dot(v, qv)).abs();
            total += err / (norm_sq(v).sqrt() * qn);
            n += 1;
        }
    }
    total / n as f64
}

/// Criterio de salida de la fase 1. 384 = 256 + 128 y 768 = 512 + 256 son
/// los casos que no son potencia de dos, donde la mezcla de Kac tiene que
/// hacer su trabajo; 256 es el control.
#[test]
fn structured_rotation_is_within_ten_percent_of_a_dense_one() {
    for dim in [256usize, 384, 768] {
        let mut g = Gen(dim as u64);
        let data: Vec<Vec<f32>> = (0..200).map(|_| g.anisotropic(dim)).collect();
        let queries: Vec<Vec<f32>> = (0..20).map(|_| g.anisotropic(dim)).collect();

        let dense = dense_rotation(dim, &mut g);
        let structured = Rotation::new(dim, 0x5EED ^ dim as u64).unwrap();

        let e_dense = mean_error(&data, &queries, &|v| apply_dense(&dense, v));
        let e_struct = mean_error(&data, &queries, &|v| structured.apply_vec(v).unwrap());
        let e_none = mean_error(&data, &queries, &|v| v.to_vec());

        println!("dim={dim}: densa {e_dense:.5}, estructurada {e_struct:.5}, sin rotar {e_none:.5}");
        assert!(
            e_struct <= 1.10 * e_dense,
            "dim={dim}: estructurada {e_struct:.5} > 1,10 × densa {e_dense:.5}"
        );
        // Y la rotación tiene que servir de algo con estos datos: si no rotar
        // diera lo mismo, la prueba no estaría midiendo la rotación.
        assert!(e_none > 1.5 * e_dense, "dim={dim}: sin rotar {e_none:.5} vs densa {e_dense:.5}");
    }
}

/// Re-rank int8 **sobre el vector rotado**, que es como se guarda
/// (`diseno-vectorial.md` §4.2): la rotación reparte las coordenadas
/// extremas y la escala por vector deja de estar dictada por unas pocas.
/// Medido con estos datos, 200 consultas: recall@10 0,966 cuantizando sin
/// rotar, 0,981 rotando. La consulta ya viene rotada de la fase RaBitQ, así
/// que la mejora no cuesta nada.
///
/// El int8 no da recall 1,0 y no se le pide: lo que pierde son casi empates.
/// Lo que se exige es que ningún resultado devuelto esté apreciablemente
/// peor que el verdadero décimo.
#[test]
fn rotated_int8_rerank_keeps_the_top_ten_up_to_near_ties() {
    let dim = 768;
    let mut g = Gen(77);
    let rot = Rotation::new(dim, 5).unwrap();
    let data: Vec<Vec<f32>> = (0..2000).map(|_| g.anisotropic(dim)).collect();
    let stored: Vec<Vec<u8>> =
        data.iter().map(|v| int8::encode(&rot.apply_vec(v).unwrap(), dim).unwrap()).collect();
    let queries = 200;
    let mut overlap = 0usize;
    let mut worst_loss = 0.0f64;
    for _ in 0..queries {
        let q = g.anisotropic(dim);
        let rq = rot.apply_vec(&q).unwrap();
        let exact_score: Vec<f32> = data.iter().map(|v| dot(v, &q)).collect();
        let top = |score: &dyn Fn(usize) -> f32| {
            let mut idx: Vec<usize> = (0..data.len()).collect();
            idx.sort_by(|&a, &b| score(b).total_cmp(&score(a)));
            idx.truncate(10);
            idx
        };
        let exact = top(&|i| exact_score[i]);
        let approx = top(&|i| int8::Int8::parse(&stored[i], dim).unwrap().dot(&rq));
        overlap += exact.iter().filter(|i| approx.contains(i)).count();
        // Pérdida: cuánto peor que el verdadero décimo es el peor devuelto,
        // relativo a la separación entre el primero y el décimo.
        let tenth = exact_score[exact[9]];
        let spread = f64::from(exact_score[exact[0]] - tenth).max(1e-6);
        let worst = approx.iter().map(|&i| exact_score[i]).fold(f32::INFINITY, f32::min);
        worst_loss = worst_loss.max(f64::from(tenth - worst) / spread);
    }
    let recall = overlap as f64 / (10 * queries) as f64;
    println!("recall@10 int8 rotado: {recall}, peor pérdida relativa: {worst_loss:.4}");
    // Medido: recall 0,981, peor pérdida 0,073 (el peor devuelto queda un
    // 7,3 % del rango top-1..top-10 por debajo del verdadero décimo, en la
    // peor de 200 consultas). Los límites son guardianes de regresión con
    // margen sobre esa medida, no objetivos: la fase 4 los repite con
    // embeddings reales.
    assert!(recall >= 0.975, "recall@10 del int8 rotado {recall}");
    assert!(worst_loss <= 0.10, "un devuelto queda {worst_loss:.4} del rango top-10 por debajo del décimo");
}

/// Bytes fijos para una entrada fija. **Si esta prueba falla, el cambio
/// rompe todas las bases existentes**: no se actualizan los valores sin
/// una migración de formato.
#[test]
fn golden_bytes_are_frozen() {
    let v: Vec<f32> = (0..10).map(|i| (i as f32 - 4.5) / 3.0).collect();
    let rot = Rotation::new(10, 42).unwrap();

    let code = rabitq::encode(&rot, &v).unwrap();
    assert_eq!(code, GOLDEN_RABITQ, "código RaBitQ: {code:02x?}");

    let iv = int8::encode(&v, 10).unwrap();
    assert_eq!(iv, GOLDEN_INT8, "int8: {iv:02x?}");

    let rotated = rot.apply_vec(&v).unwrap();
    let fingerprint = rotated.iter().fold(0u64, |h, x| h.rotate_left(5) ^ u64::from(x.to_bits()));
    assert_eq!(fingerprint, GOLDEN_ROTATION, "huella de la rotación: {fingerprint:#x}");
}

const GOLDEN_RABITQ: &[u8] = &[
    0xc6, 0x47, 0x8e, 0x6a, 0x73, 0xaa, 0x0d, 0x35, 0x06, 0xc5, 0x41, 0x40, 0x56, 0xe1, 0x4d, 0x3f,
];
const GOLDEN_INT8: &[u8] = &[0x06, 0x83, 0x41, 0x3c, 0x81, 0x9d, 0xb9, 0xd6, 0xf2, 0x0e, 0x2a, 0x47, 0x63, 0x7f];
const GOLDEN_ROTATION: u64 = 0xe2e6_cdc6_da34_f854;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn rotation_is_orthogonal_for_any_dimension(dim in 1usize..=4096, seed: u64, salt: u64) {
        let rot = Rotation::new(dim, seed).unwrap();
        let mut g = Gen(salt);
        let a: Vec<f32> = (0..dim).map(|_| g.normal() as f32).collect();
        let b: Vec<f32> = (0..dim).map(|_| g.normal() as f32).collect();
        let (ra, rb) = (rot.apply_vec(&a).unwrap(), rot.apply_vec(&b).unwrap());
        prop_assert_eq!(ra.len(), kioku::quant::padded_dim(dim));
        let scale = norm_sq(&a).max(1.0);
        prop_assert!((norm_sq(&ra) - norm_sq(&a)).abs() <= 1e-4 * scale);
        prop_assert!((f64::from(dot(&ra, &rb)) - f64::from(dot(&a, &b))).abs() <= 1e-4 * scale);
    }

    #[test]
    fn codes_have_the_declared_length_and_finite_estimates(dim in 1usize..=4096, seed: u64, salt: u64) {
        let rot = Rotation::new(dim, seed).unwrap();
        let mut g = Gen(salt);
        let v: Vec<f32> = (0..dim).map(|_| g.normal() as f32).collect();
        let qv: Vec<f32> = (0..dim).map(|_| g.normal() as f32).collect();

        let code = rabitq::encode(&rot, &v).unwrap();
        prop_assert_eq!(code.len(), rabitq::code_len(dim));
        let c = Code::parse(&code, dim).unwrap();
        let q = Query::new(&rot, &qv).unwrap();
        prop_assert!(q.estimate(&c).is_finite());
        prop_assert!(q.estimate_exact(&c).is_finite());
        prop_assert!(q.error_bound(&c).is_finite());

        let iv = int8::encode(&v, dim).unwrap();
        prop_assert_eq!(iv.len(), int8::encoded_len(dim));
        let parsed = int8::Int8::parse(&iv, dim).unwrap();
        let mut dec = vec![0.0f32; dim];
        parsed.decode(&mut dec).unwrap();
        for (x, y) in v.iter().zip(&dec) {
            prop_assert!((x - y).abs() <= parsed.scale * 0.5 + 1e-6);
        }
    }
}
