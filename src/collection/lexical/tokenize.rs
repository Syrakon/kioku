//! Tokenizador para inglés: de un texto a la lista de términos que se
//! indexan o se buscan. Es parte del esquema 3: cambiarlo cambia los
//! términos de las bases ya escritas.
//!
//! 1. **Palabras:** tramos máximos de letras, dígitos y `_`. Todo lo demás
//!    separa, incluidos `.`, `-` y `'`.
//! 2. **Normalización:** minúsculas Unicode y acentos latinos plegados a
//!    ASCII (`é → e`, `ß → ss`).
//! 3. **Identificadores:** una palabra con `_` o con mayúsculas por dentro
//!    (`snake_case`, `parseKeyValue`, `HTTPServer`) da la palabra entera, sin
//!    raíz, y además cada parte como palabra suelta. Así `parseKeyValue`
//!    encuentra tanto el identificador exacto como `parse key value`.
//! 4. **Stopwords:** las 33 de Lucene para inglés, solo en palabras sueltas.
//! 5. **Raíz:** Porter en palabras ASCII de solo letras; lo que lleva dígitos
//!    o letras no latinas queda tal cual.
//!
//! Los términos de más de [`MAX_TERM`] bytes se descartan.

use std::string::String;
use std::vec::Vec;

use super::porter::stem;

/// Bytes máximos de un término. Acota la clave de POSTINGS.
pub const MAX_TERM: usize = 64;

/// Las stopwords de `EnglishAnalyzer` de Lucene, ordenadas.
const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "if", "in", "into", "is", "it", "no", "not", "of",
    "on", "or", "such", "that", "the", "their", "then", "there", "these", "they", "this", "to", "was", "will", "with",
];

/// Términos de `text`, en orden de aparición y con repeticiones.
pub fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in text.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        let parts = split_identifier(word);
        if parts.len() > 1 {
            let whole = normalize(word.trim_matches('_'));
            if !whole.is_empty() && whole.len() <= MAX_TERM {
                out.push(whole);
            }
        }
        for p in parts {
            if let Some(t) = term(&normalize(p)) {
                out.push(t);
            }
        }
    }
    out
}

/// Una palabra suelta, ya normalizada, a término: `None` si es stopword,
/// vacía o demasiado larga.
fn term(w: &str) -> Option<String> {
    if w.is_empty() || w.len() > MAX_TERM || STOPWORDS.binary_search(&w).is_ok() {
        return None;
    }
    Some(stem(w))
}

/// Partes de un identificador: corta por `_` y por cambios de minúscula (o
/// dígito) a mayúscula, y antes de la última mayúscula de un tramo de
/// mayúsculas seguido de minúscula (`HTTPServer → HTTP, Server`). Una
/// palabra corriente da una sola parte.
fn split_identifier(word: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    for piece in word.split('_').filter(|p| !p.is_empty()) {
        let chars: Vec<(usize, char)> = piece.char_indices().collect();
        let mut start = 0;
        for i in 1..chars.len() {
            let (at, c) = chars[i];
            let prev = chars[i - 1].1;
            let next_lower = chars.get(i + 1).is_some_and(|&(_, n)| n.is_lowercase());
            let boundary =
                c.is_uppercase() && (prev.is_lowercase() || prev.is_numeric() || (prev.is_uppercase() && next_lower));
            if boundary {
                parts.push(&piece[start..at]);
                start = at;
            }
        }
        parts.push(&piece[start..]);
    }
    parts
}

/// Minúsculas y acentos latinos plegados a ASCII.
fn normalize(w: &str) -> String {
    let mut s = String::with_capacity(w.len());
    for c in w.chars().flat_map(char::to_lowercase) {
        match fold(c) {
            Some(f) => s.push_str(f),
            None => s.push(c),
        }
    }
    s
}

fn fold(c: char) -> Option<&'static str> {
    Some(match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => "a",
        'æ' => "ae",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ď' | 'đ' | 'ð' => "d",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'ĥ' | 'ħ' => "h",
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'ĵ' => "j",
        'ķ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ñ' | 'ń' | 'ņ' | 'ň' => "n",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
        'œ' => "oe",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' => "s",
        'ß' => "ss",
        'ţ' | 'ť' | 'ŧ' => "t",
        'þ' => "th",
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'ŵ' => "w",
        'ý' | 'ÿ' | 'ŷ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Vec<String> {
        tokens(s)
    }

    #[test]
    fn stopwords_are_sorted() {
        assert!(STOPWORDS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn plain_english() {
        assert_eq!(t("The connections are running, and it failed!"), ["connect", "run", "fail"]);
        assert_eq!(t("Café naïve SÉANCE"), ["cafe", "naiv", "seanc"]);
    }

    #[test]
    fn identifiers_give_whole_and_parts() {
        assert_eq!(t("parseKeyValue"), ["parsekeyvalue", "pars", "kei", "valu"]);
        assert_eq!(t("snake_case"), ["snake_case", "snake", "case"]);
        assert_eq!(t("HTTPServer"), ["httpserver", "http", "server"]);
        assert_eq!(t("_private"), ["privat"]);
        // Stopwords se quitan de las partes, no del identificador entero.
        assert_eq!(t("is_empty"), ["is_empty", "empti"]);
    }

    #[test]
    fn numbers_and_mixed_are_kept() {
        assert_eq!(t("utf8 v2 3.14 2024"), ["utf8", "v2", "3", "14", "2024"]);
        assert_eq!(t("日本語 テキスト"), ["日本語", "テキスト"]);
    }

    #[test]
    fn long_terms_are_dropped() {
        let long = "x".repeat(MAX_TERM + 1);
        assert!(t(&long).is_empty());
        assert_eq!(t(&"y".repeat(MAX_TERM)).len(), 1);
    }
}
