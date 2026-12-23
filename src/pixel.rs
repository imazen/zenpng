//! PNG's defaults at the pixel interchange boundary.

use whereat::at;
use zenpixels::{AlphaMode, ColorSpace, PixelFormat, SampleLayout, SampleType};
#[cfg(test)]
use {
    whereat::At,
    zenpixels::{PixelElement, PixelView},
};

use crate::error::PngError;

pub(crate) const fn default_spec(layout: SampleLayout) -> PixelFormat {
    let alpha = if layout.order().has_alpha_slot() {
        AlphaMode::Straight
    } else if layout.order().has_padding_slot() {
        AlphaMode::Undefined
    } else {
        AlphaMode::None
    };
    let mut color = match (layout.order().is_gray_family(), layout.sample()) {
        (true, SampleType::F32) => ColorSpace::GRAY_LINEAR,
        (true, _) => ColorSpace::GRAY_SRGB,
        (false, SampleType::F32) => ColorSpace::LINEAR_SRGB,
        (false, _) => ColorSpace::SRGB,
    };
    match &mut color {
        ColorSpace::Rgb { alpha: mode, .. } | ColorSpace::Gray { alpha: mode, .. } => *mode = alpha,
        _ => unreachable!(),
    }
    PixelFormat::new_const(layout, color)
}

pub(crate) fn require_layout(
    spec: &PixelFormat,
    expected: SampleLayout,
) -> crate::error::Result<()> {
    if spec.layout() != expected {
        return Err(at!(PngError::InvalidBuffer(format!(
            "expected {expected:?}, got {:?}",
            spec.layout()
        ))));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn view_from_imgref<P: PixelElement>(
    image: imgref::ImgRef<'_, P>,
) -> Result<PixelView<'_>, At<PngError>> {
    PixelView::from_imgref(image, default_spec(P::LAYOUT).color().clone())
        .map_err(crate::error::invalid_buffer)
}
