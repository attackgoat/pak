use {
    super::{
        Asset, Canonicalize, Writer, content::AnimationCompression, file_key,
        mesh_source::MeshSource,
    },
    crate::{
        AnimationId,
        anim::{Animation, Channel, CompressedAnimation, Outputs},
    },
    anyhow::{Context as _, ensure},
    gltf::animation::{
        Interpolation as GltfInterpolation,
        util::{ReadOutputs, Rotations},
    },
    log::{Level::Debug, debug, info, log_enabled, warn},
    parking_lot::Mutex,
    serde::Deserialize,
    std::{
        collections::{HashSet, VecDeque},
        path::{Path, PathBuf},
        sync::Arc,
        time::Duration,
    },
};

/// Holds a description of `.glb` or `.gltf` mesh animations.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq)]
pub struct AnimationAsset {
    name: Option<String>,
    src: Option<PathBuf>,

    // Tables must follow values
    exclude: Option<Vec<String>>,
}

impl AnimationAsset {
    /// Reads and processes animation source files into an existing `.pak` file buffer.
    #[allow(unused)]
    pub(super) fn bake(
        &self,
        writer: &Arc<Mutex<Writer>>,
        project_dir: impl AsRef<Path>,
        path: impl AsRef<Path>,
    ) -> anyhow::Result<AnimationId> {
        let src = self
            .src()
            .ok_or(anyhow::Error::msg("unspecified animation source"))?;

        let asset = self.clone().into();
        let key = file_key(&project_dir, &path);

        let policy = {
            let mut writer = writer.lock();
            if let Some(h) = writer.asset_id(&asset, Some(&key))? {
                return h
                    .as_animation()
                    .context("asset context returned non-animation id");
            }
            writer.policy_for(&asset)
        };

        info!("Baking animation: {}", key);

        let name = self.name();
        let MeshSource {
            document: doc,
            buffers: bufs,
        } = MeshSource::load(src).context("Importing animation source")?;

        let available_anim_names = doc
            .animations()
            .map(|anim| anim.name().unwrap_or("<unnamed>").to_owned())
            .collect::<Vec<_>>();

        if log_enabled!(Debug) {
            for name in &available_anim_names {
                debug!("Found animation '{}'", name);
            }
        }

        let mut anim = doc.animations().find(|anim| name == anim.name());
        if anim.is_none() && name.is_none() {
            anim = doc.animations().next();
        }

        let anim = anim.ok_or_else(|| {
            let available = if available_anim_names.is_empty() {
                "none".to_owned()
            } else {
                available_anim_names.join(", ")
            };

            if let Some(name) = name {
                anyhow::anyhow!(
                    "animation '{name}' not found in {}; available animations: {available}",
                    src.display()
                )
            } else {
                anyhow::anyhow!(
                    "no animation found in {}; available animations: {available}",
                    src.display()
                )
            }
        })?;
        let exclude = self
            .exclude()
            .unwrap_or_default()
            .iter()
            .map(|s| s.as_str())
            .collect::<HashSet<_>>();
        let mut channels = vec![];
        let mut channels_used = HashSet::new();

        'channel: for channel in anim.channels() {
            let name = if let Some(name) = channel.target().node().name() {
                name
            } else {
                warn!("Unnamed channel");

                continue;
            };

            if exclude.contains(name) {
                continue;
            }

            let data = channel.reader(|buf| bufs.get(buf.index()).map(|data| &*data.0));
            let inputs = data
                .read_inputs()
                .context("reading animation inputs")?
                .map(|input| {
                    let time =
                        Duration::try_from_secs_f32(input).context("invalid animation time")?;
                    u32::try_from(time.as_millis())
                        .context("animation time exceeds u32 milliseconds")
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            if inputs.is_empty() {
                warn!("Empty channel data");

                continue;
            }

            // Assure increasing sort
            {
                let mut input = inputs[0];
                for val in inputs.iter().skip(1).copied() {
                    if val > input {
                        input = val
                    } else {
                        warn!("Unsorted input data");

                        continue 'channel;
                    }
                }
            }

            let outputs = match data.read_outputs().context("reading animation outputs")? {
                ReadOutputs::Rotations(Rotations::F32(rotations)) => {
                    Outputs::Rotations(rotations.collect())
                }
                ReadOutputs::Scales(scales) => Outputs::Scales(scales.collect()),
                ReadOutputs::Translations(translations) => {
                    Outputs::Translations(translations.collect())
                }
                _ => {
                    warn!("Unsupported morph target channel");

                    continue;
                }
            };

            #[derive(Eq, Hash, PartialEq)]
            enum ChannelType {
                Rotation,
                Scale,
                Translation,
            }

            let channel_ty = match &outputs {
                Outputs::Rotations(rotations) => ChannelType::Rotation,
                Outputs::Scales(scales) => ChannelType::Scale,
                Outputs::Translations(translations) => ChannelType::Translation,
            };

            if !channels_used.insert((name, channel_ty)) {
                warn!("Duplicate channels found");

                continue;
            }

            let outputs_len = match &outputs {
                Outputs::Rotations(rotations) => rotations.len(),
                Outputs::Scales(scales) => scales.len(),
                Outputs::Translations(translations) => translations.len(),
            };
            let sampler = channel.sampler();
            let interpolation = sampler.interpolation();
            let expected_outputs = match interpolation {
                GltfInterpolation::Linear | GltfInterpolation::Step => inputs.len(),
                GltfInterpolation::CubicSpline => inputs.len() * 3,
            };

            if outputs_len != expected_outputs {
                warn!("Invalid output data");

                continue;
            }

            channels.push(Channel::new(name, interpolation, inputs, outputs)?);
        }

        let animation = Animation::new(channels);
        let baked = match policy.animation {
            AnimationCompression::None => BakedAnimation::Channels(animation),
            AnimationCompression::Acl => {
                ensure!(
                    animation.channels().len() == anim.channels().count(),
                    "ACL cannot encode skipped or excluded channels in {key}"
                );
                let hierarchy = joint_hierarchy(&doc, &anim)
                    .with_context(|| format!("resolving animation skin for {key}"))?;
                BakedAnimation::Compressed(
                    CompressedAnimation::encode(&animation, &hierarchy)
                        .with_context(|| format!("encoding animation {key}"))?,
                )
            }
        };

        let mut writer = writer.lock();
        if let Some(id) = writer.asset_id(&asset, Some(&key))? {
            return id
                .as_animation()
                .context("asset context returned non-animation id");
        }

        let id = writer.push_animation(baked, policy)?;
        writer.commit_asset(asset, id, Some(key))?;

        Ok(id)
    }

    /// The bones which were excluded when reading the animation file.
    #[allow(unused)]
    pub fn exclude(&self) -> Option<&[String]> {
        self.exclude.as_deref()
    }

    /// The name of the animation within the animation file.
    #[allow(unused)]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Sets the mesh file source.
    pub fn set_src(&mut self, src: impl AsRef<Path>) {
        self.src = Some(src.as_ref().to_path_buf());
    }

    /// The animation file source.
    #[allow(unused)]
    pub fn src(&self) -> Option<&Path> {
        self.src.as_deref()
    }
}

pub(super) enum BakedAnimation {
    Channels(Animation),
    Compressed(CompressedAnimation),
}

/// Match glTF node IDs before reducing targets to names. ACL's parent indices
/// refer to input order, independently of the sorted output target slots.
fn joint_hierarchy<'a>(
    doc: &'a gltf::Document,
    animation: &gltf::Animation<'a>,
) -> anyhow::Result<Vec<(&'a str, Option<usize>)>> {
    let targets = animation
        .channels()
        .map(|c| c.target().node().index())
        .collect::<HashSet<_>>();
    let mut matches = doc.skins().filter(|skin| {
        skin.joints().len() == targets.len()
            && skin
                .joints()
                .map(|joint| joint.index())
                .collect::<HashSet<_>>()
                == targets
    });
    let skin = matches
        .next()
        .context("ACL requires all joints of one skin")?;
    ensure!(matches.next().is_none(), "ambiguous animation skin");
    let mut roots = targets.clone();
    for joint in skin.joints() {
        for child in joint.children().filter(|c| targets.contains(&c.index())) {
            ensure!(roots.remove(&child.index()), "multiple joint parents");
        }
    }
    ensure!(roots.len() == 1, "ACL requires one joint tree");
    let root = skin
        .joints()
        .find(|j| roots.contains(&j.index()))
        .context("missing root joint")?;
    let mut pending = VecDeque::from([(root, None)]);
    let mut joints = Vec::with_capacity(targets.len());
    while let Some((node, parent)) = pending.pop_front() {
        let index = joints.len();
        joints.push((node.name().context("unnamed animation joint")?, parent));
        for child in node.children().filter(|c| targets.contains(&c.index())) {
            pending.push_back((child, Some(index)));
        }
    }
    ensure!(joints.len() == targets.len(), "cyclic animation skin");
    Ok(joints)
}

impl Canonicalize for AnimationAsset {
    fn canonicalize(&mut self, project_dir: impl AsRef<Path>, src_dir: impl AsRef<Path>) {
        if let Some(src) = self.src() {
            self.src = Some(Self::canonicalize_project_path(project_dir, src_dir, src));
        }
    }
}

impl From<AnimationAsset> for Asset {
    fn from(anim: AnimationAsset) -> Self {
        Self::Animation(anim)
    }
}
