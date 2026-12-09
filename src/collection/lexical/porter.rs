//! Stemmer de Porter (1980), el algoritmo original, sobre palabras ASCII en
//! minúsculas. Sigue la implementación de referencia en C de Martin Porter,
//! con sus dos desviaciones publicadas: `bli → ble` en vez de `abli → able`,
//! y `logi → log` en el paso 2.
//!
//! Es parte del esquema 3 de la colección: cambiar una sola regla cambia los
//! términos que ya están indexados, así que exige otro esquema.

use std::string::String;
use std::vec::Vec;

/// Raíz de `word`, que tiene que ser ASCII en minúsculas. Las palabras de
/// dos letras o menos se devuelven tal cual.
pub(crate) fn stem(word: &str) -> String {
    if word.len() <= 2 || !word.bytes().all(|c| c.is_ascii_lowercase()) {
        return word.into();
    }
    let mut p = Porter { b: word.as_bytes().to_vec(), stem: 0 };
    p.step1ab();
    if p.b.len() > 1 {
        p.step1c();
        p.step2();
        p.step3();
        p.step4();
        p.step5();
    }
    // Solo se quitan o añaden letras ASCII: sigue siendo UTF-8 válido.
    p.b.into_iter().map(char::from).collect()
}

/// `b` es la palabra en curso; `stem`, la longitud de la raíz que deja el
/// último sufijo reconocido por `ends` (el `j + 1` del original).
struct Porter {
    b: Vec<u8>,
    stem: usize,
}

impl Porter {
    fn cons(&self, i: usize) -> bool {
        match self.b[i] {
            b'a' | b'e' | b'i' | b'o' | b'u' => false,
            b'y' => i == 0 || !self.cons(i - 1),
            _ => true,
        }
    }

    /// Número de secuencias vocal-consonante en `b[..stem]`.
    fn m(&self) -> usize {
        let j = self.stem;
        let (mut n, mut i) = (0, 0);
        loop {
            if i >= j {
                return n;
            }
            if !self.cons(i) {
                break;
            }
            i += 1;
        }
        i += 1;
        loop {
            loop {
                if i >= j {
                    return n;
                }
                if self.cons(i) {
                    break;
                }
                i += 1;
            }
            i += 1;
            n += 1;
            loop {
                if i >= j {
                    return n;
                }
                if !self.cons(i) {
                    break;
                }
                i += 1;
            }
            i += 1;
        }
    }

    fn vowel_in_stem(&self) -> bool {
        (0..self.stem).any(|i| !self.cons(i))
    }

    /// Las dos últimas letras son la misma consonante.
    fn double_c(&self) -> bool {
        let k = self.b.len();
        k >= 2 && self.b[k - 1] == self.b[k - 2] && self.cons(k - 1)
    }

    /// `b[i-2..=i]` es consonante-vocal-consonante y la última no es w, x
    /// ni y.
    fn cvc(&self, i: usize) -> bool {
        if i < 2 || !self.cons(i) || self.cons(i - 1) || !self.cons(i - 2) {
            return false;
        }
        !matches!(self.b[i], b'w' | b'x' | b'y')
    }

    fn ends(&mut self, s: &str) -> bool {
        if self.b.ends_with(s.as_bytes()) {
            self.stem = self.b.len() - s.len();
            true
        } else {
            false
        }
    }

    fn set_to(&mut self, s: &str) {
        self.b.truncate(self.stem);
        self.b.extend_from_slice(s.as_bytes());
    }

    fn r(&mut self, s: &str) {
        if self.m() > 0 {
            self.set_to(s);
        }
    }

    /// Plurales y -ed / -ing.
    fn step1ab(&mut self) {
        let k = self.b.len();
        if self.b[k - 1] == b's' {
            if self.ends("sses") {
                self.b.truncate(k - 2);
            } else if self.ends("ies") {
                self.set_to("i");
            } else if self.b[k - 2] != b's' {
                self.b.truncate(k - 1);
            }
        }
        if self.ends("eed") {
            if self.m() > 0 {
                self.b.pop();
            }
        } else if (self.ends("ed") || self.ends("ing")) && self.vowel_in_stem() {
            self.b.truncate(self.stem);
            self.stem = self.b.len();
            if self.ends("at") {
                self.set_to("ate");
            } else if self.ends("bl") {
                self.set_to("ble");
            } else if self.ends("iz") {
                self.set_to("ize");
            } else if self.double_c() {
                if !matches!(self.b.last(), Some(b'l' | b's' | b'z')) {
                    self.b.pop();
                }
            } else {
                self.stem = self.b.len();
                if self.m() == 1 && self.cvc(self.b.len() - 1) {
                    self.b.push(b'e');
                }
            }
        }
    }

    /// `y` final pasa a `i` si hay otra vocal en la raíz.
    fn step1c(&mut self) {
        if self.ends("y") && self.vowel_in_stem() {
            let k = self.b.len();
            self.b[k - 1] = b'i';
        }
    }

    /// Sufijos dobles a simples. Cada sufijo cae en un solo grupo del
    /// original (por su penúltima letra), así que basta la primera
    /// coincidencia de la lista.
    fn step2(&mut self) {
        const RULES: &[(&str, &str)] = &[
            ("ational", "ate"), ("tional", "tion"),
            ("enci", "ence"), ("anci", "ance"),
            ("izer", "ize"),
            ("bli", "ble"), ("alli", "al"), ("entli", "ent"), ("eli", "e"), ("ousli", "ous"),
            ("ization", "ize"), ("ation", "ate"), ("ator", "ate"),
            ("alism", "al"), ("iveness", "ive"), ("fulness", "ful"), ("ousness", "ous"),
            ("aliti", "al"), ("iviti", "ive"), ("biliti", "ble"),
            ("logi", "log"),
        ];
        self.rules(RULES);
    }

    fn step3(&mut self) {
        const RULES: &[(&str, &str)] = &[
            ("icate", "ic"), ("ative", ""), ("alize", "al"),
            ("iciti", "ic"),
            ("ical", "ic"), ("ful", ""),
            ("ness", ""),
        ];
        self.rules(RULES);
    }

    fn rules(&mut self, rules: &[(&str, &str)]) {
        if self.b.len() < 2 {
            return;
        }
        for (suffix, to) in rules {
            if self.ends(suffix) {
                self.r(to);
                return;
            }
        }
    }

    /// Quita -ant, -ence, etc. si la raíz tiene medida > 1.
    fn step4(&mut self) {
        const SUFFIXES: &[&str] = &[
            "al", "ance", "ence", "er", "ic", "able", "ible", "ant", "ement", "ment", "ent", "ion", "ou", "ism", "ate",
            "iti", "ous", "ive", "ize",
        ];
        if self.b.len() < 2 {
            return;
        }
        for s in SUFFIXES {
            if self.ends(s) {
                if *s == "ion" && !(self.stem > 0 && matches!(self.b[self.stem - 1], b's' | b't')) {
                    return;
                }
                if self.m() > 1 {
                    self.b.truncate(self.stem);
                }
                return;
            }
        }
    }

    /// Quita la `e` final y reduce `ll` a `l` cuando la medida lo pide.
    fn step5(&mut self) {
        let k = self.b.len();
        self.stem = k;
        if self.b[k - 1] == b'e' {
            let a = self.m();
            if a > 1 || (a == 1 && !self.cvc(k - 2)) {
                self.b.pop();
            }
        }
        // El original mide aquí con la `e` ya quitada aún en el búfer. Una
        // vocal final no añade ningún par VC, así que medir sin ella da lo
        // mismo y no lee fuera de la palabra.
        self.stem = self.b.len();
        if self.b.last() == Some(&b'l') && self.double_c() && self.m() > 1 {
            self.b.pop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::stem;

    #[test]
    fn known_stems() {
        let cases = [
            ("caresses", "caress"), ("ponies", "poni"), ("ties", "ti"), ("caress", "caress"), ("cats", "cat"),
            ("feed", "feed"), ("agreed", "agre"), ("plastered", "plaster"), ("bled", "bled"), ("motoring", "motor"),
            ("sing", "sing"), ("conflated", "conflat"), ("troubled", "troubl"), ("sized", "size"), ("hopping", "hop"),
            ("tanned", "tan"), ("falling", "fall"), ("hissing", "hiss"), ("fizzed", "fizz"), ("failing", "fail"),
            ("filing", "file"), ("happy", "happi"), ("sky", "sky"), ("relational", "relat"),
            ("generalizations", "gener"), ("oscillators", "oscil"), ("connection", "connect"),
            ("connections", "connect"), ("connected", "connect"), ("connecting", "connect"), ("running", "run"),
            ("runs", "run"), ("effective", "effect"), ("adjustment", "adjust"), ("controlling", "control"),
            ("rate", "rate"), ("is", "is"), ("a", "a"),
            // `e` final quitada delante de `ll`: el paso 5 vuelve a medir.
            ("controlle", "control"), ("tagliatelle", "tagliatel"),
        ];
        for (w, s) in cases {
            assert_eq!(stem(w), s, "{w}");
        }
    }

    #[test]
    fn non_ascii_or_mixed_is_left_alone() {
        assert_eq!(stem("über"), "über");
        assert_eq!(stem("utf8"), "utf8");
    }
}
