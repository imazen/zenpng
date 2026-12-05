//! Resolve shared encode parameters before the native still, row or animation writer.

use super::{PngEncoderConfig, effort_to_compression};
use crate::{Compression, DowncastFlags, Filter, OwnedAncillaryChunk, PngError, TextChunk};
use alloc::borrow::Cow;
use core::hash::{Hash, Hasher};
use std::collections::hash_map::DefaultHasher;
use whereat::{At, at};
use zencodec::encode::{
    ConflictPolicy, ConflictResolution, CustomCodecParams, CustomParamsError, DecodeComplexity,
    DecodeComplexityError, DecodeComplexityOption, Effort, EffortError, EffortStep, EffortSupport,
    EncodeParams, EncodeParamsError, EncoderConfig, Fidelity, FidelityTargetError, LossyTarget,
    OperatingPoint, ResolutionAdjustment, ResolutionAxis,
};
use zencodec::estimate::{ContentClass, ImageCharacteristics};
use zencodec::{ImageFormat, UnsupportedOperation};
use zenpixels::SampleLayout;

/// Native PNG options carried by [`EncodeParams::with_custom`].
///
/// Unset fields inherit the encoder template. For example, the `indexed`
/// [`DowncastFlags`] flag enables an exact palette when all colors fit.
/// Lossy palette selection requires a lossy [`Fidelity`] request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PngCustomParams {
    compression: Option<Compression>,
    filter: Option<Filter>,
    downcast: Option<DowncastFlags>,
    preserve_transparent_rgb: Option<bool>,
    near_lossless_bits: Option<u8>,
    decode_segments: Option<u32>,
    text_chunks: Option<Vec<TextChunk>>,
    unknown_chunks: Option<Vec<OwnedAncillaryChunk>>,
}

impl PngCustomParams {
    /// Create an empty patch that inherits the encoder template.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            compression: None,
            filter: None,
            downcast: None,
            preserve_transparent_rgb: None,
            near_lossless_bits: None,
            decode_segments: None,
            text_chunks: None,
            unknown_chunks: None,
        }
    }

    /// Select a native compression rung.
    #[must_use]
    pub const fn with_compression(mut self, compression: Compression) -> Self {
        self.compression = Some(compression);
        self
    }

    /// Return the native compression override.
    pub const fn compression(&self) -> Option<Compression> {
        self.compression
    }

    /// Select the PNG filter strategy.
    #[must_use]
    pub const fn with_filter(mut self, filter: Filter) -> Self {
        self.filter = Some(filter);
        self
    }

    /// Return the filter strategy override.
    pub const fn filter(&self) -> Option<Filter> {
        self.filter
    }

    /// Replace the PNG color-type, bit-depth and exact-palette reductions.
    #[must_use]
    pub const fn with_downcast(mut self, flags: DowncastFlags) -> Self {
        self.downcast = Some(flags);
        self
    }

    /// Return the reduction override.
    pub const fn downcast(&self) -> Option<DowncastFlags> {
        self.downcast
    }

    /// Retain RGB sample codes under zero alpha.
    #[must_use]
    pub const fn with_preserve_transparent_rgb(mut self, preserve: bool) -> Self {
        self.preserve_transparent_rgb = Some(preserve);
        self
    }

    /// Return the transparent RGB override.
    pub const fn preserve_transparent_rgb(&self) -> Option<bool> {
        self.preserve_transparent_rgb
    }

    /// Set the number of low bits rounded in 8-bit truecolor samples (0–4).
    #[must_use]
    pub const fn with_near_lossless_bits(mut self, bits: u8) -> Self {
        self.near_lossless_bits = Some(bits);
        self
    }

    /// Return the near-lossless bit rounding override.
    pub const fn near_lossless_bits(&self) -> Option<u8> {
        self.near_lossless_bits
    }

    /// Request up to 16 independently decodable iDOT strips for eligible PNGs.
    /// Zero and one disable iDOT.
    #[must_use]
    pub const fn with_decode_segments(mut self, segments: u32) -> Self {
        self.decode_segments = Some(segments);
        self
    }

    /// Return the iDOT strip count override.
    pub const fn decode_segments(&self) -> Option<u32> {
        self.decode_segments
    }

    /// Replace the native uncompressed text chunks. An empty list clears them.
    /// The writer chooses tEXt or iTXt from the text's character encoding.
    #[must_use]
    pub fn with_text_chunks(mut self, mut chunks: Vec<TextChunk>) -> Self {
        for chunk in &mut chunks {
            chunk.compressed = false;
        }
        self.text_chunks = Some(chunks);
        self
    }

    /// Return the replacement text chunks.
    pub fn text_chunks(&self) -> Option<&[TextChunk]> {
        self.text_chunks.as_deref()
    }

    /// Replace caller-supplied ancillary chunks. An empty list clears them.
    /// See [`crate::EncodeConfig::unknown_chunks`] for naming and ownership rules.
    #[must_use]
    pub fn with_unknown_chunks(mut self, chunks: Vec<OwnedAncillaryChunk>) -> Self {
        self.unknown_chunks = Some(chunks);
        self
    }

    /// Return the replacement ancillary chunks.
    pub fn unknown_chunks(&self) -> Option<&[OwnedAncillaryChunk]> {
        self.unknown_chunks.as_deref()
    }
}

impl CustomCodecParams for PngCustomParams {
    fn format(&self) -> ImageFormat {
        ImageFormat::Png
    }

    fn dyn_eq(&self, other: &dyn CustomCodecParams) -> bool {
        zencodec::encode::custom_params_eq(self, other)
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct OperatingParams {
    pub(super) effort: Option<Effort>,
    pub(super) compression_pinned: bool,
    pub(super) preserve_pinned: bool,
    pub(super) fidelity: Option<Fidelity>,
    pub(super) complexity: Option<DecodeComplexity>,
    requested_fidelity: Option<Fidelity>,
    requested_effort: Option<Effort>,
    requested_complexity: Option<DecodeComplexity>,
    adjustments: Vec<ResolutionAdjustment>,
}

impl OperatingParams {
    pub(super) fn set_native_compression(&mut self) {
        self.effort = None;
        self.requested_effort = None;
        self.compression_pinned = true;
        self.complexity = None;
        self.requested_complexity = None;
    }

    pub(super) fn clear_fidelity(&mut self) {
        self.fidelity = None;
        self.requested_fidelity = None;
    }

    pub(super) fn adaptive_base(&self) -> Option<f32> {
        match self.effort {
            Some(Effort::Adaptive(base)) => Some(base),
            _ => None,
        }
    }

    pub(super) fn is_adaptive(&self) -> bool {
        self.adaptive_base().is_some()
    }
}

pub(super) fn adaptive_compression(base: f32, image: &ImageCharacteristics) -> Compression {
    Compression::Effort(level_to_native(Effort::adaptive_level_for_image(base, image)) as u32)
}

const MAX_NATIVE: i32 = 200;
const MAX_FIXED: f32 = 2.0;
const STORED: EffortStep = EffortStep::new(Effort::FASTEST, "Stored").with_native_effort(0);
const EFFORTS: &[EffortStep] = &[
    STORED,
    EffortStep::new(Effort::CodecSpecific(1), "Paeth").with_native_effort(1),
    EffortStep::new(Effort::CodecSpecific(2), "Turbo").with_native_effort(2),
    EffortStep::new(Effort::FAST, "Fast").with_native_effort(7),
    EffortStep::new(Effort::BALANCED, "Balanced").with_native_effort(13),
    EffortStep::new(Effort::CodecSpecific(19), "High").with_native_effort(19),
    EffortStep::new(Effort::HIGH, "Aggressive").with_native_effort(22),
    EffortStep::new(Effort::CodecSpecific(27), "Crush").with_native_effort(27),
    EffortStep::new(Effort::MAX_PRACTICAL, "Maniac").with_native_effort(30),
    EffortStep::new(Effort::CodecSpecific(31), "FullOptimal")
        .with_native_effort(31)
        .with_archival(true),
    EffortStep::new(Effort::ARCHIVAL, "Extended FullOptimal")
        .with_native_effort(115)
        .with_archival(true),
    EffortStep::new(Effort::Fixed(MAX_FIXED), "Maximum FullOptimal")
        .with_native_effort(MAX_NATIVE)
        .with_archival(true),
];

fn level_to_native(level: f32) -> i32 {
    if level > 1.0 {
        Effort::map_level_to_range(level - 1.0, [30, MAX_NATIVE]).max(31)
    } else if level > 0.5 {
        Effort::map_level_to_range((level - 0.5) * 2.0, [13, 30])
    } else {
        Effort::map_level_to_range(level * 2.0, [0, 13])
    }
}

fn fixed_native(effort: Effort) -> Option<i32> {
    match effort {
        Effort::Fixed(level) => Some(level_to_native(level)),
        Effort::CodecSpecific(native) => Some(native),
        _ => None,
    }
}

fn effective_effort(native: i32, requested: Option<Effort>) -> Effort {
    if matches!(requested, Some(Effort::Fixed(_) | Effort::Adaptive(_))) {
        if let Some(step) = EFFORTS.iter().find(|step| {
            step.native_effort() == Some(native) && matches!(step.effort(), Effort::Fixed(_))
        }) {
            return step.effort();
        }
        let level = if native <= 13 {
            Effort::normalize_from_range(native, [0, 13]) * 0.5
        } else if native <= 30 {
            0.5 + Effort::normalize_from_range(native, [13, 30]) * 0.5
        } else {
            1.0 + Effort::normalize_from_range(native, [30, MAX_NATIVE])
        };
        if level_to_native(level) == native {
            return Effort::Fixed(level);
        }
    }
    Effort::CodecSpecific(native)
}

fn validate_effort(effort: Effort) -> Result<(), EffortError> {
    effort.validate()?;
    match effort {
        Effort::Fixed(level) | Effort::Adaptive(level) if level <= MAX_FIXED => Ok(()),
        Effort::CodecSpecific(0..=MAX_NATIVE) => Ok(()),
        _ => Err(EffortError::Unsupported),
    }
}

const FASTEST: DecodeComplexityOption =
    DecodeComplexityOption::new(DecodeComplexity::Fastest, "Stored DEFLATE, filter None")
        .with_native_level(0)
        .with_decode_cost(0.35);
// Decode multipliers are coarse estimates for 8-bit RGB output on one core.
// The stored path skips Huffman/LZ parsing and unfiltering. The normal path
// includes both, and PNG carries more samples than baseline 4:2:0 JPEG.
const NORMAL: DecodeComplexityOption =
    DecodeComplexityOption::default_combined("Compressed DEFLATE, automatic filters")
        .with_native_level(1)
        .with_decode_cost(2.0);
const STORED_ONLY: DecodeComplexityOption = FASTEST
    .with_alias(DecodeComplexity::Fast)
    .with_alias(DecodeComplexity::Normal)
    .with_alias(DecodeComplexity::Unconstrained);

impl PngEncoderConfig {
    fn pinned_effort(&self) -> Option<i32> {
        self.operating
            .compression_pinned
            .then(|| self.config.compression.effort() as i32)
    }

    fn effort_allows_stored(&self) -> bool {
        self.operating
            .effort
            .is_none_or(|e| fixed_native(e) == Some(0))
            && self.pinned_effort().is_none_or(|e| e == 0)
    }

    pub(super) fn effort_support(&self) -> EffortSupport {
        if self.operating.complexity == Some(DecodeComplexity::Fastest) {
            return EffortSupport::from_static(&[STORED])
                .with_max_fixed(Some(0.0))
                .with_native_range([0, 0]);
        }
        if let Some(native) = self.pinned_effort() {
            let step = EFFORTS
                .iter()
                .find(|step| step.native_effort() == Some(native))
                .copied()
                .unwrap_or_else(|| {
                    EffortStep::new(Effort::CodecSpecific(native), "Native compression")
                        .with_native_effort(native)
                        .with_archival(native > 30)
                });
            let max_fixed = match effective_effort(native, Some(Effort::BALANCED)) {
                Effort::Fixed(level) => Some(level),
                _ => None,
            };
            return EffortSupport::new(vec![step])
                .with_max_fixed(max_fixed)
                .with_native_range([native, native]);
        }
        EffortSupport::from_static(EFFORTS)
            .with_max_fixed(Some(MAX_FIXED))
            .with_native_range([0, MAX_NATIVE])
            .with_adaptive(true)
    }

    pub(super) fn complexity_options(&self) -> Cow<'static, [DecodeComplexityOption]> {
        let stored = self.operating.complexity == Some(DecodeComplexity::Fastest)
            || self.operating.effort.and_then(fixed_native) == Some(0)
            || (self.operating.effort.is_none() && self.config.compression.effort() == 0);
        if stored {
            Cow::Borrowed(&[STORED_ONLY])
        } else if self.effort_allows_stored() && self.config.decode_segments <= 1 {
            Cow::Borrowed(&[FASTEST, NORMAL])
        } else {
            Cow::Borrowed(&[NORMAL])
        }
    }

    pub(super) fn checked_effort(mut self, effort: Effort) -> Result<Self, EffortError> {
        validate_effort(effort)?;
        if self.operating.complexity == Some(DecodeComplexity::Fastest)
            && fixed_native(effort) != Some(0)
        {
            return Err(EffortError::Unsupported);
        }
        self.operating.compression_pinned = false;
        self.operating.effort = Some(effort);
        self.operating.requested_effort = Some(effort);
        self.effort = None;
        Ok(self)
    }

    pub(super) fn checked_complexity(
        mut self,
        tier: DecodeComplexity,
    ) -> Result<Self, DecodeComplexityError> {
        self.operating.complexity = None;
        if !self
            .complexity_options()
            .iter()
            .any(|opt| opt.matches(tier))
        {
            return Err(DecodeComplexityError::Unsupported);
        }
        self.operating.complexity = Some(tier);
        self.operating.requested_complexity = Some(tier);
        Ok(self)
    }

    pub(super) fn checked_fidelity(
        mut self,
        fidelity: Fidelity,
    ) -> Result<Self, FidelityTargetError> {
        self.set_checked_fidelity(fidelity)?;
        Ok(self)
    }

    fn set_checked_fidelity(&mut self, fidelity: Fidelity) -> Result<(), FidelityTargetError> {
        match fidelity {
            Fidelity::Lossless => {
                self.lossless = true;
                self.config.preserve_transparent_rgb = true;
                self.config.near_lossless_bits = 0;
                self.config.downcast.downcast_16_to_8_low_zero = false;
                self.config.downcast.gamut_downcast = false;
            }
            Fidelity::Lossy(LossyTarget::CodecSpecificQuality(q))
                if q.is_finite() && (0.0..100.0).contains(&q) && cfg!(feature = "quantize") =>
            {
                self.lossless = false;
                self.quality = Some(q.max(0.0));
            }
            Fidelity::Lossy(
                LossyTarget::CodecSpecificQuality(q)
                | LossyTarget::ApproxSsim2(q)
                | LossyTarget::ApproxButteraugli(q)
                | LossyTarget::ApproxZensimA(q)
                | LossyTarget::ApproxZensimB(q),
            ) if !q.is_finite() => return Err(FidelityTargetError::NonFinite),
            Fidelity::Lossy(LossyTarget::ApproxSsim2(q)) if cfg!(feature = "quantize") => {
                return Err(FidelityTargetError::Substituted {
                    resolved: Fidelity::codec_quality(super::ssim2_to_quality(q)),
                });
            }
            Fidelity::Lossy(LossyTarget::ApproxButteraugli(q)) if cfg!(feature = "quantize") => {
                return Err(FidelityTargetError::Substituted {
                    resolved: Fidelity::codec_quality(super::butteraugli_to_quality(q)),
                });
            }
            _ => return Err(FidelityTargetError::Unreported),
        }
        self.operating.fidelity = Some(fidelity);
        self.operating.requested_fidelity = Some(fidelity);
        Ok(())
    }

    pub(super) fn has_checked_palette(&self) -> bool {
        matches!(self.operating.fidelity, Some(Fidelity::Lossy(_)))
    }

    pub(super) fn validate_fidelity_layout(
        &self,
        layout: SampleLayout,
        animation: bool,
    ) -> Result<(), At<PngError>> {
        match self.operating.fidelity {
            Some(Fidelity::Lossless)
                if layout.sample() == zenpixels::SampleType::F32
                    || self
                        .lossless_conflicts()
                        .into_iter()
                        .any(|field| field.is_some()) =>
            {
                Err(at!(PngError::from(UnsupportedOperation::EncodePolicy)))
            }
            Some(Fidelity::Lossy(_))
                if animation || !matches!(layout, SampleLayout::RGBA8 | SampleLayout::BGRA8) =>
            {
                Err(at!(PngError::from(UnsupportedOperation::EncodePolicy)))
            }
            _ => Ok(()),
        }
    }

    fn lossless_conflicts(&self) -> [Option<&'static str>; 3] {
        [
            (self.config.near_lossless_bits != 0).then_some("near_lossless_bits"),
            (self.config.downcast.gamut_downcast || self.config.downcast.downcast_16_to_8_low_zero)
                .then_some("downcast"),
            (self.operating.preserve_pinned && !self.config.preserve_transparent_rgb)
                .then_some("preserve_transparent_rgb"),
        ]
    }

    pub(super) fn native_effort(&self, image: &ImageCharacteristics) -> u32 {
        if self.operating.complexity == Some(DecodeComplexity::Fastest) {
            return 0;
        }
        match self.operating.effort {
            Some(Effort::Adaptive(base)) => adaptive_compression(base, image).effort(),
            Some(e) => fixed_native(e).expect("validated PNG effort") as u32,
            None => self.config.compression.effort(),
        }
    }
}

impl PngEncoderConfig {
    fn apply_custom(&mut self, patch: &PngCustomParams) {
        let config = &mut self.config;
        if let Some(value) = patch.compression {
            config.compression = value;
            self.operating.compression_pinned = true;
        }
        if let Some(value) = patch.filter {
            config.filter = value;
        }
        if let Some(value) = patch.downcast {
            config.downcast = value;
            self.downcast_set = true;
        }
        if let Some(value) = patch.preserve_transparent_rgb {
            config.preserve_transparent_rgb = value;
            self.operating.preserve_pinned = true;
        }
        if let Some(value) = patch.near_lossless_bits {
            config.near_lossless_bits = value;
        }
        if let Some(value) = patch.decode_segments {
            config.decode_segments = value;
        }
        if let Some(value) = &patch.text_chunks {
            config.text_chunks.clone_from(value);
        }
        if let Some(value) = &patch.unknown_chunks {
            config.unknown_chunks.clone_from(value);
        }
    }

    pub(super) fn apply_params(mut self, params: &EncodeParams) -> Result<Self, EncodeParamsError> {
        let policy = params.conflict_policy();
        let (patch, foreign) = policy.extract_custom::<PngCustomParams>(params)?;
        let mut adjustments: Vec<_> = foreign.into_iter().collect();
        if let Some(patch) = patch {
            self.apply_custom(patch);
            if let Some(Compression::Effort(effort)) = patch.compression
                && effort > MAX_NATIVE as u32
            {
                adjustments.push(ResolutionAdjustment::Clamped {
                    axis: ResolutionAxis::Custom,
                    detail: "native PNG compression is capped at effort 200",
                });
            }
        }
        if let Some(prefer) = params.prefer_streaming() {
            self = self.with_prefer_streaming(prefer);
        }

        if let Some(fidelity) = params.fidelity().or(self.operating.fidelity) {
            let mut keep_custom = false;
            if fidelity.is_lossless() {
                for field in self.lossless_conflicts().into_iter().flatten() {
                    let (choice, adjustment) = policy.resolve_conflict(
                        ResolutionAxis::Fidelity,
                        field,
                        "lossless PNG requires preserving every sample",
                    )?;
                    adjustments.push(adjustment);
                    if choice == ConflictResolution::UseCustom {
                        keep_custom = true;
                        break;
                    }
                }
            }
            if keep_custom {
                self.operating.fidelity = None;
            } else {
                match self.set_checked_fidelity(fidelity) {
                    Ok(()) => {}
                    Err(FidelityTargetError::Substituted { resolved })
                        if policy == ConflictPolicy::SnapToSupported =>
                    {
                        adjustments.push(ResolutionAdjustment::Snapped {
                            axis: ResolutionAxis::Fidelity,
                            detail: "mapped the metric estimate to PNG palette quality",
                        });
                        self.set_checked_fidelity(resolved)?;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            self.operating.requested_fidelity = Some(fidelity);
        }

        self.apply_effort_params(params, &mut adjustments)?;
        self.apply_complexity_params(params, &mut adjustments)?;

        if let Some(q) = params.alpha_quality() {
            const DETAIL: &str = "PNG has no independent alpha quality control";
            if !q.is_finite() || !(0.0..=100.0).contains(&q) {
                return Err(EncodeParamsError::InvalidValue {
                    axis: ResolutionAxis::AlphaQuality,
                    detail: "alpha quality must be finite and in 0..=100",
                });
            }
            if policy == ConflictPolicy::Strict {
                return Err(EncodeParamsError::UnsupportedKnob {
                    axis: ResolutionAxis::AlphaQuality,
                    detail: DETAIL,
                });
            }
            adjustments.push(ResolutionAdjustment::IgnoredUnsupported {
                axis: ResolutionAxis::AlphaQuality,
                detail: DETAIL,
            });
        }

        if self.config.near_lossless_bits > 4 {
            return Err(EncodeParamsError::InvalidValue {
                axis: ResolutionAxis::Custom,
                detail: "PNG near_lossless_bits must be in 0..=4",
            });
        }
        if self.config.decode_segments > 16 {
            if policy != ConflictPolicy::SnapToSupported {
                return Err(EncodeParamsError::InvalidValue {
                    axis: ResolutionAxis::Custom,
                    detail: "PNG decode_segments must be in 0..=16",
                });
            }
            self.config.decode_segments = 16;
            adjustments.push(ResolutionAdjustment::Clamped {
                axis: ResolutionAxis::Custom,
                detail: "iDOT supports up to 16 segments",
            });
        }
        self.operating.adjustments = adjustments;
        Ok(self)
    }

    fn apply_effort_params(
        &mut self,
        params: &EncodeParams,
        adjustments: &mut Vec<ResolutionAdjustment>,
    ) -> Result<(), EncodeParamsError> {
        let policy = params.conflict_policy();
        let generic = params.generic_effort();
        let algebraic = params.effort();
        if generic.is_some() && algebraic.is_some() {
            let detail = "algebraic effort takes precedence over legacy generic effort";
            if policy == ConflictPolicy::Strict {
                return Err(CustomParamsError::Conflict {
                    axis: ResolutionAxis::Effort,
                    detail,
                }
                .into());
            }
            adjustments.push(ResolutionAdjustment::StandardOverridden {
                axis: ResolutionAxis::Effort,
                detail,
            });
        }
        let requested = algebraic
            .or_else(|| {
                generic.map(|e| Effort::CodecSpecific(effort_to_compression(e).effort() as i32))
            })
            .or(self.operating.effort);
        let Some(request) = requested else {
            return Ok(());
        };
        let effort = match validate_effort(request) {
            Ok(()) => request,
            Err(EffortError::Unsupported) if policy == ConflictPolicy::SnapToSupported => {
                let clamped = match request {
                    Effort::Fixed(e) => Effort::Fixed(e.min(MAX_FIXED)),
                    Effort::Adaptive(e) => Effort::Adaptive(e.min(MAX_FIXED)),
                    Effort::CodecSpecific(e) => Effort::CodecSpecific(e.clamp(0, MAX_NATIVE)),
                    _ => return Err(EffortError::Unsupported.into()),
                };
                adjustments.push(ResolutionAdjustment::Clamped {
                    axis: ResolutionAxis::Effort,
                    detail: "PNG effort exceeds the native ladder",
                });
                clamped
            }
            Err(err) => return Err(err.into()),
        };
        let mut use_standard = true;
        if let Some(native) = self.pinned_effort()
            && fixed_native(effort) != Some(native)
        {
            let (choice, adjustment) = policy.resolve_conflict(
                ResolutionAxis::Effort,
                "compression",
                "the PNG compression override selects a different effort",
            )?;
            adjustments.push(adjustment);
            use_standard = choice == ConflictResolution::UseStandard;
            if use_standard {
                self.operating.compression_pinned = false;
            }
        }
        self.operating.requested_effort = Some(request);
        self.operating.effort = use_standard.then_some(effort);
        self.effort = generic.filter(|_| algebraic.is_none() && use_standard);
        Ok(())
    }

    fn apply_complexity_params(
        &mut self,
        params: &EncodeParams,
        adjustments: &mut Vec<ResolutionAdjustment>,
    ) -> Result<(), EncodeParamsError> {
        let Some(tier) = params.decode_complexity().or(self.operating.complexity) else {
            return Ok(());
        };
        let policy = params.conflict_policy();
        self.operating.complexity = None;
        self.operating.requested_complexity = Some(tier);
        if tier == DecodeComplexity::Fastest
            && self.operating.effort.is_none()
            && let Some(native) = self.pinned_effort()
            && native != 0
        {
            let (choice, adjustment) = policy.resolve_conflict(
                ResolutionAxis::DecodeComplexity,
                "compression",
                "fastest PNG decode requires stored DEFLATE",
            )?;
            adjustments.push(adjustment);
            match choice {
                ConflictResolution::UseStandard => self.operating.compression_pinned = false,
                ConflictResolution::UseCustom => return Ok(()),
            }
        }
        if tier == DecodeComplexity::Fastest
            && self.effort_allows_stored()
            && self.config.decode_segments > 1
        {
            let (choice, adjustment) = policy.resolve_conflict(
                ResolutionAxis::DecodeComplexity,
                "decode_segments",
                "iDOT segmentation requires compressed DEFLATE",
            )?;
            adjustments.push(adjustment);
            match choice {
                ConflictResolution::UseStandard => self.config.decode_segments = 0,
                ConflictResolution::UseCustom => return Ok(()),
            }
        }
        let options = self.complexity_options();
        if options.iter().any(|option| option.matches(tier)) {
            self.operating.complexity = Some(tier);
        } else if policy == ConflictPolicy::SnapToSupported
            && let Some(option) = tier.snap_to_supported(&options)
        {
            self.operating.complexity = Some(option.tier());
            adjustments.push(ResolutionAdjustment::Snapped {
                axis: ResolutionAxis::DecodeComplexity,
                detail: "selected the closest PNG tier compatible with the effort",
            });
        } else {
            return Err(DecodeComplexityError::Unsupported.into());
        }
        Ok(())
    }

    pub(super) fn operating_point(
        &self,
        image: &ImageCharacteristics,
    ) -> Result<OperatingPoint, EncodeParamsError> {
        let layout = image.pixel_format().layout();
        self.validate_fidelity_layout(layout, image.frame_count() > 1)
            .map_err(|err| EncodeParamsError::Codec(Box::new(err)))?;
        let native = self.native_effort(image) as i32;
        let requested = self.operating.requested_effort;
        let effective = effective_effort(native, requested);
        let profile = if native == 0 { FASTEST } else { NORMAL };
        let config = &self.config;
        let segments = if native == 0 || config.decode_segments <= 1 {
            0
        } else {
            config.decode_segments.min(16)
        };
        let custom = PngCustomParams::new()
            .with_compression(Compression::Effort(native as u32))
            .with_filter(config.filter)
            .with_downcast(config.downcast)
            .with_preserve_transparent_rgb(config.preserve_transparent_rgb)
            .with_near_lossless_bits(config.near_lossless_bits)
            .with_decode_segments(segments)
            .with_text_chunks(config.text_chunks.clone())
            .with_unknown_chunks(config.unknown_chunks.clone());
        let mut point = OperatingPoint::new(profile.tier())
            .with_effective_native_effort(native)
            .with_effective_effort(effective)
            .with_effective_decode_level(profile.native_level().expect("PNG decode level"))
            .with_decode_cost(profile.decode_cost().expect("PNG decode cost"))
            .with_relative_file_size(relative_size(native, image.content_class(), layout))
            .with_resolved_fingerprint(self.fingerprint(native, segments))
            .with_resolved_custom(custom)
            .with_adjustments(self.operating.adjustments.clone());
        if native == 0 && config.decode_segments > 1 {
            point = point.with_adjustment(ResolutionAdjustment::IgnoredUnsupported {
                axis: ResolutionAxis::Custom,
                detail: "iDOT segmentation requires compressed DEFLATE",
            });
        }
        if let Some(fidelity) = self.operating.requested_fidelity {
            point = point.with_requested_fidelity(fidelity);
        }
        if let Some(fidelity) = self.operating.fidelity {
            point = point.with_effective_fidelity(fidelity);
        }
        if let Some(tier) = self.operating.requested_complexity {
            point = point.with_requested_decode_complexity(tier);
        }
        if let Some(effort) = requested {
            point = point.with_requested_effort(effort);
            if matches!(effort, Effort::Fixed(_) | Effort::Adaptive(_))
                && effort != effective
                && self.operating.effort == Some(effort)
            {
                point = point.with_adjustment(ResolutionAdjustment::Snapped {
                    axis: ResolutionAxis::Effort,
                    detail: "resolved to an integer PNG compression rung",
                });
            }
        }
        Ok(point)
    }

    fn fingerprint(&self, native: i32, segments: u32) -> u64 {
        let c = &self.config;
        let mut hash = DefaultHasher::new();
        native.hash(&mut hash);
        c.filter.hash(&mut hash);
        c.downcast.hash(&mut hash);
        c.preserve_transparent_rgb.hash(&mut hash);
        c.near_lossless_bits.hash(&mut hash);
        segments.hash(&mut hash);
        // Threading is byte-neutral. The comparison scope supplies the pixels
        // and per-job metadata.
        self.has_checked_palette().hash(&mut hash);
        self.quality
            .filter(|q| {
                !self.lossless
                    && *q < 100.0
                    && cfg!(any(
                        feature = "quantize",
                        feature = "imagequant",
                        feature = "quantette"
                    ))
            })
            .map(f32::to_bits)
            .hash(&mut hash);
        c.source_gamma.hash(&mut hash);
        c.srgb_intent.hash(&mut hash);
        c.chromaticities.hash(&mut hash);
        c.cicp
            .map(|c| {
                (
                    c.color_primaries,
                    c.transfer_characteristics,
                    c.matrix_coefficients,
                    c.full_range,
                )
            })
            .hash(&mut hash);
        c.content_light_level.hash(&mut hash);
        c.content_light_level_raw.hash(&mut hash);
        c.mastering_display
            .map(|m| {
                (
                    m.primaries_xy.map(|xy| xy.map(f32::to_bits)),
                    m.white_point_xy.map(f32::to_bits),
                    m.max_luminance.to_bits(),
                    m.min_luminance.to_bits(),
                )
            })
            .hash(&mut hash);
        c.mastering_display_raw.hash(&mut hash);
        c.pixels_per_unit_x.hash(&mut hash);
        c.pixels_per_unit_y.hash(&mut hash);
        c.phys_unit.hash(&mut hash);
        c.last_modified.hash(&mut hash);
        c.text_chunks.hash(&mut hash);
        c.unknown_chunks.len().hash(&mut hash);
        for chunk in &c.unknown_chunks {
            chunk.tag.hash(&mut hash);
            chunk.data.hash(&mut hash);
            core::mem::discriminant(&chunk.position).hash(&mut hash);
        }
        hash.finish()
    }
}

fn relative_size(native: i32, content: Option<ContentClass>, layout: SampleLayout) -> f32 {
    // Approximate ratios from the repository's x86 encode Pareto and strip
    // layout studies. Stored DEFLATE has roughly one byte per filtered byte.
    // Its ratio varies primarily with the compressibility of the baseline.
    let (stored, fast) = match content {
        Some(ContentClass::Photo) => (1.7, 1.04),
        Some(ContentClass::Graphic) => (5.0, 1.09),
        Some(ContentClass::Text) => (8.0, 1.10),
        _ => (3.5, 1.06),
    };
    match native {
        0 => stored,
        1..=2 => fast + 0.12,
        3..=7 => fast,
        8..=12 => 1.02,
        13 => 1.0,
        14..=19 => 0.99,
        _ if layout.sample() == zenpixels::SampleType::U16 => 0.99,
        _ => 0.98,
    }
}
