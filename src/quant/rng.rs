//! Generador pseudoaleatorio de la rotación: SplitMix64.
//!
//! No es para criptografía ni lo necesita: de él solo salen los signos de la
//! rotación, que tienen que ser **reproducibles a partir de la semilla
//! guardada** para siempre. Por eso no puede depender de ninguna biblioteca
//! cuya salida pueda cambiar entre versiones: si cambia un bit de esta
//! secuencia, todos los códigos ya guardados dejan de corresponderse con las
//! consultas. `tests::the_sequence_is_frozen` lo fija.

pub(crate) struct SplitMix64(u64);

impl SplitMix64 {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Valores de referencia de SplitMix64 con semilla 0 (los publicados con
    /// el algoritmo). Si esto cambia, cambian todos los códigos en disco.
    #[test]
    fn the_sequence_is_frozen() {
        let mut r = SplitMix64::new(0);
        assert_eq!(r.next_u64(), 0xE220_A839_7B1D_CDAF);
        assert_eq!(r.next_u64(), 0x6E78_9E6A_A1B9_65F4);
        assert_eq!(r.next_u64(), 0x06C4_5D18_8009_454F);
    }
}
