//! Stable recipe keys. Bump the domain version for incompatible encoding changes.
//!
//! v1: domain, NUL-terminated recipe tag, then fields in the order listed below or
//! at `recipe_fields!` call sites. Integers are little endian; lengths and `usize`
//! are u64. Options, booleans and nested variant tags use one byte. Strings are
//! length-prefixed UTF-8, collections start with their element count. The key is
//! the first eight bytes of the BLAKE3 digest interpreted as a little-endian u64.

use {
    super::{
        Asset, Euler, LodRequest, LodSettings, Rotation,
        bitmap::{BitmapChannel, BitmapSwizzle, MipQuality, MipSemantic},
        material::{ColorRef, EmissiveRef, MaterialAsset, MaterialParams, NormalRef, ScalarRef},
        mesh::{MaxIndex, Scale},
        scene::{AssetRef, Data},
    },
    crate::{
        AssetKey, OpacityMicromapPayloadKey,
        bitmap::{BitmapColor, BitmapCompression},
        mesh::VertexType,
        opacity_micromap::OpacityMicromapKey,
    },
    anyhow::{Context as _, Result, bail, ensure},
    blake3::Hasher,
    ordered_float::OrderedFloat,
    std::{
        collections::BTreeMap,
        path::{Component, Path, PathBuf},
    },
};

fn start(tag: &[u8]) -> Hasher {
    let mut hash = Hasher::new();
    hash.update(b"pak/recipe/v1\0").update(tag).update(&[0]);
    hash
}

fn finish(hash: Hasher) -> u64 {
    let mut bytes = [0; 8];
    hash.finalize_xof().fill(&mut bytes);
    u64::from_le_bytes(bytes)
}

impl Asset {
    /// Hash the canonicalized, authored recipe before applying pack defaults.
    pub(super) fn key(&self, root: &Path) -> Result<AssetKey> {
        macro_rules! key {
            ($ty:ident, $tag:literal, $($field:expr),+) => {{
                let mut out = Encoder { root, hash: start($tag) };
                $(out.field($field)?;)+
                crate::$ty::from_hash(finish(out.hash)).into()
            }};
        }

        Ok(match self {
            Self::Animation(anim) => key!(AnimationKey, b"animation", anim),
            Self::Bitmap(bitmap) => key!(BitmapKey, b"bitmap", bitmap),
            Self::BitmapFont(font) => key!(BitmapFontKey, b"bitmap-font", font),
            Self::Blob(blob) => key!(BlobKey, b"blob", blob),
            Self::ColorRgb(rgb, quality) => key!(BitmapKey, b"color-rgb", rgb, quality),
            Self::ColorRgba(rgba, quality) => key!(BitmapKey, b"color-rgba", rgba, quality),
            Self::Content(_) => bail!("content groups have no asset key"),
            Self::Material(material) => key!(MaterialKey, b"material", material),
            Self::MaterialParams(params) => key!(BitmapKey, b"material-params", params),
            Self::Mesh(mesh) => key!(MeshKey, b"mesh", mesh),
            Self::Scene(scene) => key!(SceneKey, b"scene", scene),
        })
    }
}

pub(super) fn opacity_micromap_key(key: OpacityMicromapKey) -> OpacityMicromapPayloadKey {
    let OpacityMicromapKey {
        mesh,
        primitive,
        material,
        source_mip,
        recipe,
    } = key;
    let mut hash = start(b"opacity-micromap");
    hash.update(&mesh.hash_value().to_le_bytes());
    hash.update(&primitive.to_le_bytes());
    hash.update(&material.hash_value().to_le_bytes());
    hash.update(&source_mip.to_le_bytes());
    hash.update(&recipe.0);
    OpacityMicromapPayloadKey::from_hash(finish(hash))
}

pub(super) struct Encoder<'a> {
    root: &'a Path,
    hash: Hasher,
}

impl Encoder<'_> {
    pub(super) fn field(&mut self, value: &impl RecipeField) -> Result<()> {
        value.encode(self)
    }

    fn byte(&mut self, value: u8) {
        self.hash.update(&[value]);
    }

    fn count(&mut self, value: usize) {
        self.hash.update(&(value as u64).to_le_bytes());
    }

    fn sequence<T: RecipeField>(&mut self, values: &[T]) -> Result<()> {
        self.count(values.len());
        for value in values {
            self.field(value)?;
        }
        Ok(())
    }

    fn text(&mut self, value: &str) {
        self.count(value.len());
        self.hash.update(value.as_bytes());
    }
}

pub(super) trait RecipeField {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()>;
}

// Destructure exhaustively so a new field requires an explicit encoding decision.
// Call this next to the definition for recipes with private fields.
macro_rules! recipe_fields {
    ($ty:ident { $($field:ident),+ $(,)? }) => {
        impl $crate::buf::identity::RecipeField for $ty {
            fn encode(&self, out: &mut $crate::buf::identity::Encoder<'_>) -> anyhow::Result<()> {
                let Self { $($field,)+ } = self;
                $(out.field($field)?;)+
                Ok(())
            }
        }
    };
}
pub(super) use recipe_fields;

macro_rules! variants {
    ($ty:ident { $($variant:ident $(($field:ident))? = $tag:literal),+ $(,)? }) => {
        impl RecipeField for $ty {
            fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
                match self {
                    $(Self::$variant $(($field))? => {
                        out.byte($tag);
                        $(out.field($field)?;)?
                    })+
                }
                Ok(())
            }
        }
    };
}

variants!(BitmapChannel { R = 0, G = 1, B = 2, A = 3 });
variants!(BitmapColor { Linear = 0, Srgb = 1 });
variants!(BitmapCompression { Bc1Rgb = 0, Bc1Srgb = 1, Bc3 = 2, Bc4 = 3, Bc5 = 4 });
variants!(BitmapSwizzle { One(c) = 1, Two(c) = 2, Three(c) = 3, Four(c) = 4 });
variants!(ColorRef { Asset(a) = 0, Path(p) = 1, Value(v) = 2 });
variants!(Data { Array(a) = 0, Bool(b) = 1, Float(f) = 2, Number(n) = 3, String(s) = 4 });
variants!(EmissiveRef { Asset(a) = 0, Path(p) = 1, Value(v) = 2 });
variants!(Euler { XYZ = 0, XZY = 1, YXZ = 2, YZX = 3, ZXY = 4, ZYX = 5 });
variants!(MaxIndex { U8 = 0, U16 = 1, Exact(n) = 2 });
variants!(MipQuality { Default = 0, High = 1 });
variants!(MipSemantic { Auto = 0, Color = 1, Data = 2, Normal = 3 });
variants!(NormalRef { Asset(a) = 0, Path(p) = 1 });
variants!(Rotation { Euler(e) = 0, Quaternion(q) = 1 });
variants!(ScalarRef { Asset(a) = 0, Path(p) = 1, Value(v) = 2 });
variants!(Scale { Array(a) = 0, Value(v) = 1 });

recipe_fields!(LodRequest { layout, simplify });
recipe_fields!(LodSettings {
    join,
    voxelize,
    voxel_size,
    voxel_max_cells,
    min_triangles,
    target_ratio,
    target_error,
    cluster_vertices,
    cluster_triangles,
    spatial_split_factor,
    orientation_weight,
    group_size,
    max_group_size,
    proximity_weight,
    alignment_weight,
    normal_weight,
    texture_weight,
    permissive_retry,
    lock_border,
    min_reduction,
    iteration_limit,
    regrouping_retries,
});
recipe_fields!(MaterialAsset {
    mip_quality,
    alpha_test,
    color,
    landscape,
    height,
    double_sided,
    emissive,
    metal,
    normal,
    occlusion,
    rough,
    transmission,
    data,
});
recipe_fields!(MaterialParams {
    mip_quality,
    height,
    metal,
    occlusion,
    rough,
    transmission,
});

impl RecipeField for bool {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
        out.byte(u8::from(*self));
        Ok(())
    }
}

impl RecipeField for i32 {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
        out.hash.update(&self.to_le_bytes());
        Ok(())
    }
}

impl RecipeField for u32 {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
        out.hash.update(&self.to_le_bytes());
        Ok(())
    }
}

impl RecipeField for usize {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
        out.count(*self);
        Ok(())
    }
}

impl RecipeField for OrderedFloat<f32> {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
        // OrderedFloat considers both zero signs equal and all NaNs equal.
        let bits = if self.0 == 0.0 {
            0
        } else if self.0.is_nan() {
            0x7fc0_0000
        } else {
            self.0.to_bits()
        };
        out.field(&bits)
    }
}

impl RecipeField for PathBuf {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
        // Existing sources have already had symlinks resolved by Canonicalize.
        // Only unresolved paths need a scratch buffer for lexical normalization.
        let normalized;
        let path = if self.is_relative() || self.components().any(|c| c == Component::ParentDir) {
            let mut path = if self.is_absolute() {
                PathBuf::new()
            } else {
                out.root.to_owned()
            };
            for part in self.components() {
                match part {
                    Component::CurDir => (),
                    Component::ParentDir => ensure!(path.pop(), "source escapes filesystem root"),
                    _ => path.push(part.as_os_str()),
                }
            }
            normalized = path;
            normalized.as_path()
        } else {
            self.as_path()
        };

        // Sources may be siblings of the project. Encode the number of `..`
        // steps and the remaining components, never the common host prefix.
        let mut base = out.root.components().peekable();
        let mut source = path.components().peekable();
        while base.peek().is_some() && base.peek() == source.peek() {
            base.next();
            source.next();
        }
        out.count(base.count());
        out.count(source.clone().count());
        for part in source {
            let Component::Normal(name) = part else {
                bail!("source cannot be made project-relative: {}", self.display());
            };
            out.text(name.to_str().context("non-UTF-8 recipe source path")?);
        }
        Ok(())
    }
}

impl RecipeField for String {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
        out.text(self);
        Ok(())
    }
}

impl RecipeField for VertexType {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
        out.byte(self.bits());
        Ok(())
    }
}

impl<T: RecipeField> RecipeField for AssetRef<T> {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
        match self {
            Self::Asset(asset) => {
                out.byte(0);
                out.field(asset)
            }
            Self::Path(path) => {
                out.byte(1);
                out.field(path)
            }
        }
    }
}

impl<T: RecipeField> RecipeField for BTreeMap<String, T> {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
        out.count(self.len());
        for (key, value) in self {
            out.text(key);
            out.field(value)?;
        }
        Ok(())
    }
}

impl<T: RecipeField> RecipeField for Option<T> {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
        out.byte(u8::from(self.is_some()));
        if let Some(value) = self {
            out.field(value)?;
        }
        Ok(())
    }
}

impl<T: RecipeField> RecipeField for Box<[T]> {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
        out.sequence(self)
    }
}

impl<T: RecipeField> RecipeField for Vec<T> {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
        out.sequence(self)
    }
}

impl<T: RecipeField, const N: usize> RecipeField for [T; N] {
    fn encode(&self, out: &mut Encoder<'_>) -> Result<()> {
        out.sequence(self)
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{Asset, AssetKey, BitmapColor, MipQuality, MipSemantic, opacity_micromap_key},
        crate::{
            AnimationKey, BitmapKey, MaterialKey, MeshKey,
            buf::{Canonicalize, bitmap::BitmapAsset, blob::BlobAsset, scene::SceneAsset},
            opacity_micromap::{OpacityMicromapKey, OpacityMicromapRecipe},
        },
        anyhow::Result,
        ordered_float::OrderedFloat,
        std::{collections::BTreeSet, fs, path::Path},
    };

    #[test]
    fn v1_vectors() -> Result<()> {
        let root = dunce::canonicalize(".")?;
        let anim = Asset::Animation(toml::from_str(
            "name = 'Walk'\nsrc = 'actors/walk.glb'\nexclude = ['root', 'hand']",
        )?);
        assert_eq!(
            anim.key(&root)?,
            AssetKey::Animation(AnimationKey::from_hash(0xb972_b937_98ff_cece))
        );

        let rgb = Asset::ColorRgb([-0.0, 0.5, 1.0].map(OrderedFloat), MipQuality::High);
        assert_eq!(
            rgb.key(&root)?,
            AssetKey::Bitmap(BitmapKey::from_hash(0xb073_5ba1_91a0_4fc4))
        );

        let key = opacity_micromap_key(OpacityMicromapKey {
            mesh: MeshKey::from_hash(0x0123_4567_89ab_cdef),
            primitive: 7,
            material: MaterialKey::from_hash(0xfedc_ba98_7654_3210),
            source_mip: 2,
            recipe: OpacityMicromapRecipe(std::array::from_fn(|i| i as u8)),
        });
        assert_eq!(key.hash_value(), 0x21c0_5f0b_86d9_8916);
        Ok(())
    }

    #[test]
    fn relocated_scene_uses_relative_sources_including_siblings() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = dunce::canonicalize(tmp.path())?;
        let first = base.join("first/art");
        let second = base.join("second/deeper/assets");
        let recipe = r#"
            [[ref]]
            mesh = { src = "../model.glb", blob = "../../shared.bin" }
            materials = [{ color = { src = "../paint.png" }, rough = "../rough.png" }, "../m.toml"]
        "#;
        let key = |root: &Path, recipe: &str| {
            let mut scene: SceneAsset = toml::from_str(recipe)?;
            scene.canonicalize(root, root.join("maps"));
            Asset::Scene(scene).key(root)
        };
        for root in [&first, &second] {
            fs::create_dir_all(root.join("maps"))?;
            fs::write(root.join("model.glb"), [])?;
            fs::write(root.join("../shared.bin"), [])?;
        }

        let expected = key(&first, recipe)?;
        fs::write(second.join("model.glb"), b"other source bytes")?;
        assert_eq!(expected, key(&second, recipe)?);
        assert_eq!(
            expected,
            key(&second, &recipe.replace("../paint", ".././paint"))?
        );
        assert_eq!(
            expected,
            key(
                &second,
                &recipe.replace("../model.glb", "/maps/../model.glb")
            )?
        );
        for changed in [
            recipe.replace("../../shared.bin", "../shared.bin"),
            recipe.replace("model.glb", "other.glb"),
            recipe.replace("paint.png", "other.png"),
            recipe.replace("m.toml", "other.toml"),
        ] {
            assert_ne!(expected, key(&first, &changed)?);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_use_the_canonical_target_and_paths_must_be_lossless() -> Result<()> {
        use std::{
            ffi::OsStr,
            os::unix::{ffi::OsStrExt as _, fs::symlink},
        };

        let tmp = tempfile::tempdir()?;
        let base = dunce::canonicalize(tmp.path())?;
        let root = base.join("art");
        fs::create_dir(&root)?;
        fs::write(base.join("source.bin"), [])?;
        symlink("../source.bin", root.join("alias.bin"))?;

        let mut linked = BlobAsset::new("alias.bin");
        linked.canonicalize(&root, &root);
        let target = Asset::Blob(BlobAsset::new("../source.bin"));
        assert_eq!(Asset::Blob(linked).key(&root)?, target.key(&root)?);
        let invalid = Asset::Blob(BlobAsset::new(root.join(OsStr::from_bytes(b"\xff"))));
        assert!(invalid.key(&root).is_err());
        Ok(())
    }

    #[test]
    fn raw_options_and_typed_metadata_are_preserved() -> Result<()> {
        let root = dunce::canonicalize(".")?;
        let key = |fields: &str| Asset::Mesh(toml::from_str(fields)?).key(&root);
        let raw = "src = 'm.glb'\ndata = { z = ['ab', 'c'], a = 0.0 }";
        let expected = key(raw)?;
        assert_eq!(
            expected,
            key("src = 'm.glb'\ndata = { a = -0.0, z = ['ab', 'c'] }")?
        );
        assert_ne!(expected, key(&raw.replace("0.0", "0"))?);
        assert_ne!(expected, key(&raw.replace("'ab', 'c'", "'a', 'bc'"))?);
        for option in [
            "inherit-lods = true",
            "lods = []",
            "lod = { target-ratio = 0.5 }",
            "min-lod-triangles = 64",
            "flip-x = false",
        ] {
            assert_ne!(expected, key(&format!("{raw}\n{option}"))?);
        }
        Ok(())
    }

    #[test]
    fn bitmap_keys_match_resolved_semantics_and_ordered_float_equality() -> Result<()> {
        let root = dunce::canonicalize(".")?;
        for (color, semantic) in [
            (BitmapColor::Linear, MipSemantic::Data),
            (BitmapColor::Srgb, MipSemantic::Color),
        ] {
            let auto = BitmapAsset::new(root.join("image.png"))
                .with_color(color)
                .with_mip_quality(MipQuality::High);
            let explicit = auto
                .clone()
                .with_material_quality(MipQuality::High, semantic);
            let normal = auto
                .clone()
                .with_material_quality(MipQuality::High, MipSemantic::Normal);
            let key = Asset::Bitmap(auto).key(&root)?;
            assert_eq!(key, Asset::Bitmap(explicit).key(&root)?);
            assert_ne!(key, Asset::Bitmap(normal).key(&root)?);
        }

        let rgb = |value| Asset::ColorRgb([OrderedFloat(value); 3], MipQuality::Default);
        assert_eq!(
            rgb(f32::NAN).key(&root)?,
            rgb(f32::from_bits(0xffc0_0001)).key(&root)?
        );
        assert_ne!(rgb(0.0).key(&root)?, rgb(1.0).key(&root)?);
        Ok(())
    }

    #[test]
    fn recipe_domains_are_distinct_even_for_the_same_source() -> Result<()> {
        let root = dunce::canonicalize(".")?;
        let source = BlobAsset::new(root.join("fonts/menu.fnt"));
        let blob = Asset::Blob(source.clone()).key(&root)?.as_blob().unwrap();
        let font = Asset::BitmapFont(source)
            .key(&root)?
            .as_bitmap_font()
            .unwrap();
        assert_ne!(blob.hash_value(), font.hash_value());

        let mut keys = BTreeSet::new();
        for asset in [
            Asset::Bitmap(BitmapAsset::new("image.png")),
            Asset::ColorRgb([OrderedFloat(1.0); 3], MipQuality::Default),
            Asset::ColorRgba([OrderedFloat(1.0); 4], MipQuality::Default),
            Asset::MaterialParams(toml::from_str("")?),
        ] {
            assert!(keys.insert(asset.key(&root)?.as_bitmap().unwrap()));
        }
        assert!(Asset::Content(toml::from_str("")?).key(&root).is_err());
        Ok(())
    }
}
