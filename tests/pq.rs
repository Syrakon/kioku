//! Bases con la clave de datos envuelta para claves públicas X-Wing
//! (`Db::create_for_recipients`, `Db::open_with_decapsulator`), de punta a
//! punta: crear, escribir, reabrir con cada destinatario, la firma del
//! creador, y lo que tiene que fallar.
#![cfg(feature = "pq")]

use std::sync::Arc;

use kioku::pq::{Decapsulator, SecretKey, Signer, SigningKey, VerifyingKey, CIPHERTEXT_LEN, SIGNATURE_LEN};
use kioku::storage::MemStorage;
use kioku::{Algorithm, CorruptKind, Db, Encryption, Error, Options, Storage};

const ALG: Algorithm = Algorithm::XChaCha20Poly1305;

fn opts(page_size: u32) -> Options {
    Options { page_size, ..Options::default() }
}

fn key(seed: u8) -> SecretKey {
    SecretKey::from_bytes([seed; 32])
}

/// El creador de todas las bases de estas pruebas.
fn creator() -> SigningKey {
    SigningKey::from_bytes(&[0x42; 64])
}

fn vk() -> VerifyingKey {
    creator().verifying_key()
}

/// Crea una base para `recipients`, escribe unas cuantas claves y la cierra.
fn create_with(page_size: u32, recipients: &[&SecretKey]) -> Arc<MemStorage> {
    let s = Arc::new(MemStorage::new());
    let pks: Vec<_> = recipients.iter().map(|k| k.public_key()).collect();
    let db = Db::create_for_recipients(Box::new(s.clone()), opts(page_size), ALG, &pks, &creator()).unwrap();
    let mut tx = db.begin_write().unwrap();
    for i in 0u32..200 {
        tx.put(0x01, &i.to_be_bytes(), b"valor secreto").unwrap();
    }
    tx.commit().unwrap();
    assert!(db.audit_pages().unwrap());
    drop(db);
    s
}

fn assert_contents(db: &Db) {
    let r = db.begin_read();
    for i in 0u32..200 {
        assert_eq!(r.get(0x01, &i.to_be_bytes()).unwrap().as_deref(), Some(&b"valor secreto"[..]));
    }
}

#[test]
fn every_recipient_opens_the_database() {
    let (a, b) = (key(1), key(2));
    let s = create_with(512, &[&a, &b]);
    for k in [&a, &b] {
        let db = Db::open_with_decapsulator(Box::new(s.clone()), opts(512), ALG, k, &vk()).unwrap();
        assert_contents(&db);
        assert!(db.audit_pages().unwrap());
    }
}

#[test]
fn a_key_that_is_not_a_recipient_cannot_open_it() {
    let s = create_with(512, &[&key(1)]);
    let r = Db::open_with_decapsulator(Box::new(s), opts(512), ALG, &key(9), &vk());
    assert!(matches!(r, Err(Error::Decrypt { page: 0 })));
}

/// Los datos de las páginas siguen cifrados: el texto en claro no aparece
/// en ningún sitio del fichero.
#[test]
fn the_pages_are_encrypted() {
    let s = create_with(512, &[&key(1)]);
    let bytes = s.snapshot();
    assert!(!bytes.windows(13).any(|w| w == b"valor secreto"));
}

/// Con páginas de 512 B, tres destinatarios y la firma ocupan 6914 bytes:
/// catorce páginas que cruzan la posición definitiva de la meta B (la 8). El
/// bloque la salta, la meta B se reubica en el primer commit y la base sigue
/// abriendo y auditando limpia, también tras más escrituras.
#[test]
fn a_blob_that_crosses_the_meta_b_target_still_works() {
    let ks = [key(1), key(2), key(3)];
    let s = create_with(512, &[&ks[0], &ks[1], &ks[2]]);
    for k in &ks {
        let db = Db::open_with_decapsulator(Box::new(s.clone()), opts(512), ALG, k, &vk()).unwrap();
        assert_contents(&db);
        let mut tx = db.begin_write().unwrap();
        for i in 1000u32..3000 {
            tx.put(0x02, &i.to_be_bytes(), &[7u8; 40]).unwrap();
        }
        tx.commit().unwrap();
        assert!(db.audit_pages().unwrap());
    }
    let db = Db::open_with_decapsulator(Box::new(s), opts(512), ALG, &ks[2], &vk()).unwrap();
    assert_contents(&db);
    assert!(db.audit_pages().unwrap());
}

#[test]
fn works_with_every_page_size() {
    for ps in [512u32, 1024, 2048, 4096, 32768] {
        let (a, b) = (key(1), key(2));
        let s = create_with(ps, &[&a, &b]);
        let db = Db::open_with_decapsulator(Box::new(s), opts(ps), ALG, &b, &vk()).unwrap();
        assert_contents(&db);
        assert!(db.audit_pages().unwrap(), "page_size {ps}");
    }
}

/// Una base simétrica no cambia: misma versión de formato (3) y ni un byte
/// más.
#[test]
fn a_symmetric_database_is_untouched() {
    let s = Arc::new(MemStorage::new());
    let o = Options { encryption: Some(Encryption { key: [3; 32], algorithm: ALG }), ..opts(512) };
    drop(Db::create(Box::new(s.clone()), o).unwrap());
    let bytes = s.snapshot();
    assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), kioku::header::FORMAT_MAJOR);
    assert_eq!(bytes.len(), 3 * 512);
}

/// La base con destinatarios lleva la versión 4 en la cabecera: un binario
/// anterior dice `VersionTooNew`.
#[test]
fn a_recipients_database_is_format_4() {
    let s = create_with(512, &[&key(1)]);
    let bytes = s.snapshot();
    assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), kioku::header::FORMAT_MAJOR_RECIPIENTS);
}

/// Cada vía rechaza la base del otro esquema con `UnsupportedKeyWrap`, y
/// no con «clave incorrecta».
#[test]
fn each_open_path_rejects_the_other_scheme() {
    let s = create_with(512, &[&key(1)]);
    let with_master = Options { encryption: Some(Encryption { key: [3; 32], algorithm: ALG }), ..opts(512) };
    assert!(matches!(
        Db::open(Box::new(s.clone()), with_master),
        Err(Error::UnsupportedKeyWrap { scheme: 1 })
    ));
    assert!(matches!(Db::open(Box::new(s), opts(512)), Err(Error::UnsupportedKeyWrap { scheme: 1 })));

    let sym = Arc::new(MemStorage::new());
    drop(Db::create(Box::new(sym.clone()), with_master).unwrap());
    assert!(matches!(
        Db::open_with_decapsulator(Box::new(sym), opts(512), ALG, &key(1), &vk()),
        Err(Error::UnsupportedKeyWrap { scheme: 0 })
    ));

    let plain = Arc::new(MemStorage::new());
    drop(Db::create(Box::new(plain.clone()), opts(512)).unwrap());
    assert!(matches!(
        Db::open_with_decapsulator(Box::new(plain), opts(512), ALG, &key(1), &vk()),
        Err(Error::BadFormat)
    ));
}

#[test]
fn a_master_key_and_recipients_together_are_refused() {
    let with_master = Options { encryption: Some(Encryption { key: [3; 32], algorithm: ALG }), ..opts(512) };
    let r = Db::create_for_recipients(Box::new(MemStorage::new()), with_master, ALG, &[key(1).public_key()], &creator());
    assert!(matches!(r, Err(Error::BadFormat)));
    let r = Db::create_for_recipients(Box::new(MemStorage::new()), opts(512), ALG, &[], &creator());
    assert!(matches!(r, Err(Error::BadFormat)));
}

/// Un número de destinatarios fuera de rango se rechaza antes de tocar el
/// almacenamiento: no queda una cabecera de formato 4 sin metas que luego
/// se diagnosticaría como corrupción.
#[test]
fn a_bad_recipient_count_writes_nothing() {
    let too_many: Vec<_> = (0..=kioku::pq::MAX_RECIPIENTS).map(|i| key(i as u8).public_key()).collect();
    for recipients in [&[][..], &too_many[..]] {
        let s = Arc::new(MemStorage::new());
        let r = Db::create_for_recipients(Box::new(Arc::clone(&s)), opts(512), ALG, recipients, &creator());
        assert!(matches!(r, Err(Error::BadFormat)));
        assert!(s.snapshot().is_empty(), "{} destinatarios: el almacenamiento no está vacío", recipients.len());
    }
}

/// Un byte dañado en las páginas de envoltorios se diagnostica como
/// corrupción de esas páginas, no como clave incorrecta.
#[test]
fn a_damaged_wrap_page_is_reported_as_corruption() {
    let a = key(1);
    let s = create_with(512, &[&a]);
    let mut bytes = s.snapshot();
    bytes[3 * 512 + 100] ^= 1;
    s.restore(bytes);
    let r = Db::open_with_decapsulator(Box::new(s), opts(512), ALG, &a, &vk());
    assert!(matches!(r, Err(Error::Corrupt { page: 3, kind: CorruptKind::Checksum })));
}

/// Quien cambia una entrada y arregla el CRC del bloque en las dos ranuras
/// (con sus CRC de ranura) pasa el CRC, pero no la firma: la apertura se para
/// con `BadSignature` para TODOS los destinatarios, también para el dueño de
/// la entrada cambiada, y antes de desencapsular nada.
#[test]
fn a_tampered_blob_with_a_fixed_crc_fails_the_signature() {
    let (a, b) = (key(1), key(2));
    let s = create_with(512, &[&a, &b]);
    let mut bytes = s.snapshot();
    let blob_len = 1 + 2 * 1180 + SIGNATURE_LEN;
    bytes[3 * 512 + 10] ^= 1;
    let new_crc = kioku_crc(&read_blob(&bytes, blob_len));
    // La meta B ya no está en la página 2: las 200 claves llevan el fichero
    // más allá de 4 KB y el commit la reubicó. Su página la dice la cabecera.
    let meta_b = u32::from_le_bytes(bytes[44..48].try_into().unwrap()) as usize;
    for slot_page in [1usize, meta_b] {
        let off = slot_page * 512;
        bytes[off + 48..off + 52].copy_from_slice(&new_crc.to_le_bytes());
        let end = off + kioku::meta::META_SIZE;
        let crc = kioku_crc(&bytes[off..end - 4]);
        bytes[end - 4..end].copy_from_slice(&crc.to_le_bytes());
    }
    s.restore(bytes);
    for k in [&a, &b] {
        let r = Db::open_with_decapsulator(Box::new(s.clone()), opts(512), ALG, k, &vk());
        assert!(matches!(r, Err(Error::BadSignature)), "{:?}", r.err());
    }
}

/// Detrás de la firma, el tag de la meta sigue autenticando la referencia a
/// los envoltorios (bytes 40..52). Se simula a quien tiene la clave de
/// creador: cambia la entrada de A, vuelve a firmar el bloque y arregla el
/// CRC del bloque en las dos ranuras. La firma verifica; B desenvuelve su
/// clave, pero el tag ya no cuadra (`MetaAuth`). A no puede desenvolver su
/// entrada (`Decrypt`).
#[test]
fn behind_the_signature_the_meta_tag_authenticates_the_reference() {
    let (a, b) = (key(1), key(2));
    let s = create_with(512, &[&a, &b]);
    let mut bytes = s.snapshot();
    let blob_len = 1 + 2 * 1180 + SIGNATURE_LEN;
    let mut blob = read_blob(&bytes, blob_len);
    blob[10] ^= 1;
    let unsigned = blob_len - SIGNATURE_LEN;
    let mut message = kioku::pq::SIGNATURE_LABEL.to_vec();
    message.push(1);
    message.extend_from_slice(&bytes[16..32]);
    message.extend_from_slice(&blob[..unsigned]);
    let signature = creator().sign(&message).unwrap();
    blob[unsigned..].copy_from_slice(&signature);
    write_blob(&mut bytes, &blob);
    let new_crc = kioku_crc(&blob);
    let meta_b = u32::from_le_bytes(bytes[44..48].try_into().unwrap()) as usize;
    for slot_page in [1usize, meta_b] {
        let off = slot_page * 512;
        bytes[off + 48..off + 52].copy_from_slice(&new_crc.to_le_bytes());
        let end = off + kioku::meta::META_SIZE;
        let crc = kioku_crc(&bytes[off..end - 4]);
        bytes[end - 4..end].copy_from_slice(&crc.to_le_bytes());
    }
    s.restore(bytes);
    let r = Db::open_with_decapsulator(Box::new(s.clone()), opts(512), ALG, &b, &vk());
    assert!(matches!(r, Err(Error::Corrupt { kind: CorruptKind::MetaAuth, .. })), "{:?}", r.err());
    let r = Db::open_with_decapsulator(Box::new(s), opts(512), ALG, &a, &vk());
    assert!(matches!(r, Err(Error::Decrypt { page: 0 })), "{:?}", r.err());
}

/// Las páginas de 512 B que ocupa el bloque de envoltorios: consecutivas
/// desde la 3, saltando la 8 (la posición definitiva de la meta B), como
/// `tx::recipient_pages`.
fn blob_pages(len: usize) -> Vec<usize> {
    (3usize..).filter(|&p| p != 8).take(len.div_ceil(512)).collect()
}

fn write_blob(bytes: &mut [u8], blob: &[u8]) {
    for (i, p) in blob_pages(blob.len()).into_iter().enumerate() {
        let chunk = &blob[i * 512..core::cmp::min(blob.len(), (i + 1) * 512)];
        bytes[p * 512..p * 512 + chunk.len()].copy_from_slice(chunk);
    }
}

/// El bloque de envoltorios de un fichero con páginas de 512 B: páginas
/// consecutivas desde la 3, saltando la 8 (la posición definitiva de la meta
/// B), como `tx::recipient_pages`.
fn read_blob(bytes: &[u8], len: usize) -> Vec<u8> {
    let mut blob = Vec::with_capacity(len);
    for p in blob_pages(len) {
        let take = core::cmp::min(512, len - blob.len());
        blob.extend_from_slice(&bytes[p * 512..p * 512 + take]);
    }
    blob
}

/// CRC32 IEEE, el mismo que usa el formato. Copiado aquí porque `crc32` no
/// es público.
fn kioku_crc(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// La clave privada no tiene que entrar en el proceso: un `Decapsulator`
/// que delega (aquí, en una `SecretKey` que hace de HSM) abre igual.
#[test]
fn a_delegating_decapsulator_opens_the_database() {
    struct Hsm(SecretKey);
    impl Decapsulator for Hsm {
        fn decapsulate(&self, ct: &[u8; CIPHERTEXT_LEN]) -> kioku::Result<[u8; 32]> {
            self.0.decapsulate(ct)
        }
    }
    let a = key(1);
    let s = create_with(512, &[&a]);
    let db = Db::open_with_decapsulator(Box::new(s), opts(512), ALG, &Hsm(a), &vk()).unwrap();
    assert_contents(&db);
}

/// Reabrir muchas veces no toca los envoltorios: el fichero sigue abriendo
/// con cada destinatario tras varias sesiones de escritura.
#[test]
fn the_wraps_survive_many_sessions() {
    let (a, b) = (key(1), key(2));
    let s = create_with(512, &[&a, &b]);
    for round in 0u32..5 {
        let k = if round % 2 == 0 { &a } else { &b };
        let db = Db::open_with_decapsulator(Box::new(s.clone()), opts(512), ALG, k, &vk()).unwrap();
        let mut tx = db.begin_write().unwrap();
        tx.put(0x03, &round.to_be_bytes(), b"x").unwrap();
        tx.commit().unwrap();
    }
    let db = Db::open_with_decapsulator(Box::new(s.clone()), opts(512), ALG, &b, &vk()).unwrap();
    assert_contents(&db);
    assert!(db.audit_pages().unwrap());
    assert!(s.len().unwrap() > 0);
}

/// Tamaño de una base recién creada con dos destinatarios y páginas de
/// 512 B: cabecera y dos metas (3 páginas) más 5734 bytes de envoltorios y
/// firma (12 páginas, saltando la 8), 8 KB en total. Es la cifra que da
/// `docs/criptografia.md`.
#[test]
fn a_fresh_two_recipient_database_is_8_kb() {
    let s = Arc::new(MemStorage::new());
    let pks = [key(1).public_key(), key(2).public_key()];
    drop(Db::create_for_recipients(Box::new(s.clone()), opts(512), ALG, &pks, &creator()).unwrap());
    assert_eq!(s.len().unwrap(), 16 * 512);
}

/// Lo que la firma viene a impedir: alguien que tiene la clave pública de un
/// destinatario fabrica una base entera, con su propia clave de datos. El
/// destinatario podría desencapsularla, pero la firma no es del creador
/// esperado y la apertura se para con `BadSignature`.
#[test]
fn a_database_forged_with_a_recipient_public_key_is_refused() {
    let a = key(1);
    let forger = SigningKey::from_bytes(&[0x66; 64]);
    let s = Arc::new(MemStorage::new());
    let db = Db::create_for_recipients(Box::new(s.clone()), opts(512), ALG, &[a.public_key()], &forger).unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.put(0x01, b"k", b"falso").unwrap();
    tx.commit().unwrap();
    drop(db);
    let r = Db::open_with_decapsulator(Box::new(s.clone()), opts(512), ALG, &a, &vk());
    assert!(matches!(r, Err(Error::BadSignature)), "{:?}", r.err());
    // Con la clave del falsificador sí abre: la firma es suya.
    assert!(Db::open_with_decapsulator(Box::new(s), opts(512), ALG, &a, &forger.verifying_key()).is_ok());
}

/// Un `Signer` que firma con una clave distinta de la que anuncia (un HSM
/// mal configurado) falla al crear y no deja nada escrito: ni cabecera ni
/// envoltorios.
#[test]
fn a_signer_that_does_not_match_its_key_writes_nothing() {
    struct Misconfigured(SigningKey, SigningKey);
    impl Signer for Misconfigured {
        fn verifying_key(&self) -> VerifyingKey {
            self.0.verifying_key()
        }
        fn sign(&self, m: &[u8]) -> kioku::Result<[u8; SIGNATURE_LEN]> {
            self.1.sign(m)
        }
    }
    let signer = Misconfigured(creator(), SigningKey::from_bytes(&[0x66; 64]));
    let s = Arc::new(MemStorage::new());
    let r = Db::create_for_recipients(Box::new(s.clone()), opts(512), ALG, &[key(1).public_key()], &signer);
    assert!(matches!(r, Err(Error::BadSignature)));
    assert!(s.snapshot().is_empty());
}

/// Un `Signer` que falla (un HSM que no responde) tampoco deja nada escrito,
/// y su error llega tal cual.
#[test]
fn a_failing_signer_writes_nothing() {
    struct Down;
    impl Signer for Down {
        fn verifying_key(&self) -> VerifyingKey {
            vk()
        }
        fn sign(&self, _: &[u8]) -> kioku::Result<[u8; SIGNATURE_LEN]> {
            Err(Error::Io(kioku::IoError::Other(5)))
        }
    }
    let s = Arc::new(MemStorage::new());
    let r = Db::create_for_recipients(Box::new(s.clone()), opts(512), ALG, &[key(1).public_key()], &Down);
    assert!(matches!(r, Err(Error::Io(kioku::IoError::Other(5)))));
    assert!(s.snapshot().is_empty());
}
