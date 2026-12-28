//! Native Turso vectors for the collection's normalized prefix.
use crate::provider::valid_embedding;
use crate::vector::validate_embedding_prefix;
use anyhow::{bail, ensure, Result};
use turso_core::vector::{
    operations::{distance_cos::vector_distance_cos, serialize::vector_serialize},
    vector_types::{Vector, VectorType},
};
use turso_core::Value;

/// The document profile quantizes an already normalized MRL projection.
/// The second f32 norm in `encode` can change which fixed bin a value occupies.
pub(crate) fn encode_document(mut values: Vec<f32>, dims: usize, quant: &str) -> Result<Vec<u8>> {
    if quant == "int8" {
        let norm = validate_embedding_prefix(&values, dims)?;
        values.truncate(dims);
        for v in &mut values {
            *v /= norm;
        }
    }
    encode(&values, dims, quant)
}

pub(crate) fn encode(values: &[f32], dims: usize, quant: &str) -> Result<Vec<u8>> {
    let norm = validate_embedding_prefix(values, dims)?;
    let normalized = values[..dims].iter().map(|x| x / norm);
    match quant {
        "f32" => Ok(normalized.flat_map(f32::to_le_bytes).collect()),
        "int8" => {
            // Fixed bins across the collection. Turso Float8 represents a signed
            // value as q - 128, so bias the quantized byte as we produce it.
            let step = f64::from(2.0f32 / 255.0);
            let bytes: Vec<_> = normalized
                .map(|v| ((f64::from(v) + 1.) / step - 128.) as i8 as u8 ^ 0x80)
                .collect();
            ensure!(bytes.iter().any(|&v| v != 128), "zero int8 vector");
            let vector = Vector::from_f8(dims, bytes, 1., -128.)?;
            let Value::Blob(blob) = vector_serialize(vector)? else {
                bail!("Turso did not serialize a vector blob");
            };
            Ok(blob)
        }
        _ => bail!("unsupported vector quantization {quant}"),
    }
}

// Turso validates its wire format. Keen checks the collection's profile.
pub(crate) fn decode<'a>(stored: &'a [u8], dims: usize, quant: &str) -> Result<Vector<'a>> {
    let mut vector = Vector::from_slice(stored)?;
    ensure!(
        vector.dims == dims && (1..=crate::schema::MAX_STORAGE_DIMS).contains(&dims),
        "invalid vector dimensions"
    );
    match (quant, vector.vector_type) {
        ("f32", VectorType::Float32Dense) => {
            ensure!(stored.len() == vector.bin_len(), "expected raw f32 bytes");
            // as_f32_slice requires aligned memory, even for borrowed rows.
            if !stored.as_ptr().cast::<f32>().is_aligned() {
                vector = Vector::from_slice_owned(stored)?;
                ensure!(
                    vector.bin_data().as_ptr().cast::<f32>().is_aligned(),
                    "unaligned f32 allocation"
                );
            }
            ensure!(valid_embedding(vector.as_f32_slice()), "invalid f32 vector norm");
        }
        ("int8", VectorType::Float8) => {
            let (bytes, alpha, shift) = vector.as_f8_data();
            ensure!(
                alpha == 1. && shift == -128.,
                "invalid int8 vector scale or shift"
            );
            ensure!(bytes.iter().any(|&v| v != 128), "zero int8 vector");
        }
        _ => bail!("vector type does not match {quant}"),
    }
    Ok(vector)
}

/// Validate the query once so query errors cannot be attributed to stored rows.
pub(crate) fn scorer<'a>(
    encoded: &'a [u8],
    dims: usize,
    quant: &'a str,
) -> Result<impl Fn(&[u8]) -> Result<f32> + 'a> {
    let query = decode(encoded, dims, quant)?;
    Ok(move |stored: &[u8]| {
        let score = vector_distance_cos(&decode(stored, dims, quant)?, &query)? as f32;
        ensure!(score.is_finite(), "invalid cosine distance");
        Ok(score)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::f32_blob;

    #[test]
    fn document_projection_keeps_fixed_bin_boundaries() -> Result<()> {
        let blob = encode_document(vec![329., 781., 1.], 2, "int8")?;
        assert_eq!(decode(&blob, 2, "int8")?.as_f8_data().0, [176, 245]);
        let mut wide = vec![0.9; 8192];
        wide[8191] = 0.958379;
        let blob = encode_document(wide, 8192, "int8")?;
        assert_eq!(decode(&blob, 8192, "int8")?.as_f8_data().0[8191], 129);
        Ok(())
    }

    #[test]
    fn float8_cosine_uses_signed_values() -> Result<()> {
        let opposite = encode(&[-1., 0., 0.], 3, "int8")?;
        let query = encode(&[1., 0., 0.], 3, "int8")?;
        assert_eq!(scorer(&query, 3, "int8")?(&query)?, 0.);
        assert_eq!(scorer(&query, 3, "int8")?(&opposite)?, 2.);
        Ok(())
    }

    #[test]
    fn normalizes_only_the_requested_prefix_and_uses_fixed_bins() -> Result<()> {
        let input = [3., -4., 0., 100.];
        assert_eq!(encode(&input, 3, "f32")?, f32_blob(&[0.6, -0.8, 0.]));
        let blob = encode(&input, 3, "int8")?;
        assert_eq!(
            decode(&blob, 3, "int8")?.as_f8_data(),
            (&[203, 26, 128][..], 1., -128.)
        );
        for (value, expected) in [(1., 254), (-1., 0)] {
            let blob = encode(&[value], 1, "int8")?;
            assert_eq!(decode(&blob, 1, "int8")?.as_f8_data().0, [expected]);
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
        assert_eq!(decode(slice, 3, "f32")?.bin_data(), raw);
        assert!(scorer(slice, 3, "f32")?(slice)?.abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn rejects_invalid_prefix_and_damaged_rows() -> Result<()> {
        for quant in ["int8", "f32"] {
            assert!(encode(&[0., 0., 1.], 2, quant).is_err());
            assert!(encode(&[1.], 2, quant).is_err());
            assert!(encode(&[f32::NAN], 1, quant).is_err());
            assert!(decode(&[], usize::MAX, quant).is_err());
            assert!(decode(&[], 0, quant).is_err());
            let blob = encode(&[1., 0.], 2, quant)?;
            let distance = scorer(&blob, 2, quant)?;
            for len in 0..blob.len() {
                assert!(distance(&blob[..len]).is_err());
            }
            assert!(decode(&blob, 3, quant).is_err());
        }
        let query = encode(&[1.], 1, "f32")?;
        let distance = scorer(&query, 1, "f32")?;
        for value in [0., f32::NAN, f32::INFINITY, f32::MAX] {
            let bytes = value.to_le_bytes();
            assert!(decode(&bytes, 1, "f32").is_err());
            assert!(distance(&bytes).is_err());
        }
        assert!(decode(&[0], 1, "int8").is_err());
        let mut blob = encode(&[1.], 1, "int8")?;
        blob[0] = 128;
        assert!(decode(&blob, 1, "int8").is_err());
        blob[0] = 129;
        blob[4..8].copy_from_slice(&2f32.to_le_bytes());
        assert!(decode(&blob, 1, "int8").is_err());
        Ok(())
    }
}
