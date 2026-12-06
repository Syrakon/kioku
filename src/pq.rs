//! Envoltorio post-cuántico de la clave de datos: X-Wing (X25519 +
//! ML-KEM-768) a una o varias claves públicas. Feature `pq`.
//!
//! **No cambia cómo se cifran los datos.** Las páginas siguen con
//! XChaCha20-Poly1305 o AES-256-GCM-SIV bajo una clave de datos aleatoria de
//! 256 bits, que ya resiste a un ordenador cuántico. Lo que cambia es cómo se
//! protege esa clave de datos: en vez de envolverla con una clave maestra
//! simétrica que tiene que estar allí donde se abre la base, se envuelve para
//! claves públicas. Quien crea la base solo necesita las públicas; para
//! abrirla hace falta la privada de UNO de los destinatarios, y esa privada
//! puede quedarse en un HSM o en un servicio de custodia (`Decapsulator`).
//!
//! **Híbrido a propósito.** X-Wing combina los secretos de X25519 y de
//! ML-KEM-768 con SHA3-256: romper el envoltorio exige romper los dos.
//! ML-KEM es joven y la implementación de RustCrypto no está auditada; si
//! apareciera un fallo en ella, X25519 sigue protegiendo frente a un
//! atacante clásico. Ver `docs/criptografia.md` §4.3.
//!
//! # Firma del creador
//!
//! Con claves públicas, cualquiera que tenga la pública de un destinatario
//! podría crear un fichero entero, con su propia clave de datos, que la
//! privada abre sin quejarse. Por eso el bloque de envoltorios va firmado
//! por el creador (Ed25519 + ML-DSA-65, ver `sign`), y
//! `Db::open_with_decapsulator` exige la clave de verificación del creador y
//! comprueba la firma antes de desencapsular nada. La firma es obligatoria:
//! si fuera opcional, quien abriera sin comprobarla perdería la garantía sin
//! enterarse.
//!
//! # Formato de los envoltorios
//!
//! Bytes crudos en páginas consecutivas a partir de la 3 (ver
//! `meta::RecipientsRef` y `tx::recipient_pages`):
//!
//! ```text
//!  0        n — número de destinatarios (1..=MAX_RECIPIENTS)
//!  1..      n entradas de ENTRY_LEN = 1180 bytes:
//!             texto cifrado X-Wing (1120)
//!             clave de datos envuelta con ChaCha20-Poly1305 bajo el
//!             secreto compartido (crypto::WRAPPED_KEY_LEN = 60)
//!  1+1180n  firma del creador (SIGNATURE_LEN = 3373) sobre todo lo
//!             anterior, el esquema y el db_id (ver `sign`)
//! ```
//!
//! Los datos asociados de cada envoltorio son `WRAP_AD_LABEL || esquema ||
//! db_id`: atan el envoltorio a este esquema (`docs/criptografia.md` §4.2,
//! punto 4) y a esta base.
//!
//! No hay nada que identifique a cada destinatario. Al abrir se prueban las
//! entradas una a una; ML-KEM rechaza de forma implícita un texto cifrado
//! que no es para esta clave (devuelve un secreto aleatorio), así que una
//! entrada ajena solo falla al desenvolver.

use alloc::vec::Vec;

use crate::crypto::{WRAPPED_KEY_LEN, WRAP_NONCE_LEN};
use crate::meta::KEY_WRAP_RECIPIENTS;
use crate::{Error, Result};
use x_wing::{KeyExport, TryDecapsulate, TryKeyInit};

mod sign;

pub use sign::{Signer, SigningKey, VerifyingKey, SIGNATURE_LABEL, SIGNATURE_LEN, SIGNING_KEY_LEN, VERIFYING_KEY_LEN};

/// Bytes de una clave pública X-Wing: ML-KEM-768 (1184) || X25519 (32).
pub const PUBLIC_KEY_LEN: usize = x_wing::ENCAPSULATION_KEY_SIZE;
/// Bytes de una clave privada X-Wing: la semilla de la que se derivan las dos
/// mitades.
pub const SECRET_KEY_LEN: usize = x_wing::DECAPSULATION_KEY_SIZE;
/// Bytes de un texto cifrado X-Wing: ML-KEM-768 (1088) || X25519 (32).
pub const CIPHERTEXT_LEN: usize = x_wing::CIPHERTEXT_SIZE;
/// Bytes de un secreto compartido X-Wing.
pub const SHARED_SECRET_LEN: usize = 32;
/// Destinatarios como máximo por base. Cabe en el byte de cuenta con mucho
/// margen; el tope está para que una cuenta corrupta no dimensione una lectura
/// de cientos de KB antes de que nada esté autenticado. 16 entradas y la
/// firma son 22,3 KB.
pub const MAX_RECIPIENTS: usize = 16;

/// Bytes de una entrada del bloque de envoltorios.
pub(crate) const ENTRY_LEN: usize = CIPHERTEXT_LEN + WRAPPED_KEY_LEN;

/// Etiqueta de dominio de los datos asociados de cada envoltorio.
const WRAP_AD_LABEL: &[u8] = b"kioku/key-wrap/x-wing";

/// Longitud del bloque de envoltorios para `n` destinatarios, firma incluida.
pub(crate) fn blob_len(n: usize) -> usize {
    1 + n * ENTRY_LEN + SIGNATURE_LEN
}

/// Longitud máxima que puede declarar una meta. `tx` la usa para rechazar un
/// `blob_len` absurdo antes de leer nada.
pub(crate) const MAX_BLOB_LEN: usize = 1 + MAX_RECIPIENTS * ENTRY_LEN + SIGNATURE_LEN;

/// Clave pública X-Wing de un destinatario.
#[derive(Clone, PartialEq, Eq)]
pub struct PublicKey(x_wing::EncapsulationKey);

impl PublicKey {
    /// Decodifica una clave pública. Falla con `Error::InvalidPublicKey` si la
    /// parte ML-KEM-768 no pasa la comprobación de módulo de FIPS 203.
    pub fn from_bytes(bytes: &[u8; PUBLIC_KEY_LEN]) -> Result<Self> {
        x_wing::EncapsulationKey::new_from_slice(bytes)
            .map(PublicKey)
            .map_err(|_| Error::InvalidPublicKey)
    }

    pub fn to_bytes(&self) -> [u8; PUBLIC_KEY_LEN] {
        let mut out = [0u8; PUBLIC_KEY_LEN];
        out.copy_from_slice(&self.0.to_bytes());
        out
    }
}

/// Sin los 1216 bytes: no son secretos, pero llenarían cualquier `{:?}`.
impl core::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PublicKey").finish_non_exhaustive()
    }
}

/// Clave privada X-Wing: una semilla de 32 bytes.
///
/// Rechaza los textos cifrados cuya mitad X25519 no contribuye al secreto
/// (`x_wing::DecapsulationKeyRejectNonContrib`): es el comportamiento más
/// estricto de los dos que el borrador admite, y una base sana nunca lleva uno
/// de esos, porque kioku sortea la clave efímera de cada envoltorio.
///
/// La semilla se borra de memoria al soltar la clave (feature `zeroize` de
/// `x-wing`), y `generate` borra la copia que sortea. Las copias que salen
/// de `to_bytes` o que se pasan a `from_bytes` son de quien llama: bórrelas
/// cuando ya no hagan falta (por ejemplo con `zeroize::Zeroizing`).
#[derive(Clone)]
pub struct SecretKey(x_wing::DecapsulationKeyRejectNonContrib);

impl SecretKey {
    /// Clave nueva, sorteada de `/dev/urandom`.
    pub fn generate() -> Result<Self> {
        use x_wing::KeyInit as _;
        // La semilla se queda en este búfer, que se borra al salir, y la
        // clave se construye desde una referencia: no queda ninguna copia
        // suelta en la pila.
        let mut seed = zeroize::Zeroizing::new([0u8; SECRET_KEY_LEN]);
        crate::crypto::read_random(&mut seed[..])?;
        let key: &x_wing::Key<x_wing::DecapsulationKeyRejectNonContrib> = (&*seed).into();
        Ok(SecretKey(x_wing::DecapsulationKeyRejectNonContrib::new(key)))
    }

    pub fn from_bytes(seed: [u8; SECRET_KEY_LEN]) -> Self {
        SecretKey(seed.into())
    }

    /// La semilla, para guardarla. Es el secreto entero: quien la tenga abre
    /// la base.
    pub fn to_bytes(&self) -> [u8; SECRET_KEY_LEN] {
        let mut out = [0u8; SECRET_KEY_LEN];
        out.copy_from_slice(&self.0.to_bytes());
        out
    }

    pub fn public_key(&self) -> PublicKey {
        use x_wing::Decapsulator as _;
        PublicKey(self.0.encapsulation_key().clone())
    }
}

/// A mano por la misma razón que `Encryption`: un `derive` volcaría la
/// semilla.
impl core::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SecretKey").field("seed", &"[redactado]").finish()
    }
}

/// Quien sabe desencapsular con la clave privada de un destinatario.
///
/// Es un trait y no una `SecretKey` a secas para que la privada no tenga que
/// entrar en el proceso: una implementación puede pasar el texto cifrado a un
/// HSM o a un servicio de custodia y devolver solo el secreto compartido.
/// `SecretKey` es la implementación local.
pub trait Decapsulator {
    /// El secreto compartido X-Wing de `ciphertext`.
    ///
    /// `Err(Error::Decrypt { .. })` significa «este texto cifrado no es para
    /// mí»: la apertura lo salta y prueba la siguiente entrada. Cualquier otro
    /// error (un HSM que no responde, por ejemplo) detiene la apertura y llega
    /// tal cual a quien llamó a `Db::open_with_decapsulator`.
    fn decapsulate(&self, ciphertext: &[u8; CIPHERTEXT_LEN]) -> Result<[u8; SHARED_SECRET_LEN]>;
}

impl Decapsulator for SecretKey {
    fn decapsulate(&self, ciphertext: &[u8; CIPHERTEXT_LEN]) -> Result<[u8; SHARED_SECRET_LEN]> {
        let ct = x_wing::Ciphertext::try_from(&ciphertext[..]).map_err(|_| Error::Decrypt { page: 0 })?;
        let ss = self.0.try_decapsulate(&ct).map_err(|_| Error::Decrypt { page: 0 })?;
        let mut out = [0u8; SHARED_SECRET_LEN];
        out.copy_from_slice(&ss);
        Ok(out)
    }
}

/// Datos asociados de los envoltorios de la base `db_id`.
fn wrap_ad(db_id: &[u8; 16]) -> [u8; WRAP_AD_LABEL.len() + 1 + 16] {
    let mut ad = [0u8; WRAP_AD_LABEL.len() + 1 + 16];
    ad[..WRAP_AD_LABEL.len()].copy_from_slice(WRAP_AD_LABEL);
    ad[WRAP_AD_LABEL.len()] = KEY_WRAP_RECIPIENTS;
    ad[WRAP_AD_LABEL.len() + 1..].copy_from_slice(db_id);
    ad
}

/// El bloque de envoltorios de `data_key` para `recipients`, firmado por
/// `creator`.
///
/// La aleatoriedad de cada encapsulación (64 bytes: 32 para ML-KEM y 32 para
/// la clave efímera X25519) sale de `/dev/urandom`, igual que el resto de la
/// aleatoriedad del crate, y se usa una sola vez.
///
/// `Error::BadFormat` sin destinatarios o con más de `MAX_RECIPIENTS`.
/// `Error::BadSignature` si la firma que devuelve `creator` no verifica con
/// su propia `verifying_key`: mejor fallar al crear que dejar una base que
/// nadie podrá abrir.
pub(crate) fn seal_blob(
    recipients: &[PublicKey],
    data_key: &[u8; 32],
    db_id: &[u8; 16],
    creator: &dyn Signer,
) -> Result<Vec<u8>> {
    if recipients.is_empty() || recipients.len() > MAX_RECIPIENTS {
        return Err(Error::BadFormat);
    }
    let ad = wrap_ad(db_id);
    let mut blob = Vec::with_capacity(blob_len(recipients.len()));
    blob.push(recipients.len() as u8);
    for pk in recipients {
        let mut randomness = [0u8; x_wing::ENCAPSULATION_RANDOMNESS_SIZE];
        crate::crypto::read_random(&mut randomness)?;
        let (ct, ss) = pk.0.encapsulate_deterministic(&randomness.into());
        let mut kek = [0u8; SHARED_SECRET_LEN];
        kek.copy_from_slice(&ss);
        let nonce = crate::crypto::generate_wrap_nonce()?;
        let wrapped = crate::crypto::wrap_key_with_ad(&kek, data_key, nonce, &ad)?;
        blob.extend_from_slice(&ct);
        blob.extend_from_slice(&wrapped);
    }
    let message = sign::message(db_id, &blob);
    let signature = creator.sign(&message)?;
    creator.verifying_key().verify(&message, &signature)?;
    blob.extend_from_slice(&signature);
    debug_assert_eq!(blob.len(), blob_len(recipients.len()));
    Ok(blob)
}

/// Comprueba la firma de `creator` y saca la clave de datos del bloque de
/// envoltorios con `dec`.
///
/// `Err(Error::Corrupt { page: first_page, kind: MetaMismatch })` si el bloque
/// no tiene la forma que su propia cuenta dice. `Err(Error::BadSignature)`
/// si la firma no verifica con `creator`; se comprueba ANTES de desencapsular,
/// así que un bloque fabricado por otro nunca llega a `dec` (que puede ser un
/// HSM). `Err(Error::Decrypt { page: 0 })` si ninguna entrada es para `dec`,
/// igual que una clave maestra equivocada en el esquema simétrico.
pub(crate) fn open_blob(
    blob: &[u8],
    db_id: &[u8; 16],
    creator: &VerifyingKey,
    dec: &dyn Decapsulator,
    first_page: crate::PageNo,
) -> Result<[u8; 32]> {
    let malformed = Error::Corrupt { page: first_page, kind: crate::CorruptKind::MetaMismatch };
    let n = *blob.first().ok_or(malformed)? as usize;
    if n == 0 || n > MAX_RECIPIENTS || blob.len() != blob_len(n) {
        return Err(malformed);
    }
    let (unsigned, signature) = blob.split_at(blob.len() - SIGNATURE_LEN);
    let signature = signature.first_chunk::<SIGNATURE_LEN>().ok_or(malformed)?;
    creator.verify(&sign::message(db_id, unsigned), signature)?;
    let ad = wrap_ad(db_id);
    let (entries, rest) = unsigned[1..].as_chunks::<ENTRY_LEN>();
    debug_assert!(rest.is_empty());
    for entry in entries {
        let mut ct = [0u8; CIPHERTEXT_LEN];
        ct.copy_from_slice(&entry[..CIPHERTEXT_LEN]);
        let kek = match dec.decapsulate(&ct) {
            Ok(ss) => ss,
            Err(Error::Decrypt { .. }) => continue,
            Err(e) => return Err(e),
        };
        let mut wrapped = [0u8; WRAPPED_KEY_LEN];
        wrapped.copy_from_slice(&entry[CIPHERTEXT_LEN..]);
        if let Ok(key) = crate::crypto::unwrap_key_with_ad(&kek, &wrapped, &ad) {
            return Ok(key);
        }
    }
    Err(Error::Decrypt { page: 0 })
}

const _: () = assert!(WRAP_NONCE_LEN == 12);

#[cfg(test)]
mod tests {
    use super::*;

    const DB: [u8; 16] = [7u8; 16];

    fn key(seed: u8) -> SecretKey {
        SecretKey::from_bytes([seed; SECRET_KEY_LEN])
    }

    fn creator() -> SigningKey {
        SigningKey::from_bytes(&[0x42; SIGNING_KEY_LEN])
    }

    fn seal(recipients: &[PublicKey], data_key: &[u8; 32], db_id: &[u8; 16]) -> Result<Vec<u8>> {
        seal_blob(recipients, data_key, db_id, &creator())
    }

    fn open(blob: &[u8], db_id: &[u8; 16], dec: &dyn Decapsulator) -> Result<[u8; 32]> {
        open_blob(blob, db_id, &creator().verifying_key(), dec, 3)
    }

    /// Vuelve a firmar el bloque como si fuera de `db_id`: para probar las
    /// defensas que hay DETRÁS de la firma, como si quien lo manipula tuviera
    /// la clave de creador.
    fn resign(blob: &mut Vec<u8>, db_id: &[u8; 16]) {
        blob.truncate(blob.len() - SIGNATURE_LEN);
        let sig = creator().sign(&sign::message(db_id, blob)).unwrap();
        blob.extend_from_slice(&sig);
    }

    #[test]
    fn every_recipient_recovers_the_data_key() {
        let (a, b) = (key(1), key(2));
        let data_key = [0x5a; 32];
        let blob = seal(&[a.public_key(), b.public_key()], &data_key, &DB).unwrap();
        assert_eq!(blob.len(), blob_len(2));
        assert_eq!(open(&blob, &DB, &a).unwrap(), data_key);
        assert_eq!(open(&blob, &DB, &b).unwrap(), data_key);
    }

    #[test]
    fn a_key_that_is_not_a_recipient_gets_decrypt() {
        let blob = seal(&[key(1).public_key()], &[1; 32], &DB).unwrap();
        assert_eq!(open(&blob, &DB, &key(9)), Err(Error::Decrypt { page: 0 }));
    }

    /// El `db_id` entra en la firma: un bloque trasplantado de otra base no
    /// pasa de ahí.
    #[test]
    fn the_signature_is_bound_to_the_database_id() {
        let a = key(1);
        let blob = seal(&[a.public_key()], &[1; 32], &DB).unwrap();
        assert_eq!(open(&blob, &[8u8; 16], &a), Err(Error::BadSignature));
    }

    /// El `db_id` también entra en los datos asociados de cada envoltorio:
    /// aunque la firma se rehiciera para otra base, la clave no sale.
    #[test]
    fn the_wrap_is_bound_to_the_database_id_behind_the_signature() {
        let a = key(1);
        let mut blob = seal(&[a.public_key()], &[1; 32], &DB).unwrap();
        resign(&mut blob, &[8u8; 16]);
        assert_eq!(open(&blob, &[8u8; 16], &a), Err(Error::Decrypt { page: 0 }));
    }

    /// Cualquier byte cambiado, en una entrada o en la firma, rompe la firma
    /// para todos los destinatarios.
    #[test]
    fn any_change_to_the_blob_breaks_the_signature() {
        let (a, b) = (key(1), key(2));
        let blob = seal(&[a.public_key(), b.public_key()], &[3; 32], &DB).unwrap();
        for i in [1 + 100, 1 + ENTRY_LEN + 5, blob.len() - SIGNATURE_LEN, blob.len() - 1] {
            let mut bad = blob.clone();
            bad[i] ^= 1;
            assert_eq!(open(&bad, &DB, &a), Err(Error::BadSignature), "byte {i}");
            assert_eq!(open(&bad, &DB, &b), Err(Error::BadSignature), "byte {i}");
        }
    }

    /// Detrás de la firma, una entrada dañada solo falla para su
    /// destinatario.
    #[test]
    fn behind_the_signature_a_damaged_entry_only_fails_for_its_own_recipient() {
        let (a, b) = (key(1), key(2));
        let mut blob = seal(&[a.public_key(), b.public_key()], &[3; 32], &DB).unwrap();
        blob[1 + 100] ^= 1;
        resign(&mut blob, &DB);
        assert_eq!(open(&blob, &DB, &a), Err(Error::Decrypt { page: 0 }));
        assert_eq!(open(&blob, &DB, &b).unwrap(), [3; 32]);
    }

    /// Un bloque firmado por otro creador no llega a desencapsularse: la
    /// firma se comprueba antes, así que un HSM nunca ve sus textos cifrados.
    #[test]
    fn a_blob_from_another_creator_never_reaches_the_decapsulator() {
        struct MustNotBeCalled;
        impl Decapsulator for MustNotBeCalled {
            fn decapsulate(&self, _: &[u8; CIPHERTEXT_LEN]) -> Result<[u8; 32]> {
                panic!("se desencapsuló un bloque con la firma de otro creador");
            }
        }
        let forger = SigningKey::from_bytes(&[0x66; SIGNING_KEY_LEN]);
        let blob = seal_blob(&[key(1).public_key()], &[0; 32], &DB, &forger).unwrap();
        assert_eq!(open(&blob, &DB, &MustNotBeCalled), Err(Error::BadSignature));
    }

    /// Un `Signer` que firma con una clave distinta de la que anuncia falla
    /// al crear, no al abrir.
    #[test]
    fn a_signer_whose_signature_does_not_match_its_key_fails_at_creation() {
        struct Liar(SigningKey, SigningKey);
        impl Signer for Liar {
            fn verifying_key(&self) -> VerifyingKey {
                self.0.verifying_key()
            }
            fn sign(&self, m: &[u8]) -> Result<[u8; SIGNATURE_LEN]> {
                self.1.sign(m)
            }
        }
        let liar = Liar(creator(), SigningKey::from_bytes(&[0x66; SIGNING_KEY_LEN]));
        assert_eq!(seal_blob(&[key(1).public_key()], &[0; 32], &DB, &liar), Err(Error::BadSignature));
    }

    #[test]
    fn recipient_count_is_bounded() {
        assert_eq!(seal(&[], &[0; 32], &DB), Err(Error::BadFormat));
        let many: Vec<PublicKey> = (0..=MAX_RECIPIENTS).map(|i| key(i as u8).public_key()).collect();
        assert_eq!(seal(&many, &[0; 32], &DB), Err(Error::BadFormat));
    }

    #[test]
    fn a_blob_whose_length_contradicts_its_count_is_rejected() {
        let a = key(1);
        let mut blob = seal(&[a.public_key()], &[0; 32], &DB).unwrap();
        blob[0] = 2;
        assert!(matches!(open(&blob, &DB, &a), Err(Error::Corrupt { page: 3, .. })));
        assert!(matches!(open(&[], &DB, &a), Err(Error::Corrupt { .. })));
    }

    /// Un error que no es `Decrypt` (un HSM caído) para la apertura en vez de
    /// pasar a la siguiente entrada.
    #[test]
    fn a_decapsulator_failure_other_than_decrypt_stops_the_open() {
        struct Down;
        impl Decapsulator for Down {
            fn decapsulate(&self, _: &[u8; CIPHERTEXT_LEN]) -> Result<[u8; 32]> {
                Err(Error::Io(crate::IoError::Other(5)))
            }
        }
        let blob = seal(&[key(1).public_key()], &[0; 32], &DB).unwrap();
        assert_eq!(open(&blob, &DB, &Down), Err(Error::Io(crate::IoError::Other(5))));
    }

    #[test]
    fn keys_roundtrip_through_bytes() {
        let a = key(4);
        assert_eq!(SecretKey::from_bytes(a.to_bytes()).public_key(), a.public_key());
        let pk = a.public_key();
        assert_eq!(PublicKey::from_bytes(&pk.to_bytes()).unwrap(), pk);
    }

    /// FIPS 203 exige que cada coeficiente de la clave pública ML-KEM esté
    /// reducido módulo q = 3329. Todo a 0xff no lo está.
    #[test]
    fn a_public_key_that_fails_the_fips_203_check_is_rejected() {
        assert_eq!(PublicKey::from_bytes(&[0xff; PUBLIC_KEY_LEN]), Err(Error::InvalidPublicKey));
    }

    #[test]
    fn debug_does_not_print_the_seed() {
        let s = alloc::format!("{:?}", key(0xab));
        assert!(!s.contains("171"), "{s}");
        assert!(s.contains("redactado"));
    }
}
