//! Progressive compression engine with multi-strategy filter selection.

use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use enough::Stop;
use zenflate::{CompressionLevel, Compressor};

use crate::error::PngError;
#[allow(unused_imports)]
use whereat::at;

use super::filter::{
    HEURISTIC_STRATEGIES, HeuristicScratch, NONE_PAETH_MINSUM_STRATEGIES, PAETH_MINSUM_STRATEGIES,
    Strategy, filter_image, filter_image_from_precomputed, precompute_all_filters,
    precompute_all_filters_into,
};
use super::{PhaseStat, PhaseStats};

/// A zenflate level in the effort table: `G(n)` is
/// `CompressionLevel::new(n)` (the general ladder), `P(n)` is
/// `CompressionLevel::png(n)` (zenflate's PNG ladder: runs and short matches
/// tuned for filtered rows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Zl {
    G(u32),
    // Only `_dev` ladder overrides build it until the default table moves onto
    // the PNG ladder.
    #[cfg_attr(not(feature = "_dev"), allow(dead_code))]
    P(u32),
}

impl Zl {
    pub(crate) fn level(self) -> CompressionLevel {
        match self {
            Zl::G(n) => CompressionLevel::new(n),
            Zl::P(n) => CompressionLevel::png(n),
        }
    }

    /// Search depth for ordering levels of either ladder (png(n) and new(n)
    /// cost about the same at equal n).
    pub(crate) fn rank(self) -> u32 {
        match self {
            Zl::G(n) | Zl::P(n) => n,
        }
    }
}

impl core::fmt::Display for Zl {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Zl::G(n) => write!(f, "E{n}"),
            Zl::P(n) => write!(f, "P{n}"),
        }
    }
}

#[cfg_attr(not(feature = "_dev"), allow(unused_imports))]
use Zl::{G, P};

/// Parameters derived from a single effort value (0-200).
///
/// Each field controls one axis of the compression pipeline:
/// - `zenflate_effort`: final zenflate effort for Phase 2 / screen-only
/// - `strategies`: which filter strategies to screen in Phase 1
/// - `screen_effort`: cheap zenflate effort for Phase 1 screening
/// - `screen_is_final`: if true, Phase 1 IS the final pass (no Phase 2)
/// - `top_k`: how many candidates advance from Phase 1 to Phase 2
/// - `refine_efforts`: zenflate efforts to try in Phase 2
/// - `brute_configs`: (context_rows, eval_effort) for Phase 3 brute-force
/// - `fork_brute_efforts`: eval efforts for forking brute-force
/// - `use_recompress`: whether to run Phase 4 (recompression with zenflate best + optional zopfli)
///
/// Monotonicity (higher effort never produces larger output) comes from
/// nested searches (`ladder_searches_are_nested`) and zenflate's
/// `CompressionLevel::monotonicity_fallback()`, which the compression helpers
/// follow when `fallbacks` is set. Raising the screen level (png(1) → png(4)
/// at e8, → png(10) at e12) can rank a different filter first, so those two
/// steps are not strictly nested (CLAUDE.md, "Why None joins the screen").
struct EffortParams {
    zenflate_effort: Zl,
    strategies: &'static [Strategy],
    screen_effort: Zl,
    screen_is_final: bool,
    top_k: usize,
    refine_efforts: &'static [Zl],
    brute_configs: &'static [(usize, u32)],
    block_brute_configs: &'static [(usize, u32)],
    fork_brute_efforts: &'static [u32],
    adaptive_fork_configs: &'static [(u32, usize)], // (eval_level, narrow_to)
    beam_brute_configs: &'static [(u32, usize)],    // (eval_level, beam_width)
    use_recompress: bool,
    /// If set, Phase 4 also runs zenflate FullOptimal at this effort level.
    /// Effort 31+ maps to (effort-16) FullOptimal iterations.
    full_optimal_effort: Option<u32>,
    /// If true, Phase 4 runs ONLY FullOptimal (skips NearOptimal and zenzop).
    /// Used for E31-45 lean tier where FullOptimal is the sole recompressor.
    full_optimal_only: bool,
    /// Follow zenflate's `monotonicity_fallback` chain when compressing
    /// (refine, single-strategy final pass, strips). Off for rungs inside the
    /// PNG ladder, whose levels only widen the search on filtered rows.
    fallbacks: bool,
    /// With the `zopfli` feature, Phase 4 also runs zenzop (effort 27+; the
    /// NearOptimal recompress alone runs from effort 20).
    zopfli: bool,
}

pub(crate) fn uses_zopfli(effort: u32) -> bool {
    cfg!(feature = "zopfli") && EffortParams::from_effort(effort).zopfli
}

impl EffortParams {
    /// Whether [`compress_strips`] can run this effort: screening and refine
    /// only, no brute-force, recompress or FullOptimal phases (those search
    /// across the whole image).
    fn strips_apply(&self) -> bool {
        self.brute_configs.is_empty()
            && self.block_brute_configs.is_empty()
            && self.fork_brute_efforts.is_empty()
            && self.adaptive_fork_configs.is_empty()
            && self.beam_brute_configs.is_empty()
            && !self.use_recompress
            && self.full_optimal_effort.is_none()
    }

    /// Map effort (0-30) to pipeline parameters.
    ///
    /// Monotonicity is enforced by `CompressionLevel::monotonicity_fallback()`:
    /// each refine/brute compression automatically follows the fallback chain,
    /// trying each previous strategy boundary's max effort. Screen effort stays
    /// at FastHt (≤9) for consistent candidate ranking.
    ///
    /// The `bpp` parameter enables content-aware optimization: for indexed images
    /// (bpp=1), brute-force filter evaluation is enabled at lower effort thresholds
    /// because filter selection has outsized impact on indexed/graphic content.
    fn from_effort_and_bpp(effort: u32, bpp: usize) -> Self {
        let mut params = Self::from_effort(effort);

        // Content-aware adjustment: narrow-row images (low bpp) benefit heavily
        // from brute-force filter selection while the overhead is small since
        // rows have fewer bytes per pixel.
        //
        // bpp=1 (indexed/gray8): 30%+ improvement for graphic content, cheap rows
        // bpp=2 (gray+alpha/gray16): similar pattern, still relatively narrow
        if params.brute_configs.is_empty()
            && ((bpp == 1 && (16..24).contains(&effort))
                || (bpp == 2 && (20..24).contains(&effort)))
        {
            params.brute_configs = &[(5, 1)];
        }

        params
    }

    /// `_dev` only: replace effort `e`'s settings from the environment, for
    /// ladder sweeps with `benches/pareto.rs` without rebuilding.
    /// `ZENPNG_LADDER_E<e>="<strategies>|<screen>[|<refine,...>[|<top_k>[|nofb]]]"`
    /// (`nofb`: don't follow zenflate's monotonicity fallback chain; `fb` to
    /// follow it). Further `|`-separated fields add searches: `bf=`,
    /// `block=`, `fork=`, `afork=`, `beam=`, `recomp`, `zf=` (see the parser).
    /// Strategies: `none sub up avg paeth minsum entropy bigrams bigent` or
    /// the sets `pm fast heuristic`, comma-separated. Levels: `g<n>`
    /// (`CompressionLevel::new`) or `p<n>` (`CompressionLevel::png`). With no
    /// refine levels the screen pass is final.
    #[cfg(feature = "_dev")]
    fn dev_override(effort: u32) -> Option<Self> {
        use super::filter::AdaptiveHeuristic as H;
        let spec = std::env::var(alloc::format!("ZENPNG_LADDER_E{effort}"))
            .ok()
            .filter(|s| !s.trim().is_empty())?;
        let level = |t: &str| -> Zl {
            let n: u32 = t[1..].parse().expect("ZENPNG_LADDER level number");
            match &t[..1] {
                "g" => G(n),
                "p" => P(n),
                _ => panic!("ZENPNG_LADDER level must be g<n> or p<n>: {t}"),
            }
        };
        let mut parts = spec.split('|');
        let mut strategies = Vec::new();
        for t in parts.next()?.split(',') {
            match t.trim() {
                "pm" => strategies.extend_from_slice(PAETH_MINSUM_STRATEGIES),
                "npm" => strategies.extend_from_slice(NONE_PAETH_MINSUM_STRATEGIES),
                "fast" => strategies.extend_from_slice(&[
                    Strategy::Single(0),
                    Strategy::Single(4),
                    Strategy::Adaptive(H::MinSum),
                    Strategy::Adaptive(H::Bigrams),
                    Strategy::Adaptive(H::Entropy),
                ]),
                "heuristic" => strategies.extend_from_slice(HEURISTIC_STRATEGIES),
                "none" => strategies.push(Strategy::Single(0)),
                "sub" => strategies.push(Strategy::Single(1)),
                "up" => strategies.push(Strategy::Single(2)),
                "avg" => strategies.push(Strategy::Single(3)),
                "paeth" => strategies.push(Strategy::Single(4)),
                "minsum" => strategies.push(Strategy::Adaptive(H::MinSum)),
                "entropy" => strategies.push(Strategy::Adaptive(H::Entropy)),
                "bigrams" => strategies.push(Strategy::Adaptive(H::Bigrams)),
                "bigent" => strategies.push(Strategy::Adaptive(H::BigEnt)),
                other => panic!("ZENPNG_LADDER unknown strategy {other}"),
            }
        }
        let screen = level(parts.next()?.trim());
        let refine: Vec<Zl> = parts
            .next()
            .map(|r| {
                r.split(',')
                    .filter(|t| !t.trim().is_empty())
                    .map(|t| level(t.trim()))
                    .collect()
            })
            .unwrap_or_default();
        let top_k = parts
            .next()
            .map(|k| k.trim().parse().expect("ZENPNG_LADDER top_k"))
            .unwrap_or(if refine.is_empty() { 1 } else { 3 });
        let fallbacks = parts.next().map(str::trim) != Some("nofb");
        // Optional search fields after the fallback flag, `key=value` each:
        // `bf=<rows>:<level>,...` brute force, `block=<rows>:<level>,...`
        // block brute force, `fork=<level>,...`, `afork=<level>:<narrow>,...`,
        // `beam=<level>:<width>,...`, `recomp` (Phase 4), and `zf=<g|p><n>`
        // (the level brute force compresses at; default the last refine).
        let pairs = |v: &str, what: &str| -> Vec<(u32, u32)> {
            v.split(',')
                .map(|c| {
                    let (a, b) = c
                        .split_once(':')
                        .unwrap_or_else(|| panic!("{what}=<a>:<b>,..."));
                    (a.parse().expect(what), b.parse().expect(what))
                })
                .collect()
        };
        let mut brute: Vec<(usize, u32)> = Vec::new();
        let mut block: Vec<(usize, u32)> = Vec::new();
        let mut fork: Vec<u32> = Vec::new();
        let mut afork: Vec<(u32, usize)> = Vec::new();
        let mut beam: Vec<(u32, usize)> = Vec::new();
        let mut recompress = false;
        let mut zf = refine.last().copied().unwrap_or(screen);
        for field in parts.map(str::trim).filter(|f| !f.is_empty()) {
            let (key, v) = field.split_once('=').unwrap_or((field, ""));
            match key {
                "bf" => {
                    brute = pairs(v, "bf")
                        .into_iter()
                        .map(|(a, b)| (a as usize, b))
                        .collect()
                }
                "block" => {
                    block = pairs(v, "block")
                        .into_iter()
                        .map(|(a, b)| (a as usize, b))
                        .collect()
                }
                "fork" => fork = v.split(',').map(|t| t.parse().expect("fork")).collect(),
                "afork" => {
                    afork = pairs(v, "afork")
                        .into_iter()
                        .map(|(a, b)| (a, b as usize))
                        .collect()
                }
                "beam" => {
                    beam = pairs(v, "beam")
                        .into_iter()
                        .map(|(a, b)| (a, b as usize))
                        .collect()
                }
                "recomp" => recompress = true,
                "zf" => zf = level(v),
                other => panic!("ZENPNG_LADDER unknown field {other}"),
            }
        }
        Some(Self {
            zenflate_effort: zf,
            strategies: Box::leak(strategies.into_boxed_slice()),
            screen_effort: screen,
            screen_is_final: refine.is_empty(),
            top_k,
            refine_efforts: Box::leak(refine.into_boxed_slice()),
            brute_configs: Box::leak(brute.into_boxed_slice()),
            block_brute_configs: Box::leak(block.into_boxed_slice()),
            fork_brute_efforts: Box::leak(fork.into_boxed_slice()),
            adaptive_fork_configs: Box::leak(afork.into_boxed_slice()),
            beam_brute_configs: Box::leak(beam.into_boxed_slice()),
            use_recompress: recompress,
            full_optimal_effort: None,
            full_optimal_only: false,
            fallbacks,
            zopfli: recompress,
        })
    }

    fn from_effort(effort: u32) -> Self {
        #[cfg(feature = "_dev")]
        if let Some(p) = Self::dev_override(effort) {
            return p;
        }
        if effort > 60 {
            return Self::tier_full_maniac_with_full_optimal(effort);
        }
        if effort > 45 {
            return Self::tier_moderate_brute_with_full_optimal(effort);
        }
        if effort > 30 {
            return Self::tier_full_pipeline_with_full_optimal(effort);
        }
        match effort {
            // ── Low effort (0-7): screen IS final pass ──
            //
            // e0=Store, e1-4=Turbo, e5-9=FastHt.
            // Turbo→FastHt always improves (zenflate guarantee), no fallback needed.
            0 => Self {
                zenflate_effort: G(0),
                strategies: &[Strategy::Single(0)],
                screen_effort: G(0),
                screen_is_final: true,
                top_k: 1,
                refine_efforts: &[],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            // ── Effort ladder (2026-10-06) ──
            //
            // Each rung's search contains the rung below's, so output is monotone up
            // to zenflate's within-level noise.
            // - e1: Paeth at png(1). e2-e7: Paeth and MinSum screened at png(1), the
            //   winner recompressed at png(2/4/6/8/10/12). png(1..9) only widen the
            //   search on filtered rows, so e2-e5 skip the fallback chain; png(10..)
            //   are lazy parsers, so e6+ follow it (to png(9)).
            // - e8-e10: None, Paeth and MinSum screened at png(4), the winner at
            //   png(12/14/16). e11-e15: the same three screened at png(10), the
            //   winner at png(17/19/24/25/26). Unfiltered rows win by 4-21% on
            //   line art, documents and screenshots, which png(1) can't see; on
            //   91 images this screen is 1.3-2.2% smaller (mean ratio) than the
            //   Paeth/MinSum pair at png(1) for +3-35% time. zenflate a26c4b9
            //   ramps png(19..23) at 2.2-2.4x png(17)'s time; png(18) -> png(19)
            //   is still a 2.2x step, so e11 -> e12 is the widest gap. e13 is
            //   Balanced (png(24): the old Balanced size, +6% time).
            // - e16-e19 add brute-force row filtering (3,1), png(28), png(30) and
            //   brute force (5,1), in the order they paid off on 46 images at
            //   1024 px (png(28) -0.33% for 1.46x; png(30) -0.17%; the
            //   heuristic screen and top-2 refinement bought less per time).
            //   Brute force compresses at png(26).
            // - e20-e30 add, in order of size per time measured one at a time on
            //   45 images (2026-10-07): the heuristic screen (top 3), NearOptimal
            //   recompression, fork 10, beam 10:3, the full brute-force set, fork
            //   15 + beam 15:3, adaptive fork, top 5 (+ zenzop with the `zopfli`
            //   feature), block brute force, top 9. Block brute force cost 15x
            //   for -0.04% and sits at the top. The screen comes before
            //   recompression: the other order let 4 images grow up to 0.48%.
            // Measured against image-png main, zune-png and lodepng in
            // benchmarks/pareto_*_2026-10-06.*: e1 is faster and smaller than png's
            // Fast, e10 and up are smaller than png's High.
            1 => Self {
                zenflate_effort: P(1),
                strategies: &[Strategy::Single(4)],
                screen_effort: P(1),
                screen_is_final: true,
                top_k: 1,
                refine_efforts: &[],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: false,
                zopfli: false,
            },
            2 => Self {
                zenflate_effort: P(2),
                strategies: PAETH_MINSUM_STRATEGIES,
                screen_effort: P(1),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(2)],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: false,
                zopfli: false,
            },
            3 => Self {
                zenflate_effort: P(4),
                strategies: PAETH_MINSUM_STRATEGIES,
                screen_effort: P(1),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(4)],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: false,
                zopfli: false,
            },
            4 => Self {
                zenflate_effort: P(6),
                strategies: PAETH_MINSUM_STRATEGIES,
                screen_effort: P(1),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(6)],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: false,
                zopfli: false,
            },
            5 => Self {
                zenflate_effort: P(8),
                strategies: PAETH_MINSUM_STRATEGIES,
                screen_effort: P(1),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(8)],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: false,
                zopfli: false,
            },
            6 => Self {
                zenflate_effort: P(10),
                strategies: PAETH_MINSUM_STRATEGIES,
                screen_effort: P(1),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(10)],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            7 => Self {
                zenflate_effort: P(12),
                strategies: PAETH_MINSUM_STRATEGIES,
                screen_effort: P(1),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(12)],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            8 => Self {
                zenflate_effort: P(12),
                strategies: NONE_PAETH_MINSUM_STRATEGIES,
                screen_effort: P(4),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(12)],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            9 => Self {
                zenflate_effort: P(14),
                strategies: NONE_PAETH_MINSUM_STRATEGIES,
                screen_effort: P(4),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(14)],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            10 => Self {
                zenflate_effort: P(16),
                strategies: NONE_PAETH_MINSUM_STRATEGIES,
                screen_effort: P(4),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(16)],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            11 => Self {
                zenflate_effort: P(17),
                strategies: NONE_PAETH_MINSUM_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(17)],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            12 => Self {
                zenflate_effort: P(19),
                strategies: NONE_PAETH_MINSUM_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(19)],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            13 => Self {
                zenflate_effort: P(24),
                strategies: NONE_PAETH_MINSUM_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(24)],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            14 => Self {
                zenflate_effort: P(25),
                strategies: NONE_PAETH_MINSUM_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(25)],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            15 => Self {
                zenflate_effort: P(26),
                strategies: NONE_PAETH_MINSUM_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(26)],
                brute_configs: &[],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            16 => Self {
                zenflate_effort: P(26),
                strategies: NONE_PAETH_MINSUM_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(26)],
                brute_configs: &[(3, 1)],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            17 => Self {
                zenflate_effort: P(26),
                strategies: NONE_PAETH_MINSUM_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(26), P(28)],
                brute_configs: &[(3, 1)],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            18 => Self {
                zenflate_effort: P(26),
                strategies: NONE_PAETH_MINSUM_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(26), P(28), P(30)],
                brute_configs: &[(3, 1)],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            19 => Self {
                zenflate_effort: P(26),
                strategies: NONE_PAETH_MINSUM_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 1,
                refine_efforts: &[P(26), P(28), P(30)],
                brute_configs: &[(3, 1), (5, 1)],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            20 => Self {
                zenflate_effort: P(26),
                strategies: HEURISTIC_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 3,
                refine_efforts: &[P(26), P(28), P(30)],
                brute_configs: &[(3, 1), (5, 1)],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: false,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            21 => Self {
                zenflate_effort: P(26),
                strategies: HEURISTIC_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 3,
                refine_efforts: &[P(26), P(28), P(30)],
                brute_configs: &[(3, 1), (5, 1)],
                block_brute_configs: &[],
                fork_brute_efforts: &[],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: true,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            22 => Self {
                zenflate_effort: P(26),
                strategies: HEURISTIC_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 3,
                refine_efforts: &[P(26), P(28), P(30)],
                brute_configs: &[(3, 1), (5, 1)],
                block_brute_configs: &[],
                fork_brute_efforts: &[10],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[],
                use_recompress: true,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            23 => Self {
                zenflate_effort: P(26),
                strategies: HEURISTIC_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 3,
                refine_efforts: &[P(26), P(28), P(30)],
                brute_configs: &[(3, 1), (5, 1)],
                block_brute_configs: &[],
                fork_brute_efforts: &[10],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[(10, 3)],
                use_recompress: true,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            24 => Self {
                zenflate_effort: P(26),
                strategies: HEURISTIC_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 3,
                refine_efforts: &[P(26), P(28), P(30)],
                brute_configs: &[
                    (1, 1),
                    (1, 4),
                    (3, 1),
                    (3, 4),
                    (5, 1),
                    (5, 4),
                    (8, 1),
                    (8, 4),
                ],
                block_brute_configs: &[],
                fork_brute_efforts: &[10],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[(10, 3)],
                use_recompress: true,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            25 => Self {
                zenflate_effort: P(26),
                strategies: HEURISTIC_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 3,
                refine_efforts: &[P(26), P(28), P(30)],
                brute_configs: &[
                    (1, 1),
                    (1, 4),
                    (3, 1),
                    (3, 4),
                    (5, 1),
                    (5, 4),
                    (8, 1),
                    (8, 4),
                ],
                block_brute_configs: &[],
                fork_brute_efforts: &[10, 15],
                adaptive_fork_configs: &[],
                beam_brute_configs: &[(10, 3), (15, 3)],
                use_recompress: true,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            26 => Self {
                zenflate_effort: P(26),
                strategies: HEURISTIC_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 3,
                refine_efforts: &[P(26), P(28), P(30)],
                brute_configs: &[
                    (1, 1),
                    (1, 4),
                    (3, 1),
                    (3, 4),
                    (5, 1),
                    (5, 4),
                    (8, 1),
                    (8, 4),
                ],
                block_brute_configs: &[],
                fork_brute_efforts: &[10, 15],
                adaptive_fork_configs: &[(15, 2), (22, 2)],
                beam_brute_configs: &[(10, 3), (15, 3)],
                use_recompress: true,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: false,
            },
            27 => Self {
                zenflate_effort: P(26),
                strategies: HEURISTIC_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 5,
                refine_efforts: &[P(26), P(28), P(30)],
                brute_configs: &[
                    (1, 1),
                    (1, 4),
                    (3, 1),
                    (3, 4),
                    (5, 1),
                    (5, 4),
                    (8, 1),
                    (8, 4),
                ],
                block_brute_configs: &[],
                fork_brute_efforts: &[10, 15],
                adaptive_fork_configs: &[(15, 2), (22, 2)],
                beam_brute_configs: &[(10, 3), (15, 3)],
                use_recompress: true,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: true,
            },
            28 => Self {
                zenflate_effort: P(26),
                strategies: HEURISTIC_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 5,
                refine_efforts: &[P(26), P(28), P(30)],
                brute_configs: &[
                    (1, 1),
                    (1, 4),
                    (3, 1),
                    (3, 4),
                    (5, 1),
                    (5, 4),
                    (8, 1),
                    (8, 4),
                ],
                block_brute_configs: &[(5, 1)],
                fork_brute_efforts: &[10, 15],
                adaptive_fork_configs: &[(15, 2), (22, 2)],
                beam_brute_configs: &[(10, 3), (15, 3)],
                use_recompress: true,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: true,
            },
            29 => Self {
                zenflate_effort: P(26),
                strategies: HEURISTIC_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 5,
                refine_efforts: &[P(26), P(28), P(30)],
                brute_configs: &[
                    (1, 1),
                    (1, 4),
                    (3, 1),
                    (3, 4),
                    (5, 1),
                    (5, 4),
                    (8, 1),
                    (8, 4),
                ],
                block_brute_configs: &[(5, 1), (5, 4)],
                fork_brute_efforts: &[10, 15],
                adaptive_fork_configs: &[(15, 2), (22, 2)],
                beam_brute_configs: &[(10, 3), (15, 3)],
                use_recompress: true,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: true,
            },
            _ => Self {
                // effort 30
                zenflate_effort: P(26),
                strategies: HEURISTIC_STRATEGIES,
                screen_effort: P(10),
                screen_is_final: false,
                top_k: 9,
                refine_efforts: &[P(26), P(28), P(30)],
                brute_configs: &[
                    (1, 1),
                    (1, 4),
                    (3, 1),
                    (3, 4),
                    (5, 1),
                    (5, 4),
                    (8, 1),
                    (8, 4),
                ],
                block_brute_configs: &[(5, 1), (5, 4)],
                fork_brute_efforts: &[10, 15],
                adaptive_fork_configs: &[(15, 2), (22, 2)],
                beam_brute_configs: &[(10, 3), (15, 3)],
                use_recompress: true,
                full_optimal_effort: None,
                full_optimal_only: false,
                fallbacks: true,
                zopfli: true,
            },
        }
    }

    // Effort 61+: Full Maniac pipeline + FullOptimal.
    // FullOptimal iterations = effort - 16 (e.g., effort 76 = 60i).
    fn tier_full_maniac_with_full_optimal(effort: u32) -> Self {
        Self {
            zenflate_effort: P(26),
            strategies: HEURISTIC_STRATEGIES,
            screen_effort: P(10),
            screen_is_final: false,
            top_k: 3,
            refine_efforts: &[P(26), P(28), P(30)],
            brute_configs: &[
                (1, 1),
                (1, 4),
                (3, 1),
                (3, 4),
                (5, 1),
                (5, 4),
                (8, 1),
                (8, 4),
            ],
            block_brute_configs: &[(5, 1), (5, 4)],
            fork_brute_efforts: &[10, 15],
            adaptive_fork_configs: &[(15, 2), (22, 2)],
            beam_brute_configs: &[(10, 3), (15, 3)],
            use_recompress: true,
            full_optimal_effort: Some(effort),
            full_optimal_only: false,
            fallbacks: true,
            zopfli: true,
        }
    }

    // Effort 46-60: 9 strategies + refine + moderate brute-force + FullOptimal.
    fn tier_moderate_brute_with_full_optimal(effort: u32) -> Self {
        Self {
            zenflate_effort: P(26),
            strategies: HEURISTIC_STRATEGIES,
            screen_effort: P(10),
            screen_is_final: false,
            top_k: 3,
            refine_efforts: &[P(26), P(28), P(30)],
            brute_configs: &[(1, 1), (1, 4), (3, 1), (3, 4)],
            block_brute_configs: &[],
            fork_brute_efforts: &[10, 15],
            adaptive_fork_configs: &[],
            beam_brute_configs: &[],
            use_recompress: true,
            full_optimal_effort: Some(effort),
            full_optimal_only: false,
            fallbacks: true,
            zopfli: true,
        }
    }

    // Effort 31-45: Full e30 pipeline + FullOptimal recompression.
    //
    // The full e30 pipeline (screening, refinement, brute-force, BFF, beam) is included to
    // guarantee monotonicity vs e30. FullOptimal recompression adds iterative forward DP on top.
    //
    // The previous lean variant (BFF only + FullOptimal) regressed on 49% of images because
    // BFF's Greedy-eval filter selection produced suboptimal candidates for FullOptimal. The
    // full pipeline captures both screening-based and BFF-based candidates, letting FullOptimal
    // pick the best.
    //
    // FullOptimal iterations = effort - 16 (E31->15i, E36->20i, E45->29i).
    fn tier_full_pipeline_with_full_optimal(effort: u32) -> Self {
        Self {
            zenflate_effort: P(26),
            strategies: HEURISTIC_STRATEGIES,
            screen_effort: P(10),
            screen_is_final: false,
            top_k: 3,
            refine_efforts: &[P(26), P(28), P(30)],
            brute_configs: &[
                (1, 1),
                (1, 4),
                (3, 1),
                (3, 4),
                (5, 1),
                (5, 4),
                (8, 1),
                (8, 4),
            ],
            block_brute_configs: &[],
            fork_brute_efforts: &[10, 15],
            adaptive_fork_configs: &[(15, 2), (22, 2)],
            beam_brute_configs: &[(10, 3), (15, 3)],
            use_recompress: true,
            full_optimal_effort: Some(effort),
            full_optimal_only: false,
            fallbacks: true,
            zopfli: true,
        }
    }
}

std::thread_local! {
    /// Compressors kept for reuse by later encodes on this thread. Building
    /// one costs ~6.5 µs (zenflate `examples/setup_cost.rs`), a fifth of a
    /// 64×64 effort-1 encode, and a reused one also skips cold tables.
    static COMPRESSORS: core::cell::RefCell<Vec<(CompressionLevel, Compressor)>> =
        const { core::cell::RefCell::new(Vec::new()) };
}

/// Most compressors cached per thread.
const CACHED_COMPRESSORS: usize = 4;

/// Only levels with small tables are cached (FastHt and below on the general
/// ladder, the PNG ladder through png(12)); the NearOptimal and FullOptimal
/// state runs to megabytes and would sit idle on every encoding thread.
fn cacheable(level: CompressionLevel) -> bool {
    level.effort() <= 12
}

/// A compressor at `level`, from this thread's cache when one is there.
fn take_compressor(level: CompressionLevel) -> Compressor {
    COMPRESSORS
        .with(|c| {
            let mut c = c.borrow_mut();
            c.iter()
                .position(|(l, _)| *l == level)
                .map(|i| c.swap_remove(i).1)
        })
        .unwrap_or_else(|| Compressor::new(level))
}

/// Return a compressor from [`take_compressor`] for reuse.
fn give_compressor(level: CompressionLevel, compressor: Compressor) {
    if cacheable(level) {
        COMPRESSORS.with(|c| {
            let mut c = c.borrow_mut();
            if c.len() >= CACHED_COMPRESSORS {
                c.remove(0);
            }
            c.push((level, compressor));
        });
    }
}

/// Builds with debug assertions (tests, `cargo fuzz`) decode every compressed
/// candidate and require the exact filtered bytes back, panicking on any
/// difference so a compressor bug fails loudly. Release builds skip it: zenflate's conformance suite and
/// fuzzing cover every level, and a 2,098-encode exact sweep (2026-10-06,
/// `examples/roundtrip_sweep.rs`) found no mismatch. The check cost 17-23% of
/// encode instructions at efforts 1-7. It replaced a decode-only check (added
/// for a February 2026 zenflate bug) that dropped failing candidates silently.
#[inline]
fn debug_check_roundtrip(compressed: &[u8], filtered: &[u8]) {
    #[cfg(debug_assertions)]
    {
        let mut out = vec![0u8; filtered.len()];
        let got = zenflate::Decompressor::new()
            .zlib_decompress(compressed, &mut out, enough::Unstoppable)
            .unwrap_or_else(|e| panic!("zenflate output does not decode: {e:?}"));
        assert_eq!(
            got.output_written,
            filtered.len(),
            "zenflate roundtrip length"
        );
        assert!(out == filtered, "zenflate roundtrip mismatch");
    }
    #[cfg(not(debug_assertions))]
    let _ = (compressed, filtered);
}

/// Try compressing `filtered` data with all `compressors`, updating `best`
/// if a smaller result is found.
pub(crate) fn try_compress(
    filtered: &[u8],
    compressors: &mut [Compressor],
    compress_buf: &mut [u8],
    best: &mut BestSink,
    cancel: &dyn Stop,
) -> crate::error::Result<usize> {
    let mut best_for_stream = usize::MAX;
    for compressor in compressors.iter_mut() {
        let compressed_len = match compressor.zlib_compress(filtered, compress_buf, cancel) {
            Ok(len) => len,
            Err(zenflate::CompressionError::Stopped(reason)) => {
                return Err(at!(PngError::from(reason)));
            }
            Err(e) => {
                // `compress_buf` is sized from zenflate's own bound function, so
                // a non-Stopped failure is an unclassified zenflate-side
                // contract violation, not our own or the caller's fault.
                return Err(at!(PngError::Internal(
                    zencodec::errors::InternalKind::Dependency,
                    alloc::format!("compression failed: {e}")
                )));
            }
        };

        debug_check_roundtrip(&compress_buf[..compressed_len], filtered);

        best_for_stream = best_for_stream.min(compressed_len);

        let dominated = best.len().is_some_and(|b| compressed_len >= b);
        if !dominated {
            best.set(compressed_len, &compress_buf[..compressed_len]);
        }
    }
    Ok(best_for_stream)
}

/// Compress `filtered` data at the given effort, then follow zenflate's
/// monotonicity fallback chain (trying each previous strategy boundary's
/// max effort). Updates `state.best` if a smaller result is found.
///
/// `done` caches the sizes of levels already compressed for this same
/// `filtered` input: refine tiers such as `[20, 22]` share their fallback
/// chain (17, 10, 9), and compressing a level twice gives identical bytes.
fn try_compress_with_fallbacks(
    filtered: &[u8],
    effort: Zl,
    compress_buf: &mut [u8],
    best: &mut BestSink,
    done: &mut Vec<(CompressionLevel, usize)>,
    fallbacks: bool,
    cancel: &dyn Stop,
) -> crate::error::Result<usize> {
    let mut best_size = usize::MAX;
    let mut level = effort.level();
    loop {
        let size = match done.iter().find(|(l, _)| *l == level) {
            Some(&(_, size)) => size,
            None => {
                let mut compressor = take_compressor(level);
                let size = try_compress(
                    filtered,
                    core::slice::from_mut(&mut compressor),
                    compress_buf,
                    best,
                    cancel,
                );
                give_compressor(level, compressor);
                let size = size?;
                done.push((level, size));
                size
            }
        };
        best_size = best_size.min(size);
        match level.monotonicity_fallback().filter(|_| fallbacks) {
            Some(fb) => level = fb,
            None => break,
        }
    }
    Ok(best_size)
}

/// `iDOT` output straight from parallel strip encoding: when `opts` asks for
/// segments, threads are allowed, and the effort runs through
/// [`compress_strips`], the segments are compressed as strips (their first
/// rows filtered with None or Sub) instead of encoding one stream and
/// re-splitting it ([`super::segments::segment`]). `None` means the caller
/// should take that path.
pub(crate) fn compress_segmented(
    packed_rows: &[u8],
    row_bytes: usize,
    height: usize,
    format: RowFormat,
    effort: u32,
    opts: &super::CompressOptions<'_>,
) -> crate::error::Result<Option<super::segments::Idat>> {
    if effort == 0 {
        return Ok(None);
    }
    let n = super::segments::plan(opts.decode_segments, row_bytes, height);
    let params = EffortParams::from_effort_and_bpp(effort, format.bpp);
    if n < 2 || !params.strips_apply() {
        return Ok(None);
    }
    let owned_rows;
    let packed_rows =
        if format.rgba8 && !opts.preserve_transparent_rgb && has_any_transparent_pixel(packed_rows)
        {
            owned_rows = zero_transparent_rgba8(packed_rows);
            &owned_rows
        } else {
            packed_rows
        };
    let rows = super::segments::split_rows(height, n);
    let Some(strips) = compress_strips(
        packed_rows,
        row_bytes,
        height,
        format.bpp,
        effort,
        &params,
        opts,
        &rows,
    )?
    else {
        return Ok(None);
    };
    let idat = strips.into_idat();
    if let super::segments::Idat::Segmented { parts, .. } = &idat {
        debug_check_roundtrip_len(&parts.concat(), height * (row_bytes + 1));
    }
    Ok(Some(idat))
}

/// Filtered bytes below which an encode runs single-threaded even when
/// threads are allowed (see `compress_filtered`).
const PARALLEL_MIN_BYTES: usize = 512 * 1024;

/// Filtered bytes per strip in [`compress_strips`]. Fixed (not derived from
/// the thread count) so output does not depend on how many threads ran.
const STRIP_BYTES: usize = 512 * 1024;

/// [`STRIP_BYTES`], or with the `_dev` feature the `ZENPNG_STRIP_BYTES`
/// override (strip-size sweeps).
fn strip_bytes() -> usize {
    #[cfg(feature = "_dev")]
    if let Some(v) = std::env::var("ZENPNG_STRIP_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
    {
        return v;
    }
    STRIP_BYTES
}

/// Whether the measured thread rules apply ([`strip_threads`]; efforts
/// 16-19 and 24+ single-threaded, 20-23 at most 3 threads). `_dev`:
/// `ZENPNG_THREAD_RULES=off` uses what `max_threads` allows instead (scaling
/// measurements).
fn thread_rules() -> bool {
    #[cfg(feature = "_dev")]
    {
        !std::env::var("ZENPNG_THREAD_RULES").is_ok_and(|v| v == "off")
    }
    #[cfg(not(feature = "_dev"))]
    true
}

/// Threads worth using for `strips` strips at `effort`, at most `allowed`.
///
/// Each thread must keep its share: with threads the encode should run at
/// least 1.5x faster at half the ideal efficiency (speedup / threads >= 0.5).
/// Measured on i265 P-cores and Neoverse-N1
/// (`benchmarks/encode_threads_2026-10-08.md`, 20 images, 1024-4096 px):
/// effort 1 (one strategy, one level) gains 1.0-1.36x at 1024 px with any
/// count and 1.4-2.1x at 2048 px (18 strips) with 2-4 threads, so it gets a
/// thread per 6 strips, at most 4. Efforts 2-4 on 1024 px RGB8 (4 strips)
/// with 2 threads: 1.51x x86, 1.40x ARM; on RGBA8 (6 strips) 1.44-1.52x at 2
/// and 1.90-1.96x at 4: a thread per 2 strips from 6 strips. Efforts 5-15: a
/// thread per strip (1024 px RGB8 2.1-3.2x at 4 threads, 4096 px 5.7-7.3x
/// at 8).
///
/// With [`thread_rules`] off, a thread per strip up to `allowed`.
pub(crate) fn strip_threads(strips: usize, effort: u32, allowed: usize) -> usize {
    if !thread_rules() {
        return strips.min(allowed).max(1);
    }
    let (per_thread, min_strips, cap) = match effort {
        1 => (6, 12, 4),
        2..=4 => (2, 6, usize::MAX),
        _ => (1, 2, usize::MAX),
    };
    if strips < min_strips {
        return 1;
    }
    (strips / per_thread).min(cap).min(allowed).max(1)
}

/// Row ranges of the strips [`compress_strips`] splits an image into, and
/// whether each one starts an `iDOT` segment (its first row is then
/// refiltered with None or Sub). Without segments: `stride × height /`
/// [`STRIP_BYTES`] strips of near-equal row counts (at least one).
pub(crate) fn strip_bounds(
    stride: usize,
    height: usize,
    segment_rows: &[u32],
) -> (Vec<(usize, usize)>, Vec<bool>) {
    let split = |start: usize, rows: usize, n: usize, out: &mut Vec<(usize, usize)>| {
        let (base, extra) = (rows / n, rows % n);
        let mut y = start;
        for k in 0..n {
            let a = y;
            y += base + usize::from(k < extra);
            out.push((a, y));
        }
    };
    let mut bounds = Vec::new();
    let mut seg_start = Vec::new();
    if segment_rows.is_empty() {
        let n = ((stride * height) / strip_bytes()).min(height);
        split(0, height, n.max(1), &mut bounds);
        seg_start.resize(bounds.len(), false);
    } else {
        let mut y = 0usize;
        for &r in segment_rows {
            let r = r as usize;
            let k = ((stride * r) / strip_bytes()).clamp(1, r.max(1));
            let first = bounds.len();
            split(y, r, k, &mut bounds);
            seg_start.resize(bounds.len(), false);
            seg_start[first] = y > 0;
            y += r;
        }
    }
    (bounds, seg_start)
}

/// One thread's state for compressing strips at one effort (see
/// [`compress_strips`]): the screening and refine compressors and the filter
/// scratch, reused from strip to strip.
pub(crate) struct StripWorker {
    strategies: &'static [Strategy],
    top_k: usize,
    c: zenflate::png::StripCompressor,
    rc: Vec<zenflate::png::StripCompressor>,
    scratch: HeuristicScratch,
}

impl StripWorker {
    fn new(params: &EffortParams) -> Self {
        use zenflate::png::StripCompressor;
        let level = params.screen_effort.level();
        let strategies = params.strategies;
        // Levels each strip's best screened candidates are recompressed at:
        // the refine tiers (with their fallback chains when enabled), or for
        // a single screen-final strategy, its fallback chain.
        let chain = |l: CompressionLevel, out: &mut Vec<CompressionLevel>| {
            let mut l = l;
            while let Some(fb) = l.monotonicity_fallback().filter(|_| params.fallbacks) {
                if !out.contains(&fb) {
                    out.push(fb);
                }
                l = fb;
            }
        };
        let mut refine_levels = Vec::new();
        if params.screen_is_final {
            if strategies.len() == 1 {
                chain(level, &mut refine_levels);
            }
        } else {
            for &t in params.refine_efforts {
                if !refine_levels.contains(&t.level()) {
                    refine_levels.push(t.level());
                }
                chain(t.level(), &mut refine_levels);
            }
        }
        let top_k = if params.screen_is_final {
            1
        } else {
            params.top_k.max(1)
        };
        Self {
            strategies,
            top_k,
            c: StripCompressor::new(level),
            rc: refine_levels
                .iter()
                .map(|&l| StripCompressor::new(l))
                .collect(),
            scratch: HeuristicScratch::new_universal(),
        }
    }

    /// Screen-level compressed size of one strip under each strategy (same
    /// arguments as [`compress`](Self::compress)).
    #[allow(clippy::too_many_arguments)]
    fn screen_sizes(
        &mut self,
        rows: &[u8],
        row_bytes: usize,
        bpp: usize,
        lead: bool,
        seg_start: bool,
        last: bool,
        cancel: &dyn Stop,
    ) -> Result<Vec<usize>, zenflate::CompressionError> {
        use zenflate::png::StripCompressor;
        let stride = row_bytes + 1;
        let lead = usize::from(lead);
        let h = rows.len() / row_bytes;
        let pre = precompute_all_filters(rows, row_bytes, h, bpp);
        let mut filtered = Vec::with_capacity(h * stride);
        let mut out = vec![0u8; StripCompressor::bound((h - lead) * stride)];
        let mut sizes = Vec::with_capacity(self.strategies.len());
        for &strategy in self.strategies {
            filtered.clear();
            filter_image_from_precomputed(
                &pre,
                row_bytes,
                h,
                strategy,
                &mut self.scratch,
                &mut filtered,
            );
            let data = &mut filtered[lead * stride..];
            if seg_start {
                let raw = &rows[lead * row_bytes..(lead + 1) * row_bytes];
                super::segments::refilter_none_or_sub(raw, bpp, &mut data[..stride]);
            }
            sizes.push(self.c.compress(data, last, &mut out, cancel)?);
        }
        Ok(sizes)
    }

    /// Compress one strip. `rows` holds its packed rows, preceded by the
    /// image row above it when `lead` (rows filter against it; its output is
    /// dropped). `seg_start`: the strip starts an `iDOT` segment, so its first
    /// row may only use None or Sub. `last`: the strip ends the stream.
    /// Returns the strip's deflate bytes and the Adler-32 of its filtered
    /// rows.
    #[allow(clippy::too_many_arguments)]
    fn compress(
        &mut self,
        rows: &[u8],
        row_bytes: usize,
        bpp: usize,
        lead: bool,
        seg_start: bool,
        last: bool,
        allowed: Option<&[usize]>,
        cancel: &dyn Stop,
    ) -> Result<(Vec<u8>, u32), zenflate::CompressionError> {
        use zenflate::png::StripCompressor;
        let stride = row_bytes + 1;
        let lead = usize::from(lead);
        let h = rows.len() / row_bytes;
        // `allowed`: indices into the strategy list chosen for this strip
        // from the whole image's screen (all of them refined); otherwise
        // every strategy is screened and this strip's best `top_k` refined.
        let all: Vec<usize>;
        let picked: &[usize] = match allowed {
            Some(a) => a,
            None => {
                all = (0..self.strategies.len()).collect();
                &all
            }
        };
        let top_k = if allowed.is_some() {
            picked.len()
        } else {
            self.top_k
        };
        let strategies: Vec<Strategy> = picked.iter().map(|&i| self.strategies[i]).collect();
        let pre = (strategies.len() > 1).then(|| precompute_all_filters(rows, row_bytes, h, bpp));
        let mut filtered = Vec::with_capacity(h * stride);
        let mut out = vec![0u8; StripCompressor::bound((h - lead) * stride)];
        let mut best: Option<(Vec<u8>, u32)> = None;
        // Screened candidates kept for recompression: (size, strip bytes, adler).
        let mut cands: Vec<(usize, Vec<u8>, u32)> = Vec::new();
        for &strategy in &strategies {
            filtered.clear();
            match &pre {
                Some(p) => filter_image_from_precomputed(
                    p,
                    row_bytes,
                    h,
                    strategy,
                    &mut self.scratch,
                    &mut filtered,
                ),
                None => filter_image(rows, row_bytes, h, bpp, strategy, cancel, &mut filtered),
            }
            let data = &mut filtered[lead * stride..];
            if seg_start {
                // An `iDOT` segment starts here: its first row may only use
                // None or Sub, which need no previous row.
                let raw = &rows[lead * row_bytes..(lead + 1) * row_bytes];
                super::segments::refilter_none_or_sub(raw, bpp, &mut data[..stride]);
            }
            let data = &*data;
            let adler = zenflate::adler32(1, data);
            // The screen level's output is a candidate too: a cheap level
            // sometimes beats the refine levels (gray photos at png(1) vs
            // png(2)), and the whole-image search keeps it.
            let len = self.c.compress(data, last, &mut out, cancel)?;
            if best.as_ref().is_none_or(|(z, _)| len < z.len()) {
                debug_check_strip(&self.c, &out[..len], data, last);
                best = Some((out[..len].to_vec(), adler));
            }
            if allowed.is_some() && !self.rc.is_empty() {
                // Chosen from the whole image's screen: refine them all.
                cands.push((len, data.to_vec(), adler));
                continue;
            }
            if !self.rc.is_empty() {
                cands.push((len, data.to_vec(), adler));
                cands.sort_by_key(|c| c.0);
                cands.truncate(top_k);
            }
        }
        for (_, data, adler) in &cands {
            for sc in self.rc.iter_mut() {
                let len = sc.compress(data, last, &mut out, cancel)?;
                if best.as_ref().is_none_or(|(z, _)| len < z.len()) {
                    debug_check_strip(sc, &out[..len], data, last);
                    best = Some((out[..len].to_vec(), *adler));
                }
            }
        }
        Ok(best.expect("strategies is never empty"))
    }
}

/// Strip-by-strip compression for `push_rows` streaming: the same strips,
/// per-strip search and zlib framing as [`compress_strips`] (so the output
/// equals a multi-threaded one-shot encode of the same rows), compressed on
/// the caller's thread as each strip's last row arrives. Holds one strip of
/// rows (plus the row above it) instead of the image.
pub(crate) struct StripStream {
    worker: StripWorker,
    bounds: Vec<(usize, usize)>,
    row_bytes: usize,
    bpp: usize,
    rgba8: bool,
    header: [u8; 2],
    /// Index of the strip being filled.
    next: usize,
    /// Rows of that strip received so far, preceded by the row above it.
    rows: Vec<u8>,
    adler: u32,
    /// Worker threads compressing completed strips (multi-threaded encodes).
    #[cfg(not(target_arch = "wasm32"))]
    pool: Option<StripPool>,
    /// How strips are written: see [`StripFraming`].
    framing: StripFraming,
}

/// Writes strip `k`'s compressed bytes, given the Adler-32 including them.
type EmitStrip = dyn Fn(usize, &[u8], u32, &mut Vec<u8>);

/// How [`StripStream`] writes the zlib stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StripFraming {
    /// Bare zlib data, for one IDAT chunk whose length the caller patches
    /// at the end (the one-shot layout). The caller writes the zlib header;
    /// [`StripStream::finish`] appends the Adler-32 trailer.
    Continuous,
    /// Each strip as its own complete IDAT chunk, the first with the zlib
    /// header and the last with the Adler-32 trailer, so every strip's bytes
    /// are final the moment it is written (streaming output). Chunk
    /// boundaries follow the strips, never the push or thread timing.
    ChunkPerStrip,
}

/// Completed strips handed to worker threads; results come back in any
/// order and are written in strip order.
#[cfg(not(target_arch = "wasm32"))]
struct StripPool {
    jobs: Option<std::sync::mpsc::Sender<StripJob>>,
    results: std::sync::mpsc::Receiver<(usize, StripResult)>,
    handles: Vec<std::thread::JoinHandle<()>>,
    /// Strips sent and not yet written.
    in_flight: usize,
    /// At most this many strips in flight (bounds memory).
    max_in_flight: usize,
    /// Finished strips waiting for an earlier one.
    done: alloc::collections::BTreeMap<usize, (Vec<u8>, u32)>,
    /// Next strip index to write.
    next_out: usize,
}

#[cfg(not(target_arch = "wasm32"))]
struct StripJob {
    k: usize,
    rows: Vec<u8>,
    lead: bool,
    last: bool,
}

#[cfg(not(target_arch = "wasm32"))]
type StripResult = Result<(Vec<u8>, u32), zenflate::CompressionError>;

fn strip_error(e: zenflate::CompressionError) -> whereat::At<PngError> {
    match e {
        zenflate::CompressionError::Stopped(reason) => at!(PngError::from(reason)),
        e => at!(PngError::Internal(
            zencodec::errors::InternalKind::Dependency,
            alloc::format!("zenflate strip compression failed: {e}")
        )),
    }
}

/// What [`StripStream::new`] decides before it allocates or spawns.
pub(crate) struct StripPlan {
    bounds: Vec<(usize, usize)>,
    #[cfg(not(target_arch = "wasm32"))]
    threads: usize,
    /// The pool's in-flight cap, used only when [`pooled`](Self::pooled).
    pool_in_flight: usize,
}

impl StripPlan {
    /// Whether the strips run on a worker pool.
    fn pooled(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return self.threads > 1;
        #[cfg(target_arch = "wasm32")]
        false
    }

    /// The output lag the planned stream reports.
    pub(crate) fn lag_rows(&self) -> u32 {
        lag_rows(
            &self.bounds,
            if self.pooled() {
                self.pool_in_flight
            } else {
                0
            },
        )
    }
}

/// The most rows pushed whose compressed bytes may not be written yet: the
/// strip being filled, plus the strips in flight.
fn lag_rows(bounds: &[(usize, usize)], in_flight: usize) -> u32 {
    let rows = bounds.iter().map(|&(a, b)| b - a).max().unwrap_or(0);
    (rows * (1 + in_flight)).saturating_sub(1) as u32
}

impl StripStream {
    /// `None` unless `effort` is one [`compress_strips`] runs
    /// ([`EffortParams::strips_apply`]) and the image spans at least two
    /// strips (smaller images are one whole-image search either way).
    /// `threads` above 1 compresses strips on that many worker threads
    /// (output is the same); `cancel` reaches the workers.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        effort: u32,
        format: RowFormat,
        preserve_transparent_rgb: bool,
        row_bytes: usize,
        height: usize,
        threads: usize,
        cancel: Option<zencodec::SharedPulse>,
        framing: StripFraming,
    ) -> Option<Self> {
        let plan = Self::plan(effort, format, row_bytes, height, threads, framing)?;
        let params = EffortParams::from_effort_and_bpp(effort, format.bpp);
        let header =
            zenflate::png::StripCompressor::new(params.screen_effort.level()).zlib_header();
        #[cfg(not(target_arch = "wasm32"))]
        let pool = {
            let mut pool = plan
                .pooled()
                .then(|| StripPool::new(plan.threads, effort, format, row_bytes, cancel));
            if let Some(p) = pool.as_mut() {
                p.max_in_flight = plan.pool_in_flight;
            }
            pool
        };
        #[cfg(target_arch = "wasm32")]
        let _ = cancel;
        let bounds = plan.bounds;
        Some(Self {
            worker: StripWorker::new(&params),
            rows: Vec::with_capacity((bounds[0].1 + 1) * row_bytes),
            bounds,
            row_bytes,
            bpp: format.bpp,
            rgba8: format.rgba8 && !preserve_transparent_rgb,
            header,
            next: 0,
            adler: 1,
            #[cfg(not(target_arch = "wasm32"))]
            pool,
            framing,
        })
    }

    /// The strips, worker threads and in-flight cap [`new`](Self::new)
    /// would use, without allocating rows or starting workers: `None` when
    /// `new` would return `None`.
    pub(crate) fn plan(
        effort: u32,
        format: RowFormat,
        row_bytes: usize,
        height: usize,
        threads: usize,
        framing: StripFraming,
    ) -> Option<StripPlan> {
        if effort == 0 {
            return None;
        }
        let params = EffortParams::from_effort_and_bpp(effort, format.bpp);
        if !params.strips_apply() {
            return None;
        }
        let (bounds, _) = strip_bounds(row_bytes + 1, height, &[]);
        if bounds.len() < 2 {
            return None;
        }
        let mut threads = strip_threads(bounds.len(), effort, threads);
        // Streaming output promises a lag below the height: the strips in
        // flight plus the one filling must leave at least one row out.
        let max_rows = bounds.iter().map(|&(a, b)| b - a).max().unwrap_or(0);
        let in_flight_cap = ((height - 1) / max_rows.max(1)).saturating_sub(1);
        if framing == StripFraming::ChunkPerStrip && in_flight_cap == 0 {
            threads = 1;
        }
        let mut pool_in_flight = 2 * threads;
        if framing == StripFraming::ChunkPerStrip {
            pool_in_flight = pool_in_flight.min(in_flight_cap);
        }
        Some(StripPlan {
            bounds,
            #[cfg(not(target_arch = "wasm32"))]
            threads,
            pool_in_flight,
        })
    }

    /// The most rows pushed whose compressed bytes may not be written yet:
    /// the strip being filled, plus, with worker threads, the strips in
    /// flight.
    pub(crate) fn lag_rows(&self) -> u32 {
        #[cfg(not(target_arch = "wasm32"))]
        let in_flight = self.pool.as_ref().map_or(0, |p| p.max_in_flight);
        #[cfg(target_arch = "wasm32")]
        let in_flight = 0;
        lag_rows(&self.bounds, in_flight)
    }

    /// Write strip `k`'s compressed bytes `z`; `adler` already includes it.
    fn emit(
        framing: StripFraming,
        header: [u8; 2],
        k: usize,
        strips: usize,
        z: &[u8],
        adler: u32,
        out: &mut Vec<u8>,
    ) {
        match framing {
            StripFraming::Continuous => out.extend_from_slice(z),
            StripFraming::ChunkPerStrip => {
                let first: &[u8] = if k == 0 { &header } else { &[] };
                let last = if k + 1 == strips {
                    adler.to_be_bytes().to_vec()
                } else {
                    Vec::new()
                };
                let len = first.len() + z.len() + last.len();
                out.reserve(len + 12);
                out.extend_from_slice(&(len as u32).to_be_bytes());
                let start = out.len();
                out.extend_from_slice(b"IDAT");
                out.extend_from_slice(first);
                out.extend_from_slice(z);
                out.extend_from_slice(&last);
                let crc = zenflate::crc32(0, &out[start..]);
                out.extend_from_slice(&crc.to_be_bytes());
            }
        }
    }

    /// The zlib stream header (first two IDAT bytes).
    pub(crate) fn zlib_header(&self) -> [u8; 2] {
        self.header
    }

    /// Add one row (PNG byte order). Compressed strips are appended to `out`
    /// in order as they finish.
    pub(crate) fn push_row(
        &mut self,
        row: &[u8],
        out: &mut Vec<u8>,
        cancel: &dyn Stop,
    ) -> crate::error::Result<()> {
        let Some(&(a, b)) = self.bounds.get(self.next) else {
            return Err(at!(PngError::InvalidState(
                "push_rows: more rows than the canvas height".into()
            )));
        };
        let start = self.rows.len();
        self.rows.extend_from_slice(&row[..self.row_bytes]);
        if self.rgba8 {
            // As `compress_filtered`: RGB under alpha 0 is zeroed (per pixel,
            // so per row gives the same bytes).
            for px in self.rows[start..].as_chunks_mut::<4>().0 {
                if px[3] == 0 {
                    *px = [0; 4];
                }
            }
        }
        let lead = usize::from(a > 0);
        if self.rows.len() < (b - a + lead) * self.row_bytes {
            return Ok(());
        }
        let last = self.next + 1 == self.bounds.len();
        // The strip's last row is the next strip's row above.
        let keep = self.rows.len() - self.row_bytes;
        let emit = self.emitter();
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(pool) = &mut self.pool {
            let mut next_rows = Vec::with_capacity(self.rows.capacity());
            next_rows.extend_from_slice(&self.rows[keep..]);
            let rows = core::mem::replace(&mut self.rows, next_rows);
            pool.send(StripJob {
                k: self.next,
                rows,
                lead: a > 0,
                last,
            });
            pool.collect(
                false,
                &self.bounds,
                self.row_bytes,
                &mut self.adler,
                &emit,
                out,
            )?;
        } else {
            self.compress_strip_serial(a, b, last, keep, &emit, out, cancel)?;
        }
        #[cfg(target_arch = "wasm32")]
        self.compress_strip_serial(a, b, last, keep, &emit, out, cancel)?;
        self.next += 1;
        Ok(())
    }

    /// Compress the strip just filled in `self.rows` in place and emit it:
    /// the serial path, and the only path on wasm32.
    #[allow(clippy::too_many_arguments)]
    fn compress_strip_serial(
        &mut self,
        a: usize,
        b: usize,
        last: bool,
        keep: usize,
        emit: &EmitStrip,
        out: &mut Vec<u8>,
        cancel: &dyn Stop,
    ) -> crate::error::Result<()> {
        let (z, adler) = self
            .worker
            .compress(
                &self.rows,
                self.row_bytes,
                self.bpp,
                a > 0,
                false,
                last,
                None,
                cancel,
            )
            .map_err(strip_error)?;
        self.adler = zenflate::adler32_combine(self.adler, adler, (b - a) * (self.row_bytes + 1));
        emit(self.next, &z, self.adler, out);
        self.rows.drain(..keep);
        Ok(())
    }

    /// After the last row: append the remaining strips and the Adler-32
    /// trailer.
    pub(crate) fn finish(mut self, out: &mut Vec<u8>) -> crate::error::Result<()> {
        if self.next != self.bounds.len() {
            return Err(at!(PngError::InvalidState(alloc::format!(
                "finish: {} of {} rows pushed",
                self.bounds[self.next].0 + self.rows.len() / self.row_bytes
                    - usize::from(self.bounds[self.next].0 > 0),
                self.bounds.last().map_or(0, |b| b.1)
            ))));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let emit = self.emitter();
            if let Some(pool) = &mut self.pool {
                pool.collect(
                    true,
                    &self.bounds,
                    self.row_bytes,
                    &mut self.adler,
                    &emit,
                    out,
                )?;
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = &mut self;
        if self.framing == StripFraming::Continuous {
            out.extend_from_slice(&self.adler.to_be_bytes());
        }
        Ok(())
    }

    /// [`emit`](Self::emit) with this stream's framing, header and strip count.
    fn emitter(&self) -> impl Fn(usize, &[u8], u32, &mut Vec<u8>) + use<> {
        let (framing, header, strips) = (self.framing, self.header, self.bounds.len());
        move |k, z, adler, out| Self::emit(framing, header, k, strips, z, adler, out)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl StripPool {
    fn new(
        threads: usize,
        effort: u32,
        format: RowFormat,
        row_bytes: usize,
        cancel: Option<zencodec::SharedPulse>,
    ) -> Self {
        use std::sync::{Arc, Mutex, mpsc};
        let (jobs, job_rx) = mpsc::channel::<StripJob>();
        let (res_tx, results) = mpsc::channel();
        let job_rx = Arc::new(Mutex::new(job_rx));
        let handles = (0..threads)
            .map(|_| {
                let job_rx = Arc::clone(&job_rx);
                let res_tx = res_tx.clone();
                let cancel = cancel.clone();
                std::thread::spawn(move || {
                    let params = EffortParams::from_effort_and_bpp(effort, format.bpp);
                    let mut w = StripWorker::new(&params);
                    loop {
                        // A poisoned lock means another worker panicked; stop.
                        let Ok(rx) = job_rx.lock() else { return };
                        let Ok(job) = rx.recv() else { return };
                        drop(rx);
                        let stop: &dyn Stop = match &cancel {
                            Some(t) => t,
                            None => &enough::Unstoppable,
                        };
                        let r = w.compress(
                            &job.rows, row_bytes, format.bpp, job.lead, false, job.last, None, stop,
                        );
                        if res_tx.send((job.k, r)).is_err() {
                            return;
                        }
                    }
                })
            })
            .collect();
        Self {
            jobs: Some(jobs),
            results,
            handles,
            in_flight: 0,
            max_in_flight: 2 * threads,
            done: alloc::collections::BTreeMap::new(),
            next_out: 0,
        }
    }

    fn send(&mut self, job: StripJob) {
        if let Some(j) = &self.jobs {
            // Workers only stop after the sender is dropped or on a panic,
            // which `collect` reports.
            let _ = j.send(job);
        }
        self.in_flight += 1;
    }

    /// Write finished strips in order. Waits while too many strips are in
    /// flight, or for all of them when `all`.
    fn collect(
        &mut self,
        all: bool,
        bounds: &[(usize, usize)],
        row_bytes: usize,
        adler: &mut u32,
        emit: &EmitStrip,
        out: &mut Vec<u8>,
    ) -> crate::error::Result<()> {
        if all {
            self.jobs = None;
        }
        loop {
            let wait = self.in_flight > 0 && (all || self.in_flight >= self.max_in_flight);
            let got = if wait {
                match self.results.recv() {
                    Ok(r) => Some(r),
                    Err(_) => {
                        return Err(at!(PngError::Internal(
                            zencodec::errors::InternalKind::Bug,
                            "strip worker exited".into()
                        )));
                    }
                }
            } else {
                self.results.try_recv().ok()
            };
            let Some((k, r)) = got else { break };
            self.done.insert(k, r.map_err(strip_error)?);
            while let Some((z, a)) = self.done.remove(&self.next_out) {
                let (y0, y1) = bounds[self.next_out];
                *adler = zenflate::adler32_combine(*adler, a, (y1 - y0) * (row_bytes + 1));
                emit(self.next_out, &z, *adler, out);
                self.next_out += 1;
                self.in_flight -= 1;
            }
        }
        if all {
            for h in self.handles.drain(..) {
                if let Err(e) = h.join() {
                    std::panic::resume_unwind(e);
                }
            }
        }
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for StripPool {
    fn drop(&mut self) {
        // Close the queue so idle workers exit; a dropped encoder doesn't
        // wait for strips in flight.
        self.jobs = None;
    }
}

/// Threads `max_threads` allows: 0 = the available cores, else that many.
fn resolve_threads(max_threads: usize) -> usize {
    match max_threads {
        0 => std::thread::available_parallelism().map_or(1, |t| t.get()),
        t => t,
    }
}

/// Run `f` on every item on at most [`resolve_threads`]`(max_threads)`
/// threads (and at most one per item), pulling items from a shared queue;
/// results in item order. One thread, or wasm32: in order on this thread.
pub(crate) fn par_map<T: Sync, R: Send>(
    items: &[T],
    max_threads: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = max_threads;
        return items.iter().map(&f).collect();
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        use core::sync::atomic::{AtomicUsize, Ordering};
        let threads = resolve_threads(max_threads).min(items.len());
        if threads < 2 {
            return items.iter().map(&f).collect();
        }
        let next = AtomicUsize::new(0);
        let done: Vec<Vec<(usize, R)>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..threads)
                .map(|_| {
                    let (f, next) = (&f, &next);
                    s.spawn(move || {
                        let mut done = Vec::new();
                        loop {
                            let k = next.fetch_add(1, Ordering::Relaxed);
                            if k >= items.len() {
                                break done;
                            }
                            done.push((k, f(&items[k])));
                        }
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
                .collect()
        });
        let mut slots: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
        for (k, r) in done.into_iter().flatten() {
            slots[k] = Some(r);
        }
        slots
            .into_iter()
            .map(|r| r.expect("every item ran"))
            .collect()
    }
}

/// Run `f` on each strip `0..n`, on `threads` workers (each with its own
/// [`StripWorker`]) or in order on this thread; results in strip order.
fn run_strips<T: Send>(
    n: usize,
    threads: usize,
    params: &EffortParams,
    f: impl Fn(&mut StripWorker, usize) -> T + Sync,
) -> Vec<T> {
    #[cfg(not(target_arch = "wasm32"))]
    use core::sync::atomic::{AtomicUsize, Ordering};
    if threads < 2 {
        let mut w = StripWorker::new(params);
        return (0..n).map(|k| f(&mut w, k)).collect();
    }
    // `threads` is 1 on wasm32, so this scoped-thread arm is never
    // instantiated there.
    #[cfg(target_arch = "wasm32")]
    unreachable!("threads is 1 on wasm32");
    #[cfg(not(target_arch = "wasm32"))]
    {
        let next = AtomicUsize::new(0);
        let mut slots: Vec<Option<T>> = (0..n).map(|_| None).collect();
        let done: Vec<Vec<(usize, T)>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..threads)
                .map(|_| {
                    let (f, next) = (&f, &next);
                    s.spawn(move || {
                        let mut w = StripWorker::new(params);
                        let mut done = Vec::new();
                        loop {
                            let k = next.fetch_add(1, Ordering::Relaxed);
                            if k >= n {
                                break done;
                            }
                            done.push((k, f(&mut w, k)));
                        }
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
                .collect()
        });
        for (k, r) in done.into_iter().flatten() {
            slots[k] = Some(r);
        }
        slots
            .into_iter()
            .map(|r| r.expect("every strip ran"))
            .collect()
    }
}

#[cfg(test)]
std::thread_local! {
    /// Unit tests: one-shot strip encodes choose filters per strip, as
    /// strip streaming must, so the two can be compared byte for byte.
    pub(crate) static TEST_SELECT_PER_STRIP: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
}

/// Whether strips use one filter choice for the whole image (default) or
/// choose per strip (`_dev`: `ZENPNG_STRIP_SELECT=strip`). Strip streaming
/// always chooses per strip: it can't see the strips still to come.
fn strip_select_global() -> bool {
    #[cfg(test)]
    let test_per_strip = TEST_SELECT_PER_STRIP.with(|c| c.get());
    #[cfg(not(test))]
    let test_per_strip = false;

    #[cfg(feature = "_dev")]
    let dev_per_strip = std::env::var("ZENPNG_STRIP_SELECT").is_ok_and(|v| v == "strip");
    #[cfg(not(feature = "_dev"))]
    let dev_per_strip = false;

    !(test_per_strip || dev_per_strip)
}

/// Strip encode for efforts made of screening and refine only (see
/// [`EffortParams::strips_apply`]): split the image into strips of about
/// [`STRIP_BYTES`] filtered bytes; screen every strip with every strategy,
/// pick the `top_k` strategies with the smallest total over all strips
/// ([`strip_select_global`]), recompress each strip's candidates at the
/// refine levels, and keep the smallest compression per strip. Each strip
/// is compressed without history from the strips before it
/// ([`zenflate::png::StripCompressor`]), so the strips run concurrently when
/// threads are allowed (in order on this thread otherwise, with the same
/// output), and their concatenation is one ordinary zlib stream. Strip rows
/// are filtered against the real previous image row, so any filter is
/// allowed at a strip boundary (no `iDOT` table is written here).
///
/// Returns `None` when the image is too small for two strips.
#[allow(clippy::too_many_arguments)]
fn compress_strips(
    packed_rows: &[u8],
    row_bytes: usize,
    height: usize,
    bpp: usize,
    effort: u32,
    params: &EffortParams,
    opts: &super::CompressOptions<'_>,
    segment_rows: &[u32],
) -> crate::error::Result<Option<StripsOut>> {
    use zenflate::png::StripCompressor;

    let stride = row_bytes + 1;
    let (bounds, seg_start) = strip_bounds(stride, height, segment_rows);
    let n = bounds.len();
    if n < 2 {
        return Ok(None);
    }
    // The strip layout doesn't depend on the thread count, so the output
    // is the same single-threaded (strips run in order on this thread).
    #[cfg(target_arch = "wasm32")]
    let threads = {
        let _ = effort;
        1
    };
    #[cfg(not(target_arch = "wasm32"))]
    let threads = if opts.parallel {
        strip_threads(n, effort, resolve_threads(opts.max_threads))
    } else {
        1
    };
    let level = params.screen_effort.level();
    let cancel = opts.cancel;
    let (bounds, seg_start) = (&bounds, &seg_start);
    let strip_rows = |k: usize| {
        let (a, b) = bounds[k];
        let lead = usize::from(a > 0);
        (&packed_rows[(a - lead) * row_bytes..b * row_bytes], a, b)
    };

    // Filter choice for the whole image: screen every strip under every
    // strategy (in parallel), sum each strategy's sizes, and refine every
    // strip with the overall best `top_k` plus the strip's own screen
    // winner. Choosing per strip only made line art up to 8% larger than the
    // whole-image encode (7007 at e10); the overall best only, a gray photo
    // 1.2% larger at e2-e7 (9007), where strips differ.
    let global = strip_select_global() && params.strategies.len() > 1 && !params.screen_is_final;
    let allowed: Option<Vec<Vec<usize>>> = if global {
        let sizes = run_strips(n, threads, params, |w, k| {
            let (rows, a, _) = strip_rows(k);
            w.screen_sizes(
                rows,
                row_bytes,
                bpp,
                a > 0,
                seg_start[k],
                k + 1 == n,
                cancel,
            )
        });
        let sizes: Vec<Vec<usize>> = sizes
            .into_iter()
            .collect::<Result<_, _>>()
            .map_err(strip_error)?;
        let mut total = alloc::vec![0usize; params.strategies.len()];
        for r in &sizes {
            for (t, s) in total.iter_mut().zip(r) {
                *t += s;
            }
        }
        let mut order: Vec<usize> = (0..total.len()).collect();
        order.sort_by_key(|&i| total[i]);
        order.truncate(params.top_k.max(1));
        Some(
            sizes
                .iter()
                .map(|r| {
                    let own = (0..r.len()).min_by_key(|&i| r[i]).expect("strategies");
                    let mut a = order.clone();
                    if !a.contains(&own) {
                        a.push(own);
                    }
                    a
                })
                .collect(),
        )
    } else {
        None
    };

    type Strip = Result<(Vec<u8>, u32, usize), zenflate::CompressionError>;
    let results: Vec<Strip> = run_strips(n, threads, params, |w, k| {
        let (rows, a, b) = strip_rows(k);
        let (z, adler) = w.compress(
            rows,
            row_bytes,
            bpp,
            a > 0,
            seg_start[k],
            k + 1 == n,
            allowed.as_ref().map(|v| v[k].as_slice()),
            cancel,
        )?;
        Ok((z, adler, (b - a) * stride))
    });
    let parts: Vec<Option<Strip>> = results.into_iter().map(Some).collect();

    let mut out = StripsOut {
        header: StripCompressor::new(level).zlib_header(),
        strips: Vec::with_capacity(n),
        adler: 1,
        segment_rows: segment_rows.to_vec(),
        bounds: bounds.clone(),
    };
    for p in parts {
        match p {
            Some(Ok((bytes, a, len))) => {
                out.strips.push(bytes);
                out.adler = zenflate::adler32_combine(out.adler, a, len);
            }
            Some(Err(zenflate::CompressionError::Stopped(reason))) => {
                return Err(at!(PngError::from(reason)));
            }
            Some(Err(e)) => {
                return Err(at!(PngError::Internal(
                    zencodec::errors::InternalKind::Dependency,
                    alloc::format!("zenflate strip compression failed: {e}")
                )));
            }
            None => {
                return Err(at!(PngError::Internal(
                    zencodec::errors::InternalKind::Bug,
                    "strip worker produced no result".to_string()
                )));
            }
        }
    }
    Ok(Some(out))
}

/// Compressed strips from [`compress_strips`], in image order.
struct StripsOut {
    header: [u8; 2],
    strips: Vec<Vec<u8>>,
    /// Adler-32 of all filtered rows.
    adler: u32,
    /// `iDOT` segment row counts (empty: plain stream).
    segment_rows: Vec<u32>,
    /// Row range of each strip.
    bounds: Vec<(usize, usize)>,
}

impl StripsOut {
    /// One zlib stream: header, strips, Adler-32 trailer.
    fn into_zlib(self) -> Vec<u8> {
        let mut z = Vec::with_capacity(6 + self.strips.iter().map(Vec::len).sum::<usize>());
        z.extend_from_slice(&self.header);
        for s in &self.strips {
            z.extend_from_slice(s);
        }
        z.extend_from_slice(&self.adler.to_be_bytes());
        z
    }

    /// The same stream split into `iDOT` segments (each segment's strips
    /// concatenated; the first part carries the header, the last the trailer).
    fn into_idat(self) -> super::segments::Idat {
        let mut parts: Vec<Vec<u8>> = Vec::with_capacity(self.segment_rows.len());
        let mut seg_end = 0usize;
        let mut segs = self.segment_rows.iter();
        for ((a, _), s) in self.bounds.iter().zip(&self.strips) {
            if *a >= seg_end {
                seg_end += *segs.next().expect("strips stay within segments") as usize;
                parts.push(Vec::new());
            }
            parts.last_mut().expect("pushed").extend_from_slice(s);
        }
        let mut first = self.header.to_vec();
        first.extend_from_slice(&parts[0]);
        parts[0] = first;
        parts
            .last_mut()
            .expect("at least two segments")
            .extend_from_slice(&self.adler.to_be_bytes());
        super::segments::Idat::Segmented {
            rows: self.segment_rows,
            parts,
        }
    }
}

/// Debug builds: a strip decodes on its own to exactly `data`.
#[inline]
fn debug_check_strip(_c: &zenflate::png::StripCompressor, strip: &[u8], data: &[u8], last: bool) {
    #[cfg(debug_assertions)]
    {
        // The last strip carries the stream's Adler-32 trailer.
        let mut owned = strip.to_vec();
        if last {
            owned.extend_from_slice(&zenflate::adler32(1, data).to_be_bytes());
        }
        let mut d = zenflate::png::StripDecoder::new(&owned[..], false, 1 << 16);
        let mut got = Vec::with_capacity(data.len());
        while !d.is_done() {
            let n = {
                let o = d.fill().expect("strip does not decode on its own");
                got.extend_from_slice(o);
                o.len()
            };
            d.advance(n);
        }
        assert!(got == data, "strip roundtrip mismatch");
        assert_eq!(d.ended_at_strip_boundary(), !last, "strip boundary");
    }
    #[cfg(not(debug_assertions))]
    let _ = (strip, data, last);
}

/// Debug builds: the assembled zlib stream decodes to `len` bytes.
#[inline]
fn debug_check_roundtrip_len(zlib: &[u8], len: usize) {
    #[cfg(debug_assertions)]
    {
        let mut out = vec![0u8; len];
        let got = zenflate::Decompressor::new()
            .zlib_decompress(zlib, &mut out, enough::Unstoppable)
            .expect("strip stream does not decode");
        assert_eq!(got.output_written, len, "strip stream length");
    }
    #[cfg(not(debug_assertions))]
    let _ = (zlib, len);
}

/// Shared mutable state threaded through the four-phase compression pipeline.
///
/// Owns the reusable scratch buffers (`filtered`, `compress_buf`)
/// plus the running best result, so each phase helper takes a single `&mut self`
/// reference instead of a long argument list. Phase helpers stay free functions
/// taking `&mut CompressState` for testability and to keep call sites readable.
/// Running "smallest compressed result" sink. Byte mode keeps the winning
/// bytes for the caller; size mode (`size_only`) records only the length —
/// for trial compressions whose output is discarded anyway.
pub(crate) struct BestSink {
    bytes: Option<Vec<u8>>,
    len: Option<usize>,
    size_only: bool,
}

impl BestSink {
    fn len(&self) -> Option<usize> {
        self.len
    }
    /// Record `src[..len]` as a candidate; callers have already compared len.
    fn set(&mut self, len: usize, src: &[u8]) {
        self.len = Some(len);
        if !self.size_only {
            match self.bytes.as_mut() {
                Some(b) => {
                    b.clear();
                    b.extend_from_slice(src);
                }
                None => self.bytes = Some(src.to_vec()),
            }
        }
    }
    /// Same as [`set`](Self::set) for an owned candidate (parallel paths).
    fn set_vec(&mut self, v: Vec<u8>) {
        self.len = Some(v.len());
        if !self.size_only {
            self.bytes = Some(v);
        }
    }
}

struct CompressState {
    /// Current best compressed output across all phases attempted so far.
    best: BestSink,
    /// Scratch buffer reused for filtered row data in the serial paths.
    filtered: Vec<u8>,
    /// Scratch buffer reused for zlib output in the serial paths.
    compress_buf: Vec<u8>,
    /// Filtered-stream byte budget — `(row_bytes + 1) * height`.
    filtered_size: usize,
}

// Reusable scratch for `CompressState`, a few pairs per thread. `filtered`
// is `clear()`ed before every use and `compress_buf` is an output buffer
// written before it is ever read, so recycled contents need no scrubbing —
// only the first `compress_buf` pays the `vec![0; bound]` memset.
std::thread_local! {
    static SCRATCH_BUFS: core::cell::RefCell<Vec<Vec<u8>>> =
        const { core::cell::RefCell::new(Vec::new()) };
}

fn take_scratch(filtered_size: usize, compress_bound: usize) -> (Vec<u8>, Vec<u8>) {
    let (filtered, compress_buf) = SCRATCH_BUFS.with(|s| {
        let mut s = s.borrow_mut();
        (
            s.iter()
                .position(|v| v.capacity() >= filtered_size)
                .map(|i| s.swap_remove(i)),
            s.iter()
                .position(|v| v.len() >= compress_bound)
                .map(|i| s.swap_remove(i)),
        )
    });
    let mut filtered = filtered.unwrap_or_else(|| Vec::with_capacity(filtered_size));
    filtered.clear();
    (
        filtered,
        compress_buf.unwrap_or_else(|| vec![0u8; compress_bound]),
    )
}

impl CompressState {
    fn new(filtered_size: usize, size_only: bool) -> Self {
        let compress_bound = Compressor::zlib_compress_bound(filtered_size);
        let (filtered, compress_buf) = take_scratch(filtered_size, compress_bound);
        Self {
            best: BestSink {
                bytes: None,
                len: None,
                size_only,
            },
            filtered,
            compress_buf,
            filtered_size,
        }
    }
}

/// Take a pooled buffer with at least `size` capacity for filtered row data.
fn take_scratch_filtered(size: usize) -> Vec<u8> {
    let v = SCRATCH_BUFS.with(|s| {
        let mut s = s.borrow_mut();
        s.iter()
            .position(|v| v.capacity() >= size)
            .map(|i| s.swap_remove(i))
    });
    let mut v = v.unwrap_or_else(|| Vec::with_capacity(size));
    v.clear();
    v
}

/// Return a filtered-data buffer to the per-thread pool.
fn give_scratch_buf(buf: Vec<u8>) {
    if buf.capacity() == 0 {
        return;
    }
    SCRATCH_BUFS.with(|s| {
        let mut s = s.borrow_mut();
        if s.len() < 4 {
            s.push(buf);
        }
    });
}

/// Return `state`'s scratch buffers to the per-thread pool.
fn give_scratch(state: &mut CompressState) {
    SCRATCH_BUFS.with(|s| {
        let mut s = s.borrow_mut();
        if s.len() < 4 {
            s.push(core::mem::take(&mut state.filtered));
            s.push(core::mem::take(&mut state.compress_buf));
        }
    });
}

std::thread_local! {
    // `precompute_all_filters` buffers (5×image, written before read). Kept
    // separate from SCRATCH_BUFS so a `filtered` take can't steal the big
    // buffer and force the next precompute to reallocate.
    static PRECOMP_BUFS: core::cell::RefCell<Vec<Vec<u8>>> =
        const { core::cell::RefCell::new(Vec::new()) };
}

/// Take a pooled precompute buffer with at least `size` capacity. Its length
/// is adjusted by the caller (`resize` only touches the growth tail).
fn take_precompute(size: usize) -> Vec<u8> {
    PRECOMP_BUFS.with(|s| {
        s.borrow_mut()
            .pop()
            .filter(|b| b.capacity() >= size)
            .unwrap_or_default()
    })
}

/// Free this thread's compressor buffer pools (`SCRATCH_BUFS`,
/// `PRECOMP_BUFS`). APNG encodes call it when they finish, so pooled buffers
/// (up to several canvas-sized ones) live for one encode, not for the life
/// of the calling thread.
pub(crate) fn release_thread_pools() {
    drop(SCRATCH_BUFS.with(|s| core::mem::take(&mut *s.borrow_mut())));
    drop(PRECOMP_BUFS.with(|s| core::mem::take(&mut *s.borrow_mut())));
}

/// Return a precompute buffer to the per-thread pool.
fn give_precompute(buf: Vec<u8>) {
    PRECOMP_BUFS.with(|s| {
        let mut s = s.borrow_mut();
        if s.len() < 3 {
            s.push(buf);
        }
    });
}

/// Output of Phase 1 screening — one (compressed_len, filtered_bytes) per
/// strategy, sorted ascending by size.
type ScreenResults = Vec<(usize, Vec<u8>)>;

/// Output of Phase 2/3 — best zenflate size produced by each candidate plus
/// its filtered byte stream, fed into the Phase 4 recompressor.
type RecompressCandidates = Vec<(usize, Vec<u8>)>;

/// Layout of the packed rows handed to [`compress_filtered`].
///
/// Carries the PNG filter distance (`bpp`) together with the one fact the
/// transparent-pixel zeroing needs: whether the rows are 8-bit RGBA. Keying
/// that decision on `bpp == 4` alone is wrong — 16-bit gray+alpha is also
/// 4 bytes per pixel (`[G_hi, G_lo, A_hi, A_lo]`), and treating it as
/// `[R, G, B, A]` wipes the gray and the alpha high byte of every pixel
/// whose alpha low byte is 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RowFormat {
    /// Bytes per complete pixel, rounded up to 1 for sub-byte / indexed rows.
    /// This is the PNG filter distance.
    pub(crate) bpp: usize,
    /// True only for 8-bit RGBA rows — the sole layout where RGB under
    /// `alpha == 0` is zeroed before filtering.
    pub(crate) rgba8: bool,
}

impl RowFormat {
    /// Indexed / packed sub-byte rows: filter distance 1, never zeroed.
    pub(crate) const INDEXED: Self = Self {
        bpp: 1,
        rgba8: false,
    };

    /// Derive from a PNG `IHDR` color type (0/2/4/6) and bit depth (1..=16).
    pub(crate) fn from_png(color_type: u8, bit_depth: u8) -> Self {
        let channels: usize = match color_type {
            2 => 3,
            4 => 2,
            6 => 4,
            _ => 1,
        };
        Self {
            bpp: (channels * usize::from(bit_depth) / 8).max(1),
            rgba8: color_type == 6 && bit_depth == 8,
        }
    }

    /// 8-bit RGB (`bpp == 3`) or RGBA (`bpp == 4`) rows, as used by the
    /// APNG truecolor path (which always writes bit depth 8).
    pub(crate) const fn truecolor8(bpp: usize) -> Self {
        Self {
            bpp,
            rgba8: bpp == 4,
        }
    }
}

/// Progressive adaptive compression engine.
///
/// Instead of a flat loop over all strategies × all levels, works in phases:
///
/// **Phase 1 (Screen):** Try filter strategies with a cheap compressor to rank
/// them. Cost: ~1ms per strategy. This gets us a valid result immediately.
///
/// **Phase 2 (Refine):** Compress the top-K filtered streams at higher zenflate
/// effort(s). This is where 90%+ of final quality comes from.
///
/// **Phase 3 (Brute-force):** Per-row brute-force filter selection with DEFLATE
/// context evaluation. Expensive (~3-4s per config on 1024×1024) but can beat
/// heuristics on complex images.
///
/// **Phase 4 (Recompress):** Re-compress best candidates with zenflate effort 30 +
///   PNG cost biases, at effort >= 28. Optionally also tries zopfli (with `zopfli` feature).
///
/// Each phase checks the deadline before starting.
/// zenflate level for re-compressing `iDOT` segments at `effort`: the
/// pipeline's own final compressor (FullOptimal at 31+).
/// The single zenflate level effort 1 compresses at, for the pre-filtered
/// streaming encoder, which must match the one-shot output byte for byte.
pub(crate) fn effort1_level() -> CompressionLevel {
    EffortParams::from_effort(1).screen_effort.level()
}

pub(crate) fn segment_level(effort: u32) -> zenflate::CompressionLevel {
    let p = EffortParams::from_effort(effort);
    match p.full_optimal_effort {
        Some(e) => zenflate::CompressionLevel::new(e),
        None => p
            .refine_efforts
            .iter()
            .copied()
            .chain([p.zenflate_effort, p.screen_effort])
            .max_by_key(|z| z.rank())
            .unwrap_or(p.zenflate_effort)
            .level(),
    }
}

pub(crate) fn compress_filtered(
    packed_rows: &[u8],
    row_bytes: usize,
    height: usize,
    format: RowFormat,
    effort: u32,
    opts: super::CompressOptions<'_>,
    stats: Option<&mut PhaseStats>,
) -> crate::error::Result<Vec<u8>> {
    compress_filtered_t(
        packed_rows,
        row_bytes,
        height,
        format,
        effort,
        opts,
        stats,
        None,
    )
}

/// `compress_filtered` with a caller-known answer for the transparent-RGB
/// normalization pass: `Some(true)` skips the scan and zeroes RGB under
/// alpha-0 pixels, `Some(false)` skips both — correct when the input is known
/// opaque *or* already normalized (alpha-0 pixels with RGB already zero).
/// `None` scans as usual.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compress_filtered_t(
    packed_rows: &[u8],
    row_bytes: usize,
    height: usize,
    format: RowFormat,
    effort: u32,
    opts: super::CompressOptions<'_>,
    stats: Option<&mut PhaseStats>,
    transparent_hint: Option<bool>,
) -> crate::error::Result<Vec<u8>> {
    let (_len, bytes) = compress_filtered_core(
        packed_rows,
        row_bytes,
        height,
        format,
        effort,
        opts,
        stats,
        transparent_hint,
        false,
    )?;
    // Byte mode always keeps the winner; `None` would mean screening ran
    // zero strategies, which `compress_filtered_core` already rejects.
    bytes.ok_or_else(|| {
        at!(PngError::Internal(
            zencodec::errors::InternalKind::Bug,
            "no filter strategies tried".to_string()
        ))
    })
}

/// `compress_filtered_t` when only the compressed *length* is needed (APNG
/// trial compressions): skips retaining the winning bytes entirely.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compress_filtered_size(
    packed_rows: &[u8],
    row_bytes: usize,
    height: usize,
    format: RowFormat,
    effort: u32,
    opts: super::CompressOptions<'_>,
    transparent_hint: Option<bool>,
) -> crate::error::Result<usize> {
    let (len, _bytes) = compress_filtered_core(
        packed_rows,
        row_bytes,
        height,
        format,
        effort,
        opts,
        None,
        transparent_hint,
        true,
    )?;
    Ok(len)
}

#[allow(clippy::too_many_arguments)]
fn compress_filtered_core(
    packed_rows: &[u8],
    row_bytes: usize,
    height: usize,
    format: RowFormat,
    effort: u32,
    opts: super::CompressOptions<'_>,
    mut stats: Option<&mut PhaseStats>,
    transparent_hint: Option<bool>,
    size_only: bool,
) -> crate::error::Result<(usize, Option<Vec<u8>>)> {
    let bpp = format.bpp;
    let params = EffortParams::from_effort_and_bpp(effort, bpp);
    let filtered_size = (row_bytes + 1) * height;
    // Threads cost more than they save on small images: with threads,
    // 64 px encodes ran 1.6-5.7x and 256 px RGB8 (196 KiB) 1.1-1.8x the
    // single-threaded time at efforts 1/2/7 (i265, benches/pareto.rs senc,
    // 2026-10-07), while 1024 px ran 0.30-0.99x.
    // Efforts 16-19 spend their time in single-threaded brute force: 8
    // threads (screening 3 strategies concurrently) ran 1.02-1.04x faster
    // and peaked 160 MB higher (`benchmarks/encode_threads_x86_2026-10-08.md`).
    // Above effort 15 (`benchmarks/encode_threads_2026-10-08.md`, 1024 px
    // RGB8, i265): efforts 16-19 spend their time in single-threaded brute
    // force (1.01-1.02x with 2-8 threads); efforts 20-23 run 9 screening
    // and 3 recompression jobs side by side, and 3 threads give all of it
    // (1.74-2.22x, the same as 4 and 8); from effort 24 the single-threaded
    // searches dominate (1.21-1.53x with 4 threads).
    let rules = thread_rules();
    let single = (16..=19).contains(&effort) || effort >= 24;
    let opts = if filtered_size < PARALLEL_MIN_BYTES || (rules && single) {
        super::CompressOptions {
            parallel: false,
            max_threads: 1,
            ..opts
        }
    } else if rules && effort >= 20 && opts.max_threads != 1 {
        super::CompressOptions {
            max_threads: resolve_threads(opts.max_threads).min(3),
            ..opts
        }
    } else {
        opts
    };

    // Effort 0: zlib-stored fast path that bypasses the whole pipeline.
    if effort == 0 {
        return run_effort0_store(
            packed_rows,
            row_bytes,
            height,
            filtered_size,
            stats.as_deref_mut(),
        )
        .map(|z| (z.len(), Some(z)));
    }

    // Zero RGB of fully-transparent RGBA8 pixels — invisible noise defeats
    // both PNG filtering and DEFLATE; zeroing produces long runs. Keyed on
    // the declared layout, NOT on `bpp == 4`: GA16 rows are also 4 bytes
    // per pixel and must pass through untouched.
    let owned_rows;
    let packed_rows = if format.rgba8
        && !opts.preserve_transparent_rgb
        && transparent_hint.unwrap_or_else(|| has_any_transparent_pixel(packed_rows))
    {
        owned_rows = zero_transparent_rgba8(packed_rows);
        &owned_rows
    } else {
        packed_rows
    };

    if let Some(s) = &mut stats {
        s.raw_size = filtered_size;
    }

    // Efforts made of screening and refinement: images of two or more
    // strips are compressed strip by strip (concurrently when threads are
    // allowed), so the output doesn't depend on the thread count.
    if params.strips_apply()
        && let Some(z) = compress_strips(
            packed_rows,
            row_bytes,
            height,
            bpp,
            effort,
            &params,
            &opts,
            &[],
        )?
    {
        let z = z.into_zlib();
        debug_check_roundtrip_len(&z, height * (row_bytes + 1));
        return Ok((z.len(), Some(z)));
    }

    let mut state = CompressState::new(filtered_size, size_only);
    let strategies = params.strategies;
    let screen_effort = params.screen_effort;

    // Precompute the 5 PNG filter variants once when multiple strategies share
    // them. Caps at 64 MiB to bound memory; falls back to per-strategy filtering.
    // The buffer is pooled: it is write-first, so recycled contents are safe.
    let precompute_size = 5 * height * row_bytes;
    let mut precomputed = if strategies.len() > 1 && precompute_size <= 64 * 1024 * 1024 {
        let mut buf = take_precompute(precompute_size);
        precompute_all_filters_into(&mut buf, packed_rows, row_bytes, height, bpp);
        Some(buf)
    } else {
        None
    };

    let screen_results = run_phase1_screen(
        &mut state,
        packed_rows,
        row_bytes,
        height,
        bpp,
        strategies,
        screen_effort,
        precomputed.as_deref(),
        &opts,
        if params.screen_is_final {
            1
        } else {
            params.top_k
        },
        stats.as_deref_mut(),
    )?;

    // Adaptive effort allocation: if screen variance is <1%, filter choice
    // barely matters (typical for photographic content) and Phase 3 brute-force
    // would waste time without improving compression.
    let filter_variance_low = is_filter_variance_low(&screen_results);

    // A single screened strategy is the final filter choice: also compress it
    // at the levels in its monotonicity fallback chain and keep the smallest,
    // so this effort is never larger than the chain's levels on these bytes.
    if params.screen_is_final
        && params.fallbacks
        && strategies.len() == 1
        && let Some((_, filtered)) = screen_results.first()
    {
        let mut level = screen_effort.level();
        while let Some(fb) = level.monotonicity_fallback() {
            let mut c = take_compressor(fb);
            let r = try_compress(
                filtered,
                core::slice::from_mut(&mut c),
                &mut state.compress_buf,
                &mut state.best,
                opts.cancel,
            );
            give_compressor(fb, c);
            r?;
            level = fb;
        }
    }

    // Early return: screen-only modes don't need refinement, or deadline hit.
    if params.screen_is_final || opts.deadline.should_stop() {
        // `strategies` is always a non-empty compile-time-fixed set, so ending
        // up with no `state.best` is a broken invariant in our own
        // screening loop, not a caller-request fault.
        if let Some(b) = precomputed.take() {
            give_precompute(b);
        }
        give_scratch(&mut state);
        for (_, filtered) in screen_results {
            give_scratch_buf(filtered);
        }
        return state
            .best
            .len()
            .map(|len| (len, state.best.bytes.take()))
            .ok_or_else(|| {
                at!(PngError::Internal(
                    zencodec::errors::InternalKind::Bug,
                    "no filter strategies tried".to_string()
                ))
            });
    }

    let mut recompress_candidates: RecompressCandidates = Vec::new();
    run_phase2_refine(
        &mut state,
        &screen_results,
        &params,
        &mut recompress_candidates,
        &opts,
        stats.as_deref_mut(),
    )?;

    run_phase3_bruteforce(
        &mut state,
        packed_rows,
        row_bytes,
        height,
        bpp,
        &params,
        filter_variance_low,
        &mut recompress_candidates,
        &opts,
        stats.as_deref_mut(),
    )?;

    run_phase4_recompress(
        &mut state,
        &mut recompress_candidates,
        &params,
        &opts,
        stats,
    )?;

    // Same invariant as the early-return above: `strategies` is always
    // non-empty by construction.
    if let Some(b) = precomputed.take() {
        give_precompute(b);
    }
    give_scratch(&mut state);
    for (_, filtered) in screen_results {
        give_scratch_buf(filtered);
    }
    state
        .best
        .len()
        .map(|len| (len, state.best.bytes.take()))
        .ok_or_else(|| {
            at!(PngError::Internal(
                zencodec::errors::InternalKind::Bug,
                "no filter strategies tried".to_string()
            ))
        })
}

/// Phase 0 — effort=0 store-only fast path.
///
/// Bypasses the entire screening/compress/verify pipeline. No Compressor,
/// no Decompressor, no intermediate buffers. Just memcpy rows with filter
/// bytes into stored DEFLATE blocks with zlib header + Adler-32.
fn run_effort0_store(
    packed_rows: &[u8],
    row_bytes: usize,
    height: usize,
    filtered_size: usize,
    mut stats: Option<&mut PhaseStats>,
) -> crate::error::Result<Vec<u8>> {
    use std::time::Instant;

    if let Some(s) = &mut stats {
        s.raw_size = filtered_size;
    }
    let phase_start = stats.is_some().then(Instant::now);

    let result = zlib_store_unfiltered(packed_rows, row_bytes, height);

    if let (Some(s), Some(t)) = (&mut stats, phase_start) {
        s.phases.push(PhaseStat {
            name: "Store (effort 0)".to_string(),
            duration_ns: t.elapsed().as_nanos() as u64,
            best_size: result.len(),
            evaluations: 1,
        });
    }
    Ok(result)
}

/// Screen variance check — sub-1% spread across all strategies means filter
/// choice barely matters; brute-force won't help.
fn is_filter_variance_low(screen_results: &ScreenResults) -> bool {
    if screen_results.len() < 3 {
        return false;
    }
    let best = screen_results[0].0;
    let worst = screen_results[screen_results.len() - 1].0;
    best > 0 && (worst as f64 / best as f64) < 1.01
}

/// Phase 1 — Screen: apply each filter strategy and compress at `screen_effort`.
///
/// Returns `(screen_size, filtered_bytes)` per surviving strategy, sorted
/// ascending by size. Updates `state.best` if any strategy
/// produces a smaller output than the running best.
#[allow(clippy::too_many_arguments)]
fn run_phase1_screen(
    state: &mut CompressState,
    packed_rows: &[u8],
    row_bytes: usize,
    height: usize,
    bpp: usize,
    strategies: &[Strategy],
    screen_effort: Zl,
    precomputed: Option<&[u8]>,
    opts: &super::CompressOptions<'_>,
    keep: usize,
    mut stats: Option<&mut PhaseStats>,
) -> crate::error::Result<ScreenResults> {
    use std::time::Instant;

    let phase_start = stats.is_some().then(Instant::now);
    let mut screen_results: ScreenResults = Vec::with_capacity(strategies.len());

    // One strategy has nothing to run concurrently; a thread would only add cost.
    if opts.parallel && strategies.len() > 1 {
        screen_parallel(
            state,
            packed_rows,
            row_bytes,
            height,
            bpp,
            strategies,
            screen_effort,
            precomputed,
            opts,
            &mut screen_results,
        );
    } else {
        screen_serial(
            state,
            packed_rows,
            row_bytes,
            height,
            bpp,
            strategies,
            screen_effort,
            precomputed,
            opts,
            keep,
            &mut screen_results,
        )?;
    }

    screen_results.sort_by_key(|(size, _)| *size);

    if let (Some(s), Some(t)) = (&mut stats, phase_start) {
        let tried = screen_results.len();
        s.phases.push(PhaseStat {
            name: alloc::format!("Screen ({tried}×E{screen_effort})"),
            duration_ns: t.elapsed().as_nanos() as u64,
            best_size: state.best.len().unwrap_or(0),
            evaluations: tried as u32,
        });
    }

    Ok(screen_results)
}

/// Parallel screening: each strategy runs in its own scoped thread with its
/// own scratch buffers; precomputed filter data is shared immutably.
#[allow(clippy::too_many_arguments)]
fn screen_parallel(
    state: &mut CompressState,
    packed_rows: &[u8],
    row_bytes: usize,
    height: usize,
    bpp: usize,
    strategies: &[Strategy],
    screen_effort: Zl,
    precomputed: Option<&[u8]>,
    opts: &super::CompressOptions<'_>,
    screen_results: &mut ScreenResults,
) {
    let filtered_size = state.filtered_size;
    let compress_bound = state.compress_buf.len();
    let cancel = opts.cancel;
    let size_only = state.best.size_only;
    #[allow(clippy::type_complexity)]
    let par_results: Vec<Option<(usize, Vec<u8>, Option<Vec<u8>>)>> =
        par_map(strategies, opts.max_threads, |strategy| {
            let mut t_filtered = Vec::with_capacity(filtered_size);
            let mut t_compressor = Compressor::new(screen_effort.level());
            let mut t_compress_buf = vec![0u8; compress_bound];

            if let Some(pc) = precomputed {
                let mut t_scratch = HeuristicScratch::new_universal();
                filter_image_from_precomputed(
                    pc,
                    row_bytes,
                    height,
                    *strategy,
                    &mut t_scratch,
                    &mut t_filtered,
                );
            } else {
                filter_image(
                    packed_rows,
                    row_bytes,
                    height,
                    bpp,
                    *strategy,
                    cancel,
                    &mut t_filtered,
                );
            }

            let compressed_len = t_compressor
                .zlib_compress(&t_filtered, &mut t_compress_buf, cancel)
                .ok()?;

            debug_check_roundtrip(&t_compress_buf[..compressed_len], &t_filtered);

            Some((
                compressed_len,
                t_filtered,
                (!size_only).then(|| t_compress_buf[..compressed_len].to_vec()),
            ))
        });

    for (compressed_len, filtered_data, compressed_data) in par_results.into_iter().flatten() {
        let dominated = state.best.len().is_some_and(|b| compressed_len >= b);
        if !dominated {
            match compressed_data {
                Some(v) => state.best.set_vec(v),
                // size_only mode: no bytes produced, record length only.
                None => state.best.set(compressed_len, &[]),
            }
        }
        screen_results.push((compressed_len, filtered_data));
    }
}

/// Serial screening: reuse scratch buffers across strategies, check deadline
/// between strategies. Filter the image, zlib-compress, verify roundtrip,
/// then record. The first strategy always runs even with zero deadline budget.
#[allow(clippy::too_many_arguments)]
fn screen_serial(
    state: &mut CompressState,
    packed_rows: &[u8],
    row_bytes: usize,
    height: usize,
    bpp: usize,
    strategies: &[Strategy],
    screen_effort: Zl,
    precomputed: Option<&[u8]>,
    opts: &super::CompressOptions<'_>,
    keep: usize,
    screen_results: &mut ScreenResults,
) -> crate::error::Result<()> {
    let mut screen_compressor = take_compressor(screen_effort.level());
    let mut scratch = HeuristicScratch::new_universal();
    // Filtered data is kept only for the `keep` smallest candidates so far
    // (ties: the earlier strategy, as the stable sort ranks them): the
    // later phases read no others, and each kept copy is image-sized.
    let keep = keep.max(1);
    let mut kept: Vec<usize> = Vec::with_capacity(keep);
    let mut spare: Option<Vec<u8>> = None;

    for (i, strategy) in strategies.iter().enumerate() {
        if i > 0 && opts.deadline.should_stop() {
            break;
        }

        state.filtered.clear();
        if let Some(pc) = precomputed {
            filter_image_from_precomputed(
                pc,
                row_bytes,
                height,
                *strategy,
                &mut scratch,
                &mut state.filtered,
            );
        } else {
            filter_image(
                packed_rows,
                row_bytes,
                height,
                bpp,
                *strategy,
                opts.cancel,
                &mut state.filtered,
            );
        }

        let compressed_len = match screen_compressor.zlib_compress(
            &state.filtered,
            &mut state.compress_buf,
            opts.cancel,
        ) {
            Ok(len) => len,
            Err(zenflate::CompressionError::Stopped(reason)) => {
                return Err(at!(PngError::from(reason)));
            }
            Err(e) => {
                // Same reasoning as `try_compress` above: an unclassified
                // zenflate-side contract violation, not ours.
                return Err(at!(PngError::Internal(
                    zencodec::errors::InternalKind::Dependency,
                    alloc::format!("compression failed: {e}")
                )));
            }
        };

        debug_check_roundtrip(&state.compress_buf[..compressed_len], &state.filtered);
        let dominated = state.best.len().is_some_and(|b| compressed_len >= b);
        if !dominated {
            state
                .best
                .set(compressed_len, &state.compress_buf[..compressed_len]);
        }
        let idx = screen_results.len();
        let worst = kept
            .iter()
            .enumerate()
            .max_by_key(|&(_, &k)| (screen_results[k].0, k))
            .map(|(slot, &k)| (slot, k));
        let data = if kept.len() < keep {
            kept.push(idx);
            core::mem::replace(
                &mut state.filtered,
                spare
                    .take()
                    .unwrap_or_else(|| take_scratch_filtered(state.filtered_size)),
            )
        } else if let Some((slot, w)) = worst
            && compressed_len < screen_results[w].0
        {
            spare = Some(core::mem::take(&mut screen_results[w].1));
            kept[slot] = idx;
            core::mem::replace(
                &mut state.filtered,
                spare
                    .take()
                    .unwrap_or_else(|| take_scratch_filtered(state.filtered_size)),
            )
        } else {
            Vec::new()
        };
        screen_results.push((compressed_len, data));
    }
    give_compressor(screen_effort.level(), screen_compressor);
    Ok(())
}

/// Phase 2 — Refine: top-K screened candidates re-compressed at each
/// `refine_efforts` level, following zenflate's monotonicity fallback chain.
fn run_phase2_refine(
    state: &mut CompressState,
    screen_results: &ScreenResults,
    params: &EffortParams,
    recompress_candidates: &mut RecompressCandidates,
    opts: &super::CompressOptions<'_>,
    mut stats: Option<&mut PhaseStats>,
) -> crate::error::Result<()> {
    use std::time::Instant;

    let refine_tiers = params.refine_efforts;
    let phase_start = stats.is_some().then(Instant::now);
    let top_n = screen_results.len().min(params.top_k);

    // If no refine tiers but recompress is requested, pass screen results
    // straight to Phase 4. Screen sizes serve as the ranking.
    if refine_tiers.is_empty() && params.use_recompress {
        for (size, filtered_data) in &screen_results[..top_n] {
            recompress_candidates.push((*size, filtered_data.clone()));
        }
    }

    if opts.parallel && top_n > 1 {
        refine_parallel(
            state,
            screen_results,
            top_n,
            refine_tiers,
            params,
            recompress_candidates,
            opts,
        );
    } else {
        refine_serial(
            state,
            screen_results,
            top_n,
            refine_tiers,
            params,
            recompress_candidates,
            opts,
        )?;
    }

    if let (Some(s), Some(t)) = (&mut stats, phase_start) {
        let tiers_str = refine_tiers
            .iter()
            .map(|l| alloc::format!("E{l}"))
            .collect::<Vec<_>>()
            .join(",");
        s.phases.push(PhaseStat {
            name: alloc::format!("Refine ({top_n}×{tiers_str})"),
            duration_ns: t.elapsed().as_nanos() as u64,
            best_size: state.best.len().unwrap_or(0),
            evaluations: (top_n * refine_tiers.len()) as u32,
        });
    }
    Ok(())
}

/// Parallel refinement: one thread per candidate, each iterating all refine
/// tiers with the full monotonicity fallback chain.
fn refine_parallel(
    state: &mut CompressState,
    screen_results: &ScreenResults,
    top_n: usize,
    refine_tiers: &[Zl],
    params: &EffortParams,
    recompress_candidates: &mut RecompressCandidates,
    opts: &super::CompressOptions<'_>,
) {
    let compress_bound = state.compress_buf.len();
    let cancel = opts.cancel;
    let size_only = state.best.size_only;
    let refine_results: Vec<Option<(usize, Option<Vec<u8>>)>> = par_map(
        &screen_results[..top_n],
        opts.max_threads,
        |(_, filtered_data)| {
            {
                let mut t_compress_buf = vec![0u8; compress_bound];
                let mut t_best: Option<Vec<u8>> = None;
                let mut t_best_len = usize::MAX;

                // Tiers share fallback levels; compress each level once.
                // Seeding the screen level skips its duplicate compress; the
                // screen already pushed those bytes to `state.best`, so
                // this candidate's merge result is unchanged. Recompress
                // sizing tags the per-candidate best, which a seeded level
                // could be — keep exact accounting there instead.
                let mut done: Vec<CompressionLevel> = Vec::new();
                if !params.use_recompress {
                    done.push(params.screen_effort.level());
                }
                for &tier_level in refine_tiers {
                    let mut level = tier_level.level();
                    loop {
                        if done.contains(&level) {
                            match level.monotonicity_fallback().filter(|_| params.fallbacks) {
                                Some(fb) => level = fb,
                                None => break,
                            }
                            continue;
                        }
                        done.push(level);
                        let mut compressor = Compressor::new(level);
                        if let Ok(len) =
                            compressor.zlib_compress(filtered_data, &mut t_compress_buf, cancel)
                        {
                            debug_check_roundtrip(&t_compress_buf[..len], filtered_data);
                            if len < t_best_len {
                                t_best_len = len;
                                if !size_only {
                                    t_best = Some(t_compress_buf[..len].to_vec());
                                }
                            }
                        }
                        match level.monotonicity_fallback().filter(|_| params.fallbacks) {
                            Some(fb) => level = fb,
                            None => break,
                        }
                    }
                }
                (t_best_len < usize::MAX).then_some((t_best_len, t_best))
            }
        },
    );

    for (idx, result) in refine_results.into_iter().enumerate() {
        if let Some((size, compressed_data)) = result {
            let dominated = state.best.len().is_some_and(|b| size >= b);
            if !dominated {
                match compressed_data {
                    Some(v) => state.best.set_vec(v),
                    // size_only mode: no bytes produced, record length only.
                    None => state.best.set(size, &[]),
                }
            }
            if params.use_recompress {
                recompress_candidates.push((size, screen_results[idx].1.clone()));
            }
        }
    }
}

/// Serial refinement: iterate tier-by-tier with deadline checks between
/// tiers, each tier following the monotonicity fallback chain.
fn refine_serial(
    state: &mut CompressState,
    screen_results: &ScreenResults,
    top_n: usize,
    refine_tiers: &[Zl],
    params: &EffortParams,
    recompress_candidates: &mut RecompressCandidates,
    opts: &super::CompressOptions<'_>,
) -> crate::error::Result<()> {
    // Seed each candidate's `done` with its screen result: when the screen
    // effort appears in a fallback chain (e.g. png(10) inside png(24)'s
    // chain), that level's size and bytes are already known — the screen
    // pushed them to `state.best` — so the duplicate compress is pure
    // waste.
    let mut done: Vec<Vec<(CompressionLevel, usize)>> = screen_results[..top_n]
        .iter()
        .map(|(size, _)| vec![(params.screen_effort.level(), *size)])
        .collect();
    for &tier_level in refine_tiers {
        if opts.deadline.should_stop() {
            break;
        }

        for ((_, filtered_data), done) in screen_results[..top_n].iter().zip(&mut done) {
            let refine_size = try_compress_with_fallbacks(
                filtered_data,
                tier_level,
                &mut state.compress_buf,
                &mut state.best,
                done,
                params.fallbacks,
                opts.cancel,
            )?;

            if params.use_recompress && refine_size < usize::MAX {
                recompress_candidates.push((refine_size, filtered_data.clone()));
            }
        }
    }
    Ok(())
}

/// Phase 3 — Brute-force: per-row filter selection across five strategy
/// variants (BruteForce, BruteForceBlock, BruteForceFork, BruteForceBeam,
/// AdaptiveFork). Skipped when filter variance is <1% (photographic content)
/// or when none of the variants are configured.
#[allow(clippy::too_many_arguments)]
fn run_phase3_bruteforce(
    state: &mut CompressState,
    packed_rows: &[u8],
    row_bytes: usize,
    height: usize,
    bpp: usize,
    params: &EffortParams,
    filter_variance_low: bool,
    recompress_candidates: &mut RecompressCandidates,
    opts: &super::CompressOptions<'_>,
    mut stats: Option<&mut PhaseStats>,
) -> crate::error::Result<()> {
    use std::time::Instant;

    let brute_configs = params.brute_configs;
    let block_brute_configs = params.block_brute_configs;
    let fork_brute_levels = params.fork_brute_efforts;
    let beam_brute_configs = params.beam_brute_configs;
    let adaptive_fork_configs = params.adaptive_fork_configs;
    let can_brute_force = !brute_configs.is_empty()
        || !block_brute_configs.is_empty()
        || !fork_brute_levels.is_empty()
        || !beam_brute_configs.is_empty()
        || !adaptive_fork_configs.is_empty();

    let phase_start = (stats.is_some() && can_brute_force).then(Instant::now);
    let mut brute_evals = 0u32;

    if can_brute_force && !opts.deadline.should_stop() && !filter_variance_low {
        let mut run_set = |strategies: &[Strategy],
                           state: &mut CompressState,
                           evals: &mut u32|
         -> crate::error::Result<()> {
            for &strategy in strategies {
                if opts.deadline.should_stop() {
                    return Ok(());
                }
                *evals += run_one_brute_variant(
                    state,
                    packed_rows,
                    row_bytes,
                    height,
                    bpp,
                    strategy,
                    params,
                    recompress_candidates,
                    opts,
                )?;
            }
            Ok(())
        };

        let bf: Vec<Strategy> = brute_configs
            .iter()
            .map(|&(context_rows, eval_level)| Strategy::BruteForce {
                context_rows,
                eval_level,
            })
            .collect();
        run_set(&bf, state, &mut brute_evals)?;

        let bfb: Vec<Strategy> = block_brute_configs
            .iter()
            .map(|&(context_rows, eval_level)| Strategy::BruteForceBlock {
                context_rows,
                eval_level,
            })
            .collect();
        run_set(&bfb, state, &mut brute_evals)?;

        let bff: Vec<Strategy> = fork_brute_levels
            .iter()
            .map(|&eval_level| Strategy::BruteForceFork { eval_level })
            .collect();
        run_set(&bff, state, &mut brute_evals)?;

        let bfbeam: Vec<Strategy> = beam_brute_configs
            .iter()
            .map(|&(eval_level, beam_width)| Strategy::BruteForceBeam {
                eval_level,
                beam_width,
            })
            .collect();
        run_set(&bfbeam, state, &mut brute_evals)?;

        let afork: Vec<Strategy> = adaptive_fork_configs
            .iter()
            .map(|&(eval_level, narrow_to)| Strategy::AdaptiveFork {
                eval_level,
                narrow_to,
            })
            .collect();
        run_set(&afork, state, &mut brute_evals)?;
    }

    if let (Some(s), Some(t)) = (&mut stats, phase_start)
        && brute_evals > 0
    {
        let configs_desc = format_phase3_configs(
            brute_configs,
            block_brute_configs,
            fork_brute_levels,
            beam_brute_configs,
            adaptive_fork_configs,
        );
        s.phases.push(PhaseStat {
            name: alloc::format!("BruteForce ({configs_desc})"),
            duration_ns: t.elapsed().as_nanos() as u64,
            best_size: state.best.len().unwrap_or(0),
            evaluations: brute_evals,
        });
    }
    Ok(())
}

/// Build the configs-desc string for the Phase 3 stats label.
fn format_phase3_configs(
    brute_configs: &[(usize, u32)],
    block_brute_configs: &[(usize, u32)],
    fork_brute_levels: &[u32],
    beam_brute_configs: &[(u32, usize)],
    adaptive_fork_configs: &[(u32, usize)],
) -> alloc::string::String {
    brute_configs
        .iter()
        .map(|(ctx, ev)| alloc::format!("ctx{ctx}/E{ev}"))
        .chain(
            block_brute_configs
                .iter()
                .map(|(ctx, ev)| alloc::format!("blk-ctx{ctx}/E{ev}")),
        )
        .chain(
            fork_brute_levels
                .iter()
                .map(|l| alloc::format!("fork-E{l}")),
        )
        .chain(
            beam_brute_configs
                .iter()
                .map(|(ev, k)| alloc::format!("beam-E{ev}/K{k}")),
        )
        .chain(
            adaptive_fork_configs
                .iter()
                .map(|(ev, n)| alloc::format!("afork-E{ev}/N{n}")),
        )
        .collect::<Vec<_>>()
        .join(",")
}

/// One brute-force variant: filter rows with the given `Strategy`, compress
/// at `params.zenflate_effort` (following the monotonicity fallback chain),
/// and record the result as a Phase 4 candidate. Returns 1 on the eval-count
/// tally so the caller can sum across all variants for a single stats line.
#[allow(clippy::too_many_arguments)]
fn run_one_brute_variant(
    state: &mut CompressState,
    packed_rows: &[u8],
    row_bytes: usize,
    height: usize,
    bpp: usize,
    strategy: Strategy,
    params: &EffortParams,
    recompress_candidates: &mut RecompressCandidates,
    opts: &super::CompressOptions<'_>,
) -> crate::error::Result<u32> {
    state.filtered.clear();
    filter_image(
        packed_rows,
        row_bytes,
        height,
        bpp,
        strategy,
        opts.cancel,
        &mut state.filtered,
    );

    let size = try_compress_with_fallbacks(
        &state.filtered,
        params.zenflate_effort,
        &mut state.compress_buf,
        &mut state.best,
        &mut Vec::new(),
        params.fallbacks,
        opts.cancel,
    )?;

    if params.use_recompress && size < usize::MAX {
        recompress_candidates.push((size, state.filtered.clone()));
    }
    Ok(1)
}

/// Phase 4 — Recompress: take the best Phase 2/3 candidates and re-compress
/// at the strongest available levels. Lean tier (E31-45 with `full_optimal_only`)
/// runs only one candidate through zenzop (or FullOptimal as fallback).
/// Normal tier runs up to 3 candidates through NearOptimal + optional
/// FullOptimal + optional zenzop.
fn run_phase4_recompress(
    state: &mut CompressState,
    recompress_candidates: &mut RecompressCandidates,
    params: &EffortParams,
    opts: &super::CompressOptions<'_>,
    mut stats: Option<&mut PhaseStats>,
) -> crate::error::Result<()> {
    use std::time::Instant;

    if !params.use_recompress || recompress_candidates.is_empty() || opts.deadline.should_stop() {
        return Ok(());
    }

    let phase_start = stats.is_some().then(Instant::now);

    recompress_candidates.sort_by_key(|(size, _)| *size);
    if params.full_optimal_only {
        recompress_candidates.truncate(1);
    } else {
        recompress_candidates.truncate(3);
    }
    let n_candidates = recompress_candidates.len();

    if params.full_optimal_only {
        run_phase4_lean(state, recompress_candidates, params, opts)?;
    } else {
        run_phase4_normal(state, recompress_candidates, params, opts)?;
    }

    if let (Some(s), Some(t)) = (&mut stats, phase_start) {
        let mut label_parts = Vec::new();
        if params.full_optimal_only {
            #[cfg(feature = "zopfli")]
            label_parts.push("Zenzop".to_string());
            #[cfg(not(feature = "zopfli"))]
            label_parts.push("FullOpt".to_string());
        } else {
            label_parts.push("NearOpt".to_string());
            if params.full_optimal_effort.is_some() {
                label_parts.push("FullOpt".to_string());
            }
            if cfg!(feature = "zopfli") && params.zopfli {
                label_parts.push("Zopfli".to_string());
            }
        }
        let label = alloc::format!(
            "Recompress[{}] ({n_candidates} candidates)",
            label_parts.join("+")
        );
        s.phases.push(PhaseStat {
            name: label,
            duration_ns: t.elapsed().as_nanos() as u64,
            best_size: state.best.len().unwrap_or(0),
            evaluations: n_candidates as u32,
        });
    }
    Ok(())
}

/// Lean recompression tier (E31-45 with `full_optimal_only`): zenzop on the
/// single top candidate (~2.5× faster than FullOptimal at equal iterations),
/// falling back to FullOptimal when the `zopfli` feature is off.
#[allow(unused_variables)] // params/state used only with zopfli feature
fn run_phase4_lean(
    state: &mut CompressState,
    recompress_candidates: &RecompressCandidates,
    params: &EffortParams,
    opts: &super::CompressOptions<'_>,
) -> crate::error::Result<()> {
    #[cfg(feature = "zopfli")]
    {
        let iterations = params.full_optimal_effort.unwrap_or(31).saturating_sub(16) as u64;
        for (_screen_size, filtered_data) in recompress_candidates {
            if opts.cancel.should_stop() {
                break;
            }
            let zopfli_result =
                compress_with_zopfli_n(filtered_data, iterations.max(1), opts.cancel)?;
            let dominated = state.best.len().is_some_and(|b| zopfli_result.len() >= b);
            if !dominated {
                state.best.set_vec(zopfli_result);
            }
        }
    }
    #[cfg(not(feature = "zopfli"))]
    {
        if let Some(fo_effort) = params.full_optimal_effort {
            let fo_best = zenflate_full_optimal_recompress(
                recompress_candidates,
                fo_effort,
                opts.cancel,
                state.best.len(),
                opts.max_threads,
            )?;
            if let Some(b) = fo_best {
                state.best.set_vec(b);
            }
        }
    }
    Ok(())
}

/// Normal recompression tier: zenflate NearOptimal + optional FullOptimal
/// (effort 31+) + optional zenzop (with `zopfli` feature). Each step honors
/// the deadline and updates `state.best` only when smaller.
fn run_phase4_normal(
    state: &mut CompressState,
    recompress_candidates: &RecompressCandidates,
    params: &EffortParams,
    opts: &super::CompressOptions<'_>,
) -> crate::error::Result<()> {
    // zenflate NearOptimal — effort 30, always available.
    let zenflate_best = zenflate_recompress(
        recompress_candidates,
        opts.cancel,
        state.best.len(),
        opts.max_threads,
    )?;
    if let Some(b) = zenflate_best {
        state.best.set_vec(b);
    }

    // zenflate FullOptimal — effort 31+, iterative forward DP.
    if let Some(fo_effort) = params.full_optimal_effort
        && !opts.deadline.should_stop()
    {
        let fo_best = zenflate_full_optimal_recompress(
            recompress_candidates,
            fo_effort,
            opts.cancel,
            state.best.len(),
            opts.max_threads,
        )?;
        if let Some(b) = fo_best {
            state.best.set_vec(b);
        }
    }

    #[cfg(feature = "zopfli")]
    {
        if params.zopfli && !opts.deadline.should_stop() {
            let zopfli_best = zopfli_adaptive(
                recompress_candidates,
                opts.cancel,
                opts.deadline,
                opts.remaining_ns,
                state.best.len(),
                opts.max_threads,
            )?;
            if let Some(b) = zopfli_best {
                state.best.set_vec(b);
            }
        }
    }
    Ok(())
}

/// Check if any RGBA8 pixel has alpha == 0.
///
/// Quick scan to avoid copying the entire image when there are no transparent
/// pixels (common for photos). Checks every 4th byte starting at offset 3.
fn has_any_transparent_pixel(data: &[u8]) -> bool {
    data.as_chunks::<4>().0.iter().any(|px| px[3] == 0)
}

/// Copy pixel data, zeroing RGB channels of fully-transparent pixels.
///
/// For each 4-byte RGBA8 pixel where alpha (byte 3) is 0, sets R, G, B
/// (bytes 0-2) to 0. This creates runs of [0,0,0,0] that PNG filters
/// and DEFLATE compress much better than random RGB + zero alpha.
fn zero_transparent_rgba8(data: &[u8]) -> Vec<u8> {
    let mut buf = data.to_vec();
    for px in buf.as_chunks_mut::<4>().0.iter_mut() {
        if px[3] == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        }
    }
    buf
}

/// Write zlib stored blocks directly from raw pixel rows, applying filter None.
///
/// Bypasses the entire Compressor/Decompressor pipeline for L0. Writes:
/// - 2-byte zlib header (CMF=0x78, FLG=0x01)
/// - Stored DEFLATE blocks containing [0x00 filter_byte, row_data] per row
/// - 4-byte Adler-32 checksum (big-endian)
///
/// Each stored block holds as many complete rows as fit in 65535 bytes.
/// Single rows exceeding 65535 bytes get their own block(s).
fn zlib_store_unfiltered(packed_rows: &[u8], row_bytes: usize, height: usize) -> Vec<u8> {
    let filtered_row = row_bytes + 1; // filter byte + row data
    let total_filtered = filtered_row * height;

    // Single-pass: write stored DEFLATE blocks directly from source rows,
    // computing Adler-32 incrementally per row. Each row feeds a single
    // adler32 call on (filter_byte ++ row_data) by using Adler32Hasher.
    let num_blocks = if total_filtered == 0 {
        1
    } else {
        total_filtered.div_ceil(65535)
    };
    let out_size = 2 + 5 * num_blocks + total_filtered + 4;
    let mut out = Vec::with_capacity(out_size);

    // zlib header: CM=8 (deflate), CINFO=7 (32K window), FCHECK
    out.push(0x78);
    out.push(0x01);

    if height == 0 {
        write_stored_block_header(&mut out, 0, true);
        out.extend_from_slice(&zenflate::adler32(1, &[]).to_be_bytes());
        return out;
    }

    let mut adler = 1u32;
    let mut block_remaining: usize = 0;
    let mut filtered_remaining = total_filtered;

    for y in 0..height {
        let row = &packed_rows[y * row_bytes..(y + 1) * row_bytes];

        // Write filter byte (0x00 = None) into the current stored block
        if block_remaining == 0 {
            let block_len = filtered_remaining.min(65535);
            let is_final = block_len >= filtered_remaining;
            write_stored_block_header(&mut out, block_len, is_final);
            block_remaining = block_len;
        }
        out.push(0u8);
        block_remaining -= 1;
        filtered_remaining -= 1;

        // Write row data, splitting across stored blocks as needed
        let mut data = row;
        while !data.is_empty() {
            if block_remaining == 0 {
                let block_len = filtered_remaining.min(65535);
                let is_final = block_len >= filtered_remaining;
                write_stored_block_header(&mut out, block_len, is_final);
                block_remaining = block_len;
            }
            let n = data.len().min(block_remaining);
            out.extend_from_slice(&data[..n]);
            data = &data[n..];
            block_remaining -= n;
            filtered_remaining -= n;
        }

        // Adler-32: feed filter byte (0x00) then row data.
        // For 0x00: s1 unchanged, s2 += s1, both mod 65521.
        let s1 = adler & 0xFFFF;
        let s2 = ((adler >> 16) + s1) % 65521;
        adler = (s2 << 16) | s1;
        adler = zenflate::adler32(adler, row);
    }

    out.extend_from_slice(&adler.to_be_bytes());
    out
}

/// Write zlib-wrapped stored DEFLATE blocks directly into the output Vec.
///
/// Used by the L0 fast path to write IDAT data directly into the PNG output,
/// avoiding a separate allocation. The caller handles the IDAT chunk framing
/// (length, type, CRC).
pub(crate) fn write_zlib_stored_inline(
    out: &mut Vec<u8>,
    packed_rows: &[u8],
    row_bytes: usize,
    height: usize,
) {
    let filtered_row = row_bytes + 1;
    let total_filtered = filtered_row * height;

    // zlib header
    out.push(0x78);
    out.push(0x01);

    if height == 0 {
        write_stored_block_header(out, 0, true);
        out.extend_from_slice(&zenflate::adler32(1, &[]).to_be_bytes());
        return;
    }

    let mut adler = 1u32;
    let mut block_remaining: usize = 0;
    let mut filtered_remaining = total_filtered;

    for y in 0..height {
        let row = &packed_rows[y * row_bytes..(y + 1) * row_bytes];

        // Write filter byte (0x00 = None)
        if block_remaining == 0 {
            let block_len = filtered_remaining.min(65535);
            let is_final = block_len >= filtered_remaining;
            write_stored_block_header(out, block_len, is_final);
            block_remaining = block_len;
        }
        out.push(0u8);
        block_remaining -= 1;
        filtered_remaining -= 1;

        // Write row data, splitting across stored blocks as needed
        let mut data = row;
        while !data.is_empty() {
            if block_remaining == 0 {
                let block_len = filtered_remaining.min(65535);
                let is_final = block_len >= filtered_remaining;
                write_stored_block_header(out, block_len, is_final);
                block_remaining = block_len;
            }
            let n = data.len().min(block_remaining);
            out.extend_from_slice(&data[..n]);
            data = &data[n..];
            block_remaining -= n;
            filtered_remaining -= n;
        }

        // Adler-32: 0x00 filter byte then row data
        let s1 = adler & 0xFFFF;
        let s2 = ((adler >> 16) + s1) % 65521;
        adler = (s2 << 16) | s1;
        adler = zenflate::adler32(adler, row);
    }

    out.extend_from_slice(&adler.to_be_bytes());
}

/// Write a stored DEFLATE block header (5 bytes).
fn write_stored_block_header(out: &mut Vec<u8>, len: usize, is_final: bool) {
    out.push(if is_final { 1 } else { 0 });
    out.push((len & 0xFF) as u8);
    out.push(((len >> 8) & 0xFF) as u8);
    let nlen = !len & 0xFFFF;
    out.push((nlen & 0xFF) as u8);
    out.push(((nlen >> 8) & 0xFF) as u8);
}

/// Recompress a single candidate with zenflate effort 30.
fn recompress_one(data: &[u8], cancel: &dyn Stop) -> crate::error::Result<Vec<u8>> {
    let mut compressor = Compressor::new(CompressionLevel::new(30));
    let bound = Compressor::zlib_compress_bound(data.len());
    let mut output = vec![0u8; bound];
    let len = compressor
        .zlib_compress(data, &mut output, cancel)
        .map_err(|e| match e {
            zenflate::CompressionError::Stopped(reason) => PngError::Stopped(reason),
            other => PngError::Internal(
                zencodec::errors::InternalKind::Dependency,
                alloc::format!("zenflate recompress failed: {other}"),
            ),
        })?;
    output.truncate(len);
    Ok(output)
}

/// Recompress top candidates with zenflate effort 30.
///
/// This re-compresses filtered data using zenflate's near-optimal parser
/// with ECT-derived optimizations. Runs candidates in parallel when
/// `max_threads != 1` and multiple candidates are available.
fn zenflate_recompress(
    candidates: &[(usize, Vec<u8>)],
    cancel: &dyn Stop,
    current_best_len: Option<usize>,
    max_threads: usize,
) -> crate::error::Result<Option<Vec<u8>>> {
    let mut best: Option<Vec<u8>> = None;

    // wasm32 has no threads to spawn.
    let results: Vec<crate::error::Result<Vec<u8>>> = if max_threads == 1 || candidates.len() <= 1 {
        // Sequential (also the only path on wasm32: `par_map` has no
        // threads to spawn there).
        candidates
            .iter()
            .map(|(_size, data)| recompress_one(data, cancel))
            .collect()
    } else {
        #[cfg(not(target_arch = "wasm32"))]
        {
            par_map(candidates, max_threads, |(_size, data)| {
                recompress_one(data, cancel)
            })
        }
        #[cfg(target_arch = "wasm32")]
        {
            candidates
                .iter()
                .map(|(_size, data)| recompress_one(data, cancel))
                .collect()
        }
    };

    for result in results {
        let compressed = result?;
        let dominated = best.as_ref().is_some_and(|b| compressed.len() >= b.len())
            || current_best_len.is_some_and(|b| compressed.len() >= b);
        if !dominated {
            best = Some(compressed);
        }
    }

    Ok(best)
}

/// Recompress top candidates with zenflate FullOptimal (Zopfli-style forward DP).
///
/// Uses zenflate effort 31+ which maps to (effort-16) iterations of iterative
/// cost model refinement with forward DP parsing. Runs candidates in parallel.
/// Recompress a single candidate with zenflate FullOptimal at the given effort.
fn full_optimal_recompress_one(
    data: &[u8],
    effort: u32,
    cancel: &dyn Stop,
) -> crate::error::Result<Vec<u8>> {
    let mut compressor = Compressor::new(CompressionLevel::new(effort));
    let bound = Compressor::zlib_compress_bound(data.len());
    let mut output = vec![0u8; bound];
    let len = compressor
        .zlib_compress(data, &mut output, cancel)
        .map_err(|e| match e {
            zenflate::CompressionError::Stopped(reason) => PngError::Stopped(reason),
            other => PngError::Internal(
                zencodec::errors::InternalKind::Dependency,
                alloc::format!("zenflate FullOptimal recompress failed: {other}"),
            ),
        })?;
    output.truncate(len);
    Ok(output)
}

/// Recompress top candidates with zenflate FullOptimal (Zopfli-style forward DP).
///
/// Uses zenflate effort 31+ which maps to (effort-16) iterations of iterative
/// cost model refinement with forward DP parsing. Runs candidates in parallel
/// when `max_threads != 1` and multiple candidates are available.
fn zenflate_full_optimal_recompress(
    candidates: &[(usize, Vec<u8>)],
    effort: u32,
    cancel: &dyn Stop,
    current_best_len: Option<usize>,
    max_threads: usize,
) -> crate::error::Result<Option<Vec<u8>>> {
    let mut best: Option<Vec<u8>> = None;

    // wasm32 has no threads to spawn.
    let results: Vec<crate::error::Result<Vec<u8>>> = if max_threads == 1 || candidates.len() <= 1 {
        // Sequential (also the only path on wasm32: `par_map` has no
        // threads to spawn there).
        candidates
            .iter()
            .map(|(_size, data)| full_optimal_recompress_one(data, effort, cancel))
            .collect()
    } else {
        #[cfg(not(target_arch = "wasm32"))]
        {
            par_map(candidates, max_threads, |(_size, data)| {
                full_optimal_recompress_one(data, effort, cancel)
            })
        }
        #[cfg(target_arch = "wasm32")]
        {
            candidates
                .iter()
                .map(|(_size, data)| full_optimal_recompress_one(data, effort, cancel))
                .collect()
        }
    };

    for result in results {
        let compressed = result?;
        let dominated = best.as_ref().is_some_and(|b| compressed.len() >= b.len())
            || current_best_len.is_some_and(|b| compressed.len() >= b);
        if !dominated {
            best = Some(compressed);
        }
    }

    Ok(best)
}

/// Adaptive zopfli compression with time budgeting.
///
/// Strategy:
/// 1. Calibrate: compress top candidate with 5 iterations, measure wall time.
/// 2. From calibration, estimate iterations that fit in remaining time.
/// 3. If we can afford more iterations, run them in parallel on top candidates.
/// 4. Always keep the best result found at any stage.
#[cfg(feature = "zopfli")]
fn zopfli_adaptive(
    candidates: &[(usize, Vec<u8>)],
    cancel: &dyn Stop,
    deadline: &dyn Stop,
    remaining_ns: Option<&dyn Fn() -> Option<u64>>,
    current_best_len: Option<usize>,
    max_threads: usize,
) -> crate::error::Result<Option<Vec<u8>>> {
    use std::time::Instant;

    // Zenzop may return a valid partial search on timeout. Preserve a
    // caller's stop reason even when its token only reports it once.
    struct ZopfliCancel<'a> {
        stop: &'a dyn Stop,
        observed: std::sync::OnceLock<enough::StopReason>,
    }

    impl Stop for ZopfliCancel<'_> {
        fn check(&self) -> Result<(), enough::StopReason> {
            if let Some(reason) = self.observed.get() {
                return Err(*reason);
            }
            self.stop
                .check()
                .map_err(|reason| *self.observed.get_or_init(|| reason))
        }

        fn may_stop(&self) -> bool {
            self.stop.may_stop()
        }
    }

    let cancel = ZopfliCancel {
        stop: cancel,
        observed: std::sync::OnceLock::new(),
    };
    // The native deadline can still return the best candidate so far.
    let combined = almost_enough::OrStop::new(&cancel, deadline);

    let mut best: Option<Vec<u8>> = None;
    let mut update_best = |compressed: Vec<u8>| {
        let dominated = best.as_ref().is_some_and(|b| compressed.len() >= b.len())
            || current_best_len.is_some_and(|b| compressed.len() >= b);
        if !dominated {
            best = Some(compressed);
        }
    };

    // Phase 1: Calibration — compress best candidate with 5 iterations.
    let calibration_iters = 5u64;
    let cal_start = remaining_ns.map(|_| Instant::now());
    let cal_result = compress_with_zopfli_n(&candidates[0].1, calibration_iters, &combined)?;
    if let Some(reason) = cancel.observed.get() {
        return Err(at!(PngError::Stopped(*reason)));
    }
    update_best(cal_result);

    // Phase 2: Determine max affordable iterations.
    // Calibration gives us a target, but the combined stop provides a hard backstop —
    // if calibration overestimates, zenzop will gracefully stop when deadline expires.
    let effective_parallelism = if max_threads == 1 {
        1.0
    } else {
        resolve_threads(max_threads).min(num_cpus()) as f64
    };
    let max_iters = match remaining_ns.and_then(|f| f()) {
        Some(ns) => {
            let cal_elapsed = cal_start.expect("budget requires calibration").elapsed();
            let ms_per_iter = cal_elapsed.as_secs_f64() * 1000.0 / calibration_iters as f64;
            let remaining_ms = ns as f64 / 1_000_000.0;
            if remaining_ms < ms_per_iter * 2.0 {
                // Not enough time for even a meaningful run — skip
                return Ok(best);
            }
            // Divide remaining time across candidates running in parallel.
            // With N threads, wall time = time for one candidate.
            let n_candidates = candidates.len().min(3) as f64;
            let parallel_factor = n_candidates.min(effective_parallelism);
            let ms_per_candidate = remaining_ms * parallel_factor / n_candidates;
            let iters = (ms_per_candidate / ms_per_iter).floor() as u64;
            iters.clamp(5, 100)
        }
        None => 50u64,
    };

    if max_iters <= calibration_iters {
        return Ok(best);
    }

    // Phase 3: Run top candidates in parallel (or sequentially if single-threaded).
    // All threads share the combined stop — deadline expiry gracefully stops
    // all threads, cancellation hard-aborts them.
    let zopfli_results: Vec<crate::error::Result<Vec<u8>>> =
        if max_threads == 1 || candidates.len() <= 1 {
            candidates
                .iter()
                .map(|(_size, data)| compress_with_zopfli_n(data, max_iters, &combined))
                .collect()
        } else {
            #[cfg(not(target_arch = "wasm32"))]
            {
                par_map(candidates, max_threads, |(_size, data)| {
                    compress_with_zopfli_n(data, max_iters, &combined)
                })
            }
            #[cfg(target_arch = "wasm32")]
            {
                candidates
                    .iter()
                    .map(|(_size, data)| compress_with_zopfli_n(data, max_iters, &combined))
                    .collect()
            }
        };

    if let Some(reason) = cancel.observed.get() {
        return Err(at!(PngError::Stopped(*reason)));
    }
    for result in zopfli_results {
        update_best(result?);
    }

    Ok(best)
}

#[cfg(feature = "zopfli")]
fn compress_with_zopfli_n(
    data: &[u8],
    iterations: u64,
    stop: &dyn Stop,
) -> crate::error::Result<Vec<u8>> {
    use std::io::Write;
    let mut options = zenzop::Options::default();
    options.iteration_count = core::num::NonZeroU64::new(iterations.max(1)).unwrap();
    options.enhanced = true;
    let mut encoder = zenzop::ZlibEncoder::with_stop(options, Vec::new(), stop)
        .map_err(|e| zenzop_err(e, stop))?;
    encoder.write_all(data).map_err(|e| zenzop_err(e, stop))?;
    let result = encoder.finish().map_err(|e| zenzop_err(e, stop))?;
    Ok(result.into_inner())
}

/// Convert a zenzop I/O error to a `PngError`.
///
/// Zenzop only returns errors for `Cancelled` stops — budget exhaustion (`TimedOut`)
/// is handled gracefully and returns `Ok` with suboptimal-but-valid output.
#[cfg(feature = "zopfli")]
fn zenzop_err(e: std::io::Error, stop: &dyn Stop) -> PngError {
    if let Err(reason) = stop.check() {
        return PngError::Stopped(reason);
    }
    // Per the doc comment above, zenzop only errors for a Cancelled stop —
    // which is already handled — so reaching here means an io::Error surfaced
    // that we can't attribute to a stop signal: an unclassified zenzop-side
    // failure.
    PngError::Internal(
        zencodec::errors::InternalKind::Dependency,
        alloc::format!("zopfli compression failed: {e}"),
    )
}

/// Best-effort CPU count for parallel zopfli.
#[cfg(feature = "zopfli")]
fn num_cpus() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use enough::Unstoppable;

    // ---- EffortParams::from_effort property tests ----

    #[test]
    fn effort_0_is_store() {
        let p = EffortParams::from_effort(0);
        assert_eq!(p.zenflate_effort, G(0));
        assert!(p.screen_is_final);
        assert_eq!(p.strategies.len(), 1);
        assert!(!p.use_recompress);
        assert!(p.refine_efforts.is_empty());
    }

    #[test]
    fn effort_1_single_paeth() {
        let p = EffortParams::from_effort(1);
        assert_eq!(p.zenflate_effort, P(1));
        assert!(p.screen_is_final);
        assert_eq!(p.strategies.len(), 1);
    }

    #[test]
    fn effort_2_7_png_ladder() {
        let mut prev = 1;
        for effort in 2..=7 {
            let p = EffortParams::from_effort(effort);
            assert_eq!(p.strategies.len(), PAETH_MINSUM_STRATEGIES.len());
            assert_eq!(p.screen_effort, P(1));
            assert_eq!((p.top_k, p.refine_efforts.len()), (1, 1));
            let P(n) = p.refine_efforts[0] else {
                panic!("effort {effort} refines outside the PNG ladder")
            };
            assert!(n > prev && n <= 12, "effort {effort}: png({n})");
            // png(1..9) only widen the search; png(10..) are lazy parsers and
            // must fall back to png(9) to stay below the hash-chain rungs.
            assert_eq!(p.fallbacks, n >= 10, "effort {effort}: png({n}) fallbacks");
            prev = n;
        }
    }

    /// The parallel strip encoder covers exactly the rungs with no
    /// whole-stream search (README and CHANGELOG quote this range).
    /// `max_threads` above 1 caps the threads `par_map` runs at once (the
    /// screening, refinement and recompression phases spawned one per item).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn par_map_caps_concurrency_and_keeps_order() {
        use core::sync::atomic::{AtomicUsize, Ordering};
        for cap in [1usize, 2, 3] {
            let (live, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let items: Vec<usize> = (0..9).collect();
            let out = par_map(&items, cap, |&i| {
                let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(20));
                live.fetch_sub(1, Ordering::SeqCst);
                i * 10
            });
            assert_eq!(out, (0..9).map(|i| i * 10).collect::<Vec<_>>());
            let peak = peak.load(Ordering::SeqCst);
            assert!(peak <= cap, "cap {cap}: {peak} ran at once");
        }
    }

    /// The measured thread rule (see `strip_threads`).
    #[test]
    fn strip_thread_counts() {
        // effort 1: a thread per 6 strips from 12, at most 4
        assert_eq!(strip_threads(6, 1, 8), 1);
        assert_eq!(strip_threads(18, 1, 8), 3);
        assert_eq!(strip_threads(72, 1, 8), 4);
        // efforts 2-4: a thread per 2 strips from 6
        assert_eq!(strip_threads(4, 2, 8), 1);
        assert_eq!(strip_threads(6, 4, 8), 3);
        assert_eq!(strip_threads(72, 3, 8), 8);
        // efforts 5-15: a thread per strip
        assert_eq!(strip_threads(4, 5, 8), 4);
        assert_eq!(strip_threads(72, 15, 8), 8);
        assert_eq!(strip_threads(72, 15, 1), 1);
    }

    #[test]
    fn strips_apply_to_efforts_1_through_15() {
        let covered: Vec<u32> = (1..=30)
            .filter(|&e| EffortParams::from_effort(e).strips_apply())
            .collect();
        assert_eq!(covered, (1..=15).collect::<Vec<_>>());
    }

    /// Every rung's search contains the previous rung's (strategies, top-k,
    /// strongest refine level, brute-force/fork/block/beam configs,
    /// recompress), so a higher effort is never worse up to zenflate's
    /// within-level noise.
    #[test]
    fn ladder_searches_are_nested() {
        fn subset<T: PartialEq>(a: &[T], b: &[T]) -> bool {
            a.iter().all(|x| b.contains(x))
        }
        let strat_key = |s: &Strategy| alloc::format!("{s:?}");
        for effort in 2..=30u32 {
            let lo = EffortParams::from_effort(effort - 1);
            let hi = EffortParams::from_effort(effort);
            let (ls, hs): (Vec<_>, Vec<_>) = (
                lo.strategies.iter().map(strat_key).collect(),
                hi.strategies.iter().map(strat_key).collect(),
            );
            assert!(subset(&ls, &hs), "e{effort}: strategies shrink");
            assert!(
                hi.screen_effort.rank() >= lo.screen_effort.rank(),
                "e{effort}: screen level drops"
            );
            assert!(hi.top_k >= lo.top_k, "e{effort}: top_k shrinks");
            let top = |p: &EffortParams| {
                p.refine_efforts
                    .iter()
                    .map(|z| z.rank())
                    .max()
                    .unwrap_or(p.screen_effort.rank())
            };
            assert!(top(&hi) >= top(&lo), "e{effort}: refine level drops");
            assert!(
                subset(lo.brute_configs, hi.brute_configs),
                "e{effort}: brute"
            );
            assert!(
                subset(lo.block_brute_configs, hi.block_brute_configs),
                "e{effort}: block brute"
            );
            assert!(
                subset(lo.fork_brute_efforts, hi.fork_brute_efforts),
                "e{effort}: fork"
            );
            assert!(
                subset(lo.adaptive_fork_configs, hi.adaptive_fork_configs),
                "e{effort}: adaptive fork"
            );
            assert!(
                subset(lo.beam_brute_configs, hi.beam_brute_configs),
                "e{effort}: beam"
            );
            assert!(
                hi.use_recompress || !lo.use_recompress,
                "e{effort}: recompress"
            );
            assert!(hi.zopfli || !lo.zopfli, "e{effort}: zopfli");
        }
    }

    #[test]
    fn effort_8_15_have_refinement() {
        for effort in 8..=15 {
            let p = EffortParams::from_effort(effort);
            assert!(
                !p.screen_is_final,
                "effort {effort} should not be screen-only"
            );
            assert!(
                !p.refine_efforts.is_empty(),
                "effort {effort} should have refine"
            );
            assert!(p.brute_configs.is_empty() || effort >= 10);
        }
    }

    #[test]
    fn effort_17_has_brute_force() {
        let p = EffortParams::from_effort(17);
        assert!(!p.brute_configs.is_empty());
    }

    #[test]
    fn effort_24_has_fork() {
        let p = EffortParams::from_effort(24);
        assert!(!p.fork_brute_efforts.is_empty());
    }

    #[test]
    fn effort_29_has_beam() {
        let p = EffortParams::from_effort(29);
        assert!(!p.beam_brute_configs.is_empty());
    }

    #[test]
    fn effort_30_maniac() {
        let p = EffortParams::from_effort(30);
        assert!(p.use_recompress);
        assert!(!p.brute_configs.is_empty());
        assert!(!p.fork_brute_efforts.is_empty());
        assert!(!p.beam_brute_configs.is_empty());
        assert!(p.full_optimal_effort.is_none());
    }

    #[test]
    fn effort_31_full_optimal() {
        let p = EffortParams::from_effort(31);
        assert!(p.full_optimal_effort.is_some());
        assert!(p.use_recompress);
    }

    #[test]
    fn effort_50_medium_tier() {
        let p = EffortParams::from_effort(50);
        assert!(p.full_optimal_effort.is_some());
        assert!(p.use_recompress);
    }

    #[test]
    fn effort_100_full_tier() {
        let p = EffortParams::from_effort(100);
        assert!(p.full_optimal_effort.is_some());
        assert!(p.use_recompress);
        assert!(!p.brute_configs.is_empty());
    }

    #[test]
    fn effort_monotonicity_zenflate_effort() {
        let mut prev = 0;
        for effort in 0..=30 {
            let p = EffortParams::from_effort(effort);
            assert!(
                p.zenflate_effort.rank() >= prev,
                "zenflate effort should be monotonic: e{effort} = {} < {prev}",
                p.zenflate_effort
            );
            prev = p.zenflate_effort.rank();
        }
    }

    // ---- RowFormat: zeroing eligibility keyed on layout, not bpp ----

    #[test]
    fn row_format_only_rgba8_is_zeroable() {
        // (color_type, bit_depth) -> (bpp, rgba8)
        let cases: &[(u8, u8, usize, bool)] = &[
            (6, 8, 4, true),   // RGBA8: the only zeroable layout
            (4, 16, 4, false), // GA16: same bpp as RGBA8, must NOT be zeroed
            (6, 16, 8, false), // RGBA16
            (4, 8, 2, false),  // GA8
            (2, 8, 3, false),  // RGB8
            (2, 16, 6, false), // RGB16
            (0, 8, 1, false),  // Gray8
            (0, 16, 2, false), // Gray16
            (0, 4, 1, false),  // Gray4 (packed)
            (0, 1, 1, false),  // Gray1 (packed)
            (3, 8, 1, false),  // Indexed8
            (3, 2, 1, false),  // Indexed2 (packed)
        ];
        for &(ct, bd, bpp, rgba8) in cases {
            let f = RowFormat::from_png(ct, bd);
            assert_eq!(f.bpp, bpp, "bpp for color_type={ct} bit_depth={bd}");
            assert_eq!(f.rgba8, rgba8, "rgba8 for color_type={ct} bit_depth={bd}");
        }
        assert_eq!(RowFormat::INDEXED, RowFormat::from_png(3, 8));
        assert!(RowFormat::truecolor8(4).rgba8);
        assert!(!RowFormat::truecolor8(3).rgba8);
    }

    // ---- from_effort_and_bpp content-aware adjustment ----

    #[test]
    fn bpp1_gets_brute_at_lower_effort() {
        // For bpp=1, brute-force should be injected at effort 16-23
        let p = EffortParams::from_effort_and_bpp(20, 1);
        assert!(!p.brute_configs.is_empty());
    }

    #[test]
    fn bpp4_no_extra_brute() {
        // For bpp=4, no extra brute-force injection
        let p = EffortParams::from_effort_and_bpp(20, 4);
        // Should match the raw from_effort result
        let p_raw = EffortParams::from_effort(20);
        assert_eq!(p.brute_configs.len(), p_raw.brute_configs.len());
    }

    // ---- try_compress ----

    #[test]
    fn try_compress_basic() {
        let data: Vec<u8> = (0..=255).collect::<Vec<u8>>().repeat(4);
        let mut compressors = [Compressor::new(CompressionLevel::new(1))];
        let bound = Compressor::zlib_compress_bound(data.len());
        let mut compress_buf = vec![0u8; bound];
        let mut best = BestSink {
            bytes: None,
            len: None,
            size_only: false,
        };

        let size = try_compress(
            &data,
            &mut compressors,
            &mut compress_buf,
            &mut best,
            &Unstoppable,
        )
        .unwrap();

        assert!(size < data.len());
        assert!(best.bytes.is_some());

        // Verify decompression
        let compressed = best.bytes.unwrap();
        let decompressed = miniz_oxide::inflate::decompress_to_vec_zlib(&compressed).unwrap();
        assert_eq!(decompressed, data);
    }

    // ---- zlib_store_unfiltered ----

    #[test]
    fn zlib_store_empty() {
        let result = zlib_store_unfiltered(&[], 4, 0);
        // Should be valid zlib with stored blocks
        let decompressed = miniz_oxide::inflate::decompress_to_vec_zlib(&result).unwrap();
        assert!(decompressed.is_empty());
    }

    #[test]
    fn zlib_store_small() {
        let row = [10u8, 20, 30];
        let result = zlib_store_unfiltered(&row, 3, 1);
        let decompressed = miniz_oxide::inflate::decompress_to_vec_zlib(&result).unwrap();
        // Should be: filter byte (0) + row data
        assert_eq!(decompressed.len(), 4); // 1 + 3
        assert_eq!(decompressed[0], 0); // filter byte
        assert_eq!(&decompressed[1..], &row);
    }

    #[test]
    fn zlib_store_multi_row() {
        let data = [1u8, 2, 3, 4, 5, 6];
        let result = zlib_store_unfiltered(&data, 3, 2);
        let decompressed = miniz_oxide::inflate::decompress_to_vec_zlib(&result).unwrap();
        // 2 rows × (filter_byte + 3 bytes) = 8 bytes
        assert_eq!(decompressed.len(), 8);
        assert_eq!(decompressed[0], 0); // filter byte
        assert_eq!(&decompressed[1..4], &[1, 2, 3]);
        assert_eq!(decompressed[4], 0); // filter byte
        assert_eq!(&decompressed[5..8], &[4, 5, 6]);
    }

    // ---- write_zlib_stored_inline ----

    #[test]
    fn write_stored_inline_matches_standalone() {
        let data = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let standalone = zlib_store_unfiltered(&data, 4, 3);

        let mut inline = Vec::new();
        write_zlib_stored_inline(&mut inline, &data, 4, 3);

        assert_eq!(standalone, inline);
    }

    #[test]
    fn write_stored_inline_zero_height() {
        let mut out = Vec::new();
        write_zlib_stored_inline(&mut out, &[], 4, 0);
        let decompressed = miniz_oxide::inflate::decompress_to_vec_zlib(&out).unwrap();
        assert!(decompressed.is_empty());
    }

    // ---- write_stored_block_header ----

    #[test]
    fn stored_block_header_format() {
        let mut out = Vec::new();
        write_stored_block_header(&mut out, 100, false);
        assert_eq!(out.len(), 5);
        assert_eq!(out[0], 0); // not final
        assert_eq!(out[1], 100); // len low
        assert_eq!(out[2], 0); // len high

        let mut out2 = Vec::new();
        write_stored_block_header(&mut out2, 100, true);
        assert_eq!(out2[0], 1); // final
    }

    // ---- compress_filtered integration ----

    #[test]
    fn compress_filtered_effort_0() {
        let data = vec![128u8; 12 * 4]; // 4 rows of 12 bytes
        let opts = super::super::CompressOptions {
            preserve_transparent_rgb: false,
            cancel: &Unstoppable,
            deadline: &Unstoppable,
            parallel: false,
            remaining_ns: None,
            max_threads: 0,
            decode_segments: 0,
        };
        let result =
            compress_filtered(&data, 12, 4, RowFormat::truecolor8(3), 0, opts, None).unwrap();
        let decompressed = miniz_oxide::inflate::decompress_to_vec_zlib(&result).unwrap();
        // 4 rows × (1 filter byte + 12 data bytes) = 52 bytes
        assert_eq!(decompressed.len(), 52);
    }

    #[test]
    fn compress_filtered_effort_1() {
        let data = vec![128u8; 12 * 4];
        let opts = super::super::CompressOptions {
            preserve_transparent_rgb: false,
            cancel: &Unstoppable,
            deadline: &Unstoppable,
            parallel: false,
            remaining_ns: None,
            max_threads: 0,
            decode_segments: 0,
        };
        let result =
            compress_filtered(&data, 12, 4, RowFormat::truecolor8(3), 1, opts, None).unwrap();
        // Should produce valid zlib
        let decompressed = miniz_oxide::inflate::decompress_to_vec_zlib(&result).unwrap();
        assert_eq!(decompressed.len(), 52);
    }

    #[test]
    fn compress_filtered_effort_10_with_stats() {
        let data = vec![128u8; 12 * 4];
        let opts = super::super::CompressOptions {
            preserve_transparent_rgb: false,
            cancel: &Unstoppable,
            deadline: &Unstoppable,
            parallel: false,
            remaining_ns: None,
            max_threads: 0,
            decode_segments: 0,
        };
        let mut stats = PhaseStats::default();
        let result = compress_filtered(
            &data,
            12,
            4,
            RowFormat::truecolor8(3),
            10,
            opts,
            Some(&mut stats),
        )
        .unwrap();
        let decompressed = miniz_oxide::inflate::decompress_to_vec_zlib(&result).unwrap();
        assert_eq!(decompressed.len(), 52);
        // Should have at least screen + refine phases
        assert!(
            stats.phases.len() >= 2,
            "should have ≥2 phases, got {}",
            stats.phases.len()
        );
        assert!(stats.raw_size > 0);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))] // uses parallel thread::scope
    fn compress_filtered_parallel() {
        let data = vec![128u8; 12 * 4];
        let opts = super::super::CompressOptions {
            preserve_transparent_rgb: false,
            cancel: &Unstoppable,
            deadline: &Unstoppable,
            parallel: true,
            remaining_ns: None,
            max_threads: 0,
            decode_segments: 0,
        };
        let result =
            compress_filtered(&data, 12, 4, RowFormat::truecolor8(3), 7, opts, None).unwrap();
        let decompressed = miniz_oxide::inflate::decompress_to_vec_zlib(&result).unwrap();
        assert_eq!(decompressed.len(), 52);
    }

    /// Strips refine the image-wide best strategies plus their own screen
    /// winner, and keep the screen-level output, so choosing over the whole
    /// image is never larger than choosing per strip (every strip effort
    /// refines its top 1). `banded`: four bands of different content, so the
    /// strips' winners differ (without each strip's own winner: +3.6%).
    /// `sparse`: flat gray with sparse noise, where png(1) beats png(2..12)
    /// (without the screen-level output: +2.3% at e2-e7).
    #[test]
    fn global_strip_selection_never_loses_to_per_strip() {
        let (w, h) = (1024usize, 1400usize);
        let image = |banded: bool| {
            let mut x = 0x9e37_79b9u32;
            let mut data = Vec::with_capacity(w * h);
            for y in 0..h {
                let band = (y * 4 / h) as u32;
                for i in 0..w {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    let v = if !banded {
                        if x.is_multiple_of(7) { x >> 24 } else { 128 }
                    } else {
                        match band {
                            0 => u32::from(!x.is_multiple_of(61)) * 255,
                            1 => ((i + y) / 4) as u32 ^ (x & 7),
                            2 => 40 + 160 * (((i / 8 + y / 8) % 2) as u32),
                            _ => (x >> 24) & 0xf0,
                        }
                    };
                    data.push(v as u8);
                }
            }
            data
        };
        let opts = || super::super::CompressOptions {
            preserve_transparent_rgb: false,
            cancel: &Unstoppable,
            deadline: &Unstoppable,
            parallel: false,
            remaining_ns: None,
            max_threads: 1,
            decode_segments: 0,
        };
        for banded in [true, false] {
            let data = image(banded);
            for e in [2, 5, 7, 8, 10, 13, 15] {
                let fmt = RowFormat::truecolor8(1);
                let global = compress_filtered(&data, w, h, fmt, e, opts(), None).unwrap();
                TEST_SELECT_PER_STRIP.with(|c| c.set(true));
                let strip = compress_filtered(&data, w, h, fmt, e, opts(), None);
                TEST_SELECT_PER_STRIP.with(|c| c.set(false));
                let strip = strip.unwrap();
                assert!(
                    global.len() <= strip.len(),
                    "banded {banded} e{e}: global {} > per-strip {}",
                    global.len(),
                    strip.len()
                );
            }
        }
    }

    #[test]
    fn compress_filtered_rgba_transparent() {
        // RGBA with transparent pixels should trigger zeroing
        let mut data = vec![0u8; 16 * 4]; // 4 rows of 4 RGBA pixels
        // Set some pixels with alpha=0 but non-zero RGB
        data[0] = 255; // R
        data[1] = 128; // G
        data[2] = 64; // B
        data[3] = 0; // A=0 (transparent)

        let opts = super::super::CompressOptions {
            preserve_transparent_rgb: false,
            cancel: &Unstoppable,
            deadline: &Unstoppable,
            parallel: false,
            remaining_ns: None,
            max_threads: 0,
            decode_segments: 0,
        };
        let result =
            compress_filtered(&data, 16, 4, RowFormat::truecolor8(4), 2, opts, None).unwrap();
        let decompressed = miniz_oxide::inflate::decompress_to_vec_zlib(&result).unwrap();
        assert_eq!(decompressed.len(), 4 * (1 + 16));
    }
}

#[cfg(all(test, feature = "zopfli"))]
mod zopfli_tests {
    use super::*;
    use core::sync::atomic::{AtomicI64, Ordering};

    #[cfg(feature = "zopfli")]
    #[test]
    fn zopfli_does_not_return_a_partial_encode_after_caller_timeout() {
        use core::sync::atomic::{AtomicBool, Ordering};

        struct TimeoutOnce(AtomicBool);

        impl Stop for TimeoutOnce {
            fn check(&self) -> Result<(), enough::StopReason> {
                if self.0.swap(true, Ordering::Relaxed) {
                    Ok(())
                } else {
                    Err(enough::StopReason::TimedOut)
                }
            }
        }

        let candidates = [(32, vec![1u8; 4096])];
        let err = zopfli_adaptive(
            &candidates,
            &TimeoutOnce(AtomicBool::new(false)),
            &enough::Unstoppable,
            None,
            None,
            1,
        )
        .unwrap_err();
        assert!(matches!(
            err.error(),
            PngError::Stopped(enough::StopReason::TimedOut)
        ));
    }

    /// Deadline stop that fires `TimedOut` after a fixed number of `check()` calls.
    /// Deterministic — no wall-clock dependency.
    struct CallCountDeadline(AtomicI64);

    impl CallCountDeadline {
        fn new(calls: i64) -> Self {
            Self(AtomicI64::new(calls))
        }
    }

    impl Stop for CallCountDeadline {
        fn check(&self) -> Result<(), enough::StopReason> {
            let prev = self.0.fetch_sub(1, Ordering::Relaxed);
            if prev <= 0 {
                Err(enough::StopReason::TimedOut)
            } else {
                Ok(())
            }
        }
    }

    /// Remaining-time callback that reports 1 second remaining for N calls,
    /// then 0 (expired). Deterministic.
    struct CallCountRemainingNs(AtomicI64);

    impl CallCountRemainingNs {
        fn new(calls: i64) -> Self {
            Self(AtomicI64::new(calls))
        }

        fn as_fn(&self) -> impl Fn() -> Option<u64> + '_ {
            move || {
                let prev = self.0.fetch_sub(1, Ordering::Relaxed);
                if prev <= 0 {
                    Some(0)
                } else {
                    Some(1_000_000_000)
                }
            }
        }
    }

    /// Stop that fires `Cancelled` after a fixed number of `check()` calls.
    struct CallCountCancel(AtomicI64);

    impl CallCountCancel {
        fn new(calls: i64) -> Self {
            Self(AtomicI64::new(calls))
        }
    }

    impl Stop for CallCountCancel {
        fn check(&self) -> Result<(), enough::StopReason> {
            let prev = self.0.fetch_sub(1, Ordering::Relaxed);
            if prev <= 0 {
                Err(enough::StopReason::Cancelled)
            } else {
                Ok(())
            }
        }
    }

    /// Generate compressible test data (repeating pattern).
    fn test_data() -> Vec<u8> {
        let pattern: Vec<u8> = (0..=255).collect();
        pattern.repeat(8) // 2048 bytes, compresses well
    }

    fn verify_zlib(compressed: &[u8], expected: &[u8]) {
        let decompressed = miniz_oxide::inflate::decompress_to_vec_zlib(compressed)
            .expect("decompression failed — zlib stream is invalid");
        assert_eq!(decompressed, expected);
    }

    // ---- compress_with_zopfli_n tests ----

    #[test]
    fn zopfli_unlimited_returns_valid_output() {
        let data = test_data();
        let stop = enough::Unstoppable;
        let result = compress_with_zopfli_n(&data, 5, &stop).unwrap();
        verify_zlib(&result, &data);
    }

    #[test]
    fn zopfli_deadline_expiry_returns_valid_output() {
        // OrStop with a deadline that expires after 2 check() calls.
        // Zenzop should gracefully stop and return best-so-far.
        let data = test_data();
        let cancel = enough::Unstoppable;
        let deadline = CallCountDeadline::new(2);
        let stop = almost_enough::OrStop::new(&cancel, &deadline);
        let result = compress_with_zopfli_n(&data, 50, &stop).unwrap();
        verify_zlib(&result, &data);
    }

    #[test]
    fn zopfli_cancel_returns_stopped() {
        // Cancel after a few check() calls — zenzop should error.
        let data = test_data();
        let cancel = CallCountCancel::new(2);
        let result = compress_with_zopfli_n(&data, 50, &cancel).map_err(|e| e.decompose().0);
        assert!(
            matches!(
                result,
                Err(PngError::Stopped(enough::StopReason::Cancelled))
            ),
            "expected Stopped(Cancelled), got {result:?}",
        );
    }

    #[test]
    fn or_stop_cancel_takes_priority() {
        // Both cancel and deadline would fire — cancel should win (checked first).
        let cancel = CallCountCancel::new(0); // fires immediately
        let deadline = CallCountDeadline::new(0); // also exhausted
        let stop = almost_enough::OrStop::new(&cancel, &deadline);
        let result = stop.check();
        assert!(matches!(result, Err(enough::StopReason::Cancelled)));
    }

    #[test]
    fn or_stop_deadline_fires_timed_out() {
        // Cancel is fine but deadline is exhausted — should get TimedOut.
        let cancel = enough::Unstoppable;
        let deadline = CallCountDeadline::new(0); // exhausted
        let stop = almost_enough::OrStop::new(&cancel, &deadline);
        let result = stop.check();
        assert!(matches!(result, Err(enough::StopReason::TimedOut)));
    }

    #[test]
    fn or_stop_neither_fires() {
        // Both cancel and deadline are fine — should get Ok.
        let cancel = enough::Unstoppable;
        let deadline = CallCountDeadline::new(100);
        let stop = almost_enough::OrStop::new(&cancel, &deadline);
        assert!(stop.check().is_ok());
    }

    // ---- zopfli_adaptive tests ----

    #[test]
    fn zopfli_adaptive_unlimited_returns_valid() {
        let data = test_data();
        let compressed_size = {
            let c = compress_with_zopfli_n(&data, 5, &enough::Unstoppable).unwrap();
            c.len()
        };
        let candidates = vec![(compressed_size, data.clone())];
        let cancel = enough::Unstoppable;
        let deadline = enough::Unstoppable;

        let result = zopfli_adaptive(&candidates, &cancel, &deadline, None, None, 1).unwrap();

        assert!(result.is_some(), "should find a result");
        verify_zlib(result.as_ref().unwrap(), &data);
    }

    #[test]
    fn zopfli_adaptive_deadline_expiry_returns_valid() {
        // Give enough calls for calibration then expire during Phase 3.
        let data = test_data();
        let compressed_size = {
            let c = compress_with_zopfli_n(&data, 5, &enough::Unstoppable).unwrap();
            c.len()
        };
        let candidates = vec![(compressed_size, data.clone())];
        let cancel = enough::Unstoppable;
        // Deadline expires after a few checks — zopfli_adaptive should
        // gracefully return with at least the calibration result.
        let deadline = CallCountDeadline::new(10);
        let remaining = CallCountRemainingNs::new(10);
        let remaining_fn = remaining.as_fn();

        let result = zopfli_adaptive(
            &candidates,
            &cancel,
            &deadline,
            Some(&remaining_fn),
            None,
            1,
        )
        .unwrap();

        // Should have at least the calibration result.
        assert!(result.is_some(), "should have calibration result");
        verify_zlib(result.as_ref().unwrap(), &data);
    }

    #[test]
    fn zopfli_adaptive_cancel_returns_stopped() {
        let data = test_data();
        let compressed_size = {
            let c = compress_with_zopfli_n(&data, 5, &enough::Unstoppable).unwrap();
            c.len()
        };
        let candidates = vec![(compressed_size, data.clone())];
        // Cancel fires after 2 checks — should abort during calibration.
        let cancel = CallCountCancel::new(2);
        let deadline = enough::Unstoppable;

        let result = zopfli_adaptive(&candidates, &cancel, &deadline, None, None, 1)
            .map_err(|e| e.decompose().0);
        assert!(
            matches!(
                result,
                Err(PngError::Stopped(enough::StopReason::Cancelled))
            ),
            "expected Stopped(Cancelled), got {result:?}",
        );
    }

    // ---- non-regression tests ----

    /// Compress data with zenflate at the given level, return the zlib stream.
    fn zenflate_baseline(data: &[u8], level: u32) -> Vec<u8> {
        let mut compressor = Compressor::new(CompressionLevel::new(level));
        let bound = Compressor::zlib_compress_bound(data.len());
        let mut buf = vec![0u8; bound];
        let len = compressor
            .zlib_compress(data, &mut buf, enough::Unstoppable)
            .unwrap();
        buf[..len].to_vec()
    }

    /// Property: zopfli_adaptive must NEVER return a result larger than
    /// the zenflate baseline passed as current_best.
    #[test]
    fn zopfli_adaptive_never_regresses_vs_zenflate() {
        let data = test_data();
        let zenflate_result = zenflate_baseline(&data, 12);
        let zenflate_size = zenflate_result.len();
        let candidates = vec![(zenflate_size, data.clone())];

        // Test with no deadline (unlimited)
        let cancel = enough::Unstoppable;
        let deadline = enough::Unstoppable;

        let result = zopfli_adaptive(
            &candidates,
            &cancel,
            &deadline,
            None,
            Some(zenflate_size),
            1,
        )
        .unwrap();

        if let Some(ref better) = result {
            assert!(
                better.len() < zenflate_size,
                "zopfli ({}) must be strictly smaller than zenflate ({zenflate_size})",
                better.len(),
            );
            verify_zlib(better, &data);
        }
    }

    /// Same property but with multiple candidates, testing the parallel phase.
    #[test]
    fn zopfli_adaptive_multi_candidate_never_regresses() {
        // Three different filter outputs (simulated with different data patterns).
        let patterns: Vec<Vec<u8>> = vec![
            (0..=255u8).collect::<Vec<_>>().repeat(8),
            (0..=255u8).rev().collect::<Vec<_>>().repeat(8),
            (0..=255u8)
                .flat_map(|b| [b, b])
                .collect::<Vec<_>>()
                .repeat(4),
        ];

        let candidates: Vec<(usize, Vec<u8>)> = patterns
            .iter()
            .map(|p| {
                let baseline = zenflate_baseline(p, 12);
                (baseline.len(), p.clone())
            })
            .collect();

        // Use the smallest zenflate result as current_best (realistic scenario).
        let best_pattern_idx = candidates
            .iter()
            .enumerate()
            .min_by_key(|(_, (size, _))| *size)
            .unwrap()
            .0;
        let zenflate_best = zenflate_baseline(&patterns[best_pattern_idx], 12);
        let zenflate_best_size = zenflate_best.len();

        let cancel = enough::Unstoppable;
        let deadline = enough::Unstoppable;

        let result = zopfli_adaptive(
            &candidates,
            &cancel,
            &deadline,
            None,
            Some(zenflate_best_size),
            1,
        )
        .unwrap();

        if let Some(ref better) = result {
            assert!(
                better.len() < zenflate_best_size,
                "zopfli ({}) must be strictly smaller than zenflate ({zenflate_best_size})",
                better.len(),
            );
            // Verify it decompresses to one of the candidate patterns.
            let decompressed =
                miniz_oxide::inflate::decompress_to_vec_zlib(better).expect("invalid zlib");
            assert!(
                patterns.contains(&decompressed),
                "decompressed data doesn't match any candidate",
            );
        }
    }
}
