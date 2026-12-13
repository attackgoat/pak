use {
    super::{Animation, Interpolation, Outputs, Transform},
    anyhow::{Result, ensure},
    glam::{Quat, Vec3},
    std::collections::BTreeSet,
};

/// Regular rows ordered by target name. The final pose is separate, even
/// when the duration falls exactly on the sampling grid.
pub struct UniformAnimation {
    pub first_millis: u32,
    pub duration_millis: u32,
    pub targets: Box<[String]>,
    pub samples: Box<[Transform]>,
    pub endpoint: Box<[Transform]>,
}

impl Animation {
    /// Sample the imported channels using the same clock as the animation baker.
    pub fn uniform(&self, interval_millis: u32) -> Result<UniformAnimation> {
        self.uniform_bounded(interval_millis, usize::MAX, usize::MAX)
    }

    pub(super) fn uniform_bounded(
        &self,
        interval_millis: u32,
        max_rows: usize,
        max_transforms: usize,
    ) -> Result<UniformAnimation> {
        ensure!(interval_millis != 0, "zero animation interval");
        let mut first = u32::MAX;
        let mut last = 0;
        let mut names = BTreeSet::new();
        for channel in &self.channels {
            let inputs = channel.inputs();
            ensure!(
                !inputs.is_empty()
                    && inputs.windows(2).all(|pair| pair[0] < pair[1])
                    && inputs.len() == channel.outputs().len()
                    && channel.interpolation() != Interpolation::CubicSpline,
                "invalid or unsupported channel for {}",
                channel.target()
            );
            let valid = match channel.outputs() {
                Outputs::Rotations(values) => {
                    values.iter().all(|&q| Quat::from_array(q).is_normalized())
                }
                Outputs::Translations(values) | Outputs::Scales(values) => {
                    values.iter().all(|&v| Vec3::from_array(v).is_finite())
                }
            };
            ensure!(valid, "invalid animation key for {}", channel.target());
            first = first.min(inputs[0]);
            last = last.max(inputs[inputs.len() - 1]);
            names.insert(channel.target());
        }
        ensure!(!names.is_empty(), "empty animation");
        let targets: Box<[_]> = names.into_iter().map(str::to_owned).collect();
        let duration_millis = last - first;
        let count = duration_millis.div_ceil(interval_millis).max(1) as usize;
        let len = count
            .checked_mul(targets.len())
            .filter(|&n| {
                count <= max_rows
                    && n <= max_transforms
                    && n <= crate::MAX_STORED_PAYLOAD_BYTES as usize / size_of::<Transform>()
            })
            .ok_or_else(|| anyhow::anyhow!("animation sample table too large"))?;
        let mut samples = vec![Transform::default(); len];
        let mut endpoint = vec![Transform::default(); targets.len()];

        for channel in &self.channels {
            let slot = targets
                .binary_search_by(|name| name.as_str().cmp(channel.target()))
                .unwrap();
            let inputs = channel.inputs();
            let write = |sample: &mut Transform, input: u32| {
                let (a, b) = match inputs.binary_search(&input) {
                    Ok(i) => (i, i),
                    // Preserve interpolation across the repeat seam before a delayed first key.
                    Err(0) => (inputs.len() - 1, 0),
                    Err(i) if i == inputs.len() => (i - 1, i - 1),
                    Err(i) => (i - 1, i),
                };
                let weight = if a == b || channel.interpolation() == Interpolation::Step {
                    0.0
                } else if a > b {
                    input as f32 / inputs[b] as f32
                } else {
                    (input - inputs[a]) as f32 / (inputs[b] - inputs[a]) as f32
                };
                let vector = |v: &[[f32; 3]]| {
                    if weight == 0.0 {
                        v[a]
                    } else {
                        Vec3::from_array(v[a])
                            .lerp(Vec3::from_array(v[b]), weight)
                            .to_array()
                    }
                };
                match channel.outputs() {
                    Outputs::Rotations(v) => {
                        sample.rotation = if weight == 0.0 {
                            v[a]
                        } else {
                            Quat::from_array(v[a])
                                .slerp(Quat::from_array(v[b]), weight)
                                .to_array()
                        };
                    }
                    Outputs::Translations(v) => sample.translation = vector(v),
                    Outputs::Scales(v) => sample.scale = vector(v),
                }
            };
            for (i, row) in samples.chunks_exact_mut(targets.len()).enumerate() {
                write(&mut row[slot], first + i as u32 * interval_millis);
            }
            write(&mut endpoint[slot], *inputs.last().unwrap());
        }
        ensure!(
            samples.iter().chain(&endpoint).all(Transform::is_valid),
            "invalid animation transform"
        );
        Ok(UniformAnimation {
            first_millis: first,
            duration_millis,
            targets,
            samples: samples.into_boxed_slice(),
            endpoint: endpoint.into_boxed_slice(),
        })
    }
}
