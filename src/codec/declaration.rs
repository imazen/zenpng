//! Establish image-wide facts before mode selection and header emission.
use super::{EncodeDeclaration, PixelView, PngEncoder, PngError, StreamingMode};
use crate::error::{Result, invalid_buffer};
use whereat::at;
use zencodec::decode::RowMetadata;

pub(super) fn from_view(pixels: &PixelView<'_>) -> EncodeDeclaration {
    EncodeDeclaration::new(pixels.width(), pixels.height(), pixels.format().clone())
        .with_pixel_metadata(RowMetadata::from_view(pixels))
}

impl PngEncoder {
    pub(super) fn bind_declaration(&mut self, declaration: &EncodeDeclaration) -> Result<()> {
        let format = &declaration.pixel_format;
        declaration.validate_format().map_err(invalid_buffer)?;
        declaration
            .validate_exact_depth()
            .map_err(|err| at!(PngError::InvalidInput(alloc::format!("{err}"))))?;
        self.resolve_still(
            declaration.width,
            declaration.height,
            format,
            declaration.height != 0,
        )?;
        self.describe_stored_f32(format);
        if let Some(source) = &declaration.pixel_metadata {
            Self::bind_pixel_metadata(format, source, &mut self.config.config, &mut self.metadata)?;
        }
        self.bind_color(format)?;
        self.check_retained_color(Some(format.layout().channels() as u8))
    }

    pub(super) fn verify_depth(
        &self,
        decl: &EncodeDeclaration,
        rows: &PixelView<'_>,
    ) -> Result<()> {
        // A strip can have a finer or coarser local grid. Check both assertions
        // against active samples, including when only one of them was supplied.
        let local = rows
            .attached_claims()
            .depth
            .filter(|d| Some(*d) != decl.exact_depth);
        for depth in decl.exact_depth.into_iter().chain(local) {
            // Bound the scan even for a single very wide row.
            const TILE: u32 = 8192;
            let height = (TILE / rows.width().max(1)).max(1);
            for y in (0..rows.height()).step_by(height as usize) {
                for x in (0..rows.width()).step_by(TILE as usize) {
                    if let Some(stop) = &self.stop {
                        enough::Stop::check(stop).map_err(|e| at!(PngError::from(e)))?;
                    }
                    let tile = rows
                        .crop(zenpixels::PixelRect::new(
                            x,
                            y,
                            TILE.min(rows.width() - x),
                            height.min(rows.height() - y),
                        ))
                        .map_err(invalid_buffer)?;
                    if !depth
                        .holds_for(&tile)
                        .map_err(|err| at!(PngError::InvalidInput(alloc::format!("{err}"))))?
                    {
                        return Err(at!(PngError::InvalidInput(
                            "samples contradict exact depth".into()
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn validate_strip(&mut self, rows: &PixelView<'_>) -> Result<()> {
        let decl = self.declared.as_ref().expect("started with a declaration");
        self.verify_depth(decl, rows)?;
        let mut strip = RowMetadata::from_view(rows);
        // GamaChrm carries no values of its own. For a legacy format the
        // declaration already supplied both codes through the pixel format.
        if strip.origin == Some(zenpixels::ColorOrigin::gama_chrm())
            && decl
                .pixel_metadata
                .as_ref()
                .is_none_or(|m| m.origin.is_none())
            && matches!(
                Self::stored_color(&decl.pixel_format)?,
                super::StoredColor::Legacy { .. }
            )
        {
            strip.origin = None;
        }
        if strip.origin.is_none() && strip.hdr.is_empty() {
            return Ok(());
        }
        if let Some(image) = &decl.pixel_metadata {
            if strip
                .origin
                .as_ref()
                .is_none_or(|o| Some(o) == image.origin.as_ref())
                && (strip.hdr.is_empty() || strip.hdr == image.hdr)
            {
                return Ok(());
            }
        } else if let Some(StreamingMode::Buffered(state)) = &self.streaming
            && state.rows_pushed == 0
            && rows.height() <= decl.height
        {
            // Legacy buffered callers can still supply provenance on the first
            // nonempty strip. Never promote local sample claims to image facts.
            strip.claims = Default::default();
            let updated = decl.clone().with_pixel_metadata(strip);
            self.bind_declaration(&updated)?;
            self.declared = Some(updated);
            return Ok(());
        }
        Err(at!(PngError::InvalidInput(
            "strip provenance or HDR differs from the image declaration".into()
        )))
    }
}
