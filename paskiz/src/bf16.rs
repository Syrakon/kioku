//! bfloat16: los 16 bits altos del float32, con redondeo al par más cercano.
//! Línea base del tramo x2.

use crate::disco::Tipo;
use crate::{Codec, Error, longitud};

pub struct Bf16 { dim: usize }

impl Bf16 {
    pub fn new(dim: usize) -> Result<Self, Error> {
        if dim == 0 { return Err(Error::Dim { dim, len: 0 }); }
        Ok(Self { dim })
    }
}

#[inline]
pub(crate) fn a_bf16(x: f32) -> u16 {
    let b = x.to_bits();
    if x.is_nan() { return ((b >> 16) | 0x40) as u16; }
    ((b + 0x7fff + ((b >> 16) & 1)) >> 16) as u16
}

#[inline]
pub(crate) fn de_bf16(b: u16) -> f32 { f32::from_bits((b as u32) << 16) }

impl Codec for Bf16 {
    fn nombre(&self) -> String { "bf16".into() }
    fn tipo(&self) -> Tipo { Tipo::Bf16 }
    fn dim(&self) -> usize { self.dim }
    fn longitud_fija(&self) -> Option<usize> { Some(2 * self.dim) }
    fn modelo(&self) -> Vec<u8> { Vec::new() }

    fn codifica(&self, v: &[f32], out: &mut Vec<u8>) -> Result<(), Error> {
        longitud(self.dim, v.len())?;
        out.extend(v.iter().flat_map(|x| a_bf16(*x).to_le_bytes()));
        Ok(())
    }

    fn decodifica(&self, bytes: &[u8], out: &mut [f32]) -> Result<usize, Error> {
        longitud(self.dim, out.len())?;
        let n = 2 * self.dim;
        let code = bytes.get(..n).ok_or(Error::Longitud { esperada: n, real: bytes.len() })?;
        for (c, o) in code.as_chunks::<2>().0.iter().zip(out.iter_mut()) {
            *o = de_bf16(u16::from_le_bytes(*c));
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_error_relativo_es_de_media_unidad_de_mantisa() {
        let c = Bf16::new(4).unwrap();
        let v = [0.1f32, -0.33, 1.0e-3, 0.5];
        let (mut code, mut back) = (Vec::new(), [0f32; 4]);
        c.codifica(&v, &mut code).unwrap();
        assert_eq!(code.len(), 8);
        assert_eq!(c.decodifica(&code, &mut back).unwrap(), 8);
        for (a, b) in v.iter().zip(back) { assert!(((a - b) / a).abs() <= 1.0 / 256.0, "{a} {b}"); }
    }
}
