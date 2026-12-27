use super::*;

struct Rng(u64);
impl Rng {
    fn next_f32(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((self.0 >> 33) as u32) as f32 / u32::MAX as f32
    }
    fn vector(&mut self, dim: usize) -> Vec<f32> {
        (0..dim).map(|_| self.next_f32()).collect()
    }
}

/// Port of `test_lsg_build_ut.cpp::test_avg`: sampling can only make the
/// top-k mean larger than the exhaustive ground truth.
#[test]
fn avg_is_at_least_the_exhaustive_topk_mean() {
    let dim = 128;
    let n = 128;
    let mut rng = Rng(0);
    let vectors: Vec<Vec<f32>> = (0..n).map(|_| rng.vector(dim)).collect();
    let config = LsgConfig {
        sample_ratio: 0.1,
        ls_k: 10,
        alpha: 1.0,
    };
    let lsg = LsgIndex::build(&vectors, Metric::L2, config);
    for i in 0..n {
        let mut all: Vec<f32> = vectors
            .iter()
            .map(|v| distance(&vectors[i], v, Metric::L2))
            .collect();
        all.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let gt: f32 = all.iter().take(config.ls_k).sum::<f32>() / config.ls_k as f32;
        assert!(
            lsg.avg()[i] >= gt - 1e-3,
            "row {i}: avg {} < gt {gt}",
            lsg.avg()[i]
        );
    }
}

#[test]
fn config_parses_the_reference_format() {
    let c = LsgConfig::parse("sample_raito=0.25,ls_k=7,alpha=0.5").unwrap();
    assert_eq!(
        c,
        LsgConfig {
            sample_ratio: 0.25,
            ls_k: 7,
            alpha: 0.5
        }
    );
    // The pre-alignment spelling is still accepted, so a statement written
    // against an older build keeps working.
    assert_eq!(
        LsgConfig::parse("sample_ratio=0.25,ls_k=7,alpha=0.5"),
        Some(c)
    );
    assert_eq!(LsgConfig::parse("bogus=1"), None);
    // `LSGConfig::ToString`'s exact text: misspelt key, spaces around `=`.
    assert_eq!(c.to_string(), "sample_raito = 0.25, ls_k = 7, alpha = 0.5");
    // The reference prints a whole alpha without a decimal point.
    assert_eq!(
        LsgConfig::default().to_string(),
        "sample_raito = 0.01, ls_k = 10, alpha = 1"
    );
}

#[test]
fn adjustment_divides_by_the_scaling_factor() {
    let lsg = LsgIndex {
        avg: vec![4.0, 9.0],
        alpha: 1.0,
        metric: Metric::L2,
    };
    // sqrt(4*9) = 6.
    assert!((lsg.adjust(12.0, 0, 1) - 2.0).abs() < 1e-6);
    assert_eq!(lsg.adjust(1.0, 0, 9), 1.0);
}
