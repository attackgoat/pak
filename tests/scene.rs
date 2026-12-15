#![cfg(feature = "bake")]

use {
    glam::{EulerRot, Quat},
    pak::{AssetKey, MaterialParameterFlags, Pak as _, PakBuf},
    std::{
        collections::BTreeSet,
        fs,
        io::{Error, Read as _},
        path::{Path, PathBuf},
        sync::LazyLock,
    },
};

const EPSILON: f32 = 0.0001;

static CARGO_MANIFEST_DIR: LazyLock<PathBuf> =
    LazyLock::new(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
static TESTS_DATA_DIR: LazyLock<PathBuf> = LazyLock::new(|| CARGO_MANIFEST_DIR.join("tests/data"));

#[test]
fn deserialize_scene_materials() -> Result<(), Error> {
    let directory = tempfile::tempdir()?;
    let pak_dst = directory.path().join("test.pak");
    PakBuf::bake(TESTS_DATA_DIR.join("scene/pak.toml"), &pak_dst).unwrap();

    let mut pak = PakBuf::open(&pak_dst)?;
    let key = pak.scene("scene").unwrap();
    let scene_01 = pak.read_scene(key)?;
    let find_ref = |id| scene_01.refs().find(|r| r.id() == Some(id));

    {
        let mesh_ref = find_ref("mesh-with-one-material").unwrap();

        assert_eq!(mesh_ref.translation(), [1.0, 2.0, 3.0]);

        let (x, y, z) = Quat::from_array(mesh_ref.rotation()).to_euler(EulerRot::XYZ);
        assert!((x - 4f32.to_radians()).abs() < EPSILON);
        assert!((y - 5f32.to_radians()).abs() < EPSILON);
        assert!((z - 6f32.to_radians()).abs() < EPSILON);

        assert_eq!(mesh_ref.materials().len(), 1);

        let material = pak.read_material(mesh_ref.materials()[0]).unwrap();
        assert!(material.alpha_test);
        assert!(material.params.is_some());
        assert_eq!(
            material.params_used,
            MaterialParameterFlags::METAL
                | MaterialParameterFlags::HEIGHT
                | MaterialParameterFlags::TRANSMISSION
        );
        assert!(!material.params_used.contains(MaterialParameterFlags::ROUGH));
    }

    {
        let mesh_ref = find_ref("mesh-with-zero-materials").unwrap();

        assert_eq!(mesh_ref.materials().len(), 0);
    }

    {
        let mesh_ref = find_ref("mesh-with-two-materials-same").unwrap();

        assert_eq!(mesh_ref.materials().len(), 2);
        assert_eq!(mesh_ref.materials()[0], mesh_ref.materials()[1]);
    }

    {
        let mesh_ref = find_ref("mesh-with-two-materials-different").unwrap();

        assert_eq!(mesh_ref.materials().len(), 2);
        assert_ne!(mesh_ref.materials()[0], mesh_ref.materials()[1]);
    }

    {
        let mesh_ref = find_ref("just data").unwrap();

        let my_value = mesh_ref.data("my-value").unwrap();
        assert!(my_value.is_f32());
        assert_eq!(my_value.as_f32(), Some(42.0));

        let another_value = mesh_ref.data("another-value").unwrap();
        assert!(another_value.is_str());
        assert_eq!(another_value.as_str(), Some("foo"));

        let bar = mesh_ref.data("bar").unwrap();
        assert!(bar.is_iter());

        let mut bar_iter = bar.as_iter().unwrap();

        let next = bar_iter.next().unwrap();
        assert!(next.is_i32());
        assert_eq!(next.as_i32(), Some(1));

        let next = bar_iter.next().unwrap();
        assert!(next.is_i32());
        assert_eq!(next.as_i32(), Some(2));

        let next = bar_iter.next().unwrap();
        assert!(next.is_i32());
        assert_eq!(next.as_i32(), Some(3));

        let next = bar_iter.next().unwrap();
        assert!(next.is_str());
        assert_eq!(next.as_str(), Some("banana"));
    }

    Ok(())
}

#[test]
fn bake_with_generated_content_file() -> Result<(), Error> {
    let generated_dir =
        std::env::temp_dir().join(format!("pak-generated-content-{}", std::process::id()));
    fs::create_dir_all(&generated_dir)?;

    let pak_src = generated_dir.join("pak.toml");
    let pak_dst = generated_dir.join("scene.pak");
    fs::write(
        &pak_src,
        "[content]\ncompression = 'snap'\n\n[[content.group]]\nassets = ['scene/scene.toml']\n",
    )?;

    PakBuf::bake_with_dir(&pak_src, &pak_dst, &*TESTS_DATA_DIR).unwrap();

    let source_files = PakBuf::source_files_with_dir(&pak_src, &*TESTS_DATA_DIR).unwrap();
    assert!(source_files.contains(&pak_src));
    assert!(source_files.contains(&TESTS_DATA_DIR.join("scene/scene.toml")));
    assert!(source_files.contains(&TESTS_DATA_DIR.join("scene/mesh_01.toml")));
    assert!(source_files.contains(&TESTS_DATA_DIR.join("scene/material_01.toml")));

    let mut pak = PakBuf::open(&pak_dst)?;
    pak.read_scene(pak.scene("scene/scene").unwrap())?;

    Ok(())
}

fn bake_scene_dependencies(dir: &Path) -> anyhow::Result<PakBuf> {
    fs::copy(TESTS_DATA_DIR.join("scene/cube.glb"), dir.join("cube.glb"))?;
    let material = "[material]\ncolor = '#ffffff'\n";
    fs::write(dir.join("material-a.toml"), material)?;
    fs::write(dir.join("material-b.toml"), material)?;
    fs::write(
        dir.join("mesh.toml"),
        "[mesh]\nsrc = 'cube.glb'\ninherit-lods = false\nlods = []\noptimize = false\n",
    )?;

    let inline_mesh = "{ src = 'cube.glb', inherit-lods = false, lods = [], optimize = false }";
    let mut scene = String::from("[scene]\n");
    for index in 0..32 {
        let material = match index {
            1 => "'material-b.toml'",
            3 => "{ color = '#ffffff' }",
            _ => "'material-a.toml'",
        };
        let mesh = if index == 2 {
            "'mesh.toml'"
        } else {
            inline_mesh
        };
        scene.push_str(&format!(
            "\n[[scene.ref]]\nmaterials = [{material}]\nmesh = {mesh}\n"
        ));
    }
    fs::write(dir.join("scene.toml"), scene)?;
    fs::copy(dir.join("scene.toml"), dir.join("alias.toml"))?;
    fs::write(
        dir.join("inline.toml"),
        "[[scene.ref]]\nmesh = { src = '/cube.glb', offset = [5.0, 0.0, 0.0] }\n\
         materials = [{ color = '#112233' }]\n",
    )?;
    fs::write(
        dir.join("pak.toml"),
        "[[content.group]]\nname = 'shared'\nassets = ['scene.toml', 'alias.toml']\n\
         [[content.group]]\nname = 'inline'\nassets = ['inline.toml']\n",
    )?;

    let destination = dir.join("scene.pak");
    PakBuf::bake_with_dir_without_cargo_watches(dir.join("pak.toml"), &destination, dir)?;
    Ok(PakBuf::open(destination)?)
}

#[test]
fn parallel_scene_bakes_preserve_aliases_and_inline_keys_across_roots() -> anyhow::Result<()> {
    let first = tempfile::tempdir()?;
    let second = tempfile::tempdir()?;
    let (left, right) = rayon::join(
        || bake_scene_dependencies(first.path()),
        || bake_scene_dependencies(second.path()),
    );
    let mut pak = left?;
    let mut other = right?;
    assert!(pak.entries().eq(other.entries()));
    assert!(pak.segment_file_names().eq(other.segment_file_names()));
    for name in std::iter::once("scene.pak").chain(pak.segment_file_names()) {
        assert_eq!(
            fs::read(first.path().join(name))?,
            fs::read(second.path().join(name))?
        );
    }

    let scene = pak.scene("scene").unwrap();
    let inline = pak.scene("inline").unwrap();
    let material = pak.material("material-a").unwrap();
    let mesh = pak.mesh("mesh").unwrap();
    assert_eq!(
        pak.entries().collect::<Vec<_>>(),
        [
            ("alias", AssetKey::Scene(scene)),
            ("inline", AssetKey::Scene(inline)),
            ("material-a", AssetKey::Material(material)),
            ("material-b", AssetKey::Material(material)),
            ("mesh", AssetKey::Mesh(mesh)),
            ("scene", AssetKey::Scene(scene)),
        ]
    );
    assert_eq!(
        pak.scene_keys().collect::<BTreeSet<_>>(),
        BTreeSet::from([scene, inline])
    );
    let shared = pak.read_scene(scene)?;
    assert_eq!(shared.refs().len(), 32);
    for reference in shared.refs() {
        assert_eq!(reference.materials(), &[material]);
        assert_eq!(reference.mesh(), Some(mesh));
    }

    let inline_scene = pak.read_scene(inline)?;
    let reference = inline_scene.refs().next().unwrap();
    let inline_mesh = reference.mesh().unwrap();
    let inline_material = reference.materials()[0];
    assert_ne!(mesh, inline_mesh);
    assert_ne!(material, inline_material);
    assert_eq!(pak.mesh_count(), 2);
    assert_eq!(pak.material_count(), 2);
    assert_eq!(
        pak.mesh_keys().collect::<BTreeSet<_>>(),
        BTreeSet::from([mesh, inline_mesh])
    );
    assert_eq!(
        pak.material_keys().collect::<BTreeSet<_>>(),
        BTreeSet::from([material, inline_material])
    );

    // Keys from the first archive must resolve even without aliases in the second.
    assert!(!other.read_mesh(inline_mesh)?.primitives().is_empty());
    let white = pak.read_material(material).unwrap().color;
    let color = pak.read_material(inline_material).unwrap().color;
    assert_eq!(other.read_material(inline_material).unwrap().color, color);
    assert_eq!(
        pak.bitmap_keys().collect::<BTreeSet<_>>(),
        BTreeSet::from([white, color])
    );
    assert_eq!(
        other.read_bitmap(color)?.pixels(),
        &[0x11, 0x22, 0x33, 0xff]
    );
    Ok(())
}

#[test]
fn transitive_direct_aggregate_uses_its_own_policy_for_dependencies() -> Result<(), Error> {
    let generated_dir =
        std::env::temp_dir().join(format!("pak-direct-aggregate-{}", std::process::id()));
    fs::create_dir_all(&generated_dir)?;
    fs::copy(
        TESTS_DATA_DIR.join("scene/cube.glb"),
        generated_dir.join("cube.glb"),
    )?;
    fs::write(generated_dir.join("payload.bin"), b"mesh dependency")?;
    fs::write(
        generated_dir.join("z-mesh.toml"),
        "[mesh]\nsrc = 'cube.glb'\nblob = 'payload.bin'\ninherit-lods = false\nlods = []\noptimize = false\n",
    )?;
    fs::write(
        generated_dir.join("a-scene.toml"),
        "[scene]\n\n[[scene.ref]]\nmesh = 'z-mesh.toml'\n",
    )?;
    let manifest = generated_dir.join("pak.toml");
    fs::write(
        &manifest,
        "[[content.group]]\nname = 'scene'\ncompression = 'brotli'\nassets = ['a-scene.toml']\n\n[[content.group]]\nname = 'mesh'\ncompression = 'none'\nassets = ['z-mesh.toml']\n",
    )?;
    let destination = generated_dir.join("scene.pak");

    PakBuf::bake(&manifest, &destination).unwrap();
    let mut pak = PakBuf::open(&destination)?;
    let scene = pak.read_scene(pak.scene("a-scene").unwrap())?;
    let mesh = scene.refs().next().unwrap().mesh().unwrap();
    assert_eq!(pak.mesh("z-mesh"), Some(mesh));
    let blob = pak.read_mesh(mesh)?.blob().unwrap();
    assert_eq!(pak.blob("payload.bin"), Some(blob));
    let mut dependency = pak.stream_blob(blob)?;
    let mut bytes = Vec::new();
    dependency.read_to_end(&mut bytes)?;
    assert_eq!(bytes, b"mesh dependency");
    drop(dependency);

    if let Some(mesh_sidecar) = pak
        .segment_file_names()
        .find(|name| name.starts_with("group-1-mesh."))
    {
        fs::remove_file(generated_dir.join(mesh_sidecar))?;
    }
    let mut dependency = pak.stream_blob(blob)?;
    let mut bytes = Vec::new();
    dependency.read_to_end(&mut bytes)?;
    assert_eq!(bytes, b"mesh dependency");

    fs::remove_dir_all(generated_dir)?;
    Ok(())
}
