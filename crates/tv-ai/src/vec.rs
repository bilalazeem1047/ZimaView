//! Small vector helpers: unit length, 8-bit packing, dot products.

/// Scales `v` to unit length (left as is when it is all zeros).
pub fn normalize(v: &mut [f32]) {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        v.iter_mut().for_each(|x| *x /= n);
    }
}

/// A unit vector as signed bytes (x * 127): a quarter of the size, and
/// rankings by dot product stay the same to within a hair.
pub fn to_i8(v: &[f32]) -> Vec<i8> {
    v.iter().map(|x| (x * 127.0).round().clamp(-127.0, 127.0) as i8).collect()
}

pub fn i8_bytes(v: &[i8]) -> Vec<u8> {
    v.iter().map(|&x| x as u8).collect()
}

pub fn bytes_i8(b: &[u8]) -> Vec<i8> {
    b.iter().map(|&x| x as i8).collect()
}

pub fn f32_bytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

pub fn bytes_f32(b: &[u8]) -> Vec<f32> {
    b.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

/// Dot product of a unit query with a packed unit vector: cosine similarity.
pub fn dot_i8(q: &[f32], v: &[i8]) -> f32 {
    q.iter().zip(v).map(|(a, &b)| a * b as f32).sum::<f32>() / 127.0
}

pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packing_keeps_cosines() {
        let mut a: Vec<f32> = (0..512).map(|i| ((i * 37 % 101) as f32 - 50.0) / 50.0).collect();
        let mut b: Vec<f32> = (0..512).map(|i| ((i * 53 % 97) as f32 - 48.0) / 48.0).collect();
        normalize(&mut a);
        normalize(&mut b);
        let exact = dot(&a, &b);
        let packed = dot_i8(&a, &bytes_i8(&i8_bytes(&to_i8(&b))));
        assert!((exact - packed).abs() < 0.01, "{exact} vs {packed}");
        assert!((dot(&a, &a) - 1.0).abs() < 1e-5);
        assert_eq!(bytes_f32(&f32_bytes(&a)), a);
    }
}
