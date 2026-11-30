//! Las tres operaciones de coma flotante que `core` no trae (o no trae en la
//! versión mínima del crate) y la cuantización necesita: raíz cuadrada, valor
//! absoluto y redondeo a entero.
//!
//! Se escriben a mano **y se usan también con `std`**, no solo como sustituto
//! en `no_std`. Los factores de un código RaBitQ y la escala de un int8 se
//! guardan en disco; si un binario `std` los calculara con `f32::sqrt` y uno
//! `no_std` con esto, el mismo vector daría bytes distintos según con qué se
//! compiló. Con una sola implementación, no.

/// Raíz cuadrada en `f64` por Newton desde una aproximación por exponente.
///
/// La aproximación inicial (dividir el exponente por dos con aritmética de
/// bits) tiene un error relativo por debajo del 6 %; Newton duplica los bits
/// correctos en cada paso, así que seis pasos llegan sobrados a la precisión
/// de `f64` para cualquier entrada normal. Las entradas de este módulo son
/// sumas de cuadrados de `f32`, que en `f64` nunca son subnormales salvo el
/// cero, tratado aparte.
pub(crate) fn sqrt_f64(x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 || x == f64::INFINITY {
        return x;
    }
    let mut y = f64::from_bits((x.to_bits() >> 1) + (1023u64 << 51));
    for _ in 0..6 {
        y = 0.5 * (y + x / y);
    }
    y
}

/// Raíz cuadrada en `f32`, calculada en `f64` y redondeada una vez. Con 53
/// bits de mantisa intermedia frente a los 2 × 24 + 2 que hacen falta, el
/// redondeo final coincide con el de una raíz correctamente redondeada.
pub(crate) fn sqrt(x: f32) -> f32 {
    sqrt_f64(f64::from(x)) as f32
}

/// Valor absoluto por bits: borra el signo.
pub(crate) fn abs(x: f32) -> f32 {
    f32::from_bits(x.to_bits() & 0x7fff_ffff)
}

/// Redondeo al entero más cercano, empates lejos del cero. `as i32` trunca
/// hacia cero y satura en los extremos, que es justo lo que se quiere para
/// valores ya acotados por quien llama.
pub(crate) fn round_i32(x: f32) -> i32 {
    if x >= 0.0 { (x + 0.5) as i32 } else { (x - 0.5) as i32 }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn sqrt_matches_the_correctly_rounded_one() {
        // Barrido determinista sobre exponentes y mantisas de f32 positivos.
        let mut bits: u32 = 0x0080_0000; // menor normal
        let mut n = 0u32;
        while bits < 0x7f80_0000 {
            let x = f32::from_bits(bits);
            assert_eq!(sqrt(x).to_bits(), x.sqrt().to_bits(), "sqrt({x})");
            bits = bits.wrapping_add(0x0000_1f3b);
            n += 1;
        }
        assert!(n > 100_000);
        // Subnormales de f32: en f64 son normales.
        for b in [1u32, 2, 3, 0x1234, 0x007f_ffff] {
            let x = f32::from_bits(b);
            assert_eq!(sqrt(x).to_bits(), x.sqrt().to_bits(), "sqrt({x:e})");
        }
    }

    #[test]
    fn sqrt_edge_cases() {
        assert_eq!(sqrt(0.0), 0.0);
        assert_eq!(sqrt(1.0), 1.0);
        assert_eq!(sqrt(4.0), 2.0);
        assert_eq!(sqrt(f32::INFINITY), f32::INFINITY);
        assert!(sqrt(-1.0).is_nan());
        assert!(sqrt(f32::NAN).is_nan());
        // En f64 puede quedar a 1 ulp de la correctamente redondeada; para
        // f32 basta (ver `sqrt`), y el barrido de arriba lo comprueba.
        let ulps = (sqrt_f64(2.0).to_bits() as i64 - std::f64::consts::SQRT_2.to_bits() as i64).abs();
        assert!(ulps <= 1, "sqrt_f64(2) a {ulps} ulp");
    }

    #[test]
    fn abs_and_round() {
        assert_eq!(abs(-3.5), 3.5);
        assert_eq!(abs(3.5), 3.5);
        assert_eq!(abs(-0.0).to_bits(), 0.0f32.to_bits());
        assert_eq!(round_i32(2.5), 3);
        assert_eq!(round_i32(-2.5), -3);
        assert_eq!(round_i32(2.49), 2);
        assert_eq!(round_i32(-2.49), -2);
        assert_eq!(round_i32(0.0), 0);
    }
}
