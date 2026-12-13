use {
    super::{Animation, Channel, Interpolation, Outputs, Transform},
    acl_codec::{CompressedTracks, MAX_TRACKS},
    anyhow::{Result, ensure},
    serde::{Deserialize, Deserializer, Serialize, de::Error as _},
    std::io,
};

#[cfg(feature = "bake")]
use acl_codec::{MAX_ROWS, MAX_TRANSFORMS, Track};

const INTERVAL_MS: u32 = 8;
const RATE: f32 = 1000.0 / INTERVAL_MS as f32;
const RECIPE: u32 = 1;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum AnimationFormat {
    /// ACL 2.2 uniformly sampled local VQV tracks, metres, 125 Hz.
    Acl,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
enum Property {
    Rotation,
    Translation,
    Scale,
}

#[derive(Deserialize, Serialize)]
struct ChannelInfo {
    slot: u32,
    property: Property,
    interpolation: Interpolation,
}

#[derive(Deserialize, Serialize)]
struct Clip {
    format: AnimationFormat,
    recipe: u32,
    hierarchy_hash: [u8; 32],
    first: u32,
    duration: u32,
    #[serde(deserialize_with = "read_targets")]
    targets: Box<[String]>,
    channels: Box<[ChannelInfo]>,
    endpoint: Box<[Transform]>,
    stream: CompressedTracks,
}

fn read_targets<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Box<[String]>, D::Error> {
    // Check the encoded lengths against the payload slice before allocating names.
    let names = Box::<[&str]>::deserialize(deserializer)?;
    if !(1..=MAX_TRACKS).contains(&names.len()) {
        return Err(D::Error::custom("invalid animation target count"));
    }
    Ok(names.iter().map(|name| (*name).to_owned()).collect())
}

/// An owned, immutable clip. The exact endpoint follows the regular rows
/// logically, but is stored separately from the native codec stream.
#[derive(Serialize)]
#[serde(transparent)]
pub struct CompressedAnimation(Clip);

impl<'de> Deserialize<'de> for CompressedAnimation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::checked(Clip::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

impl CompressedAnimation {
    fn checked(clip: Clip) -> Result<Self> {
        ensure!(clip.recipe == RECIPE, "unsupported animation recipe");
        let n = clip.targets.len();
        ensure!(
            clip.stream.track_count() == n
                && clip.stream.sample_rate() == RATE
                && clip.stream.sample_count() == clip.duration.div_ceil(INTERVAL_MS).max(1)
                && clip.first.checked_add(clip.duration).is_some(),
            "invalid compressed animation dimensions"
        );
        ensure!(
            clip.targets.iter().all(|name| !name.is_empty())
                && clip.targets.windows(2).all(|p| p[0] < p[1])
                && clip.endpoint.len() == n
                && clip.endpoint.iter().all(Transform::is_valid)
                && clip.channels.len() == n * 3,
            "invalid compressed animation targets"
        );
        let mut seen = vec![[false; 3]; n];
        for channel in &clip.channels {
            let slot = channel.slot as usize;
            let index = channel.property as usize;
            ensure!(
                slot < n
                    && !seen[slot][index]
                    && channel.interpolation != Interpolation::CubicSpline,
                "invalid compressed channel"
            );
            seen[slot][index] = true;
        }
        Ok(Self(clip))
    }

    pub fn format(&self) -> AnimationFormat {
        self.0.format
    }
    /// Identifies the named parent relationships used to measure compression error.
    pub fn hierarchy_hash(&self) -> &[u8; 32] {
        &self.0.hierarchy_hash
    }
    /// Aligned ACL compressed_tracks bytes, without the pak envelope.
    pub fn as_bytes(&self) -> &[u8] {
        self.0.stream.as_bytes()
    }
    pub fn targets(&self) -> &[String] {
        &self.0.targets
    }
    pub fn first_millis(&self) -> u32 {
        self.0.first
    }
    pub fn duration_millis(&self) -> u32 {
        self.0.duration
    }
    pub fn sample_interval_millis(&self) -> u32 {
        INTERVAL_MS
    }
    pub fn sample_count(&self) -> u32 {
        self.0.stream.sample_count()
    }
    pub fn endpoint(&self) -> &[Transform] {
        &self.0.endpoint
    }

    /// Decode a single regular row in `targets()` order, without allocation.
    pub fn decode_row_into(&self, row: u32, output: &mut [Transform]) -> io::Result<()> {
        self.0.stream.decode_row_into(row, output)
    }

    /// Decode contiguous whole rows, e.g. into upload scratch. Excludes `endpoint()`.
    pub fn decode_rows_into(&self, first: u32, output: &mut [Transform]) -> io::Result<()> {
        self.0.stream.decode_rows_into(first, output)
    }

    /// Reconstruct ordinary channels on the baked clock, not the author's original key grid.
    pub fn decompress(&self) -> io::Result<Animation> {
        let clip = &self.0;
        let count = clip.duration.div_ceil(INTERVAL_MS);
        let mut channels: Vec<_> = clip
            .channels
            .iter()
            .map(|info| Channel {
                inputs: (0..count)
                    .map(|i| clip.first + i * INTERVAL_MS)
                    .chain([clip.first + clip.duration])
                    .collect(),
                interpolation: info.interpolation,
                target: clip.targets[info.slot as usize].clone(),
                outputs: match info.property {
                    Property::Rotation => {
                        Outputs::Rotations(Vec::with_capacity(count as usize + 1))
                    }
                    Property::Translation => {
                        Outputs::Translations(Vec::with_capacity(count as usize + 1))
                    }
                    Property::Scale => Outputs::Scales(Vec::with_capacity(count as usize + 1)),
                },
            })
            .collect();
        let mut scratch = vec![Transform::default(); clip.targets.len()];
        for i in 0..=count {
            let row = if i == count {
                self.endpoint()
            } else {
                self.decode_row_into(i, &mut scratch)?;
                &scratch
            };
            for (channel, info) in channels.iter_mut().zip(&clip.channels) {
                let value = row[info.slot as usize];
                match &mut channel.outputs {
                    Outputs::Rotations(v) => v.push(value.rotation),
                    Outputs::Translations(v) => v.push(value.translation),
                    Outputs::Scales(v) => v.push(value.scale),
                }
            }
        }
        Ok(Animation { channels })
    }

    /// Compress complete local TRS channels in metres. Supply the hierarchy in
    /// parent-first order, with `(name, None)` for the root and parent indices
    /// into this slice for children. Output slots are sorted by name.
    #[cfg(feature = "bake")]
    pub fn encode(animation: &Animation, hierarchy: &[(&str, Option<usize>)]) -> Result<Self> {
        let n = hierarchy.len();
        ensure!(
            (1..=MAX_TRACKS).contains(&n) && animation.channels.len() == n * 3,
            "ACL requires complete local TRS tracks"
        );
        let uniform = animation.uniform_bounded(INTERVAL_MS, MAX_ROWS, MAX_TRANSFORMS)?;
        ensure!(uniform.targets.len() == n, "invalid ACL sample table");
        let slot = |name: &str| {
            uniform
                .targets
                .binary_search_by(|s| s.as_str().cmp(name))
                .map_err(|_| anyhow::anyhow!("missing animation target {name}"))
        };
        let tracks = hierarchy
            .iter()
            .map(|&(name, parent)| {
                Ok(Track {
                    parent,
                    output_index: slot(name)?,
                })
            })
            .collect::<Result<Box<[_]>>>()?;
        let stream = CompressedTracks::compress(&tracks, &uniform.samples, RATE)?;
        // Hash relationships in sorted output order, independent of glTF traversal order.
        let mut parent_slots = vec![u32::MAX; n];
        for track in &tracks {
            if let Some(parent) = track.parent {
                parent_slots[track.output_index] = tracks[parent].output_index as u32;
            }
        }
        let mut hash = blake3::Hasher::new();
        for (name, parent) in uniform.targets.iter().zip(parent_slots) {
            hash.update(&(name.len() as u64).to_le_bytes());
            hash.update(name.as_bytes());
            hash.update(&parent.to_le_bytes());
        }
        let channels = animation
            .channels
            .iter()
            .map(|c| {
                Ok(ChannelInfo {
                    slot: slot(c.target())? as u32,
                    property: match c.outputs() {
                        Outputs::Rotations(_) => Property::Rotation,
                        Outputs::Translations(_) => Property::Translation,
                        Outputs::Scales(_) => Property::Scale,
                    },
                    interpolation: c.interpolation(),
                })
            })
            .collect::<Result<Box<[_]>>>()?;
        let clip = Self::checked(Clip {
            format: AnimationFormat::Acl,
            recipe: RECIPE,
            hierarchy_hash: *hash.finalize().as_bytes(),
            first: uniform.first_millis,
            duration: uniform.duration_millis,
            targets: uniform.targets,
            channels,
            endpoint: uniform.endpoint,
            stream,
        })?;
        clip.verify(&uniform.samples, &tracks)?;
        Ok(clip)
    }

    #[cfg(feature = "bake")]
    fn verify(&self, source: &[Transform], tracks: &[Track]) -> Result<()> {
        use glam::{Mat4, Quat, Vec3};
        let matrix = |t: Transform| {
            Mat4::from_scale_rotation_translation(
                Vec3::from_array(t.scale),
                Quat::from_array(t.rotation),
                Vec3::from_array(t.translation),
            )
        };
        let mut decoded = vec![Transform::default(); tracks.len()];
        let mut reference = vec![Mat4::IDENTITY; tracks.len()];
        let mut actual = reference.clone();
        for (row, src) in source.chunks_exact(tracks.len()).enumerate() {
            self.decode_row_into(row as u32, &mut decoded)?;
            for (i, track) in tracks.iter().enumerate() {
                let slot = track.output_index;
                reference[i] =
                    track.parent.map_or(Mat4::IDENTITY, |p| reference[p]) * matrix(src[slot]);
                actual[i] =
                    track.parent.map_or(Mat4::IDENTITY, |p| actual[p]) * matrix(decoded[slot]);
                ensure!(
                    actual[i].is_finite()
                        && (actual[i].w_axis - reference[i].w_axis).length() <= 0.001,
                    "ACL joint displacement exceeds 1 mm: {} at {} ms",
                    self.targets()[slot],
                    row * INTERVAL_MS as usize
                );
            }
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "bake"))]
mod tests {
    use super::*;

    fn animation(end: Option<u32>) -> Animation {
        let mut translations = vec![[0.0; 3]];
        let mut times = vec![100];
        if let Some(end) = end {
            translations.push([2.0; 3]);
            times.push(end);
        }
        let channel = |inputs, outputs| Channel {
            inputs,
            interpolation: Interpolation::Linear,
            outputs,
            target: "root".to_owned(),
        };
        Animation {
            channels: vec![
                channel(vec![100], Outputs::Rotations(vec![[0.0, 0.0, 0.0, 1.0]])),
                channel(vec![100], Outputs::Scales(vec![[1.0; 3]])),
                channel(times, Outputs::Translations(translations)),
            ],
        }
    }

    #[test]
    fn exact_endpoints_are_not_rounded_to_the_sample_grid() -> Result<()> {
        for end in [None, Some(101), Some(116), Some(117)] {
            let source = animation(end);
            let clip = CompressedAnimation::encode(&source, &[("root", None)])?;
            let decoded = clip.decompress()?;
            let keys = decoded.channels()[0].inputs();
            assert_eq!(keys.first(), Some(&100));
            assert_eq!(keys.last(), Some(&end.unwrap_or(100)));
            assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
            assert_eq!(clip.endpoint(), &*source.uniform(8)?.endpoint);
            assert_eq!(clip.endpoint(), &*decoded.uniform(8)?.endpoint);
            if end.is_none() {
                assert_eq!(keys, [100]);
                assert_eq!(clip.sample_count(), 1);
            }
        }
        Ok(())
    }

    #[test]
    fn reject_mismatched_clip_metadata_before_sampling() -> Result<()> {
        let mut clip = CompressedAnimation::encode(&animation(Some(500)), &[("root", None)])?;
        let rejected = |value: &CompressedAnimation| {
            let config = bincode::config::legacy();
            let bytes = bincode::serde::encode_to_vec(value, config).unwrap();
            assert!(
                bincode::serde::decode_from_slice::<CompressedAnimation, _>(&bytes, config)
                    .is_err()
            );
        };
        clip.0.duration = 1;
        rejected(&clip);
        clip.0.duration = 400;
        clip.0.channels[1].slot = 1;
        rejected(&clip);
        clip.0.channels[1].slot = 0;
        clip.0.endpoint[0].translation[1] = f32::INFINITY;
        rejected(&clip);
        Ok(())
    }
}
