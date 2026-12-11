//! Desglose de la búsqueda por fases, para la fase 5 de
//! `docs/diseno-vectorial.md` (feature `profile`).
//!
//! Sustituye a `perf` donde no se puede usar: la búsqueda marca el final de
//! cada tramo con [`Clock::lap`] y el tiempo transcurrido se suma a la fase
//! correspondiente en un acumulador por hilo. Con la feature apagada,
//! `Clock` y [`count`] son vacíos y el compilador los elimina: el camino
//! caliente no cambia.
//!
//! Cada `lap` hace una llamada a `Instant::now`, y su coste cae dentro de la
//! fase que cierra. [`Profile::laps`] dice cuántas hubo por fase para que
//! quien mide lo reste (`examples/medidas.rs` calibra el coste de una
//! llamada). En el re-rank hay dos por candidato.
//!
//! ```text
//! kioku::profile::reset();
//! for q in &queries { c.search(q, &opts)?; }
//! let p = kioku::profile::take();
//! ```

/// Tramos de la búsqueda, en el orden en que ocurren.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Rotar y normalizar la consulta, leer el umbral de la base y abrir la
    /// transacción de lectura.
    Prepare,
    /// Leer los centroides, elegir las `nprobe` listas y preparar la
    /// consulta de cada una.
    Probe,
    /// Obtener los códigos de cada lista: del índice en RAM, o del B+tree
    /// si no están (primera consulta tras abrir o tras un commit).
    Cursor,
    /// Estimación RaBitQ, cota y poda de cada código.
    Estimate,
    /// Afinar la estimación de los candidatos con el código extendido
    /// (`quant::exrabitq`), con más de 1 bit por coordenada.
    Refine,
    /// Filtrar y ordenar candidatos antes y después del re-rank.
    Select,
    /// Leer de VECS el int8 de cada candidato re-rankeado.
    RerankRead,
    /// Puntuación exacta int8 de cada candidato.
    RerankScore,
    /// Leer PAYLOAD y SOURCES de los resultados que pasan el umbral.
    Hits,
    /// Mezcla final entre bases.
    Merge,
}

/// Cantidades contadas durante la búsqueda.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Count {
    /// Códigos RaBitQ recorridos.
    Codes,
    /// Candidatos que sobreviven a la poda y llegan al re-rank.
    Candidates,
    /// Candidatos efectivamente re-rankeados (lecturas de VECS).
    Reranked,
    /// Candidatos afinados con el código extendido (`quant::exrabitq`).
    Refined,
    /// Resultados para los que se leyó PAYLOAD y SOURCES.
    Hits,
    /// Consultas (llamadas a `search`).
    Searches,
}

#[cfg(feature = "profile")]
pub use on::*;

#[cfg(feature = "profile")]
mod on {
    use super::{Count, Phase};
    use std::cell::RefCell;
    use std::time::Instant;

    const PHASES: usize = 10;
    const COUNTS: usize = 6;

    impl Phase {
        /// Todas, en orden.
        pub const ALL: [Phase; PHASES] = [
            Phase::Prepare,
            Phase::Probe,
            Phase::Cursor,
            Phase::Estimate,
            Phase::Refine,
            Phase::Select,
            Phase::RerankRead,
            Phase::RerankScore,
            Phase::Hits,
            Phase::Merge,
        ];

        pub fn name(self) -> &'static str {
            match self {
                Phase::Prepare => "prepare",
                Phase::Probe => "probe",
                Phase::Cursor => "cursor",
                Phase::Estimate => "estimate",
                Phase::Refine => "refine",
                Phase::Select => "select",
                Phase::RerankRead => "rerank_read",
                Phase::RerankScore => "rerank_score",
                Phase::Hits => "hits",
                Phase::Merge => "merge",
            }
        }
    }

    impl Count {
        pub const ALL: [Count; COUNTS] =
            [Count::Codes, Count::Candidates, Count::Reranked, Count::Refined, Count::Hits, Count::Searches];

        pub fn name(self) -> &'static str {
            match self {
                Count::Codes => "codes",
                Count::Candidates => "candidates",
                Count::Reranked => "reranked",
                Count::Refined => "refined",
                Count::Hits => "hits",
                Count::Searches => "searches",
            }
        }
    }

    /// Lo acumulado en este hilo desde el último [`reset`] o [`take`].
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Profile {
        nanos: [u64; PHASES],
        laps: [u64; PHASES],
        counts: [u64; COUNTS],
        starts: u64,
    }

    impl Profile {
        const ZERO: Profile = Profile { nanos: [0; PHASES], laps: [0; PHASES], counts: [0; COUNTS], starts: 0 };

        /// Nanosegundos medidos en la fase, con el coste de las marcas
        /// incluido.
        pub fn nanos(&self, p: Phase) -> u64 {
            self.nanos[p as usize]
        }

        /// Marcas que cerraron la fase: cada una añadió una llamada a
        /// `Instant::now` a su tiempo.
        pub fn laps(&self, p: Phase) -> u64 {
            self.laps[p as usize]
        }

        pub fn count(&self, c: Count) -> u64 {
            self.counts[c as usize]
        }

        /// Llamadas a `Instant::now` en total, contando las de arranque de
        /// cada reloj.
        pub fn timer_calls(&self) -> u64 {
            self.starts + self.laps.iter().sum::<u64>()
        }
    }

    std::thread_local! {
        static CURRENT: RefCell<Profile> = const { RefCell::new(Profile::ZERO) };
    }

    /// Pone a cero el acumulador de este hilo.
    pub fn reset() {
        CURRENT.with(|c| *c.borrow_mut() = Profile::ZERO);
    }

    /// Devuelve lo acumulado en este hilo y lo pone a cero.
    pub fn take() -> Profile {
        CURRENT.with(|c| core::mem::replace(&mut *c.borrow_mut(), Profile::ZERO))
    }

    /// Coste medio de una marca en nanosegundos, medido con `n` marcas
    /// seguidas sin trabajo entre medias. Es lo que cada marca añade a la
    /// fase que cierra: `Instant::now` más la actualización del acumulador.
    /// No altera lo acumulado.
    pub fn lap_cost_nanos(n: u32) -> f64 {
        let saved = take();
        let mut clk = Clock::start();
        for _ in 0..n {
            clk.lap(Phase::Merge);
        }
        let spent = take().nanos(Phase::Merge);
        CURRENT.with(|c| *c.borrow_mut() = saved);
        spent as f64 / f64::from(n.max(1))
    }

    pub(crate) fn count(c: Count, n: u64) {
        CURRENT.with(|p| p.borrow_mut().counts[c as usize] += n);
    }

    /// Reloj de vueltas: cada `lap` suma lo transcurrido desde la anterior.
    pub(crate) struct Clock {
        last: Instant,
    }

    impl Clock {
        pub(crate) fn start() -> Self {
            CURRENT.with(|p| p.borrow_mut().starts += 1);
            Self { last: Instant::now() }
        }

        #[inline]
        pub(crate) fn lap(&mut self, phase: Phase) {
            let now = Instant::now();
            let d = now.duration_since(self.last);
            self.last = now;
            let nanos = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
            CURRENT.with(|p| {
                let mut p = p.borrow_mut();
                p.nanos[phase as usize] = p.nanos[phase as usize].saturating_add(nanos);
                p.laps[phase as usize] += 1;
            });
        }
    }
}

#[cfg(not(feature = "profile"))]
pub(crate) use off::*;

#[cfg(not(feature = "profile"))]
mod off {
    use super::{Count, Phase};

    #[inline(always)]
    pub(crate) fn count(_: Count, _: u64) {}

    pub(crate) struct Clock;

    impl Clock {
        #[inline(always)]
        pub(crate) fn start() -> Self {
            Clock
        }

        #[inline(always)]
        pub(crate) fn lap(&mut self, _: Phase) {}
    }
}
