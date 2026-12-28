//! PNG chunk writing helpers.

use alloc::string::ToString;
use alloc::vec::Vec;
use whereat::at;
use zenflate::crc32;

use crate::error::PngError;

/// Write a PNG chunk (length + type + data + CRC) to the output buffer.
///
/// Validates that `data.len() <= u32::MAX` and reserves space fallibly.
pub(crate) fn write_chunk(
    out: &mut Vec<u8>,
    chunk_type: &[u8; 4],
    data: &[u8],
) -> crate::error::Result<()> {
    let len = u32::try_from(data.len()).map_err(|_| {
        at!(PngError::InvalidInput(
            "PNG chunk payload exceeds 4 GiB length limit".to_string()
        ))
    })?;
    let total = data
        .len()
        .checked_add(12)
        .ok_or_else(|| at!(PngError::OutOfMemory("PNG chunk size overflow".to_string())))?;
    out.try_reserve(total)
        .map_err(|e| at!(PngError::OutOfMemory(e.to_string())))?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let crc = crc32(crc32(0, chunk_type), data);
    out.extend_from_slice(&crc.to_be_bytes());
    Ok(())
}
