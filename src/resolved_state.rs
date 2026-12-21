//! Configuration-level identity for a fixed raster and encode job.
//!
//! Expert sweep cells use native default color and no gain map.

#[cfg(any(feature = "__expert", test))]
use core::hash::{Hash, Hasher};

#[cfg(any(feature = "__expert", test))]
use jxl_encoder::api::{EncoderStrategy, SectionedTrees};
#[cfg(any(feature = "__expert", test))]
use jxl_encoder::{LosslessConfig, LossyConfig, ProgressiveMode};
#[cfg(any(feature = "__expert", test))]
use zenpixels::ColorSpace;

/// Read the native config after effort, distance and tier resolution. The
/// encoder has setters but no getters for invisible-pixel policy, so callers
/// supply the same flag they passed to the native constructor.
#[cfg(any(feature = "__expert", test))]
pub(crate) enum ResolvedState<'a> {
    VarDct(&'a LossyConfig, bool),
    Modular(&'a LosslessConfig, bool),
}

#[cfg(any(feature = "__expert", test))]
impl ResolvedState<'_> {
    pub(crate) fn fingerprint(
        self,
        color: Option<&ColorSpace>,
        gain_map: Option<&[u8]>,
    ) -> Fingerprint {
        let mut hash = Fingerprint::new();
        match self {
            Self::VarDct(config, keep_invisible) => {
                hash.write_u8(1);
                hash.write_u32(float_bits(config.distance()));
                hash.write_u8(config.effort());
                hash.write_u8(config.mode() as u8);
                hash.strategy(config.strategy());
                gaborish(config).hash(&mut hash);
                hash.write_i8(config.epf_level());
                // Keep legacy sweep fingerprints independent of native enum order.
                match config.progressive() {
                    ProgressiveMode::Single => hash.write_u8(0),
                    ProgressiveMode::QuantizedAcFullAc => hash.write_u8(1),
                    ProgressiveMode::Quantized3Pass => hash.write_u8(2),
                    ProgressiveMode::Spectral => hash.write_u8(3),
                    ProgressiveMode::SalienceSpectral => hash.write_u8(4),
                    other => {
                        hash.write_u8(0xff);
                        hash.write(alloc::format!("{other:?}").as_bytes());
                        hash.write_u8(0xff);
                    }
                }
                config.noise().hash(&mut hash);
                hash.write_u8(config.faster_decoding());
                config.ans().hash(&mut hash);
                // A distance of zero disables lossy alpha and alpha squeeze.
                // Positive distances stay distinct across alpha bit depths.
                let alpha = config.alpha_distance().filter(|&distance| distance > 0.0);
                alpha.map(float_bits).hash(&mut hash);
                (alpha.is_some() && config.alpha_squeeze()).hash(&mut hash);
                keep_invisible.hash(&mut hash);
            }
            Self::Modular(config, keep_invisible) => {
                hash.write_u8(2);
                hash.write_u8(config.effort());
                hash.write_u8(config.mode() as u8);
                hash.strategy(config.strategy());
                config.modular_predictor().hash(&mut hash);
                let tier = config.faster_decoding();
                // The archival search can replace an automatic group size.
                let group = config
                    .modular_group_size()
                    .or((tier >= 2 && config.effort() <= 10).then_some(0));
                group.hash(&mut hash);
                hash.write_u8(tier);
                config.modular_palette_colors().hash(&mut hash);
                keep_invisible.hash(&mut hash);
                let ans = config.ans();
                ans.hash(&mut hash);

                let trees = config.sectioned_trees();
                hash.write_u8(trees as u8);
                // A consumer can enable jxl-encoder/parallel independently.
                // Auto can then switch to local trees at low effort.
                let parallel_auto = trees == SectionedTrees::Auto
                    && config.effort() <= 7
                    && config.threads() != 1
                    && ans
                    && config.resolved_profile().tree_learning;
                parallel_auto.hash(&mut hash);
            }
        }
        color.hash(&mut hash);
        gain_map.hash(&mut hash);
        hash
    }
}

/// Gaborish is suppressed at tier 4 and at small VarDCT distances.
pub(crate) fn gaborish(config: &jxl_encoder::LossyConfig) -> Option<bool> {
    (config.effective_distance() > 0.5 && config.faster_decoding() < 4).then(|| config.gaborish())
}

pub(crate) fn float_bits(value: f32) -> u32 {
    if value == 0.0 { 0 } else { value.to_bits() }
}

#[cfg(any(feature = "__expert", test))]
pub(crate) struct Fingerprint(u64);

#[cfg(any(feature = "__expert", test))]
impl Fingerprint {
    pub(crate) fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn strategy(&mut self, strategy: &EncoderStrategy) {
        match strategy {
            EncoderStrategy::Libjxl => self.write_u8(0),
            EncoderStrategy::LeanFaster => self.write_u8(1),
            EncoderStrategy::Zenjxl => self.write_u8(2),
            EncoderStrategy::Aggressive => self.write_u8(3),
            EncoderStrategy::Custom(custom) => {
                self.write_u8(4);
                self.write(alloc::format!("{custom:?}").as_bytes());
                // Debug text is UTF-8. Delimit it before subsequent fields.
                self.write_u8(0xff);
            }
            other => {
                self.write_u8(5);
                self.write(alloc::format!("{other:?}").as_bytes());
                self.write_u8(0xff);
            }
        }
    }
}

#[cfg(any(feature = "__expert", test))]
impl Hasher for Fingerprint {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }

    fn write_u16(&mut self, value: u16) {
        self.write(&value.to_le_bytes());
    }

    fn write_u32(&mut self, value: u32) {
        self.write(&value.to_le_bytes());
    }

    fn write_u64(&mut self, value: u64) {
        self.write(&value.to_le_bytes());
    }

    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }

    fn write_i16(&mut self, value: i16) {
        self.write(&value.to_le_bytes());
    }

    fn write_i32(&mut self, value: i32) {
        self.write(&value.to_le_bytes());
    }

    fn write_i64(&mut self, value: i64) {
        self.write(&value.to_le_bytes());
    }

    fn write_isize(&mut self, value: isize) {
        self.write_i64(value as i64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modular_group_normalization_respects_archival_trials() {
        let digest = |config: &LosslessConfig| {
            ResolvedState::Modular(config, true)
                .fingerprint(None, None)
                .finish()
        };
        let automatic = LosslessConfig::new().with_faster_decoding(2);
        let pinned = automatic.clone().with_modular_group_size(Some(0));
        assert_eq!(digest(&automatic), digest(&pinned));
        assert_ne!(
            digest(&automatic.with_effort(11)),
            digest(&pinned.with_effort(11)),
        );
    }

    #[test]
    fn modular_tree_policy_keeps_only_the_byte_relevant_thread_distinction() {
        let digest = |config: &LosslessConfig| {
            ResolvedState::Modular(config, true)
                .fingerprint(None, None)
                .finish()
        };
        let ambient = LosslessConfig::new().with_effort(7);
        let serial = ambient.clone().with_threads(1);
        assert_ne!(digest(&ambient), digest(&serial));
        // Both explicit policies are thread-invariant and can produce
        // different bytes from one another.
        let global = ambient.clone().with_sectioned_trees(SectionedTrees::Off);
        let local = ambient.clone().with_sectioned_trees(SectionedTrees::On);
        assert_ne!(digest(&global), digest(&local));
        assert_eq!(digest(&local), digest(&local.clone().with_threads(1)));
        let high = ambient.with_effort(9);
        assert_eq!(digest(&high), digest(&high.clone().with_threads(1)));
    }
}
