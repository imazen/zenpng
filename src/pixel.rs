//! PNG's defaults at the pixel interchange boundary.

use whereat::{At, at};
use zenpixels::{
    AlphaMode, ColorSpace, PixelElement, PixelFormat, PixelView, PixelViewMut, SampleLayout,
    SampleType,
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

static RGB8_SRGB: PixelFormat = PixelFormat::RGB8_SRGB;
static RGBA8_SRGB: PixelFormat = PixelFormat::RGBA8_SRGB;
static RGBX8_SRGB: PixelFormat = PixelFormat::RGBX8_SRGB;
static BGR8_SRGB: PixelFormat = default_spec(SampleLayout::BGR8);
static BGRA8_SRGB: PixelFormat = PixelFormat::BGRA8_SRGB;
static BGRX8_SRGB: PixelFormat = PixelFormat::BGRX8_SRGB;
static GRAY8_SRGB: PixelFormat = PixelFormat::GRAY8_SRGB;
static GRAYA8_SRGB: PixelFormat = default_spec(SampleLayout::GRAYA8);
static RGB16_SRGB: PixelFormat = PixelFormat::RGB16_SRGB;
static RGBA16_SRGB: PixelFormat = PixelFormat::RGBA16_SRGB;
static GRAY16_SRGB: PixelFormat = PixelFormat::GRAY16_SRGB;
static GRAYA16_SRGB: PixelFormat = default_spec(SampleLayout::GRAYA16);
static RGBF32_LINEAR: PixelFormat = PixelFormat::RGBF32_LINEAR;
static RGBAF32_LINEAR: PixelFormat = PixelFormat::RGBAF32_LINEAR;
static GRAYF32_LINEAR: PixelFormat = PixelFormat::GRAYF32_LINEAR;
static GRAYAF32_LINEAR: PixelFormat = default_spec(SampleLayout::GRAYAF32);

pub(crate) fn default_spec_ref(layout: SampleLayout) -> &'static PixelFormat {
    match layout {
        SampleLayout::RGB8 => &RGB8_SRGB,
        SampleLayout::RGBA8 => &RGBA8_SRGB,
        SampleLayout::RGBX8 => &RGBX8_SRGB,
        SampleLayout::BGR8 => &BGR8_SRGB,
        SampleLayout::BGRA8 => &BGRA8_SRGB,
        SampleLayout::BGRX8 => &BGRX8_SRGB,
        SampleLayout::GRAY8 => &GRAY8_SRGB,
        SampleLayout::GRAYA8 => &GRAYA8_SRGB,
        SampleLayout::RGB16 => &RGB16_SRGB,
        SampleLayout::RGBA16 => &RGBA16_SRGB,
        SampleLayout::GRAY16 => &GRAY16_SRGB,
        SampleLayout::GRAYA16 => &GRAYA16_SRGB,
        SampleLayout::RGBF32 => &RGBF32_LINEAR,
        SampleLayout::RGBAF32 => &RGBAF32_LINEAR,
        SampleLayout::GRAYF32 => &GRAYF32_LINEAR,
        SampleLayout::GRAYAF32 => &GRAYAF32_LINEAR,
        _ => &RGBA8_SRGB,
    }
}

pub(crate) fn view_from_imgref<P: PixelElement>(
    image: imgref::ImgRef<'_, P>,
) -> Result<PixelView<'_>, At<PngError>> {
    let width =
        u32::try_from(image.width()).map_err(|e| at!(PngError::InvalidBuffer(e.to_string())))?;
    let height =
        u32::try_from(image.height()).map_err(|e| at!(PngError::InvalidBuffer(e.to_string())))?;
    let stride = image
        .stride()
        .checked_mul(core::mem::size_of::<P>())
        .ok_or_else(|| {
            at!(PngError::InvalidBuffer(
                "image stride overflows bytes".into()
            ))
        })?;
    PixelView::new(
        bytemuck::cast_slice(image.buf()),
        width,
        height,
        stride,
        default_spec_ref(P::LAYOUT),
    )
    .map_err(|e| at!(PngError::InvalidBuffer(e.to_string())))
}

pub(crate) fn view_from_imgref_mut<P: PixelElement>(
    image: imgref::ImgRefMut<'_, P>,
) -> Result<PixelViewMut<'_>, At<PngError>> {
    let width =
        u32::try_from(image.width()).map_err(|e| at!(PngError::InvalidBuffer(e.to_string())))?;
    let height =
        u32::try_from(image.height()).map_err(|e| at!(PngError::InvalidBuffer(e.to_string())))?;
    let stride = image
        .stride()
        .checked_mul(core::mem::size_of::<P>())
        .ok_or_else(|| {
            at!(PngError::InvalidBuffer(
                "image stride overflows bytes".into()
            ))
        })?;
    PixelViewMut::new(
        bytemuck::cast_slice_mut(image.into_buf()),
        width,
        height,
        stride,
        default_spec_ref(P::LAYOUT),
    )
    .map_err(|e| at!(PngError::InvalidBuffer(e.to_string())))
}
