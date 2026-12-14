//! RaBitQ de 1 bit (Gao y Long, SIGMOD 2024), `diseno-vectorial.md` §4.1.
//!
//! ## Qué se guarda
//!
//! Para un vector `o` con residuo `r = o − c` respecto a su centroide `c`
//! (`c = 0` en el índice plano), y `r' = R·r` rotado:
//!
//! - un bit por coordenada: `b_i = [r'_i > 0]`;
//! - `rnorm = ‖r‖`;
//! - `ipo = ⟨ō, r/‖r‖⟩ = Σ|r'_i| / (√n · ‖r‖)`, donde `ō = Rᵀ x̄` y
//!   `x̄ = (2b − 1)/√n` es el vértice del hipercubo más alineado con `r'`.
//!
//! Formato: `[bits: n/8 bytes, palabras u64 LE][rnorm f32 LE][ipo f32 LE]`,
//! con `n = padded_dim(dim)`. Para D = 768, 104 bytes.
//!
//! ## Qué se estima
//!
//! Para una consulta `q` cualquiera (sin normalizar), con `q' = R·q`:
//!
//! ```text
//! ⟨r, q⟩ ≈ rnorm / ipo · ⟨x̄, q'⟩
//!        = rnorm / ipo · (2·S − T) / √n,   S = Σ_{b_i=1} q'_i,  T = Σ q'_i
//! ```
//!
//! que es el estimador de RaBitQ escalado por `‖r‖` (es lineal en `q`, así
//! que no hace falta normalizar la consulta). Con él:
//!
//! - producto escalar / coseno: `⟨o, q⟩ = ⟨r, q⟩ + ⟨c, q⟩`, rotando `q` una
//!   vez para toda la base;
//! - L2: `‖o − q‖² = ‖r‖² + ‖q − c‖² − 2⟨r, q − c⟩`, rotando `q − c` una vez
//!   por lista.
//!
//! ## Rápido y exacto
//!
//! [`Query::estimate`] cuantiza `q'` a 4 bits por coordenada y calcula `S`
//! con cuatro popcount por palabra: es el camino del escaneo.
//! [`Query::estimate_exact`] calcula `S` en `f32` coordenada a coordenada:
//! es la referencia contra la que se prueba el rápido.

use alloc::vec::Vec;

use wide::bytemuck::cast;
use wide::{f32x8, i16x8, i32x8, u16x16, u16x8, u8x16, u8x32};

use super::{check_vector, fmath, norm_sq_f64, Rotation};
use crate::{Error, Result};

/// Bits por coordenada de la consulta en el camino rápido. Cuatro es lo que
/// el artículo muestra suficiente: el error que añade queda muy por debajo
/// del del propio código de 1 bit.
pub const QUERY_BITS: usize = 4;

/// Constante de confianza por defecto de la cota de error (ε₀ del artículo).
///
/// La cota es, en la práctica, ε₀ desviaciones típicas del error del
/// estimador. **Con 1,9 se cumple en ~94 % de los pares vector-consulta**
/// (medido en `estimates_inner_products_within_the_bound`, igual en todas las
/// dimensiones), no en «casi todos». Es el valor del artículo para decidir
/// qué re-rankear, donde fallar la cota solo importa si el vector afectado
/// estaba en el verdadero top-k *y* el error va en la dirección que lo saca.
/// Quien necesite una cota más conservadora usa
/// [`Query::error_bound_eps`] con 3,0 (> 99,5 % medido).
pub const EPSILON0: f32 = 1.9;

/// Códigos por bloque del escaneo traspuesto ([`pack_block`]): los que caben
/// en un registro de 256 bits, un byte por código.
pub const BLOCK: usize = 32;

/// Añade a `out` los bits de hasta [`BLOCK`] códigos traspuestos, como los
/// lee [`Query::estimate_block`]: por cada byte `p` del código, 32 bytes con
/// el byte `p` de cada código. Los huecos de un bloque incompleto van a
/// cero. `codes` son [`Code::bit_bytes`], todos de `stride` bytes.
///
/// Es la disposición de FastScan (André, Kermarrec y Le Scouarnec, 2015;
/// la de `IndexIVFFastScan` de FAISS): con ella, el byte `p` de 32 códigos
/// es una sola carga de registro. Dentro de esos 32 bytes, el código `j`
/// de 0 a 15 va en el byte `2j` y el `16 + j` en el `2j + 1`: al leerlos
/// como 16 `u16`, las partes bajas son los códigos 0..15 en orden y las
/// altas los 16..31, y las sumas salen en orden sin barajar carriles.
pub fn pack_block(codes: &[&[u8]], stride: usize, out: &mut Vec<u8>) {
    let base = out.len();
    out.resize(base + stride * BLOCK, 0);
    for (j, code) in codes.iter().take(BLOCK).enumerate() {
        let at = if j < BLOCK / 2 { 2 * j } else { 2 * (j - BLOCK / 2) + 1 };
        for (p, &b) in code.iter().take(stride).enumerate() {
            out[base + p * BLOCK + at] = b;
        }
    }
}

/// `NIBBLE_BITS[k]`: 0xFF en las entradas `v` de una tabla de nibble con el
/// bit `k` de `v` a 1, repetidas en las dos mitades.
const NIBBLE_BITS: [u8x32; 4] = {
    let mut t = [[0u8; 32]; 4];
    let mut k = 0;
    while k < 4 {
        let mut v = 0;
        while v < 32 {
            if (v >> k) & 1 == 1 {
                t[k][v] = 0xFF;
            }
            v += 1;
        }
        k += 1;
    }
    [u8x32::new(t[0]), u8x32::new(t[1]), u8x32::new(t[2]), u8x32::new(t[3])]
};

/// Ocho carriles por registro, cuatro registros: un valor por código de un
/// bloque, en orden.
pub type Lanes = [f32x8; 4];

/// [`Factors`] de los códigos de un bloque, por columnas: lo que
/// [`Query::estimate_block`] y [`Query::bound_block`] cargan en registros.
/// Las posiciones de relleno van a cero (estimación y cota 0).
#[derive(Debug, Clone, Copy)]
pub struct BlockFactors {
    ones: Lanes,
    scale: Lanes,
    spread: Lanes,
    /// `rnorm²`, para L2.
    rnorm_sq: Lanes,
}

impl BlockFactors {
    /// Los factores de hasta [`BLOCK`] códigos, en orden.
    pub fn new(fs: &[Factors]) -> Self {
        let (mut ones, mut scale, mut spread, mut rnorm_sq) = ([0.0f32; BLOCK], [0.0f32; BLOCK], [0.0f32; BLOCK], [0.0f32; BLOCK]);
        for (i, f) in fs.iter().take(BLOCK).enumerate() {
            ones[i] = f.ones as f32;
            scale[i] = f.scale;
            spread[i] = f.spread;
            rnorm_sq[i] = f.rnorm * f.rnorm;
        }
        Self { ones: cast(ones), scale: cast(scale), spread: cast(spread), rnorm_sq: cast(rnorm_sq) }
    }
}

/// Longitud del código para una dimensión (sin rellenar).
pub const fn code_len(dim: usize) -> usize {
    super::padded_dim(dim) / 8 + 8
}

/// Codifica el residuo `r` (longitud `rot.dim()`).
pub fn encode(rot: &Rotation, residual: &[f32]) -> Result<Vec<u8>> {
    check_vector(residual, rot.dim())?;
    let rotated = rot.apply_vec(residual)?;
    let rnorm = fmath::sqrt_f64(norm_sq_f64(residual));
    Ok(encode_rotated(&rotated, rnorm))
}

/// Codifica un residuo **ya rotado** (longitud múltiplo de 64) cuya norma
/// antes de rotar es `rnorm`. Existe para poder probar el estimador con otra
/// rotación (la densa de referencia de `tests/quant.rs`) sin duplicarlo.
///
/// Si `rotated.len()` no es múltiplo de 64, las coordenadas sobrantes del
/// final se ignoran; `encode` nunca le pasa una longitud así.
pub fn encode_rotated(rotated: &[f32], rnorm: f64) -> Vec<u8> {
    let words = rotated.len() / 64;
    let n = words * 64;
    let mut out = Vec::with_capacity(words * 8 + 8);
    let mut sum_abs = 0.0f64;
    for chunk in rotated[..n].chunks(64) {
        let mut w = 0u64;
        for (b, &v) in chunk.iter().enumerate() {
            if v > 0.0 {
                w |= 1 << b;
            }
            sum_abs += f64::from(fmath::abs(v));
        }
        out.extend_from_slice(&w.to_le_bytes());
    }
    // Residuo nulo (el vector es su centroide): la estimación tiene que dar
    // cero, y con rnorm = 0 lo da para cualquier ipo. ipo = 1 evita dividir
    // por cero sin tratar el caso en el escaneo.
    let ipo = if rnorm > 0.0 && sum_abs > 0.0 {
        sum_abs / (fmath::sqrt_f64(n as f64) * rnorm)
    } else {
        1.0
    };
    out.extend_from_slice(&(rnorm as f32).to_le_bytes());
    out.extend_from_slice(&(ipo as f32).to_le_bytes());
    out
}

/// Vista de un código guardado, sin copiar los bits.
#[derive(Debug, Clone, Copy)]
pub struct Code<'a> {
    bits: &'a [[u8; 8]],
    pub rnorm: f32,
    pub ipo: f32,
}

impl<'a> Code<'a> {
    /// Interpreta `bytes` como el código de un vector de dimensión `dim`.
    pub fn parse(bytes: &'a [u8], dim: usize) -> Result<Self> {
        let expected = code_len(dim);
        if bytes.len() != expected {
            return Err(Error::CodeLength { expected: expected as u32, found: bytes.len() as u32 });
        }
        let (bits, tail) = bytes.split_at(expected - 8);
        let (bits, _) = bits.as_chunks::<8>();
        let (tail, _) = tail.as_chunks::<4>();
        let (rnorm, ipo) = match tail {
            [a, b] => (f32::from_le_bytes(*a), f32::from_le_bytes(*b)),
            _ => return Err(Error::CodeLength { expected: expected as u32, found: bytes.len() as u32 }),
        };
        Ok(Self { bits, rnorm, ipo })
    }

    fn word(&self, i: usize) -> u64 {
        u64::from_le_bytes(self.bits[i])
    }

    fn words(&self) -> usize {
        self.bits.len()
    }

    /// Los bits, como bytes: lo que guarda el índice en RAM para
    /// [`Query::estimate_scan`].
    pub fn bit_bytes(&self) -> &'a [u8] {
        self.bits.as_flattened()
    }

    /// Lo que el escaneo necesita de este código y no depende de la
    /// consulta. Calcularlo cuesta dos raíces y dos divisiones; se hace una
    /// vez por código al cargarlo, no una por consulta.
    pub fn factors(&self) -> Factors {
        let ones = (0..self.words()).map(|w| self.word(w).count_ones()).sum();
        if self.ipo.is_nan() || self.ipo <= 0.0 {
            // Lo mismo que devuelven `scale` y `error_bound_eps` en ese caso:
            // estimación 0 y cota infinita.
            return Factors {
                ones,
                rnorm: self.rnorm,
                scale: 0.0,
                spread: f32::INFINITY,
            };
        }
        let ipo = self.ipo.min(1.0);
        let spread = fmath::sqrt((1.0 - ipo * ipo) / (ipo * ipo));
        Factors {
            ones,
            rnorm: self.rnorm,
            scale: self.rnorm / self.ipo,
            spread: self.rnorm * spread,
        }
    }
}

/// Factores de un código precalculados para [`Query::estimate_scan`] y
/// [`Query::error_bound_scan`]. Salen de [`Code::factors`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Factors {
    /// Bits a 1 del código.
    ones: u32,
    rnorm: f32,
    /// `rnorm / ipo`, o 0 con un `ipo` no válido.
    scale: f32,
    /// `rnorm · √((1 − ipo²) / ipo²)`, o ∞ con un `ipo` no válido.
    spread: f32,
}

impl Factors {
    /// Bits a 1 del código.
    pub fn ones(&self) -> u32 {
        self.ones
    }

    /// `rnorm / ipo`, o 0 con un `ipo` no válido.
    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// Bytes de [`to_bytes`](Self::to_bytes).
    pub const LEN: usize = 16;

    /// `[ones u32][rnorm f32][scale f32][spread f32]`, LE: para guardar los
    /// factores ya calculados en vez de recalcularlos al cargar.
    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let mut out = [0u8; Self::LEN];
        out[..4].copy_from_slice(&self.ones.to_le_bytes());
        out[4..8].copy_from_slice(&self.rnorm.to_le_bytes());
        out[8..12].copy_from_slice(&self.scale.to_le_bytes());
        out[12..].copy_from_slice(&self.spread.to_le_bytes());
        out
    }

    pub fn from_bytes(b: &[u8; Self::LEN]) -> Self {
        let (w, _) = b.as_chunks::<4>();
        Self {
            ones: u32::from_le_bytes(w[0]),
            rnorm: f32::from_le_bytes(w[1]),
            scale: f32::from_le_bytes(w[2]),
            spread: f32::from_le_bytes(w[3]),
        }
    }
}

/// Consulta preparada para estimar contra códigos de una rotación dada.
///
/// Prepararla cuesta una rotación (O(n log n)) y es lo único que asigna
/// memoria; estimar contra cada código ya no asigna.
#[derive(Debug, Clone)]
pub struct Query {
    /// `q'`, la consulta rotada, para el camino exacto.
    rotated: Vec<f32>,
    /// `QUERY_BITS` planos de bits por palabra, intercalados:
    /// `planes[w * QUERY_BITS + j]` es el bit `j` de las 64 coordenadas de la
    /// palabra `w`.
    planes: Vec<u64>,
    /// Cuantización de `q'`: `q'_i ≈ lo + delta · u_i`, `u_i ∈ [0, 15]`.
    lo: f32,
    delta: f32,
    /// `T` de la consulta cuantizada.
    sum_quant: f32,
    /// `‖q‖`, para la cota de error.
    norm: f32,
    /// `‖q‖²`, para L2.
    norm_sq: f32,
    inv_sqrt_n: f32,
    /// `‖q‖ / √(n − 1)`, la parte de la cota que solo depende de la
    /// consulta; ∞ con n < 2.
    bound_q: f32,
    /// Tablas de [`weighted_block`](Self::weighted_block): dos por byte del
    /// código (nibble bajo y alto), de 16 entradas repetidas en 32 bytes.
    nib: Vec<u8x32>,
}

impl Query {
    /// Prepara `q` (longitud `rot.dim()`). Para L2 en IVF, `q` es `q − c`.
    pub fn new(rot: &Rotation, q: &[f32]) -> Result<Self> {
        check_vector(q, rot.dim())?;
        let rotated = rot.apply_vec(q)?;
        let norm_sq = norm_sq_f64(q);
        Ok(Self::from_rotated(rotated, norm_sq))
    }

    /// Prepara una consulta **ya rotada** cuya norma al cuadrado antes de
    /// rotar es `norm_sq`. Pareja de [`encode_rotated`].
    pub fn from_rotated(rotated: Vec<f32>, norm_sq: f64) -> Self {
        let n = (rotated.len() / 64) * 64;
        let (blocks, _) = rotated.as_chunks::<64>();
        let (mut lo, mut hi) = (f32x8::splat(f32::INFINITY), f32x8::splat(f32::NEG_INFINITY));
        for block in blocks {
            for v in cast::<[f32; 64], [f32x8; 8]>(*block) {
                lo = lo.fast_min(v);
                hi = hi.fast_max(v);
            }
        }
        let mut lo = lo.to_array().into_iter().fold(f32::INFINITY, f32::min);
        let mut hi = hi.to_array().into_iter().fold(f32::NEG_INFINITY, f32::max);
        if n == 0 {
            (lo, hi) = (0.0, 0.0);
        }
        let levels = ((1u32 << QUERY_BITS) - 1) as f32;
        let delta = (hi - lo) / levels;
        let inv = if delta > 0.0 { 1.0 / delta } else { 0.0 };
        let (lov, invv, half, top) = (f32x8::splat(lo), f32x8::splat(inv), f32x8::splat(0.5), i32x8::splat(levels as i32));
        let mut planes = Vec::with_capacity(blocks.len() * QUERY_BITS);
        let mut nib = Vec::with_capacity(blocks.len() * 16);
        let mut sum_u = 0u64;
        for block in blocks {
            // `v ≥ lo`, así que el redondeo de `fmath::round_i32` es siempre
            // la rama positiva. Un NaN (rango que no cabe en `f32`) trunca a
            // `i32::MIN` y acaba en 0, como con `as i32`.
            let wide = cast::<[f32; 64], [f32x8; 8]>(*block).map(|v| ((v - lov) * invv + half).fast_trunc_int().max(i32x8::ZERO).min(top));
            let mut us = [0u8; 64];
            for (out, w) in us.as_chunks_mut::<16>().0.iter_mut().zip(wide.as_chunks::<2>().0) {
                *out = u8x16::narrow_i16x8(i16x8::from_i32x8_saturate(w[0]), i16x8::from_i32x8_saturate(w[1])).to_array();
            }
            sum_u += us.iter().map(|&u| u32::from(u)).sum::<u32>() as u64;
            // Plano `j`: el bit `j` de cada byte, llevado al bit alto, que es
            // el que recoge `to_bitmask`.
            let halves: [u16x16; 2] = cast(us);
            for j in 0..QUERY_BITS {
                let [a, b]: [u8x32; 2] = cast(halves.map(|h| h << (7 - j as u32)));
                planes.push(u64::from(a.to_bitmask()) | u64::from(b.to_bitmask()) << 32);
            }
            // Para `weighted_block`, por cada byte `p` del código (bit `k`
            // del byte es la coordenada `8p + k`, en palabras u64 LE): la
            // tabla del nibble bajo (coordenadas 8p..8p+3) y la del alto
            // (8p+4..8p+7), repetidas en las dos mitades del registro porque
            // `pshufb` busca en cada mitad de 16 bytes por separado. La
            // entrada `v` es la suma de las coordenadas de los bits de `v`.
            for u16s in us.as_chunks::<16>().0 {
                let both: u8x32 = cast([*u16s; 2]);
                for g in 0..4u8 {
                    let pick = |k: u8| both.swizzle_half_relaxed(u8x32::splat(4 * g + k)) & NIBBLE_BITS[usize::from(k)];
                    nib.push((pick(0) + pick(1)) + (pick(2) + pick(3)));
                }
            }
        }
        let sum_quant = (f64::from(lo) * n as f64 + f64::from(delta) * sum_u as f64) as f32;
        let inv_sqrt_n = if n > 0 { 1.0 / fmath::sqrt(n as f32) } else { 0.0 };
        Self {
            rotated,
            planes,
            lo,
            delta,
            sum_quant,
            norm: fmath::sqrt_f64(norm_sq) as f32,
            norm_sq: norm_sq as f32,
            inv_sqrt_n,
            bound_q: if n < 2 {
                f32::INFINITY
            } else {
                (fmath::sqrt_f64(norm_sq) as f32) / fmath::sqrt((n - 1) as f32)
            },
            nib,
        }
    }

    /// [`estimate`](Self::estimate) para el escaneo: `bits` son los de
    /// [`Code::bit_bytes`] y `f` sus [`Code::factors`]. Da el mismo valor
    /// sin popcount ni divisiones: idéntico bit a bit salvo con un `ipo` no
    /// válido, donde puede dar −0 en vez de 0.
    pub fn estimate_scan(&self, bits: &[u8], f: &Factors) -> f32 {
        self.finish_scan(self.weighted(bits), f)
    }

    /// [`estimate_scan`](Self::estimate_scan) con solo los dos factores que
    /// usa, [`Factors::ones`] y [`Factors::scale`]: para quien los guarda
    /// junto a los bits en vez de guardar los [`Factors`] enteros. El mismo
    /// valor, bit a bit.
    pub fn estimate_parts(&self, bits: &[u8], ones: u32, scale: f32) -> f32 {
        let s = self.lo * ones as f32 + self.delta * self.weighted(bits) as f32;
        scale * (2.0 * s - self.sum_quant) * self.inv_sqrt_n
    }

    /// `Σ u_i` sobre los bits a 1 de `bits`, con un popcount por plano de
    /// la consulta, como [`estimate`](Self::estimate). Es el camino de uno
    /// en uno; el escaneo usa [`weighted_block`](Self::weighted_block).
    fn weighted(&self, bits: &[u8]) -> u32 {
        let mut weighted = 0u32;
        for (w, p) in bits.as_chunks::<8>().0.iter().zip(self.planes.as_chunks::<QUERY_BITS>().0) {
            let b = u64::from_le_bytes(*w);
            for (j, plane) in p.iter().enumerate() {
                weighted += (b & plane).count_ones() << j;
            }
        }
        weighted
    }

    /// [`weighted`](Self::weighted) de los [`BLOCK`] códigos de un bloque de
    /// [`pack_block`], a la vez, en orden. Por cada byte `p` del código, sus
    /// dos nibbles son índices en dos tablas de 16 entradas (`nib`), y una
    /// búsqueda en registro (`pshufb`) hace las 32 de golpe. Las sumas son
    /// enteras y las mismas que con popcount: el resultado es idéntico.
    ///
    /// Cada búsqueda da como mucho 4 · 15 = 60; las dos de un byte, 120, que
    /// cabe en `u8`, y las de dos bytes, 240. Se acumulan en `u16` (códigos
    /// 0..15 en la parte baja, 16..31 en la alta; ver [`pack_block`]) y se
    /// vuelcan a `i32` cada `FLUSH` bytes, antes de que puedan desbordar:
    /// 512 · 120 = 61.440 < 65.536.
    fn weighted_block(&self, block: &[u8]) -> [i32x8; 4] {
        const FLUSH: usize = 512;
        let mask = u8x32::splat(0x0F);
        let (rows, _) = block.as_chunks::<BLOCK>();
        let mut out = [i32x8::ZERO; 4];
        for (rows, tables) in rows.chunks(FLUSH).zip(self.nib.chunks(2 * FLUSH)) {
            let (mut first, mut second) = (u16x16::ZERO, u16x16::ZERO);
            let lookup = |row: &[u8; BLOCK], t: &[u8x32; 2]| {
                let v = u8x32::new(*row);
                let lo = v & mask;
                let hi = cast::<u16x16, u8x32>(cast::<u8x32, u16x16>(v) >> 4) & mask;
                t[0].swizzle_half_relaxed(lo) + t[1].swizzle_half_relaxed(hi)
            };
            // Dos bytes del código por vuelta: sus sumas (≤ 120 cada una)
            // caben juntas en `u8` (≤ 240), y se ensancha una vez por cada
            // dos. `stride` es múltiplo de 8, así que no sobra ninguno; el
            // resto suelto queda por si acaso.
            //
            // `first` suma el `u16` entero (parte baja + 256 · parte alta) y
            // `second` la parte alta sola; al final, la baja es `first −
            // 256 · second`, en aritmética módulo 2¹⁶, exacta porque la suma
            // verdadera de la parte baja no pasa de 65.535. Un `and` menos
            // por vuelta (el truco de FAISS).
            let (pairs, rest) = rows.as_chunks::<2>();
            let (tpairs, trest) = tables.as_chunks::<4>();
            for (rows, t) in pairs.iter().zip(tpairs) {
                let s: u16x16 = cast(lookup(&rows[0], &[t[0], t[1]]) + lookup(&rows[1], &[t[2], t[3]]));
                first += s;
                second += s >> 8;
            }
            for (row, t) in rest.iter().zip(trest.as_chunks::<2>().0) {
                let s: u16x16 = cast(lookup(row, t));
                first += s;
                second += s >> 8;
            }
            let first = first - (second << 8);
            let [a, b]: [u16x8; 2] = cast(first);
            let [c, d]: [u16x8; 2] = cast(second);
            for (o, h) in out.iter_mut().zip([a, b, c, d]) {
                *o += i32x8::from_u16x8(h);
            }
        }
        out
    }

    /// [`estimate_scan`](Self::estimate_scan) de un bloque de
    /// [`pack_block`]: el mismo valor, bit a bit, para cada código, en
    /// orden. Cada operación es la del camino de uno en uno, carril a
    /// carril, sin FMA.
    pub fn estimate_block(&self, block: &[u8], f: &BlockFactors) -> Lanes {
        self.finish_block(&self.weighted_block(block), f)
    }

    fn finish_block(&self, w: &[i32x8; 4], f: &BlockFactors) -> Lanes {
        let (lo, delta) = (f32x8::splat(self.lo), f32x8::splat(self.delta));
        let (sum_quant, inv_sqrt_n) = (f32x8::splat(self.sum_quant), f32x8::splat(self.inv_sqrt_n));
        let two = f32x8::splat(2.0);
        let mut out = [f32x8::ZERO; 4];
        for (i, o) in out.iter_mut().enumerate() {
            // `w` < 2²⁴ (D ≤ 65.536, 15 por coordenada): la conversión es
            // exacta, como `weighted as f32`.
            let s = lo * f.ones[i] + delta * f32x8::from_i32x8(w[i]);
            *o = f.scale[i] * (two * s - sum_quant) * inv_sqrt_n;
        }
        out
    }

    /// [`estimate_l2_scan`](Self::estimate_l2_scan) de un bloque, a partir
    /// de su [`estimate_block`](Self::estimate_block).
    pub fn l2_block(&self, est: &Lanes, f: &BlockFactors) -> Lanes {
        let (norm_sq, two) = (f32x8::splat(self.norm_sq), f32x8::splat(2.0));
        let mut out = [f32x8::ZERO; 4];
        for (i, o) in out.iter_mut().enumerate() {
            *o = (f.rnorm_sq[i] + norm_sq - two * est[i]).max(f32x8::ZERO);
        }
        out
    }

    /// `est + add − tilt · rnorm²` de un bloque: la puntuación a partir de
    /// la estimación del residuo, con consulta centrada o sin centrar
    /// (`tilt` = 0).
    pub fn shift_block(&self, est: &Lanes, f: &BlockFactors, add: f32x8, tilt: f32x8) -> Lanes {
        let mut out = [f32x8::ZERO; 4];
        for (i, o) in out.iter_mut().enumerate() {
            *o = est[i] + add - tilt * f.rnorm_sq[i];
        }
        out
    }

    /// [`error_bound_scan`](Self::error_bound_scan) de un bloque.
    pub fn bound_block(&self, f: &BlockFactors, eps: f32) -> Lanes {
        let inf = f32x8::splat(f32::INFINITY);
        if self.bound_q.is_infinite() {
            return [inf; 4];
        }
        let (bq, eps) = (f32x8::splat(self.bound_q), f32x8::splat(eps));
        let mut out = [f32x8::ZERO; 4];
        for (i, o) in out.iter_mut().enumerate() {
            let sp = f.spread[i];
            *o = sp.is_inf().select(inf, sp * bq * eps);
        }
        out
    }

    fn finish_scan(&self, weighted: u32, f: &Factors) -> f32 {
        let s = self.lo * f.ones as f32 + self.delta * weighted as f32;
        f.scale * (2.0 * s - self.sum_quant) * self.inv_sqrt_n
    }

    fn l2_from_estimate(&self, est: f32, f: &Factors) -> f32 {
        (f.rnorm * f.rnorm + self.norm_sq - 2.0 * est).max(0.0)
    }

    /// [`estimate_l2`](Self::estimate_l2) para el escaneo.
    pub fn estimate_l2_scan(&self, bits: &[u8], f: &Factors) -> f32 {
        self.l2_from_estimate(self.estimate_scan(bits, f), f)
    }

    /// [`error_bound_eps`](Self::error_bound_eps) para el escaneo, sin
    /// raíces ni divisiones. Puede diferir en el último bit: el producto se
    /// asocia de otra forma.
    pub fn error_bound_scan(&self, f: &Factors, eps: f32) -> f32 {
        if f.spread.is_infinite() || self.bound_q.is_infinite() {
            return f32::INFINITY;
        }
        f.spread * self.bound_q * eps
    }

    /// `‖q‖²` de la consulta tal como se preparó.
    pub fn norm_sq(&self) -> f32 {
        self.norm_sq
    }

    /// `q'`, la consulta rotada.
    pub fn rotated(&self) -> &[f32] {
        &self.rotated
    }

    /// `‖q‖ / √(n − 1)`, la parte de la cota que solo depende de la
    /// consulta; ∞ con n < 2.
    pub fn bound_q(&self) -> f32 {
        self.bound_q
    }

    /// Estimación rápida de `⟨r, q⟩` (popcount sobre la consulta de 4 bits).
    pub fn estimate(&self, code: &Code<'_>) -> f32 {
        let words = code.words().min(self.planes.len() / QUERY_BITS);
        let mut ones = 0u64;
        let mut weighted = 0u64;
        for w in 0..words {
            let b = code.word(w);
            ones += u64::from(b.count_ones());
            let p = &self.planes[w * QUERY_BITS..(w + 1) * QUERY_BITS];
            for (j, plane) in p.iter().enumerate() {
                weighted += u64::from((b & plane).count_ones()) << j;
            }
        }
        let s = self.lo * ones as f32 + self.delta * weighted as f32;
        self.scale(code, 2.0 * s - self.sum_quant)
    }

    /// Estimación de referencia de `⟨r, q⟩`, con `q'` en `f32`.
    pub fn estimate_exact(&self, code: &Code<'_>) -> f32 {
        let words = code.words().min(self.rotated.len() / 64);
        let mut s = 0.0f32;
        for w in 0..words {
            let b = code.word(w);
            for (i, &v) in self.rotated[w * 64..(w + 1) * 64].iter().enumerate() {
                if (b >> i) & 1 == 1 {
                    s += v;
                }
            }
        }
        let n = self.rotated.len() / 64 * 64;
        let sum = self.rotated[..n].iter().map(|&v| f64::from(v)).sum::<f64>() as f32;
        self.scale(code, 2.0 * s - sum)
    }

    fn scale(&self, code: &Code<'_>, two_s_minus_t: f32) -> f32 {
        if code.ipo.is_nan() || code.ipo <= 0.0 {
            return 0.0;
        }
        code.rnorm / code.ipo * two_s_minus_t * self.inv_sqrt_n
    }

    /// Distancia L2 al cuadrado estimada, `‖r‖² + ‖q‖² − 2⟨r, q⟩`, para una
    /// consulta preparada sobre `q − c`.
    pub fn estimate_l2(&self, code: &Code<'_>) -> f32 {
        (code.rnorm * code.rnorm + self.norm_sq - 2.0 * self.estimate(code)).max(0.0)
    }

    /// Semianchura de la cota de error de [`estimate_exact`](Self::estimate_exact)
    /// con ε₀ = [`EPSILON0`]: `|estimación − ⟨r, q⟩| ≤` esto en ~94 % de los
    /// pares (ver [`EPSILON0`]).
    pub fn error_bound(&self, code: &Code<'_>) -> f32 {
        self.error_bound_eps(code, EPSILON0)
    }

    /// La cota del artículo con ε₀ = `eps`:
    /// `√((1 − ipo²) / ipo²) · ε₀ / √(n − 1)`, escalada por `‖r‖·‖q‖` porque
    /// aquí ni el residuo ni la consulta van normalizados. Sirve para decidir
    /// cuántos candidatos re-rankear sin perder el verdadero top-k.
    pub fn error_bound_eps(&self, code: &Code<'_>, eps: f32) -> f32 {
        let n = self.rotated.len() / 64 * 64;
        if n < 2 || code.ipo.is_nan() || code.ipo <= 0.0 {
            return f32::INFINITY;
        }
        let ipo = code.ipo.min(1.0);
        let spread = fmath::sqrt((1.0 - ipo * ipo) / (ipo * ipo));
        code.rnorm * self.norm * spread * eps / fmath::sqrt((n - 1) as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quant::dot;
    use crate::quant::rng::SplitMix64;
    use alloc::vec;

    fn gaussianish(dim: usize, r: &mut SplitMix64) -> Vec<f32> {
        // Suma de cuatro uniformes: aproximadamente normal y sin `ln`/`cos`,
        // que no están en `core`.
        (0..dim)
            .map(|_| {
                (0..4).map(|_| (r.next_u64() >> 40) as f32 / (1u64 << 24) as f32).sum::<f32>() - 2.0
            })
            .collect()
    }

    /// Los planos, las tablas y los límites de la consulta, que se calculan
    /// con SIMD, son los de la definición coordenada a coordenada.
    #[test]
    fn the_query_tables_match_the_scalar_definition() {
        let mut r = SplitMix64::new(11);
        for n in [0usize, 64, 128, 384, 768, 1536] {
            for case in 0..4 {
                let v: Vec<f32> = match case {
                    0 => vec![0.0; n],
                    1 => vec![-3.5; n],
                    _ => gaussianish(n, &mut r),
                };
                let q = Query::from_rotated(v.clone(), norm_sq_f64(&v));
                let (mut lo, mut hi) = v.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(l, h), &x| (l.min(x), h.max(x)));
                if n == 0 {
                    (lo, hi) = (0.0, 0.0);
                }
                let delta = (hi - lo) / 15.0;
                let inv = if delta > 0.0 { 1.0 / delta } else { 0.0 };
                assert_eq!((q.lo, q.delta), (lo, delta));
                let us: Vec<u8> = v.iter().map(|&x| fmath::round_i32((x - lo) * inv).clamp(0, 15) as u8).collect();
                assert_eq!((q.planes.len(), q.nib.len()), (n / 64 * QUERY_BITS, n / 4));
                for (i, &u) in us.iter().enumerate() {
                    let got = (0..QUERY_BITS).fold(0u8, |a, j| a | (((q.planes[i / 64 * QUERY_BITS + j] >> (i % 64)) & 1) as u8) << j);
                    assert_eq!(got, u, "n={n} coordenada {i}");
                }
                for (u4, t) in us.chunks(4).zip(&q.nib) {
                    for (e, &x) in t.to_array().iter().enumerate() {
                        let want: u8 = (0..4).filter(|k| (e >> k) & 1 == 1).map(|k| u4[k]).sum();
                        assert_eq!(x, want, "n={n} entrada {e}");
                    }
                }
            }
        }
    }

    /// `estimate_block`, `l2_block` y `bound_block` dan, bit a bit, lo mismo
    /// que una llamada suelta por código, en cualquier posición del bloque y con
    /// bloques incompletos: un código traspuesto al sitio equivocado, o los
    /// pares y los impares cruzados, darían otro valor en alguna posición.
    /// D = 8.192 pasa del volcado de los acumuladores de 16 bits (512 bytes
    /// de código), con una consulta cuantizada casi entera a 15 para que las sumas
    /// sean las máximas posibles.
    #[test]
    fn the_block_scan_matches_single_scans() {
        for dim in [1usize, 63, 64, 100, 384, 768, 1024, 8192] {
            let rot = Rotation::new(dim, 0x4C0D).unwrap();
            let mut r = SplitMix64::new(dim as u64 ^ 0x44);
            let mut codes: Vec<Vec<u8>> = (0..44)
                .map(|_| encode(&rot, &gaussianish(dim, &mut r)).unwrap())
                .collect();
            let mut bad = codes[0].clone();
            let at = bad.len() - 4;
            bad[at..].copy_from_slice(&f32::NAN.to_le_bytes());
            codes.push(bad);
            let n = crate::quant::padded_dim(dim);
            let mut ones = vec![0u8; n / 8 + 8];
            ones[..n / 8].fill(0xFF);
            ones[n / 8..n / 8 + 4].copy_from_slice(&1.0f32.to_le_bytes());
            ones[n / 8 + 4..].copy_from_slice(&0.5f32.to_le_bytes());
            codes.push(ones);
            let parsed: Vec<Code<'_>> = codes.iter().map(|b| Code::parse(b, dim).unwrap()).collect();
            let factors: Vec<Factors> = parsed.iter().map(Code::factors).collect();
            let stride = n / 8;
            let queries = [Query::new(&rot, &gaussianish(dim, &mut r)).unwrap(), {
                let mut v = vec![1.0f32; n];
                v[0] = 0.0;
                Query::from_rotated(v, (n - 1) as f64)
            }];
            for q in &queries {
                for start in (0..parsed.len()).step_by(BLOCK) {
                    let end = (start + BLOCK).min(parsed.len());
                    let bits: Vec<&[u8]> = parsed[start..end].iter().map(Code::bit_bytes).collect();
                    let mut block = Vec::new();
                    pack_block(&bits, stride, &mut block);
                    let fs = &factors[start..end];
                    let bf = BlockFactors::new(fs);
                    let raw = q.estimate_block(&block, &bf);
                    let ip: [f32; BLOCK] = cast(raw);
                    let l2: [f32; BLOCK] = cast(q.l2_block(&raw, &bf));
                    let bound: [f32; BLOCK] = cast(q.bound_block(&bf, 3.0));
                    for i in 0..end - start {
                        let one = q.estimate_scan(bits[i], &fs[i]);
                        assert_eq!(ip[i].to_bits(), one.to_bits(), "D={dim}, código {}", start + i);
                        let one = q.estimate_l2_scan(bits[i], &fs[i]);
                        assert_eq!(l2[i].to_bits(), one.to_bits(), "D={dim}, código {}", start + i);
                        let one = q.error_bound_scan(&fs[i], 3.0);
                        assert_eq!(bound[i].to_bits(), one.to_bits(), "D={dim}, código {}", start + i);
                    }
                }
            }
        }
    }


    #[test]
    fn code_length_and_layout() {
        assert_eq!(code_len(768), 104);
        assert_eq!(code_len(384), 56);
        assert_eq!(code_len(1), 16);
        let rot = Rotation::new(100, 5).unwrap();
        let code = encode(&rot, &vec![1.0; 100]).unwrap();
        assert_eq!(code.len(), code_len(100));
        let c = Code::parse(&code, 100).unwrap();
        assert!((c.rnorm - 10.0).abs() < 1e-5);
        assert!(c.ipo > 0.0 && c.ipo <= 1.0);
    }

    #[test]
    fn parse_rejects_wrong_lengths() {
        let bytes = vec![0u8; 103];
        assert_eq!(
            Code::parse(&bytes, 768).unwrap_err(),
            Error::CodeLength { expected: 104, found: 103 }
        );
    }

    /// El camino del escaneo (tabla y factores precalculados) da la misma
    /// estimación que `estimate` y la misma cota salvo el último bit, en varias dimensiones y con residuos nulos y códigos de
    /// `ipo` no válido.
    #[test]
    fn the_scan_path_matches_estimate_and_bound() {
        for dim in [1usize, 63, 64, 100, 384, 768, 1024] {
            let rot = Rotation::new(dim, 0x5CA7).unwrap();
            let mut r = SplitMix64::new(dim as u64);
            let mut codes: Vec<Vec<u8>> = (0..60)
                .map(|_| encode(&rot, &gaussianish(dim, &mut r)).unwrap())
                .collect();
            codes.push(encode(&rot, &vec![0.0; dim]).unwrap());
            for ipo in [0.0f32, -1.0, f32::NAN] {
                let mut c = codes[0].clone();
                let at = c.len() - 4;
                c[at..].copy_from_slice(&ipo.to_le_bytes());
                codes.push(c);
            }
            for _ in 0..5 {
                let q = Query::new(&rot, &gaussianish(dim, &mut r)).unwrap();
                for bytes in &codes {
                    let c = Code::parse(bytes, dim).unwrap();
                    let f = c.factors();
                    // Por valor: con un `ipo` no válido uno da 0 y otro −0.
                    // Fuera de los ceros, `==` entre f32 es igualdad de bits.
                    assert_eq!(
                        q.estimate_scan(c.bit_bytes(), &f),
                        q.estimate(&c),
                        "D={dim}"
                    );
                    assert_eq!(
                        q.estimate_l2_scan(c.bit_bytes(), &f),
                        q.estimate_l2(&c),
                        "D={dim}"
                    );
                    let (a, b) = (q.error_bound_scan(&f, 3.0), q.error_bound_eps(&c, 3.0));
                    if b.is_infinite() {
                        assert!(a.is_infinite(), "D={dim}: {a} frente a {b}");
                    } else {
                        assert!((a - b).abs() <= b.abs() * 1e-6, "D={dim}: {a} frente a {b}");
                    }
                }
            }
        }
    }

    #[test]
    fn zero_residual_estimates_zero() {
        let rot = Rotation::new(64, 1).unwrap();
        let code = encode(&rot, &vec![0.0; 64]).unwrap();
        let c = Code::parse(&code, 64).unwrap();
        let q = Query::new(&rot, &vec![1.0; 64]).unwrap();
        assert_eq!(q.estimate(&c), 0.0);
        assert_eq!(q.estimate_exact(&c), 0.0);
    }

    /// El estimador recupera el producto escalar con error acotado, y el
    /// camino rápido no se aleja del exacto más de una fracción de la cota.
    #[test]
    fn estimates_inner_products_within_the_bound() {
        let dim = 384;
        let rot = Rotation::new(dim, 0xABCD).unwrap();
        let mut r = SplitMix64::new(11);
        let data: Vec<Vec<f32>> = (0..200).map(|_| gaussianish(dim, &mut r)).collect();
        let codes: Vec<Vec<u8>> = data.iter().map(|v| encode(&rot, v).unwrap()).collect();
        let mut inside = 0usize;
        let mut inside_wide = 0usize;
        let mut total = 0usize;
        let mut fast_gap = 0.0f64;
        let mut bound_sum = 0.0f64;
        for _ in 0..20 {
            let qv = gaussianish(dim, &mut r);
            let q = Query::new(&rot, &qv).unwrap();
            for (v, code) in data.iter().zip(&codes) {
                let c = Code::parse(code, dim).unwrap();
                let truth = dot(v, &qv);
                let exact = q.estimate_exact(&c);
                let bound = q.error_bound(&c);
                if (exact - truth).abs() <= bound {
                    inside += 1;
                }
                if (exact - truth).abs() <= q.error_bound_eps(&c, 3.0) {
                    inside_wide += 1;
                }
                fast_gap += f64::from((q.estimate(&c) - exact).abs());
                bound_sum += f64::from(bound);
                total += 1;
            }
        }
        // ε₀ = 1,9 ≈ 1,9 desviaciones típicas: ~94 %. Si esto sube a ~100 %
        // la cota se ha vuelto inútilmente ancha; si baja, el estimador o la
        // rotación se han estropeado.
        let coverage = inside as f64 / total as f64;
        assert!((0.91..=0.97).contains(&coverage), "cobertura con ε₀=1,9: {coverage}");
        let wide = inside_wide as f64 / total as f64;
        assert!(wide >= 0.995, "cobertura con ε₀=3: {wide}");
        // El camino de 4 bits añade un error medio de menos de un 25 % de
        // la cota media.
        assert!(fast_gap / bound_sum < 0.25, "rápido vs exacto: {}", fast_gap / bound_sum);
    }

    #[test]
    fn l2_estimate_is_close() {
        let dim = 768;
        let rot = Rotation::new(dim, 3).unwrap();
        let mut r = SplitMix64::new(4);
        let v = gaussianish(dim, &mut r);
        let qv = gaussianish(dim, &mut r);
        let c = encode(&rot, &v).unwrap();
        let q = Query::new(&rot, &qv).unwrap();
        let truth: f32 = v.iter().zip(&qv).map(|(a, b)| (a - b) * (a - b)).sum();
        let est = q.estimate_l2(&Code::parse(&c, dim).unwrap());
        assert!((est - truth).abs() / truth < 0.1, "{est} vs {truth}");
    }

    #[test]
    fn query_rejects_bad_input() {
        let rot = Rotation::new(8, 1).unwrap();
        assert_eq!(
            Query::new(&rot, &[0.0; 7]).unwrap_err(),
            Error::DimensionMismatch { expected: 8, found: 7 }
        );
        assert_eq!(encode(&rot, &[f32::NAN; 8]).unwrap_err(), Error::NonFiniteVector);
    }
}
