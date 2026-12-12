//! Empaquetado de valores de `b` bits (1..=8), del bit menos significativo
//! al más, sin relleno entre valores.

/// Bytes que ocupan `n` valores de `b` bits.
pub const fn bytes(n: usize, b: u8) -> usize { (n * b as usize).div_ceil(8) }

/// Escribe el valor `v` de `b` bits empezando en el bit `pos`. `out` tiene
/// que venir a cero en esos bits.
#[inline]
pub fn escribe_en(out: &mut [u8], pos: usize, b: u8, v: u8) {
    let (byte, off) = (pos / 8, pos % 8);
    let w = (v as u16) << off;
    out[byte] |= w as u8;
    if off + b as usize > 8 { out[byte + 1] |= (w >> 8) as u8; }
}

/// Lee el valor de `b` bits que empieza en el bit `pos`.
#[inline]
pub fn lee_en(code: &[u8], pos: usize, b: u8) -> u8 {
    let (byte, off) = (pos / 8, pos % 8);
    let mut w = code[byte] as u16;
    if off + b as usize > 8 { w |= (code[byte + 1] as u16) << 8; }
    ((w >> off) & ((1u16 << b) - 1)) as u8
}

/// Escribe el valor `v` de `b` bits en la posición `i` de una tira de valores
/// de `b` bits.
#[inline]
pub fn escribe(out: &mut [u8], b: u8, i: usize, v: u8) { escribe_en(out, i * b as usize, b, v) }

/// Lee el valor `i` de una tira de valores de `b` bits.
#[inline]
pub fn lee(code: &[u8], b: u8, i: usize) -> u8 { lee_en(code, i * b as usize, b) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ida_y_vuelta_con_todos_los_anchos() {
        for b in 1..=8u8 {
            let n = 37;
            let vals: Vec<u8> = (0..n).map(|i| ((i * 7 + 3) % (1 << b)) as u8).collect();
            let mut out = vec![0u8; bytes(n, b)];
            for (i, &v) in vals.iter().enumerate() { escribe(&mut out, b, i, v); }
            let back: Vec<u8> = (0..n).map(|i| lee(&out, b, i)).collect();
            assert_eq!(back, vals, "b = {b}");
        }
    }
}
