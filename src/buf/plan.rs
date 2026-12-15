use {
    super::{
        Asset, CargoWatches, LodRequest, LodSettings, MeshLodRequests, MipQuality,
        anim::BakedAnimation,
        blob::BlobAsset,
        file_key,
        material::MaterialAsset,
        mesh_source::MeshSourceCache,
        scene::Bindings,
        writer::{StoragePolicy, Writer},
    },
    crate::{
        AnimationKey, AssetKey, BitmapFontKey, BitmapKey, BlobKey, MaterialInfo, MaterialKey,
        MeshKey, SceneKey, bitmap::Bitmap, bitmap_font::BitmapFont, mesh::Mesh, scene::Scene,
    },
    anyhow::{Context as _, ensure},
    parking_lot::Mutex,
    rayon::prelude::*,
    std::{
        collections::{BTreeMap, HashMap, HashSet},
        path::Path,
    },
};

/// Import settings are shared read-only. The source cache only locks while acquiring the
/// buffers; geometry processing and image compression never hold the writer or cache lock.
#[derive(Default)]
pub(super) struct Imports {
    pub(super) cargo_watches: CargoWatches,
    pub(super) default_lods: Box<[LodRequest]>,
    pub(super) default_source_lods: bool,
    pub(super) lod: LodSettings,
    pub(super) mesh_lod_requests: Option<MeshLodRequests>,
    pub(super) mesh_sources: Mutex<MeshSourceCache>,
}

enum Baked {
    Animation(AnimationKey, BakedAnimation),
    Bitmap(BitmapKey, Bitmap),
    BitmapFont(BitmapFontKey, BitmapFont),
    Blob(BlobKey, Vec<u8>),
    Material(MaterialKey, MaterialInfo),
    Mesh(MeshKey, Mesh),
    Scene(SceneKey, Scene),
}

// Resolve references before import, even for otherwise anonymous dependencies.
enum Dependencies {
    None,
    Material(MaterialInfo),
    Mesh(Option<BlobKey>),
    Scene(Box<[Bindings]>),
}

struct Job {
    key: AssetKey,
    recipe: Asset,
    name: Option<String>,
    policy: StoragePolicy,
    dependencies: Dependencies,
}

impl Job {
    fn import(self, root: &Path, imports: &Imports) -> anyhow::Result<Baked> {
        let watches = imports.cargo_watches;
        Ok(match (self.key, self.recipe, self.dependencies) {
            (AssetKey::Animation(key), Asset::Animation(anim), _) => Baked::Animation(
                key,
                anim.bake(
                    self.policy.animation,
                    self.name.as_deref().context("unnamed animation")?,
                )?,
            ),
            (AssetKey::Bitmap(key), Asset::Bitmap(bitmap), _) => Baked::Bitmap(
                key,
                bitmap
                    .with_default_compression_if(self.policy.texture_compression)
                    .as_bitmap_buf_with_watches(watches)?,
            ),
            (AssetKey::Bitmap(key), Asset::ColorRgb(val, quality), _) => {
                Baked::Bitmap(key, MaterialAsset::constant(val, quality))
            }
            (AssetKey::Bitmap(key), Asset::ColorRgba(val, quality), _) => {
                Baked::Bitmap(key, MaterialAsset::constant(val, quality))
            }
            (AssetKey::Bitmap(key), Asset::MaterialParams(params), _) => Baked::Bitmap(
                key,
                params.bake(root, self.policy.texture_compression, watches)?,
            ),
            (AssetKey::BitmapFont(key), Asset::BitmapFont(font), _) => {
                Baked::BitmapFont(key, font.bake_bitmap_font(watches)?)
            }
            (AssetKey::Blob(key), Asset::Blob(blob), _) => Baked::Blob(key, blob.bake(watches)?),
            (AssetKey::Material(key), _, Dependencies::Material(info)) => {
                Baked::Material(key, info)
            }
            (AssetKey::Mesh(key), Asset::Mesh(recipe), Dependencies::Mesh(blob)) => {
                let mut mesh = recipe.bake(imports)?;
                if let Some(blob) = blob {
                    mesh.set_blob(blob);
                }
                Baked::Mesh(key, mesh)
            }
            (AssetKey::Scene(key), Asset::Scene(scene), Dependencies::Scene(bindings)) => {
                Baked::Scene(key, scene.bake(bindings)?)
            }
            _ => unreachable!("asset key and import recipe must agree"),
        })
    }
}

/// Declaration order determines storage placement only. No position in this plan is an asset key.
pub(super) struct Plan<'a> {
    pub(super) root: &'a Path,
    direct: HashMap<AssetKey, StoragePolicy>,
    roots: Vec<(AssetKey, Asset, String)>,
    aliases: BTreeMap<String, AssetKey>,
    indices: HashMap<AssetKey, usize>,
    jobs: Vec<Job>,
    normals: HashSet<BitmapKey>,
    required: HashSet<BitmapKey>,
}

impl<'a> Plan<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self {
            root,
            direct: HashMap::new(),
            roots: Vec::new(),
            aliases: BTreeMap::new(),
            indices: HashMap::new(),
            jobs: Vec::new(),
            normals: HashSet::new(),
            required: HashSet::new(),
        }
    }

    /// Collect all explicit policies before following references. A directly named dependency
    /// uses its own policy even when a scene sorts before it.
    pub(super) fn declare(
        &mut self,
        asset: Asset,
        path: &Path,
        policy: StoragePolicy,
    ) -> anyhow::Result<()> {
        let key = asset.key(self.root)?;
        let name = file_key(self.root, path);
        let first = self.direct.entry(key).or_insert(policy);
        if !first.has_same_encoding(policy) {
            let (_, previous, alias) = self
                .roots
                .iter()
                .find(|(k, _, _)| *k == key)
                .expect("direct policy has a declaration");
            ensure!(
                previous == &asset,
                "pak hash collision for {key:?}: {alias:?} and {name:?}"
            );
            anyhow::bail!(
                "asset {name:?} is directly declared with conflicting storage policies: {first:?} and {policy:?}"
            );
        }
        self.roots.push((key, asset, name));
        Ok(())
    }

    pub(super) fn request(
        &mut self,
        asset: Asset,
        path: Option<&Path>,
        inherited: StoragePolicy,
    ) -> anyhow::Result<AssetKey> {
        let key = asset.key(self.root)?;
        self.schedule(
            key,
            asset,
            path.map(|path| file_key(self.root, path)),
            inherited,
        )?;
        Ok(key)
    }

    pub(super) fn bitmap(
        &mut self,
        asset: Asset,
        policy: StoragePolicy,
        normal: bool,
    ) -> anyhow::Result<BitmapKey> {
        let check_normal = normal
            && matches!(&asset, Asset::Bitmap(bitmap) if bitmap.mip_quality() != MipQuality::High);
        let key = self
            .request(asset, None, policy)?
            .as_bitmap()
            .context("expected bitmap key")?;
        if check_normal {
            self.normals.insert(key);
        } else {
            self.required.insert(key);
        }
        Ok(key)
    }

    fn schedule(
        &mut self,
        key: AssetKey,
        recipe: Asset,
        name: Option<String>,
        inherited: StoragePolicy,
    ) -> anyhow::Result<()> {
        let policy = self.direct.get(&key).copied().unwrap_or(inherited);
        if let Some(name) = &name
            && let Some(previous) = self.aliases.insert(name.clone(), key)
        {
            ensure!(
                previous == key,
                "pak name {name:?} maps to two different asset keys"
            );
        }
        if let Some(&idx) = self.indices.get(&key) {
            let existing = &self.jobs[idx];
            ensure!(
                existing.recipe == recipe,
                "pak hash collision for {key:?}: {:?} {:?} and {name:?} {recipe:?}",
                existing.name,
                existing.recipe
            );
            ensure!(
                existing.policy.has_same_encoding(policy),
                "asset {key:?} was requested with conflicting inherited storage policies: {:?} and {policy:?}",
                existing.policy
            );
            return Ok(());
        }

        // The supported dependency graph is acyclic: scene -> material/mesh -> bitmap/blob.
        // Resolve in authored order so shared dependencies get a deterministic first segment.
        let dependencies = match &recipe {
            Asset::Material(material) => Dependencies::Material(material.plan(self, policy)?),
            Asset::Scene(scene) => Dependencies::Scene(scene.plan(self, policy)?),
            Asset::Mesh(mesh) => Dependencies::Mesh(
                mesh.blob()
                    .map(|path| {
                        self.request(BlobAsset::new(path).into(), Some(path), policy)?
                            .as_blob()
                            .context("expected mesh blob key")
                    })
                    .transpose()?,
            ),
            _ => Dependencies::None,
        };
        self.indices.insert(key, self.jobs.len());
        self.jobs.push(Job {
            key,
            recipe,
            policy,
            name,
            dependencies,
        });
        Ok(())
    }

    pub(super) fn bake(mut self, imports: &Imports, writer: &mut Writer) -> anyhow::Result<()> {
        for (key, asset, name) in std::mem::take(&mut self.roots) {
            let policy = self.direct[&key];
            self.schedule(key, asset, Some(name.clone()), policy)
                .with_context(|| format!("planning {name}"))?;
        }
        writer.data.aliases = self.aliases;
        let mut invalid_normals = HashSet::new();
        // Decoded textures and meshes can each be large. Bound live payloads even when
        // the global pool has many threads, and drain in plan order, never completion order.
        let batch_size = rayon::current_num_threads().min(4);
        let mut jobs = self.jobs.into_iter();
        while jobs.len() > 0 {
            let batch: Vec<_> = jobs.by_ref().take(batch_size).collect();
            let results: Vec<_> = batch
                .into_par_iter()
                .map(|job| {
                    let policy = job.policy;
                    let name = job.name.clone();
                    let key = job.key;
                    job.import(self.root, imports)
                        .map(|item| (item, policy))
                        .with_context(|| {
                            format!(
                                "baking {} ({key:?})",
                                name.as_deref().unwrap_or("inline asset")
                            )
                        })
                })
                .collect();
            for result in results {
                let (item, policy) = result?;
                match item {
                    Baked::Animation(key, animation) => {
                        writer.push_animation(key, animation, policy)?
                    }
                    Baked::Bitmap(key, bitmap) => {
                        if self.normals.contains(&key)
                            && !MaterialAsset::normal_bitmap_is_valid(&bitmap)
                        {
                            log::warn!("invalid normal map {key}; omitting from materials");
                            invalid_normals.insert(key);
                            if !self.required.contains(&key)
                                && !self.direct.contains_key(&key.into())
                            {
                                continue;
                            }
                        }
                        writer.push_bitmap(key, bitmap, policy)?;
                    }
                    Baked::BitmapFont(key, font) => writer.push_bitmap_font(key, font, policy)?,
                    Baked::Blob(key, blob) => writer.push_blob(key, blob, policy)?,
                    Baked::Material(key, mut info) => {
                        info.normal = info.normal.filter(|key| !invalid_normals.contains(key));
                        writer.push_material(key, info)?;
                    }
                    Baked::Mesh(key, mesh) => writer.push_mesh(key, mesh, policy)?,
                    Baked::Scene(key, scene) => writer.push_scene(key, scene, policy)?,
                };
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::compression::Compression};

    #[test]
    fn collision_reports_both_sources_instead_of_aliasing() {
        let root = tempfile::tempdir().unwrap();
        let mut plan = Plan::new(root.path());
        let first = BlobAsset::new(root.path().join("first.bin"));
        let second = BlobAsset::new(root.path().join("second.bin"));
        let policy = StoragePolicy::default();
        let key = plan.request(first.into(), None, policy).unwrap();
        // Force a collision at the registration boundary without weakening the real hash.
        let error = plan
            .schedule(key, second.into(), None, policy)
            .unwrap_err()
            .to_string();
        assert!(error.contains("hash collision"), "{error}");
        assert!(
            error.contains("first.bin") && error.contains("second.bin"),
            "{error}"
        );
    }

    #[test]
    fn shared_dependency_keeps_first_segment_and_rejects_incompatible_encoding() {
        let root = tempfile::tempdir().unwrap();
        let mut plan = Plan::new(root.path());
        let source = root.path().join("shared.bin");
        std::fs::write(&source, [42]).unwrap();
        let blob = Asset::Blob(BlobAsset::new(&source));
        let first = StoragePolicy {
            segment: 1,
            ..Default::default()
        };
        let second = StoragePolicy {
            segment: 2,
            ..first
        };
        let key = plan.request(blob.clone(), None, first).unwrap();
        assert_eq!(
            plan.request(blob.clone(), Some(&source), second).unwrap(),
            key
        );
        let error = plan
            .request(
                blob,
                None,
                StoragePolicy {
                    compression: Some(Compression::Snap),
                    ..second
                },
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("conflicting inherited storage policies")
        );

        let mut writer = Writer::default();
        writer
            .set_segments(vec!["one".into(), "two".into()])
            .unwrap();
        plan.bake(&Imports::default(), &mut writer).unwrap();
        assert_eq!(writer.data.aliases["shared.bin"], key);
        assert_eq!(writer.data.blobs.len(), 1);
        let blob = writer.data.blobs.get(key.as_blob().unwrap()).unwrap();
        assert_eq!(blob.data_range().unwrap().segment, first.segment);
    }

    #[test]
    fn direct_aliases_require_matching_encodings_and_keep_first_segment() {
        let root = tempfile::tempdir().unwrap();
        let mut plan = Plan::new(root.path());
        let blob = Asset::Blob(BlobAsset::new(root.path().join("shared.bin")));
        let first = StoragePolicy {
            segment: 1,
            ..Default::default()
        };
        let second = StoragePolicy {
            segment: 2,
            ..first
        };
        plan.declare(blob.clone(), &root.path().join("a.toml"), first)
            .unwrap();
        plan.declare(blob.clone(), &root.path().join("b.toml"), second)
            .unwrap();
        for policy in [
            StoragePolicy {
                compression: Some(Compression::Snap),
                ..second
            },
            StoragePolicy {
                texture_compression: true,
                ..second
            },
        ] {
            let error = plan
                .declare(blob.clone(), &root.path().join("c.toml"), policy)
                .unwrap_err();
            assert!(error.to_string().contains("conflicting storage policies"));
        }
        assert_eq!(plan.direct[&blob.key(root.path()).unwrap()], first);
    }
}
