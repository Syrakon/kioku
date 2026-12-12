//! Codificador de rango binario, del tipo del de LZMA: probabilidades de 12
//! bits, renormalización por bytes y propagación del acarreo con `cache`.
//! Las probabilidades son fijas (entrenadas aparte): así cada vector se
//! codifica solo y se puede leer sin los anteriores.

use crate::Error;

/// Bits de las probabilidades: `p0` va de 1 a `UNO - 1`.
pub const BITS: u32 = 12;
pub const UNO: u16 = 1 << BITS;
const TOPE: u32 = 1 << 24;

/// El primer byte que produce el esquema de LZMA es siempre 0: el valor
/// codificado está en `[0, 1)`. No se escribe, y el decodificador lo da por
/// leído.
pub struct Codificador<'a> { out: &'a mut Vec<u8>, ini: usize, low: u64, range: u32, cache: u8, pendientes: u64, primero: bool }

impl<'a> Codificador<'a> {
    pub fn new(out: &'a mut Vec<u8>) -> Self {
        let ini = out.len();
        Self { out, ini, low: 0, range: u32::MAX, cache: 0, pendientes: 1, primero: true }
    }

    fn desplaza(&mut self) {
        if (self.low as u32) < 0xFF00_0000 || (self.low >> 32) != 0 {
            let acarreo = (self.low >> 32) as u8;
            let mut t = self.cache;
            loop {
                let b = t.wrapping_add(acarreo);
                if self.primero { self.primero = false; } else { self.out.push(b); }
                t = 0xFF;
                self.pendientes -= 1;
                if self.pendientes == 0 { break; }
            }
            self.cache = (self.low >> 24) as u8;
        }
        self.pendientes += 1;
        self.low = ((self.low as u32) << 8) as u64;
    }

    fn normaliza(&mut self) { while self.range < TOPE { self.range <<= 8; self.desplaza(); } }

    /// Codifica `bit` con probabilidad `p0` (sobre `UNO`) de que sea 0.
    #[inline]
    pub fn bit(&mut self, p0: u16, bit: bool) {
        let cota = (self.range >> BITS) * p0 as u32;
        if bit { self.low += cota as u64; self.range -= cota; } else { self.range = cota; }
        self.normaliza();
    }

    /// Codifica los `n` bits bajos de `v` con probabilidad 1/2, del más alto
    /// al más bajo.
    pub fn directos(&mut self, v: u64, n: u32) {
        for i in (0..n).rev() {
            self.range >>= 1;
            if (v >> i) & 1 == 1 { self.low += self.range as u64; }
            self.normaliza();
        }
    }

    /// Cierra el flujo con lo mínimo: dentro del intervalo final elige el
    /// valor con más ceros a la derecha y quita los bytes cero del final, que
    /// el decodificador vuelve a poner.
    pub fn termina(mut self) {
        let alto = self.low + self.range as u64;
        if let Some(v) = (0..=32u32).rev().map(|k| { let m = (1u64 << k) - 1; (self.low + m) & !m }).find(|&v| v < alto) {
            self.low = v;
        }
        for _ in 0..5 { self.desplaza(); }
        while self.out.len() > self.ini && self.out.last() == Some(&0) { self.out.pop(); }
    }
}

pub struct Decodificador<'a> { b: &'a [u8], pos: usize, range: u32, code: u32 }

impl<'a> Decodificador<'a> {
    /// Los bytes que faltan al final se leen como cero: el codificador no
    /// escribe los que no hacen falta para decidir.
    pub fn new(b: &'a [u8]) -> Self {
        let mut d = Self { b, pos: 0, range: u32::MAX, code: 0 };
        for _ in 0..4 { d.code = (d.code << 8) | d.byte() as u32; }
        d
    }

    #[inline]
    fn byte(&mut self) -> u8 {
        let v = self.b.get(self.pos).copied().unwrap_or(0);
        self.pos += 1;
        v
    }

    fn normaliza(&mut self) {
        while self.range < TOPE { self.range <<= 8; self.code = (self.code << 8) | self.byte() as u32; }
    }

    #[inline]
    pub fn bit(&mut self, p0: u16) -> bool {
        let cota = (self.range >> BITS) * p0 as u32;
        let b = if self.code < cota { self.range = cota; false } else { self.code -= cota; self.range -= cota; true };
        self.normaliza();
        b
    }

    pub fn directos(&mut self, n: u32) -> u64 {
        let mut v = 0u64;
        for _ in 0..n {
            self.range >>= 1;
            let b = self.code >= self.range;
            if b { self.code -= self.range; }
            v = (v << 1) | b as u64;
            self.normaliza();
        }
        v
    }

    /// Error si se leyó más allá de lo que se podía rellenar con ceros.
    pub fn comprueba(&self) -> Result<(), Error> {
        if self.pos > self.b.len() + 6 { Err(Error::Formato("código de rango truncado")) } else { Ok(()) }
    }
}

/// Probabilidad de 0 a partir de cuentas, con medio de suavizado.
pub fn prob(c0: u32, c1: u32) -> u16 {
    let p = ((c0 as f64 + 0.5) / (c0 as f64 + c1 as f64 + 1.0) * UNO as f64).round();
    p.clamp(1.0, (UNO - 1) as f64) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flujos_cortos_y_vacios() {
        for n in 0..40u32 {
            let mut out = Vec::new();
            let mut c = Codificador::new(&mut out);
            for i in 0..n { c.bit(prob(3, 1), i % 3 == 0); c.directos(i as u64, 5); }
            c.termina();
            let mut d = Decodificador::new(&out);
            for i in 0..n { assert_eq!(d.bit(prob(3, 1)), i % 3 == 0, "n {n} i {i}"); assert_eq!(d.directos(5), i as u64 & 31); }
            d.comprueba().unwrap();
        }
    }

    #[test]
    fn ida_y_vuelta_con_bits_sesgados_y_directos() {
        let bits: Vec<bool> = (0..5000u32).map(|i| (i * 2654435761u32) >> 29 == 0).collect();
        let p = prob(7, 1);
        let mut out = Vec::new();
        let mut c = Codificador::new(&mut out);
        for (i, &b) in bits.iter().enumerate() {
            c.bit(p, b);
            if i % 100 == 0 { c.directos(i as u64, 13); }
        }
        c.termina();
        // Sesgo 7/8: ~0,54 bits por símbolo más los directos.
        assert!(out.len() < 5000 * 6 / 80 + 50 * 13 / 8 + 20, "{}", out.len());
        let mut d = Decodificador::new(&out);
        for (i, &b) in bits.iter().enumerate() {
            assert_eq!(d.bit(p), b, "bit {i}");
            if i % 100 == 0 { assert_eq!(d.directos(13), i as u64 & 0x1fff); }
        }
        d.comprueba().unwrap();
    }
}
