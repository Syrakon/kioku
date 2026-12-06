//! Firma del creador de una base con destinatarios: Ed25519 + ML-DSA-65.
//!
//! Cierra el hueco que deja el envoltorio a claves públicas por sí solo:
//! cualquiera que tenga la pública de un destinatario puede fabricar una base
//! entera que la privada abre. Con la firma, `Db::open_with_decapsulator`
//! exige que el bloque de envoltorios lo haya firmado la clave de creador que
//! le pasa quien abre, y no desencapsula nada antes de comprobarlo.
//!
//! **Qué se firma.** `SIGNATURE_LABEL || esquema || db_id || bloque`, donde
//! el bloque es la cuenta de destinatarios y sus envoltorios (todo menos la
//! propia firma). Eso basta para atar la base entera al creador: la clave de
//! datos solo sale de esos envoltorios, y sin ella nadie puede escribir una
//! meta cuyo tag cuadre. Lo que haya en la base lo escribió el creador o un
//! destinatario, porque son los únicos que tienen la clave de datos.
//!
//! **Qué no da.** No dice cuál de ellos escribió cada commit: un destinatario
//! puede modificar la base y la firma sigue siendo válida. Tampoco impide
//! devolver la base entera a una versión anterior, igual que sin firma.
//!
//! **Híbrida a propósito**, igual que X-Wing: las dos firmas tienen que
//! verificar. ML-DSA-65 (FIPS 204, categoría 3 como ML-KEM-768) resiste a
//! un ordenador cuántico; Ed25519 (RFC 8032) sigue protegiendo si apareciera
//! un fallo en ML-DSA o en su implementación, que no está auditada.
//!
//! # Formato de la firma
//!
//! ```text
//!  0      64    Ed25519 puro (RFC 8032) sobre el mensaje
//!  64   3309    ML-DSA-65 (FIPS 204, firma con aleatoriedad, contexto
//!               vacío) sobre el mismo mensaje
//! ```
//!
//! Las dos firman los mismos bytes y la separación de dominio va dentro del
//! mensaje (`SIGNATURE_LABEL`), no en el contexto de ML-DSA: así un HSM que
//! solo sabe firmar mensajes enteros puede implementar `Signer`.

use alloc::vec::Vec;

use crate::meta::KEY_WRAP_RECIPIENTS;
use crate::{Error, Result};
use ml_dsa::signature::rand_core::{TryCryptoRng, TryRng};
use ml_dsa::MlDsa65;

/// Bytes de la parte Ed25519 de la firma.
const ED25519_SIGNATURE_LEN: usize = ed25519_dalek::SIGNATURE_LENGTH;
/// Bytes de la parte ML-DSA-65 de la firma.
const ML_DSA_SIGNATURE_LEN: usize = 3309;
/// Bytes de la parte ML-DSA-65 de la clave de verificación.
const ML_DSA_VERIFYING_KEY_LEN: usize = 1952;

/// Bytes de una firma de creador: Ed25519 (64) || ML-DSA-65 (3309).
pub const SIGNATURE_LEN: usize = ED25519_SIGNATURE_LEN + ML_DSA_SIGNATURE_LEN;
/// Bytes de una clave de verificación: Ed25519 (32) || ML-DSA-65 (1952).
pub const VERIFYING_KEY_LEN: usize = ed25519_dalek::PUBLIC_KEY_LENGTH + ML_DSA_VERIFYING_KEY_LEN;
/// Bytes de una clave de firma: semilla Ed25519 (32) || semilla ML-DSA-65
/// (32).
pub const SIGNING_KEY_LEN: usize = ed25519_dalek::SECRET_KEY_LENGTH + 32;

/// Etiqueta de dominio al principio de cada mensaje firmado.
pub const SIGNATURE_LABEL: &[u8] = b"kioku/creator-signature/ed25519+ml-dsa-65";

const _: () = assert!(ML_DSA_SIGNATURE_LEN == <ml_dsa::EncodedSignature<MlDsa65> as hybrid_len::Len>::LEN);
const _: () = assert!(ML_DSA_VERIFYING_KEY_LEN == <ml_dsa::EncodedVerifyingKey<MlDsa65> as hybrid_len::Len>::LEN);

/// Longitud de los arrays de `hybrid-array` en tiempo de compilación, para
/// comprobar arriba que las constantes cuadran con las del crate.
mod hybrid_len {
    pub trait Len {
        const LEN: usize;
    }
    impl<N: ml_dsa::common::array::ArraySize> Len for ml_dsa::common::array::Array<u8, N> {
        const LEN: usize = N::USIZE;
    }
}

/// El mensaje que firma el creador para la base `db_id` con el bloque de
/// envoltorios `unsigned` (sin la firma).
pub(crate) fn message(db_id: &[u8; 16], unsigned: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(SIGNATURE_LABEL.len() + 1 + 16 + unsigned.len());
    m.extend_from_slice(SIGNATURE_LABEL);
    m.push(KEY_WRAP_RECIPIENTS);
    m.extend_from_slice(db_id);
    m.extend_from_slice(unsigned);
    m
}

/// Clave de verificación del creador: Ed25519 y ML-DSA-65.
#[derive(Clone)]
pub struct VerifyingKey {
    ed: ed25519_dalek::VerifyingKey,
    ml: ml_dsa::VerifyingKey<MlDsa65>,
}

impl VerifyingKey {
    /// Decodifica una clave de verificación. Falla con
    /// `Error::InvalidPublicKey` si la parte Ed25519 no es un punto válido o
    /// es de orden pequeño (una clave así aceptaría firmas que no prueban
    /// nada).
    pub fn from_bytes(bytes: &[u8; VERIFYING_KEY_LEN]) -> Result<Self> {
        let (ed_bytes, ml_bytes) = bytes.split_at(ed25519_dalek::PUBLIC_KEY_LENGTH);
        let mut ed_arr = [0u8; ed25519_dalek::PUBLIC_KEY_LENGTH];
        ed_arr.copy_from_slice(ed_bytes);
        let ed = ed25519_dalek::VerifyingKey::from_bytes(&ed_arr).map_err(|_| Error::InvalidPublicKey)?;
        if ed.is_weak() {
            return Err(Error::InvalidPublicKey);
        }
        let ml_enc = ml_dsa::EncodedVerifyingKey::<MlDsa65>::try_from(ml_bytes).map_err(|_| Error::InvalidPublicKey)?;
        Ok(VerifyingKey { ed, ml: ml_dsa::VerifyingKey::decode(&ml_enc) })
    }

    pub fn to_bytes(&self) -> [u8; VERIFYING_KEY_LEN] {
        let mut out = [0u8; VERIFYING_KEY_LEN];
        out[..ed25519_dalek::PUBLIC_KEY_LENGTH].copy_from_slice(self.ed.as_bytes());
        out[ed25519_dalek::PUBLIC_KEY_LENGTH..].copy_from_slice(&self.ml.encode());
        out
    }

    /// `Ok` solo si las DOS firmas verifican sobre `message`. Ed25519 con
    /// `verify_strict`, que rechaza firmas maleables y claves de orden
    /// pequeño.
    pub(crate) fn verify(&self, message: &[u8], signature: &[u8; SIGNATURE_LEN]) -> Result<()> {
        let (ed_sig, ml_sig) = signature.split_at(ED25519_SIGNATURE_LEN);
        let ed_sig = ed25519_dalek::Signature::from_slice(ed_sig).map_err(|_| Error::BadSignature)?;
        let ed_ok = self.ed.verify_strict(message, &ed_sig).is_ok();
        let ml_ok = ml_dsa::EncodedSignature::<MlDsa65>::try_from(ml_sig)
            .ok()
            .and_then(|enc| ml_dsa::Signature::<MlDsa65>::decode(&enc))
            .is_some_and(|sig| self.ml.verify_with_context(message, &[], &sig));
        if ed_ok && ml_ok {
            Ok(())
        } else {
            Err(Error::BadSignature)
        }
    }
}

/// Por bytes: `ml_dsa::VerifyingKey` tiene `PartialEq` pero no `Eq`, y su
/// codificación es canónica (una clave, unos bytes).
impl PartialEq for VerifyingKey {
    fn eq(&self, other: &Self) -> bool {
        self.to_bytes() == other.to_bytes()
    }
}

impl Eq for VerifyingKey {}

/// Sin los 1984 bytes: no son secretos, pero llenarían cualquier `{:?}`.
impl core::fmt::Debug for VerifyingKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VerifyingKey").finish_non_exhaustive()
    }
}

/// Clave de firma del creador: dos semillas de 32 bytes, una para Ed25519 y
/// otra para ML-DSA-65.
///
/// Las dos claves se borran de memoria al soltarla (feature `zeroize` de
/// `ed25519-dalek` y de `ml-dsa`), y `generate` borra la copia que sortea.
/// Las copias que salen de `to_bytes` o que se pasan a `from_bytes` son de
/// quien llama: bórrelas cuando ya no hagan falta.
pub struct SigningKey {
    ed: ed25519_dalek::SigningKey,
    ml: ml_dsa::SigningKey<MlDsa65>,
}

impl SigningKey {
    /// Clave nueva, sorteada de `/dev/urandom`.
    pub fn generate() -> Result<Self> {
        let mut seed = zeroize::Zeroizing::new([0u8; SIGNING_KEY_LEN]);
        crate::crypto::read_random(&mut seed[..])?;
        Ok(Self::from_bytes(&seed))
    }

    pub fn from_bytes(bytes: &[u8; SIGNING_KEY_LEN]) -> Self {
        // Copias en búferes que se borran al salir: las dos semillas tienen
        // que llegar como `&[u8; 32]` y `split_at` solo da rodajas.
        let mut ed_seed = zeroize::Zeroizing::new([0u8; ed25519_dalek::SECRET_KEY_LENGTH]);
        let mut ml_seed = zeroize::Zeroizing::new([0u8; 32]);
        ed_seed.copy_from_slice(&bytes[..ed25519_dalek::SECRET_KEY_LENGTH]);
        ml_seed.copy_from_slice(&bytes[ed25519_dalek::SECRET_KEY_LENGTH..]);
        SigningKey {
            ed: ed25519_dalek::SigningKey::from_bytes(&ed_seed),
            ml: ml_dsa::SigningKey::from_seed((&*ml_seed).into()),
        }
    }

    /// Las dos semillas, para guardarlas. Es el secreto entero: quien lo
    /// tenga puede crear bases que pasen por tuyas.
    pub fn to_bytes(&self) -> [u8; SIGNING_KEY_LEN] {
        let mut out = [0u8; SIGNING_KEY_LEN];
        out[..ed25519_dalek::SECRET_KEY_LENGTH].copy_from_slice(self.ed.as_bytes());
        // `as_seed` y no `to_seed`: este devolvería una copia por valor que
        // se soltaría sin borrar.
        out[ed25519_dalek::SECRET_KEY_LENGTH..].copy_from_slice(self.ml.as_seed());
        out
    }
}

const _: () = assert!(SIGNING_KEY_LEN == 64 && ed25519_dalek::SECRET_KEY_LENGTH == 32);

/// A mano: un `derive` volcaría las semillas.
impl core::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SigningKey").field("seeds", &"[redactado]").finish()
    }
}

/// Quien sabe firmar como creador.
///
/// Es un trait por la misma razón que `Decapsulator`: la clave de firma no
/// tiene que entrar en el proceso. Una implementación puede pasar el mensaje
/// a un HSM y devolver la firma. `SigningKey` es la implementación local.
///
/// `Db::create_for_recipients` comprueba la firma devuelta con
/// `verifying_key` antes de escribir nada, así que un `Signer` que firme con
/// otra clave, o que devuelva una firma rota, falla al crear con
/// `Error::BadSignature` y no deja una base que nadie podrá abrir.
pub trait Signer {
    /// La clave de verificación de quien firma.
    fn verifying_key(&self) -> VerifyingKey;

    /// La firma híbrida de `message`, en el formato descrito en el módulo:
    /// Ed25519 puro (64 bytes) seguido de ML-DSA-65 con contexto vacío
    /// (3309 bytes), las dos sobre `message` entero.
    fn sign(&self, message: &[u8]) -> Result<[u8; SIGNATURE_LEN]>;
}

impl Signer for SigningKey {
    fn verifying_key(&self) -> VerifyingKey {
        VerifyingKey { ed: self.ed.verifying_key(), ml: self.ml.expanded_key().verifying_key() }
    }

    fn sign(&self, message: &[u8]) -> Result<[u8; SIGNATURE_LEN]> {
        use ed25519_dalek::Signer as _;
        let mut out = [0u8; SIGNATURE_LEN];
        out[..ED25519_SIGNATURE_LEN].copy_from_slice(&self.ed.sign(message).to_bytes());
        // Firma con aleatoriedad («hedged», la variante por defecto de FIPS
        // 204): mezcla 32 bytes de `/dev/urandom` con la semilla, así que un
        // fallo de canal lateral en una firma no se repite exactamente.
        let mut rng = Urandom::default();
        let sig = self.ml.expanded_key().sign_randomized(message, &[], &mut rng);
        if let Some(e) = rng.failed {
            return Err(e);
        }
        // Con el contexto vacío y la aleatoriedad ya comprobada, el único
        // fallo que queda es agotar el muestreo de rechazo, que FIPS 204 da
        // por imposible en la práctica. No es una firma que no verifique.
        let sig = sig.map_err(|_| Error::SigningFailed)?;
        out[ED25519_SIGNATURE_LEN..].copy_from_slice(&sig.encode());
        Ok(out)
    }
}

/// `/dev/urandom` con la interfaz que pide `ml-dsa`. `crate::Error` no
/// implementa `core::error::Error`, así que el error real se guarda aquí y
/// `Signer::sign` lo devuelve tal cual.
#[derive(Default)]
struct Urandom {
    failed: Option<Error>,
}

#[derive(Debug)]
struct RandomUnavailable;

impl core::fmt::Display for RandomUnavailable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("no se pudo leer /dev/urandom")
    }
}

impl core::error::Error for RandomUnavailable {}

impl TryRng for Urandom {
    type Error = RandomUnavailable;

    fn try_next_u32(&mut self) -> core::result::Result<u32, Self::Error> {
        let mut b = [0u8; 4];
        self.try_fill_bytes(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn try_next_u64(&mut self) -> core::result::Result<u64, Self::Error> {
        let mut b = [0u8; 8];
        self.try_fill_bytes(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> core::result::Result<(), Self::Error> {
        crate::crypto::read_random(dst).map_err(|e| {
            self.failed = Some(e);
            RandomUnavailable
        })
    }
}

impl TryCryptoRng for Urandom {}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; SIGNING_KEY_LEN])
    }

    #[test]
    fn a_signature_verifies_with_its_own_key_only() {
        let (a, b) = (key(1), key(2));
        let sig = a.sign(b"hola").unwrap();
        assert_eq!(a.verifying_key().verify(b"hola", &sig), Ok(()));
        assert_eq!(a.verifying_key().verify(b"adios", &sig), Err(Error::BadSignature));
        assert_eq!(b.verifying_key().verify(b"hola", &sig), Err(Error::BadSignature));
    }

    /// Las dos mitades cuentan: romper solo una basta para que falle.
    #[test]
    fn both_halves_must_verify() {
        let a = key(1);
        let sig = a.sign(b"m").unwrap();
        for i in [0, 63, ED25519_SIGNATURE_LEN, SIGNATURE_LEN - 1] {
            let mut bad = sig;
            bad[i] ^= 1;
            assert_eq!(a.verifying_key().verify(b"m", &bad), Err(Error::BadSignature), "byte {i}");
        }
    }

    /// Una mitad cambiada por la de otra clave tampoco pasa: no se puede
    /// combinar la Ed25519 de una firma con la ML-DSA de otra.
    #[test]
    fn halves_from_different_keys_do_not_mix() {
        let (a, b) = (key(1), key(2));
        let mut mixed = a.sign(b"m").unwrap();
        let other = b.sign(b"m").unwrap();
        mixed[ED25519_SIGNATURE_LEN..].copy_from_slice(&other[ED25519_SIGNATURE_LEN..]);
        assert_eq!(a.verifying_key().verify(b"m", &mixed), Err(Error::BadSignature));
        assert_eq!(b.verifying_key().verify(b"m", &mixed), Err(Error::BadSignature));
    }

    #[test]
    fn keys_round_trip_through_bytes() {
        let a = SigningKey::generate().unwrap();
        let again = SigningKey::from_bytes(&a.to_bytes());
        assert_eq!(again.verifying_key(), a.verifying_key());
        let vk = a.verifying_key();
        assert_eq!(VerifyingKey::from_bytes(&vk.to_bytes()).unwrap(), vk);
    }

    /// Una clave Ed25519 de orden pequeño aceptaría firmas que no prueban
    /// nada: se rechaza al decodificar. La identidad (y = 1) es la más
    /// sencilla de ellas.
    #[test]
    fn a_weak_ed25519_key_is_refused() {
        let mut bytes = key(1).verifying_key().to_bytes();
        bytes[..32].fill(0);
        bytes[0] = 1;
        assert_eq!(VerifyingKey::from_bytes(&bytes), Err(Error::InvalidPublicKey));
    }

    #[test]
    fn the_debug_output_hides_the_seeds() {
        let a = key(0xab);
        let shown = alloc::format!("{a:?}");
        assert!(!shown.contains("171"), "{shown}");
        assert!(shown.contains("redactado"));
    }
}
