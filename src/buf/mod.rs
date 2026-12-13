//! Contains functions and types used to bake assets into .pak files
//!
//! Assets are regular art such as `.glb`, `.jpeg` and `.ttf` files.

mod anim;
mod asset;
mod bitmap;
mod blob;
mod content;
mod material;
mod mesh;
mod mesh_source;
mod scene;
mod writer;

pub use self::bitmap::{MipQuality, TEXTURE_MIP_PRODUCER, decode_bc3_alpha_mip};
pub use self::mesh::lod::{
    LodFinalizeSettings, LodGroupRequest, LodRequest, LodSettings, LodSource, ResolvedLodSettings,
};

/// Include this producer identity in caches of baked animation payloads.
pub const ANIMATION_PRODUCER: &str = "acl-2.2.0-rtm-2.4.0-vqv-125hz-v2";

/// Include this producer identity, the content manifest and mesh recipes in bake cache keys.
pub const MESH_LOD_PRODUCER: &str = "clustered-v7-surface-correspondence";

use {
    self::{
        asset::Asset,
        bitmap::BitmapAsset,
        blob::BlobAsset,
        material::{ColorRef, EmissiveRef, MaterialAsset, NormalRef, ScalarRef},
        mesh::MeshAsset,
        scene::AssetRef,
        writer::{StoragePolicy, Writer},
    },
    crate::{
        MaterialId, MeshId, PakBuf,
        bitmap::CompressedBitmap,
        opacity_micromap::{OpacityMicromap, OpacityMicromapRecipe},
    },
    anyhow::Context,
    log::info,
    ordered_float::OrderedFloat,
    parking_lot::Mutex,
    serde::{
        Deserialize, Deserializer,
        de::{Error, SeqAccess, Visitor, value::SeqAccessDeserializer},
    },
    std::{
        collections::BTreeSet,
        env::var,
        fmt::{Debug, Formatter},
        fs::{File, create_dir_all},
        num::FpCategory,
        path::{Path, PathBuf},
        sync::Arc,
    },
    tempfile::NamedTempFile,
    tokio::runtime::Runtime,
};

pub struct DerivedAssetBakeCandidate<'a> {
    pub alpha_bitmap: &'a CompressedBitmap,
    pub indices: Box<[u32]>,
    pub material: MaterialId,
    pub mesh: MeshId,
    pub primitive: u32,
    pub texture0: Box<[[f32; 2]]>,
}

pub struct DerivedAssetBakeOutput {
    pub payload: OpacityMicromap,
    pub recipe: OpacityMicromapRecipe,
    pub source_mip: u32,
}

pub trait DerivedAssetBaker {
    /// Supplies application requests before import captures appearance references and applies
    /// index limits. The callback receives resolved settings and metadata and may run concurrently.
    /// Authored layout requests take precedence over these additional requests.
    fn mesh_lod_requests(&self) -> Option<MeshLodRequests> {
        None
    }

    /// Augments each unique final mesh, including meshes without scene references or OMM
    /// candidates. Authored metadata and the associated blob are already available.
    /// Called once after geometry processing and before final archive serialization.
    fn bake_mesh(&mut self, _mesh: &mut crate::mesh::Mesh) -> anyhow::Result<()> {
        Ok(())
    }

    /// Number of meshes to process together. The default keeps stateful bakers serial.
    fn mesh_batch_size(&self) -> usize {
        1
    }

    /// Augments a batch while preserving its mesh ID order. Independent bakers may override this.
    fn bake_meshes(
        &mut self,
        first_index: usize,
        meshes: &mut [crate::mesh::Mesh],
    ) -> anyhow::Result<()> {
        for (offset, mesh) in meshes.iter_mut().enumerate() {
            self.bake_mesh(mesh).with_context(|| {
                format!("baking mesh metadata for mesh {}", first_index + offset)
            })?;
        }
        Ok(())
    }

    fn bake(
        &mut self,
        candidate: &DerivedAssetBakeCandidate<'_>,
    ) -> anyhow::Result<Box<[DerivedAssetBakeOutput]>>;
}

/// Effective recipe facts available before source geometry is imported.
pub struct MeshLodImport<'a> {
    pub data: &'a crate::scene::DataMap,
    pub normals: bool,
    pub settings: &'a ResolvedLodSettings,
}

/// Additional neutral layouts requested before import.
pub type MeshLodRequests = fn(MeshLodImport<'_>) -> anyhow::Result<Box<[LodRequest]>>;

/// Given some parent directory and a filename, returns just the portion after the directory.
fn file_key(dir: impl AsRef<Path>, path: impl AsRef<Path>) -> String {
    let res_dir = dir.as_ref();
    let path = path.as_ref();

    let mut key = vec![];
    for part in path.ancestors() {
        if part == res_dir {
            break;
        }

        if !key.is_empty() {
            key.push("/".to_string());
        }

        if let Some(file_name) = part.file_name() {
            key.push(file_name.to_string_lossy().to_string());
        }
    }

    let key = key.into_iter().rev().collect::<String>();
    key.strip_suffix(".toml").unwrap_or(&key).to_owned()
}

fn is_cargo_build() -> bool {
    var("CARGO").is_ok()
}

fn is_debug_bake(profile: Option<&str>) -> bool {
    // Build dependencies can disable debug assertions even when the target uses the dev profile.
    profile.map_or(cfg!(debug_assertions), |profile| profile == "debug")
}

/// Returns `true` when a given path has the `.toml` file extension.
fn is_toml(path: impl AsRef<Path>) -> bool {
    path.as_ref()
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| *ext == "toml")
        .is_some()
}

/// Returns either the parent directory of the given path or the project root if the path has no
/// parent.
fn parent(path: impl AsRef<Path>) -> PathBuf {
    path.as_ref()
        .parent()
        .map(|path| path.to_owned())
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn project_path(dir: impl AsRef<Path>, path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    if !path.is_absolute() {
        return dir.as_ref().join(path);
    }

    path.components()
        .fold(dir.as_ref().to_path_buf(), |res, component| {
            if let std::path::Component::Normal(part) = component {
                res.join(part)
            } else {
                res
            }
        })
}

fn parse_hex_color(val: &str) -> Option<[u8; 4]> {
    let mut res = [u8::MAX; 4];
    let len = val.len();
    match len {
        4 | 5 => {
            res[0] = u8::from_str_radix(&val[1..2].repeat(2), 16).ok()?;
            res[1] = u8::from_str_radix(&val[2..3].repeat(2), 16).ok()?;
            res[2] = u8::from_str_radix(&val[3..4].repeat(2), 16).ok()?;
        }
        7 | 9 => {
            res[0] = u8::from_str_radix(&val[1..3], 16).ok()?;
            res[1] = u8::from_str_radix(&val[3..5], 16).ok()?;
            res[2] = u8::from_str_radix(&val[5..7], 16).ok()?;
        }
        _ => return None,
    }

    res[3] = match len {
        5 => u8::from_str_radix(&val[4..5].repeat(2), 16).ok()?,
        9 => u8::from_str_radix(&val[7..9], 16).ok()?,
        _ => u8::MAX,
    };

    Some(res)
}

fn parse_hex_scalar(val: &str) -> Option<u8> {
    match val.len() {
        2 => Some(u8::from_str_radix(&val[1..2].repeat(2), 16).ok()?),
        3 => Some(u8::from_str_radix(&val[1..3], 16).ok()?),
        _ => None,
    }
}

#[derive(Clone, Copy, Default)]
enum CargoWatches {
    #[default]
    Enabled,
    Disabled,
}

impl CargoWatches {
    fn re_run_if_changed(self, path: impl AsRef<Path>) {
        if matches!(self, Self::Enabled) && is_cargo_build() {
            println!("cargo:rerun-if-changed={}", path.as_ref().display());
        }
    }
}

/// Describes an animation source selected by a content manifest.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SourceAnimation {
    /// The key used for the baked animation.
    pub key: String,
    /// The animation asset TOML selected by the content manifest.
    pub manifest_path: PathBuf,
    /// The referenced GLTF or GLB source. This path is not required to exist.
    pub source_path: PathBuf,
    /// The optional animation name within the source file.
    pub name: Option<String>,
    /// Animation channel names excluded during baking.
    pub exclude: Vec<String>,
}

/// Euler rotation sequences.
///
/// The angles are applied starting from the right. E.g. XYZ will first apply the z-axis rotation.
///
/// YXZ can be used for yaw (y-axis), pitch (x-axis), roll (z-axis).
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq)]
pub enum Euler {
    /// Intrinsic three-axis rotation XYZ
    #[serde(rename = "xyz")]
    XYZ,
    /// Intrinsic three-axis rotation XZY
    #[serde(rename = "xzy")]
    XZY,
    /// Intrinsic three-axis rotation YXZ
    #[serde(rename = "yxz")]
    YXZ,
    /// Intrinsic three-axis rotation YZX
    #[serde(rename = "yzx")]
    YZX,
    /// Intrinsic three-axis rotation ZXY
    #[serde(rename = "zxy")]
    ZXY,
    /// Intrinsic three-axis rotation ZYX
    #[serde(rename = "zyx")]
    ZYX,
}

trait Canonicalize {
    fn canonicalize(&mut self, project_dir: impl AsRef<Path>, src_dir: impl AsRef<Path>);

    /// Gets the fully rooted source path.
    ///
    /// If `src` is relative, then `src_dir` is used to determine the relative parent.
    /// If `src` is absolute, then `project_dir` is considered to be its root.
    fn canonicalize_project_path(
        project_dir: impl AsRef<Path>,
        src_dir: impl AsRef<Path>,
        src: impl AsRef<Path>,
    ) -> PathBuf {
        // info!(
        //     "Getting path for {} in {} (res_dir={}, absolute={})",
        //     src.as_ref().display(),
        //     src_dir.as_ref().display(),
        //     project_dir.as_ref().display(),
        //     src.as_ref().is_absolute()
        // );

        // Absolute paths are 'project aka resource directory' absolute, not *your host file system*
        // absolute!
        let res = if src.as_ref().is_absolute() {
            // TODO: This could be way simpler!

            // Build an array of path items (file and directories) until the root
            let mut temp = Some(src.as_ref());
            let mut parts = vec![];
            while let Some(path) = temp {
                if let Some(part) = path.file_name() {
                    parts.push(part);
                    temp = path.parent();
                } else {
                    break;
                }
            }

            // Paste the incoming path (minus root) onto the res_dir parameter
            let mut temp = project_dir.as_ref().to_path_buf();
            for part in parts.iter().rev() {
                temp = temp.join(part);
            }

            temp
        } else {
            src_dir.as_ref().join(&src)
        };

        dunce::canonicalize(&res).unwrap_or(res)
    }
}

impl PakBuf {
    /// Returns the animation sources selected by a content manifest.
    pub fn source_animations(manifest: impl AsRef<Path>) -> anyhow::Result<Box<[SourceAnimation]>> {
        Self::source_animations_with_dir(&manifest, parent(&manifest))
    }

    /// Returns the animation sources selected by a content manifest using `asset_root` to resolve
    /// asset globs, project-rooted paths, and generated pak keys.
    ///
    /// Referenced GLTF and GLB files are not opened and are not required to exist.
    pub fn source_animations_with_dir(
        manifest: impl AsRef<Path>,
        asset_root: impl AsRef<Path>,
    ) -> anyhow::Result<Box<[SourceAnimation]>> {
        let asset_root = asset_root.as_ref();
        let content = Asset::read(&manifest)?
            .into_content()
            .context("Unable to read asset file")?;
        let mut animations = BTreeSet::new();

        for manifest_path in content.selected_asset_paths(asset_root)? {
            if !is_toml(&manifest_path) {
                continue;
            }

            let Asset::Animation(mut animation) = Asset::read(&manifest_path)? else {
                continue;
            };
            animation.canonicalize(asset_root, parent(&manifest_path));
            let source_path = animation
                .src()
                .context("unspecified animation source")?
                .to_path_buf();

            animations.insert(SourceAnimation {
                key: file_key(asset_root, &manifest_path),
                manifest_path,
                source_path,
                name: animation.name().map(str::to_owned),
                exclude: animation.exclude().unwrap_or_default().to_vec(),
            });
        }

        Ok(animations.into_iter().collect())
    }

    /// Returns the list of source files used to bake this pak, including all assets
    /// specified inline or within scenes.
    ///
    /// Includes the provided `src` parameter.
    pub fn source_files(src: impl AsRef<Path>) -> anyhow::Result<Box<[PathBuf]>> {
        Self::source_files_with_dir(&src, parent(&src))
    }

    /// Returns the list of source files used to bake this pak, including all assets
    /// specified inline or within scenes.
    ///
    /// Includes the provided `src` parameter. Asset globs and project-rooted paths are resolved
    /// from `dir` instead of the content file's parent directory.
    pub fn source_files_with_dir(
        src: impl AsRef<Path>,
        dir: impl AsRef<Path>,
    ) -> anyhow::Result<Box<[PathBuf]>> {
        fn handle_bitmap(res: &mut BTreeSet<PathBuf>, bitmap: &BitmapAsset) {
            if let Some(src) = bitmap.src() {
                res.insert(src.to_path_buf());
            }
        }

        fn handle_bitmap_path(
            res: &mut BTreeSet<PathBuf>,
            project_dir: &Path,
            path: &Path,
        ) -> anyhow::Result<()> {
            res.insert(path.to_path_buf());

            if is_toml(path) {
                let mut bitmap = Asset::read(path)?
                    .into_bitmap()
                    .context("Source file should be a bitmap asset")?;
                bitmap.canonicalize(project_dir, parent(path));
                handle_bitmap(res, &bitmap);
            }

            Ok(())
        }

        fn handle_material(
            res: &mut BTreeSet<PathBuf>,
            project_dir: &Path,
            material: &MaterialAsset,
        ) -> anyhow::Result<()> {
            match &material.color {
                Some(ColorRef::Asset(bitmap)) => handle_bitmap(res, bitmap),
                Some(ColorRef::Path(path)) => {
                    handle_bitmap_path(res, project_dir, path)?;
                }
                _ => (),
            }

            if let Some(height) = &material.height {
                handle_scalar_ref(res, project_dir, height)?;
            }

            match &material.emissive {
                Some(EmissiveRef::Asset(bitmap)) => handle_bitmap(res, bitmap),
                Some(EmissiveRef::Path(path)) => {
                    handle_bitmap_path(res, project_dir, path)?;
                }
                _ => (),
            }

            if let Some(metal) = &material.metal {
                handle_scalar_ref(res, project_dir, metal)?;
            }

            match &material.normal {
                Some(NormalRef::Asset(bitmap)) => handle_bitmap(res, bitmap),
                Some(NormalRef::Path(path)) => {
                    handle_bitmap_path(res, project_dir, path)?;
                }
                None => (),
            }

            if let Some(occlusion) = &material.occlusion {
                handle_scalar_ref(res, project_dir, occlusion)?;
            }

            if let Some(rough) = &material.rough {
                handle_scalar_ref(res, project_dir, rough)?;
            }

            if let Some(transmission) = &material.transmission {
                handle_scalar_ref(res, project_dir, transmission)?;
            }

            Ok(())
        }

        fn handle_mesh(res: &mut BTreeSet<PathBuf>, mesh: &MeshAsset) {
            if let Some(data) = mesh.blob() {
                res.insert(data.to_path_buf());
            }

            if let Some(src) = mesh.src() {
                res.insert(src.to_path_buf());
            }
        }

        fn handle_scalar_ref(
            res: &mut BTreeSet<PathBuf>,
            project_dir: &Path,
            scalar_ref: &ScalarRef,
        ) -> anyhow::Result<()> {
            match scalar_ref {
                ScalarRef::Asset(bitmap) => handle_bitmap(res, bitmap),
                ScalarRef::Path(path) => {
                    handle_bitmap_path(res, project_dir, path)?;
                }
                _ => (),
            }

            Ok(())
        }

        // Load the source file into an Asset::Content instance
        let src_dir = dir.as_ref().to_path_buf();
        let content = Asset::read(&src)?
            .into_content()
            .context("Unable to read asset file")?;

        let mut res = BTreeSet::new();

        res.insert(src.as_ref().to_path_buf());

        for asset_path in content.selected_asset_paths(&src_dir)? {
            if asset_path
                .extension()
                .map(|ext| ext.to_string_lossy().into_owned())
                .unwrap_or_default()
                .to_lowercase()
                .as_str()
                == "toml"
            {
                let asset = Asset::read(&asset_path)?;
                let asset_parent = parent(&asset_path);

                match asset {
                    Asset::Animation(mut anim) => {
                        anim.canonicalize(&src_dir, &asset_parent);

                        if let Some(src) = anim.src() {
                            res.insert(src.to_path_buf());
                        }
                    }
                    Asset::Bitmap(mut bitmap) => {
                        bitmap.canonicalize(&src_dir, &asset_parent);
                        handle_bitmap(&mut res, &bitmap);
                    }
                    Asset::BitmapFont(mut blob) | Asset::Blob(mut blob) => {
                        blob.canonicalize(&src_dir, &asset_parent);

                        if let Some(src) = blob.src() {
                            res.insert(src.to_path_buf());
                        }
                    }
                    Asset::Material(mut material) => {
                        material.canonicalize(&src_dir, &asset_parent);
                        handle_material(&mut res, &src_dir, &material)?;
                    }
                    Asset::Mesh(mut mesh) => {
                        mesh.canonicalize(&src_dir, &asset_parent);
                        handle_mesh(&mut res, &mesh);
                    }
                    Asset::Scene(mut scene) => {
                        scene.canonicalize(&src_dir, &asset_parent);

                        for scene_ref in scene.refs() {
                            if let Some(mesh) = scene_ref.mesh() {
                                match mesh {
                                    AssetRef::Asset(mesh) => {
                                        handle_mesh(&mut res, mesh);
                                    }
                                    AssetRef::Path(path) => {
                                        if res.insert(path.to_path_buf()) && is_toml(path) {
                                            let Some(mut mesh) = Asset::read(path)?.into_mesh()
                                            else {
                                                continue;
                                            };

                                            mesh.canonicalize(&src_dir, parent(path));
                                            handle_mesh(&mut res, &mesh);
                                        }
                                    }
                                }
                            }

                            for material in scene_ref.materials() {
                                match material {
                                    AssetRef::Asset(material) => {
                                        handle_material(&mut res, &src_dir, material)?;
                                    }
                                    AssetRef::Path(path) => {
                                        if res.insert(path.to_path_buf()) && is_toml(path) {
                                            let Some(mut material) =
                                                Asset::read(path)?.into_material()
                                            else {
                                                continue;
                                            };

                                            material.canonicalize(&src_dir, parent(path));
                                            handle_material(&mut res, &src_dir, &material)?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => (),
                }
            }

            res.insert(asset_path);
        }

        Ok(res.into_iter().collect())
    }

    pub fn bake(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> anyhow::Result<()> {
        Self::bake_with_dir(&src, dst, parent(&src))
    }

    /// Bakes content into a `.pak` file using `dir` as the asset root.
    ///
    /// The content file `src` may live outside the asset root. Asset globs, project-rooted paths,
    /// and generated pak keys are resolved from `dir`.
    pub fn bake_with_dir(
        src: impl AsRef<Path>,
        dst: impl AsRef<Path>,
        dir: impl AsRef<Path>,
    ) -> anyhow::Result<()> {
        Self::bake_with_dir_impl(src, dst, dir, CargoWatches::Enabled, None)
    }

    /// Bakes content into a `.pak` file using `dir` as the asset root without emitting Cargo
    /// change watches.
    ///
    /// This is intended for build scripts that collect and emit their own precise watch list.
    pub fn bake_with_dir_without_cargo_watches(
        src: impl AsRef<Path>,
        dst: impl AsRef<Path>,
        dir: impl AsRef<Path>,
    ) -> anyhow::Result<()> {
        Self::bake_with_dir_impl(src, dst, dir, CargoWatches::Disabled, None)
    }

    pub fn bake_with_dir_and_derived_assets(
        src: impl AsRef<Path>,
        dst: impl AsRef<Path>,
        dir: impl AsRef<Path>,
        baker: &mut dyn DerivedAssetBaker,
    ) -> anyhow::Result<()> {
        Self::bake_with_dir_impl(src, dst, dir, CargoWatches::Enabled, Some(baker))
    }

    /// Bakes content with derived assets without emitting Cargo change watches.
    pub fn bake_with_dir_and_derived_assets_without_cargo_watches(
        src: impl AsRef<Path>,
        dst: impl AsRef<Path>,
        dir: impl AsRef<Path>,
        baker: &mut dyn DerivedAssetBaker,
    ) -> anyhow::Result<()> {
        Self::bake_with_dir_impl(src, dst, dir, CargoWatches::Disabled, Some(baker))
    }

    fn bake_with_dir_impl(
        src: impl AsRef<Path>,
        dst: impl AsRef<Path>,
        dir: impl AsRef<Path>,
        cargo_watches: CargoWatches,
        mut baker: Option<&mut dyn DerivedAssetBaker>,
    ) -> anyhow::Result<()> {
        cargo_watches.re_run_if_changed(&src);

        let rt = Arc::new(Runtime::new()?);
        let mut tasks: Vec<tokio::task::JoinHandle<anyhow::Result<()>>> = vec![];
        let writer: Arc<Mutex<Writer>> = Arc::new(Mutex::new(Default::default()));

        // Load the source file into an Asset::Content instance
        let src_dir = dir.as_ref().to_path_buf();
        let content = Asset::read(&src)?
            .into_content()
            .context("Unable to read asset file")?;

        {
            let mut writer = writer.lock();
            writer.cargo_watches = cargo_watches;
            let mut layouts = BTreeSet::new();
            for request in content.default_lod_requests() {
                anyhow::ensure!(
                    layouts.insert(request.layout),
                    "duplicate default lod vertex layout request"
                );
            }
            writer.default_lods = content.default_lod_requests().into();
            writer.default_source_lods = content.default_source_lods();
            writer.mesh_lod_requests = baker.as_ref().and_then(|baker| baker.mesh_lod_requests());
            content.lod.resolve(&LodSettings::default())?;
            writer.lod = content.lod.clone();
            writer.with_compression_is(content.compression()?);
        }
        let debug_bake = is_debug_bake(var("PROFILE").ok().as_deref());
        if debug_bake {
            writer.lock().set_segments(content.debug_segment_names())?;
        }

        let mut planned = Vec::new();
        for selected in content.selected_assets(&src_dir)? {
            let asset_path = &selected.path;
            let asset_parent = parent(asset_path);
            let extension = asset_path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(str::to_ascii_lowercase);
            let mut asset = match extension.as_deref() {
                Some("glb" | "gltf") => Asset::Mesh(MeshAsset::new(asset_path)),
                Some(
                    "jpg" | "jpeg" | "png" | "bmp" | "tga" | "dds" | "webp" | "gif" | "ico"
                    | "tiff",
                ) => Asset::Bitmap(BitmapAsset::new(asset_path)),
                Some("toml") => Asset::read(asset_path)?,
                _ => Asset::Blob(BlobAsset::new(asset_path)),
            };
            if extension.as_deref() == Some("toml") {
                match &mut asset {
                    Asset::Animation(asset) => asset.canonicalize(&src_dir, &asset_parent),
                    Asset::Bitmap(asset) => asset.canonicalize(&src_dir, &asset_parent),
                    Asset::BitmapFont(asset) | Asset::Blob(asset) => {
                        asset.canonicalize(&src_dir, &asset_parent)
                    }
                    Asset::Material(asset) => asset.canonicalize(&src_dir, &asset_parent),
                    Asset::Mesh(asset) => asset.canonicalize(&src_dir, &asset_parent),
                    Asset::Scene(asset) => asset.canonicalize(&src_dir, &asset_parent),
                    _ => anyhow::bail!("content groups may only select bakeable assets"),
                }
            }
            asset = match asset {
                Asset::Bitmap(bitmap) => Asset::Bitmap(
                    bitmap.with_default_color_compression_if(selected.texture_compression),
                ),
                asset => asset,
            };
            let policy = StoragePolicy {
                animation: if matches!(asset, Asset::Animation(_)) {
                    anyhow::ensure!(
                        !selected.animation_conflict,
                        "conflicting animation storage policies for {}: {}",
                        asset_path.display(),
                        selected.groups.join(", ")
                    );
                    selected.animation
                } else {
                    content::AnimationCompression::None
                },
                segment: if debug_bake {
                    // set_segments checked that every enabled group fits in a segment ID.
                    selected.group as u16 + 1
                } else {
                    0
                },
                compression: selected.compression,
                texture_compression: selected.texture_compression,
            };
            planned.push((selected.path, policy, asset));
        }

        // Register every direct declaration before baking so direct policy always wins over an
        // inherited dependency policy, regardless of which top-level asset references it first.
        {
            let mut writer = writer.lock();
            for (_, policy, asset) in &planned {
                writer.register_direct_policy(asset.clone(), *policy)?;
            }
        }

        // Process each file we find as a separate runtime task.
        for (asset_path, policy, asset) in planned {
            info!("processing {}", asset_path.display());

            cargo_watches.re_run_if_changed(&asset_path);
            writer.lock().set_active_policy(policy);

            match asset {
                Asset::Animation(anim) => {
                    let writer = Arc::clone(&writer);
                    let src_dir = src_dir.clone();
                    let asset_path = asset_path.clone();
                    tasks.push(rt.spawn_blocking(move || {
                        anim.bake(&writer, src_dir, &asset_path)
                            .context(asset_path.as_os_str().to_string_lossy().into_owned())?;
                        Ok(())
                    }));
                }
                Asset::Bitmap(mut bitmap) => {
                    let writer = Arc::clone(&writer);
                    let src_dir = src_dir.clone();
                    let asset_path = asset_path.clone();
                    tasks.push(rt.spawn_blocking(move || {
                        bitmap
                            .bake_from_path(&writer, src_dir, Some(&asset_path))
                            .context(asset_path.as_os_str().to_string_lossy().into_owned())?;
                        Ok(())
                    }));
                }
                Asset::BitmapFont(blob) => {
                    let writer = Arc::clone(&writer);
                    let src_dir = src_dir.clone();
                    let asset_path = asset_path.clone();
                    tasks.push(rt.spawn_blocking(move || {
                        blob.bake_bitmap_font(&writer, src_dir, &asset_path)
                            .context(asset_path.as_os_str().to_string_lossy().into_owned())?;
                        Ok(())
                    }));
                }
                Asset::Blob(blob) => {
                    let writer = Arc::clone(&writer);
                    let src_dir = src_dir.clone();
                    let asset_path = asset_path.clone();
                    tasks.push(rt.spawn_blocking(move || {
                        blob.bake_from_path(&writer, &src_dir, &asset_path)
                            .context(asset_path.as_os_str().to_string_lossy().into_owned())?;
                        Ok(())
                    }));
                }
                Asset::Material(mut material) => {
                    let writer = Arc::clone(&writer);
                    let src_dir = src_dir.clone();
                    let asset_path = asset_path.clone();
                    let rt2 = rt.clone();
                    tasks.push(rt.spawn_blocking(move || {
                        material
                            .bake(&rt2, &writer, src_dir, Some(&asset_path))
                            .context(asset_path.as_os_str().to_string_lossy().into_owned())?;
                        Ok(())
                    }));
                }
                Asset::Mesh(mesh) => {
                    let writer = Arc::clone(&writer);
                    let src_dir = src_dir.clone();
                    let asset_path = asset_path.clone();
                    tasks.push(rt.spawn_blocking(move || {
                        mesh.bake(&writer, &src_dir, Some(&asset_path))
                            .context(asset_path.as_os_str().to_string_lossy().into_owned())?;
                        Ok(())
                    }));
                }
                Asset::Scene(scene) => {
                    let writer = Arc::clone(&writer);
                    let src_dir = src_dir.clone();
                    let asset_path = asset_path.clone();
                    let rt2 = rt.clone();
                    tasks.push(rt.spawn_blocking(move || {
                        scene
                            .bake(&rt2, &writer, &src_dir, &asset_path)
                            .context(asset_path.as_os_str().to_string_lossy().into_owned())?;
                        Ok(())
                    }));
                }
                _ => unreachable!("planning rejects non-bakeable assets"),
            }

            // IDs are assigned when an asset commits to Writer. Await each top-level asset before
            // spawning the next one so task completion timing cannot change the generated IDs.
            let task = tasks.pop().expect("asset branch must create one bake task");
            rt.block_on(task).context("spawned task failed")??;
        }

        let result: anyhow::Result<()> = rt.block_on(async {
            for task in tasks.into_iter() {
                task.await.context("spawned task failed")??;
            }

            let dst = dst.as_ref().to_path_buf();
            if let Some(parent) = dst.parent() {
                create_dir_all(parent).context("Unable to create directory")?;
            }

            let mut writer = Arc::try_unwrap(writer)
                .map_err(|_| anyhow::anyhow!("pak writer still has active users"))?
                .into_inner();
            if let Some(baker) = baker.as_deref_mut() {
                writer.bake_derived_assets(baker)?;
            }
            let parent = dst.parent().unwrap_or_else(|| Path::new("."));
            // Writer replaces its destination, so retain only the temporary path here.
            // Keep it beside the final archive so generation sidecars resolve identically.
            let staged_pak = NamedTempFile::new_in(parent)
                .context("creating staged pak file")?
                .into_temp_path();
            writer
                .write(&staged_pak)
                .context("Unable to write pak file")?;

            let mut reports = Vec::with_capacity(2);
            {
                let mut pak =
                    Self::open(&staged_pak).context("opening staged pak for lod reporting")?;
                for (extension, diagnostics) in
                    [("mesh-lods.csv", false), ("mesh-lod-diagnostics.csv", true)]
                {
                    let path = dst.with_extension(extension);
                    anyhow::ensure!(
                        !path.is_dir(),
                        "mesh lod report destination is a directory: {}",
                        path.display()
                    );
                    let report =
                        NamedTempFile::new_in(parent).context("creating staged mesh lod report")?;
                    if diagnostics {
                        pak.write_mesh_lod_diagnostics(report.path())
                    } else {
                        pak.write_mesh_lod_report(report.path())
                    }
                    .with_context(|| format!("writing mesh lod report {}", path.display()))?;
                    reports.push((report, path));
                }
            }

            // Publish complete reports first; any report failure must leave the archive intact.
            for (report, path) in reports {
                report
                    .persist(&path)
                    .map_err(|error| error.error)
                    .with_context(|| format!("publishing mesh lod report {}", path.display()))?;
            }
            staged_pak
                .persist(&dst)
                .map_err(|error| error.error)
                .context("publishing pak file")?;

            if let Ok(directory) = File::open(parent) {
                let _ = directory.sync_all();
            }

            Ok(())
        });

        result
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Rotation {
    /// A three component euler rotation.
    Euler([OrderedFloat<f32>; 3]),

    /// A four component quaternion rotation.
    Quaternion([OrderedFloat<f32>; 4]),
}

impl<'de> Rotation {
    /// Deserialize from any of absent or:
    ///
    /// euler xyz:
    /// .. = [1.0, 2.0, 3.0]
    ///
    /// quaternion xyzw:
    /// .. = [1.0, 2.0, 3.0, 0.0]
    fn de<D>(deserializer: D) -> Result<Option<Self>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RotationVisitor;

        impl<'de> Visitor<'de> for RotationVisitor {
            type Value = Option<Rotation>;

            fn expecting(&self, formatter: &mut Formatter) -> std::fmt::Result {
                formatter.write_str("floating point sequence of length 3 or 4")
            }

            fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let val: Vec<f32> = Deserialize::deserialize(SeqAccessDeserializer::new(seq))?;

                if !matches!(val.len(), 3 | 4) {
                    return Err(Error::custom("expected 3 or 4 values"));
                }

                for val in &val {
                    match val.classify() {
                        FpCategory::Zero | FpCategory::Normal => (),
                        _ => return Err(Error::custom("expected a normal floating point value")),
                    }
                }

                Ok(Some(if val.len() == 3 {
                    Rotation::Euler([
                        OrderedFloat(val[0]),
                        OrderedFloat(val[1]),
                        OrderedFloat(val[2]),
                    ])
                } else {
                    Rotation::Quaternion([
                        OrderedFloat(val[0]),
                        OrderedFloat(val[1]),
                        OrderedFloat(val[2]),
                        OrderedFloat(val[3]),
                    ])
                }))
            }
        }

        deserializer.deserialize_seq(RotationVisitor)
    }
}

impl<'de> Deserialize<'de> for Rotation {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Rotation::de(deserializer)?.ok_or_else(|| D::Error::custom("expected rotation"))
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{file_key, is_debug_bake},
        std::path::Path,
    };

    #[test]
    fn cargo_profile_controls_debug_baking_before_dependency_debug_assertions() {
        assert!(is_debug_bake(Some("debug")));
        assert!(!is_debug_bake(Some("release")));
        assert!(!is_debug_bake(Some("distribution")));
        assert_eq!(is_debug_bake(None), cfg!(debug_assertions));
    }

    #[test]
    fn file_keys_use_forward_slashes_on_every_platform() {
        let root = Path::new("project").join("art");
        let asset = root
            .join("kaykit")
            .join("adventurer")
            .join("barbarian.toml");

        assert_eq!(file_key(root, asset), "kaykit/adventurer/barbarian");
    }
}
