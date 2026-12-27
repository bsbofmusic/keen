//! Preserve sqlite-vec's normalized f32 and signed int8 values in Turso vectors.
use crate::provider::valid_embedding;
use crate::vector::{f32_blob, truncate_normalized, validate_embedding_prefix};
use anyhow::{bail, ensure, Context, Result};
use turso_core::vector::{
    operations::{distance_cos::vector_distance_cos, serialize::vector_serialize},
    vector_types::{Vector, VectorType},
};
use turso_core::Value;

pub(crate) fn encode(values: &[f32], dims: usize, quant: &str) -> Result<Vec<u8>> {
    validate_embedding_prefix(values, dims)?;
    let prefix = truncate_normalized(values, dims);
    match quant {
        "f32" => Ok(f32_blob(&prefix)),
        "int8" => {
            // sqlite-vec 0.1.9 stores the step in f32 but evaluates in double,
            // then clamps and truncates toward zero (Rust's saturating cast).
            let step = f64::from(2.0f32 / 255.0);
            let raw: Vec<_> = prefix
                .into_iter()
                .map(|v| ((f64::from(v) + 1.) / step - 128.) as i8 as u8)
                .collect();
            pack(&raw, dims, quant)
        }
        _ => bail!("unsupported vector quantization {quant}"),
    }
}

pub(crate) fn pack(raw: &[u8], dims: usize, quant: &str) -> Result<Vec<u8>> {
    if quant == "f32" {
        // Turso dense f32 is already the legacy little-endian blob.
        return unpack(raw, dims, quant);
    }
    ensure!(quant == "int8", "unsupported vector quantization {quant}");
    ensure!(
        raw.len() == dims && raw.iter().any(|&v| v != 0),
        "invalid int8 vector"
    );
    // Float8 stores unsigned q with value alpha*q + shift. Flip the sign bit
    // to bias by 128, preserving every signed value without requantization.
    let bytes = raw.iter().map(|v| v ^ 0x80).collect();
    let vector = Vector::from_f8(dims, bytes, 1., -128.)?;
    let Value::Blob(blob) = vector_serialize(vector)? else {
        bail!("Turso did not serialize a vector blob");
    };
    Ok(blob)
}

// Turso's as_f32_slice asserts alignment even for borrowed database bytes.
// Copy only on the unaligned path and check the allocation before use.
fn dense(bytes: &[u8], dims: usize) -> Result<Vector<'_>> {
    ensure!(
        dims > 0 && dims.checked_mul(4) == Some(bytes.len()),
        "invalid f32 vector length"
    );
    let vector = if bytes.as_ptr().cast::<f32>().is_aligned() {
        Vector::from_slice(bytes)?
    } else {
        Vector::from_slice_owned(bytes)?
    };
    ensure!(
        vector.bin_data().as_ptr().cast::<f32>().is_aligned(),
        "unaligned f32 allocation"
    );
    Ok(vector)
}

fn decode<'a>(stored: &'a [u8], dims: usize, quant: &str) -> Result<Vector<'a>> {
    match quant {
        "f32" => {
            let vector = dense(stored, dims)?;
            ensure!(valid_embedding(vector.as_f32_slice()), "invalid f32 vector norm");
            Ok(vector)
        }
        "int8" => {
            ensure!(
                dims > 0
                    && dims <= crate::schema::MAX_STORAGE_DIMS
                    && stored.len() == dims.next_multiple_of(4) + 11
                    && stored.last() == Some(&4),
                "invalid int8 vector length"
            );
            let vector = Vector::from_slice(stored)?;
            ensure!(
                vector.vector_type == VectorType::Float8 && vector.dims == dims,
                "invalid int8 vector shape"
            );
            let (bytes, alpha, shift) = vector.as_f8_data();
            ensure!(
                alpha == 1. && shift == -128.,
                "invalid int8 vector scale or shift"
            );
            ensure!(bytes.iter().any(|&v| v != 128), "zero int8 vector");
            Ok(vector)
        }
        _ => bail!("unsupported vector quantization {quant}"),
    }
}

pub(crate) fn unpack(stored: &[u8], dims: usize, quant: &str) -> Result<Vec<u8>> {
    let vector = decode(stored, dims, quant)?;
    if vector.vector_type == VectorType::Float8 {
        Ok(vector.as_f8_data().0.iter().map(|v| v ^ 0x80).collect())
    } else {
        Ok(vector.bin_eject()?)
    }
}

/// The query is encoded once before scanning. Validate each row in place.
pub(crate) fn distance(stored: &[u8], query: &Vector<'_>, dims: usize, quant: &str) -> Result<f32> {
    let row = decode(stored, dims, quant)?;
    ensure!(
        query.vector_type == row.vector_type && query.dims == dims,
        "invalid query vector shape"
    );
    let bytes = query
        .owned
        .as_deref()
        .or(query.refer)
        .context("missing query vector data")?;
    ensure!(bytes.len() == row.bin_len(), "invalid query vector length");
    let aligned;
    let query = if query.vector_type == VectorType::Float32Dense && !bytes.as_ptr().cast::<f32>().is_aligned()
    {
        aligned = dense(bytes, dims)?;
        &aligned
    } else {
        query
    };
    let score = vector_distance_cos(&row, query)? as f32;
    ensure!(score.is_finite(), "invalid cosine distance");
    Ok(score)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_bytes_survive_float8_and_cosine() -> Result<()> {
        let raw: Vec<u8> = (0..=255).collect();
        let blob = pack(&raw, 256, "int8")?;
        let query = Vector::from_slice(&blob)?;
        let (bytes, alpha, shift) = query.as_f8_data();
        assert_eq!((alpha, shift), (1., -128.));
        assert_eq!([bytes[0], bytes[127], bytes[128], bytes[255]], [128, 255, 0, 127]);
        assert_eq!(unpack(&blob, 256, "int8")?, raw);
        assert_eq!(distance(&blob, &query, 256, "int8")?, 0.);
        let opposite = pack(&[255, 2, 0], 3, "int8")?;
        let query = Vector::from_vec(pack(&[1, 254, 0], 3, "int8")?)?;
        assert_eq!(distance(&opposite, &query, 3, "int8")?, 2.);
        Ok(())
    }

    #[test]
    fn normalizes_only_prefix_with_sqlite_vec_rounding() -> Result<()> {
        let input = [3., -4., 0., 100.];
        assert_eq!(encode(&input, 3, "f32")?, f32_blob(&[0.6, -0.8, 0.]));
        assert_eq!(unpack(&encode(&input, 3, "int8")?, 3, "int8")?, [75, 154, 0]);
        for (value, expected) in [(1., 126), (-1., 128)] {
            assert_eq!(unpack(&encode(&[value], 1, "int8")?, 1, "int8")?, [expected]);
        }
        Ok(())
    }

    #[test]
    fn unaligned_f32_keeps_exact_bits_and_scores() -> Result<()> {
        let raw = f32_blob(&[-0., 2.5, -3.]);
        let mut buf = vec![0; raw.len() + 4];
        let offset = buf.as_ptr().align_offset(align_of::<f32>()) + 1;
        let slice = &mut buf[offset..][..raw.len()];
        slice.copy_from_slice(&raw);
        assert_eq!(pack(slice, 3, "f32")?, raw);
        assert_eq!(unpack(slice, 3, "f32")?, raw);
        let query = Vector::from_slice(slice)?;
        assert!(distance(slice, &query, 3, "f32")?.abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn rejects_invalid_prefix_and_damaged_rows() -> Result<()> {
        for quant in ["int8", "f32"] {
            assert!(encode(&[0., 0., 1.], 2, quant).is_err());
            assert!(encode(&[1.], 2, quant).is_err());
            assert!(encode(&[f32::NAN], 1, quant).is_err());
            assert!(pack(&[], usize::MAX, quant).is_err());
            assert!(pack(&[], 0, quant).is_err());
            let blob = encode(&[1., 0.], 2, quant)?;
            let query = Vector::from_slice(&blob)?;
            for len in 0..blob.len() {
                assert!(distance(&blob[..len], &query, 2, quant).is_err());
            }
            assert!(unpack(&blob, 3, quant).is_err());
        }
        let query = Vector::from_vec(encode(&[1.], 1, "f32")?)?;
        for value in [0., f32::NAN, f32::INFINITY, f32::MAX] {
            let bytes = value.to_le_bytes();
            assert!(pack(&bytes, 1, "f32").is_err());
            assert!(distance(&bytes, &query, 1, "f32").is_err());
        }
        assert!(pack(&[0], 1, "int8").is_err());
        let mut blob = pack(&[1], 1, "int8")?;
        blob[0] = 128;
        assert!(unpack(&blob, 1, "int8").is_err());
        blob[0] = 129;
        blob[4..8].copy_from_slice(&2f32.to_le_bytes());
        assert!(unpack(&blob, 1, "int8").is_err());
        Ok(())
    }
}
