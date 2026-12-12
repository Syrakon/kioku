//! Línea sin pérdida: float32 exactos, bit a bit.
//!
//! Para cada dimensión `d`, en orden:
//! 1. Se predice `p` con una regresión lineal sobre las dimensiones
//!    anteriores, ya conocidas por el decodificador. Sale de la factorización
//!    de Cholesky de la covarianza. Sin predicción, `p` es la media.
//! 2. Se codifica el exponente `e` de `x` en un contexto formado por el
//!    exponente de `p`, su medio binade y la escala del error de predicción
//!    de `d`.
//! 3. Se codifica el signo, en un contexto con el signo de `p` y la distancia
//!    entre exponentes.
//! 4. Conocidos `e` y el signo, `x` es uno de los 2^23 valores de su binade.
//!    Se predice la mantisa `pm` llevando `p` a ese binade y se codifica la
//!    distancia plegada: alterna arriba y abajo de `pm` mientras quepa a los
//!    dos lados, y sigue por el lado que tenga sitio. Primero va su longitud
//!    en bits, luego los bits altos con modelo y el resto tal cual.
//!
//! Los ceros, los subnormales, los infinitos y los NaN van por un camino
//! aparte: signo y mantisa tal cual.
//!
//! Con una aproximación previa de `x` ([`crate::capas`]), todo va sobre ella: la
//! media y la regresión son las del error que deja la aproximación.
//!
//! Codificador y decodificador tienen que predecir lo mismo en cualquier
//! máquina, así que de aquí solo salen operaciones exactas o con el redondeo
//! de IEEE 754: nada de `log2` ni `powi`, y ningún NaN entra en la predicción.
//!
//! Las probabilidades son fijas y se entrenan con los datos. Cada vector se
//! codifica solo, precedido por su longitud en LEB128.

use crate::bf16::{a_bf16, de_bf16};
use crate::disco::Tipo;
use crate::medida::punto;
use crate::pca::covarianza;
use crate::rango::{Codificador, Decodificador, prob};
use crate::{Codec, Error, filas, longitud};

const MANT: u64 = 1 << 23;
const ALTO: u32 = 3;
/// Cubos de `|p| / σ` ([`SinPerdida::cubo_q`]).
const CUBOS_Q: usize = 32;
/// El exponente va relativo al de σ, desplazado; `ESCAPE` lo manda tal cual.
const DESP_E: i32 = 40;
const ESCAPE: u32 = 63;
const CTX_E: usize = CUBOS_Q * 4;
const CTX_S: usize = 2 * CUBOS_Q * 16;
const CTX_L: usize = 16 * 4 * 2;
const LONGITUDES: usize = 24;
const OFF_E: usize = 0;
const OFF_S: usize = OFF_E + CTX_E * 64;
const OFF_L: usize = OFF_S + CTX_S * 2;
const OFF_A: usize = OFF_L + CTX_L * 32;
const NODOS: usize = OFF_A + CTX_L * LONGITUDES * (1 << ALTO);

pub struct SinPerdida {
    dim: usize,
    prediccion: bool,
    media: Vec<f32>,
    /// Desviación del error de predicción de cada dimensión.
    sigma: Vec<f32>,
    /// Pesos de la regresión, triángulo inferior por filas: la fila `d` tiene
    /// `d` pesos. Vacío sin predicción. Redondeados a bf16 al entrenar, que es
    /// como van en el modelo: la mitad de disco, y el códec sigue sin pérdida
    /// porque los dos lados predicen con los mismos pesos.
    pesos: Vec<f32>,
    probs: Vec<u16>,
}

trait Canal {
    fn bit(&mut self, nodo: usize, b: bool);
    fn directos(&mut self, v: u64, n: u32);
}

struct Cuenta<'a>(&'a mut [[u32; 2]]);
impl Canal for Cuenta<'_> {
    fn bit(&mut self, nodo: usize, b: bool) { self.0[nodo][b as usize] += 1; }
    fn directos(&mut self, _: u64, _: u32) {}
}

struct Escribe<'a, 'b> { c: Codificador<'a>, p: &'b [u16] }
impl Canal for Escribe<'_, '_> {
    fn bit(&mut self, nodo: usize, b: bool) { self.c.bit(self.p[nodo], b); }
    fn directos(&mut self, v: u64, n: u32) { self.c.directos(v, n); }
}

fn arbol<C: Canal>(c: &mut C, base: usize, v: u32, n: u32) {
    let mut nodo = 1;
    for i in (0..n).rev() {
        let b = (v >> i) & 1 == 1;
        c.bit(base + nodo, b);
        nodo = 2 * nodo + b as usize;
    }
}

fn lee_arbol(d: &mut Decodificador<'_>, p: &[u16], base: usize, n: u32) -> u32 {
    let mut nodo = 1usize;
    for _ in 0..n { nodo = 2 * nodo + d.bit(p[base + nodo]) as usize; }
    (nodo - (1 << n)) as u32
}

#[inline]
fn exponente(x: f32) -> i32 { ((x.to_bits() >> 23) & 0xff) as i32 }

/// Mantisa predicha para un `x` de exponente `e` y del signo de `p`: `p`
/// llevado al binade de `x` y recortado a él. Escalado por potencias de dos
/// en f64, exacto.
#[inline]
fn mant_pred(p: f32, e: i32, mismo_signo: bool) -> u64 {
    if !mismo_signo { return 0; }
    let t = (p.abs() as f64 * f64::from_bits(((1023 + 150 - e) as u64) << 52)).round() - MANT as f64;
    t.clamp(0.0, (MANT - 1) as f64) as u64
}

/// Distancia plegada de `m` a `pm` en `[0, MANT)`: biyectiva en ese rango.
#[inline]
fn pliega(m: u64, pm: u64) -> u64 {
    let d = pm.min(MANT - 1 - pm);
    let r = m as i64 - pm as i64;
    if r.unsigned_abs() <= d { ((r << 1) ^ (r >> 63)) as u64 } else { d + r.unsigned_abs() }
}

#[inline]
fn despliega(z: u64, pm: u64) -> u64 {
    let d = pm.min(MANT - 1 - pm);
    if z <= 2 * d {
        let r = ((z >> 1) as i64) ^ -((z & 1) as i64);
        (pm as i64 + r) as u64
    } else if pm > MANT - 1 - pm { pm - (z - d) } else { pm + (z - d) }
}

/// Diferencia con el centro, o cero si no es finita.
#[inline]
fn innovacion(x: f32, centro: f32) -> f32 { let e = x - centro; if e.is_finite() { e } else { 0.0 } }

impl SinPerdida {
    pub fn entrena(datos: &[f32], dim: usize, prediccion: bool) -> Result<Self, Error> {
        Self::entrena_con(datos, None, dim, prediccion)
    }

    /// Entrena para codificar `datos` conociendo ya `aprox`, una aproximación
    /// de cada vector.
    pub fn entrena_sobre(datos: &[f32], aprox: &[f32], dim: usize) -> Result<Self, Error> {
        longitud(datos.len(), aprox.len())?;
        Self::entrena_con(datos, Some(aprox), dim, true)
    }

    fn entrena_con(datos: &[f32], aprox: Option<&[f32]>, dim: usize, prediccion: bool) -> Result<Self, Error> {
        let n = filas(datos, dim)?;
        // La media, la covarianza y las probabilidades salen de los vectores
        // finitos: un NaN o un infinito estropearía la regresión entera. Los
        // otros se siguen pudiendo codificar, por el camino de escape.
        let fila = |i: usize| (&datos[i * dim..(i + 1) * dim], aprox.map(|a| &a[i * dim..(i + 1) * dim]));
        let error = |(v, a): (&[f32], Option<&[f32]>)| -> Vec<f32> { v.iter().enumerate().map(|(d, x)| x - a.map_or(0.0, |a| a[d])).collect() };
        // El cuadrado descarta también los que desbordarían la covarianza.
        let buenas: Vec<usize> = (0..n).filter(|&i| error(fila(i)).iter().all(|x| (x * x).is_finite())).collect();
        let errores: Vec<f32> = buenas.iter().flat_map(|&i| error(fila(i))).collect();
        let n = buenas.len();
        if n == 0 { return Err(Error::Vacio); }
        let mut m = vec![0f64; dim];
        for v in errores.chunks_exact(dim) { for (a, x) in m.iter_mut().zip(v) { *a += *x as f64; } }
        let media: Vec<f32> = m.iter().map(|a| (a / n as f64) as f32).collect();
        let centrados: Vec<f32> = errores.chunks_exact(dim).flat_map(|v| v.iter().zip(&media).map(|(x, m)| x - m)).collect();
        let cov = covarianza(&centrados, dim, n)?;
        let (sigma, pesos) = if prediccion { regresion(&cov, dim)? } else { ((0..dim).map(|d| cov[d * dim + d].sqrt() as f32).collect(), Vec::new()) };
        let mut s = Self { dim, prediccion, media, sigma, pesos, probs: vec![UNO_MEDIO; NODOS] };
        let mut cuentas = vec![[0u32; 2]; NODOS];
        let mut c = Cuenta(&mut cuentas);
        for &i in &buenas { let (v, a) = fila(i); s.recorre(v, &s.centro(a)?, &mut c); }
        s.probs = cuentas.iter().map(|c| prob(c[0], c[1])).collect();
        Ok(s)
    }

    pub fn desde_modelo(dim: usize, m: &[u8]) -> Result<Self, Error> {
        let (&pred, mut r) = m.split_first().ok_or(Error::Formato("modelo sin pérdida vacío"))?;
        let prediccion = match pred { 0 => false, 1 => true, _ => return Err(Error::Formato("bandera de predicción")) };
        let mut f32s = |n: usize| -> Result<Vec<f32>, Error> {
            let (a, b) = r.split_at_checked(4 * n).ok_or(Error::Formato("modelo sin pérdida truncado"))?;
            r = b;
            Ok(a.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect())
        };
        let media = f32s(dim)?;
        let sigma = f32s(dim)?;
        let np = if prediccion { dim * (dim - 1) / 2 } else { 0 };
        let (bp, resto) = r.split_at_checked(2 * np).ok_or(Error::Formato("pesos truncados"))?;
        let pesos: Vec<f32> = bp.as_chunks::<2>().0.iter().map(|c| de_bf16(u16::from_le_bytes(*c))).collect();
        let r = resto;
        longitud(2 * NODOS, r.len())?;
        let probs: Vec<u16> = r.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        if probs.iter().any(|&p| p == 0 || p >= crate::rango::UNO) { return Err(Error::Formato("probabilidad fuera de rango")); }
        Ok(Self { dim, prediccion, media, sigma, pesos, probs })
    }

    /// De dónde parte la predicción: la media, más la aproximación si la hay.
    fn centro(&self, aprox: Option<&[f32]>) -> Result<Vec<f32>, Error> {
        let Some(a) = aprox else { return Ok(self.media.clone()) };
        longitud(self.dim, a.len())?;
        Ok(self.media.iter().zip(a).map(|(m, a)| { let c = m + a; if c.is_finite() { c } else { *m } }).collect())
    }

    /// Predicción de la dimensión `d`; `c` son los errores de las anteriores.
    #[inline]
    fn prediccion_en(&self, d: usize, centro: &[f32], c: &[f32]) -> f32 {
        if !self.prediccion || d == 0 { return centro[d]; }
        let ini = d * (d - 1) / 2;
        let p = centro[d] + punto(&self.pesos[ini..ini + d], &c[..d]);
        if p.is_finite() { p } else { centro[d] }
    }

    #[inline]
    fn es(&self, d: usize) -> i32 { exponente(self.sigma[d]) }

    #[inline]
    fn cubo_q(&self, d: usize, p: f32) -> usize {
        // Lineal de octavo en octavo hasta 2σ; luego, en tercios de octava.
        let q = (p / self.sigma[d]).abs();
        if !q.is_finite() { return CUBOS_Q - 1; }
        if q < 2.0 { return (q * 8.0) as usize; }
        let m = f32::from_bits((q.to_bits() & 0x7f_ffff) | 0x3f80_0000);
        // 2^(1/3) y 2^(2/3).
        let tercio = (m >= 1.259_921) as usize + (m >= 1.587_401) as usize;
        (16 + 3 * (exponente(q) - 128) as usize + tercio).min(CUBOS_Q - 1)
    }

    #[inline]
    fn cuarto(&self, d: usize) -> usize { ((self.sigma[d].to_bits() >> 21) & 3) as usize }

    #[inline]
    fn ctx_e(&self, d: usize, p: f32) -> usize { self.cubo_q(d, p) * 4 + self.cuarto(d) }

    #[inline]
    fn ctx_s(&self, d: usize, p: f32, e: i32) -> usize {
        let sp = (p.to_bits() >> 31) as usize;
        (sp * CUBOS_Q + self.cubo_q(d, p)) * 16 + (e - self.es(d) + 8).clamp(0, 15) as usize
    }

    #[inline]
    fn ctx_l(&self, d: usize, e: i32, mismo: bool) -> usize {
        // Escala del error frente al ULP de `x`: octava y cuarto de octava.
        ((e - self.es(d) + 4).clamp(0, 15) as usize * 4 + self.cuarto(d)) * 2 + mismo as usize
    }

    #[inline]
    fn off_alto(cl: usize, l: u32) -> usize { OFF_A + (cl * LONGITUDES + l as usize) * (1 << ALTO) }

    fn recorre<C: Canal>(&self, v: &[f32], centro: &[f32], canal: &mut C) {
        let mut c = vec![0f32; self.dim];
        for d in 0..self.dim {
            let (x, p) = (v[d], self.prediccion_en(d, centro, &c));
            let bx = x.to_bits();
            let e = exponente(x);
            let de = e - self.es(d) + DESP_E;
            let base = OFF_E + self.ctx_e(d, p) * 64;
            if (0..ESCAPE as i32).contains(&de) { arbol(canal, base, de as u32, 6); }
            else { arbol(canal, base, ESCAPE, 6); canal.directos(e as u64, 8); }
            if e == 0 || e == 255 {
                canal.directos((bx >> 31) as u64, 1);
                canal.directos((bx & 0x7f_ffff) as u64, 23);
            } else {
                let sx = bx >> 31 == 1;
                canal.bit(OFF_S + self.ctx_s(d, p, e) * 2 + 1, sx);
                let mismo = sx == (p.to_bits() >> 31 == 1);
                let z = pliega((bx & 0x7f_ffff) as u64, mant_pred(p, e, mismo));
                let l = 64 - z.leading_zeros();
                let cl = self.ctx_l(d, e, mismo);
                arbol(canal, OFF_L + cl * 32, l, 5);
                if l >= 2 {
                    let nb = l - 1;
                    let t = ALTO.min(nb);
                    arbol(canal, Self::off_alto(cl, l), ((z >> (nb - t)) & ((1 << t) - 1)) as u32, t);
                    canal.directos(z & ((1 << (nb - t)) - 1), nb - t);
                }
            }
            c[d] = innovacion(x, centro[d]);
        }
    }

    /// Bits por dimensión que gasta cada parte del código sobre `datos`, con
    /// las probabilidades del modelo: exponente, signo, longitud, bits altos
    /// y bits directos.
    pub fn desglose(&self, datos: &[f32]) -> Result<[(&'static str, f64); 5], Error> {
        let n = filas(datos, self.dim)?;
        let mut c = Coste { p: &self.probs, bits: [0.0; 5] };
        for v in datos.chunks_exact(self.dim) { self.recorre(v, &self.media, &mut c); }
        let k = 1.0 / (n.max(1) * self.dim) as f64;
        let b = c.bits;
        Ok([("exponente", b[0] * k), ("signo", b[1] * k), ("longitud", b[2] * k), ("altos", b[3] * k), ("directos", b[4] * k)])
    }
}

struct Coste<'a> { p: &'a [u16], bits: [f64; 5] }
impl Canal for Coste<'_> {
    fn bit(&mut self, nodo: usize, b: bool) {
        let p0 = self.p[nodo] as f64 / crate::rango::UNO as f64;
        let t = if nodo >= OFF_A { 3 } else if nodo >= OFF_L { 2 } else if nodo >= OFF_S { 1 } else { 0 };
        self.bits[t] -= if b { 1.0 - p0 } else { p0 }.log2();
    }
    fn directos(&mut self, _: u64, n: u32) { self.bits[4] += n as f64; }
}

const UNO_MEDIO: u16 = crate::rango::UNO / 2;

/// Regresión de cada dimensión sobre las anteriores a partir de la
/// covarianza: `C = R Rᵀ` (Cholesky), `A = R⁻¹`, pesos `w[d][j] = -R[d][d] A[d][j]`
/// y desviación del error `R[d][d]`.
fn regresion(cov: &[f64], n: usize) -> Result<(Vec<f32>, Vec<f32>), Error> {
    let traza: f64 = (0..n).map(|i| cov[i * n + i]).sum();
    let eps = 1e-9 * traza / n as f64;
    if eps.is_nan() || eps <= 0.0 { return Err(Error::Convergencia); }
    let mut r = vec![0f64; n * n];
    for i in 0..n {
        for j in 0..=i {
            let s: f64 = cov[i * n + j] - (0..j).map(|k| r[i * n + k] * r[j * n + k]).sum::<f64>();
            if i == j {
                // Covarianza singular: la dimensión es combinación exacta de
                // las anteriores. El error de predicción se queda en el
                // suelo `eps` en vez de en cero o negativo por redondeo.
                r[i * n + i] = (s.max(0.0) + eps).sqrt();
            } else {
                r[i * n + j] = s / r[j * n + j];
            }
        }
    }
    // A = R⁻¹, triangular inferior, por sustitución hacia delante.
    let mut a = vec![0f64; n * n];
    for j in 0..n {
        a[j * n + j] = 1.0 / r[j * n + j];
        for i in j + 1..n {
            let s: f64 = (j..i).map(|k| r[i * n + k] * a[k * n + j]).sum();
            a[i * n + j] = -s / r[i * n + i];
        }
    }
    // En f32 la predicción no baja del redondeo: σ no puede quedar por
    // debajo de una millonésima de la desviación de la dimensión, o los
    // contextos esperarían un acierto que no llega.
    let sigma = (0..n).map(|d| r[d * n + d].max(1e-6 * cov[d * n + d].sqrt()) as f32).collect();
    let pesos = (0..n).flat_map(|d| { let (r, a) = (&r, &a); (0..d).map(move |j| de_bf16(a_bf16((-r[d * n + d] * a[d * n + j]) as f32))) }).collect();
    Ok((sigma, pesos))
}

fn leb128(mut v: usize, out: &mut Vec<u8>) {
    while v >= 0x80 { out.push((v as u8) | 0x80); v >>= 7; }
    out.push(v as u8);
}

fn lee_leb128(b: &[u8]) -> Result<(usize, usize), Error> {
    let mut v = 0usize;
    for (i, &x) in b.iter().enumerate().take(5) {
        v |= ((x & 0x7f) as usize) << (7 * i);
        if x & 0x80 == 0 { return Ok((v, i + 1)); }
    }
    Err(Error::Formato("longitud LEB128 rota"))
}

/// Bytes que ocupa el vector codificado que empieza en `b`, sin decodificarlo.
pub(crate) fn salta(b: &[u8]) -> Result<usize, Error> {
    let (len, cab) = lee_leb128(b)?;
    if cab + len > b.len() { return Err(Error::Formato("vector sin pérdida truncado")); }
    Ok(cab + len)
}

impl SinPerdida {
    /// Como [`Codec::codifica`], conociendo ya la aproximación `aprox`.
    pub fn codifica_sobre(&self, v: &[f32], aprox: Option<&[f32]>, out: &mut Vec<u8>) -> Result<(), Error> {
        longitud(self.dim, v.len())?;
        let centro = self.centro(aprox)?;
        let mut cuerpo = Vec::with_capacity(4 * self.dim);
        let mut e = Escribe { c: Codificador::new(&mut cuerpo), p: &self.probs };
        self.recorre(v, &centro, &mut e);
        e.c.termina();
        leb128(cuerpo.len(), out);
        out.extend_from_slice(&cuerpo);
        Ok(())
    }

    /// Como [`Codec::decodifica`]; `aprox` tiene que ser la de al codificar.
    pub fn decodifica_sobre(&self, bytes: &[u8], aprox: Option<&[f32]>, out: &mut [f32]) -> Result<usize, Error> {
        longitud(self.dim, out.len())?;
        let centro = self.centro(aprox)?;
        let (len, cab) = lee_leb128(bytes)?;
        let cuerpo = bytes.get(cab..cab + len).ok_or(Error::Formato("vector sin pérdida truncado"))?;
        let mut dec = Decodificador::new(cuerpo);
        let p = &self.probs;
        let mut c = vec![0f32; self.dim];
        for d in 0..self.dim {
            let pr = self.prediccion_en(d, &centro, &c);
            let de = lee_arbol(&mut dec, p, OFF_E + self.ctx_e(d, pr) * 64, 6);
            let e = if de == ESCAPE { dec.directos(8) as i32 } else { de as i32 + self.es(d) - DESP_E };
            if !(0..=255).contains(&e) { return Err(Error::Formato("exponente fuera de rango")); }
            let bx = if e == 0 || e == 255 {
                let s = dec.directos(1) as u32;
                (s << 31) | ((e as u32) << 23) | dec.directos(23) as u32
            } else {
                let sx = dec.bit(p[OFF_S + self.ctx_s(d, pr, e) * 2 + 1]);
                let mismo = sx == (pr.to_bits() >> 31 == 1);
                let cl = self.ctx_l(d, e, mismo);
                let l = lee_arbol(&mut dec, p, OFF_L + cl * 32, 5);
                if l > 23 { return Err(Error::Formato("longitud de mantisa fuera de rango")); }
                let z = if l == 0 { 0 } else if l == 1 { 1 } else {
                    let nb = l - 1;
                    let t = ALTO.min(nb);
                    let alto = lee_arbol(&mut dec, p, Self::off_alto(cl, l), t) as u64;
                    (1u64 << nb) | (alto << (nb - t)) | dec.directos(nb - t)
                };
                let m = despliega(z, mant_pred(pr, e, mismo));
                if m >= MANT { return Err(Error::Formato("mantisa fuera de rango")); }
                ((sx as u32) << 31) | ((e as u32) << 23) | m as u32
            };
            let x = f32::from_bits(bx);
            out[d] = x;
            c[d] = innovacion(x, centro[d]);
        }
        dec.comprueba()?;
        Ok(cab + len)
    }
}

impl Codec for SinPerdida {
    fn nombre(&self) -> String { if self.prediccion { "sp-pred".into() } else { "sp-ctx".into() } }
    fn tipo(&self) -> Tipo { Tipo::SinPerdida }
    fn dim(&self) -> usize { self.dim }
    fn sin_perdida(&self) -> bool { true }

    fn modelo(&self) -> Vec<u8> {
        let mut m = vec![self.prediccion as u8];
        for x in self.media.iter().chain(&self.sigma) { m.extend(x.to_le_bytes()); }
        for x in &self.pesos { m.extend(a_bf16(*x).to_le_bytes()); }
        for p in &self.probs { m.extend(p.to_le_bytes()); }
        m
    }

    fn codifica(&self, v: &[f32], out: &mut Vec<u8>) -> Result<(), Error> { self.codifica_sobre(v, None, out) }
    fn decodifica(&self, bytes: &[u8], out: &mut [f32]) -> Result<usize, Error> { self.decodifica_sobre(bytes, None, out) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_pliegue_es_biyectivo() {
        for pm in [0, 1, 5, MANT / 2, MANT - 2, MANT - 1] {
            for m in (0..MANT).step_by(9973).chain([0, 1, pm, MANT - 1]) {
                let z = pliega(m, pm);
                assert!(z < MANT, "pm {pm} m {m}");
                assert_eq!(despliega(z, pm), m, "pm {pm} m {m}");
            }
        }
    }

    fn datos(n: usize, dim: usize) -> Vec<f32> {
        (0..n).flat_map(|i| {
            let b = ((i * 13) as f32 * 0.3).cos();
            (0..dim).map(move |d| ((i * 31 + d * 17) as f32 * 0.7).sin() * 0.05 / (1.0 + d as f32) + 0.03 * b)
        }).collect()
    }

    #[test]
    fn ida_y_vuelta_exacta_bit_a_bit_y_comprime() {
        let (n, dim) = (600, 24);
        let mut x = datos(n, dim);
        // Casos raros: ceros con signo, subnormal, infinito y NaN.
        x[3] = 0.0; x[4] = -0.0; x[5] = 1.0e-40; x[6] = f32::INFINITY; x[7] = f32::NAN;
        for pred in [false, true] {
            let c = SinPerdida::entrena(&x, dim, pred).unwrap();
            let c2 = SinPerdida::desde_modelo(dim, &c.modelo()).unwrap();
            let mut todo = Vec::new();
            for v in x.chunks_exact(dim) { c.codifica(v, &mut todo).unwrap(); }
            let mut pos = 0;
            let mut r = vec![0f32; dim];
            for v in x.chunks_exact(dim) {
                pos += c2.decodifica(&todo[pos..], &mut r).unwrap();
                assert!(v.iter().zip(&r).all(|(a, b)| a.to_bits() == b.to_bits()));
            }
            assert_eq!(pos, todo.len());
            assert!(todo.len() < x.len() * 4, "pred = {pred}: {} B", todo.len());
        }
    }
}
