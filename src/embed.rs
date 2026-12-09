pub type Vector = [f32; 512];

pub fn embed(text: &str) -> Vector {
    let lowercase = text.to_lowercase();
    let words: Vec<_> = lowercase
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let mut vector = [0.0; 512];
    let features = words.iter().map(|word| word.to_string()).chain(
        words
            .windows(2)
            .map(|pair| format!("{} {}", pair[0], pair[1])),
    );
    for feature in features {
        let mut hash = 0xcbf29ce484222325_u64;
        for byte in feature.bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
        vector[(hash & 511) as usize] += if hash & 512 == 0 { 1.0 } else { -1.0 };
    }
    let norm = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
    if norm > 0.0 {
        for value in &mut vector {
            *value /= norm;
        }
    }
    vector
}

pub fn cosine(left: &Vector, right: &Vector) -> f32 {
    left.iter().zip(right).map(|(a, b)| a * b).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalised_identical_and_unrelated_text() {
        let vector = embed("Hello, world! Hello.");
        assert!((cosine(&vector, &vector) - 1.0).abs() < 1e-6);
        assert!((cosine(&vector, &embed("hello world hello")) - 1.0).abs() < 1e-6);
        assert!(cosine(&vector, &embed("quantum banana telescope")).abs() < 0.3);
        assert_eq!(embed(""), [0.0; 512]);
    }
}
