#![cfg(feature = "bake")]

use {
    gltf::binary::{Glb, Header},
    pak::{
        AssetKey, Pak as _, PakBuf,
        anim::{AnimationFormat, Interpolation, Outputs, Transform},
    },
    serde_json::{Value, json},
    std::{borrow::Cow, fs, path::Path},
};

fn write_source(path: &Path, document: &Value, bytes: &[u8]) {
    let json = serde_json::to_vec(document).unwrap();
    if path.extension().unwrap() == "glb" {
        let glb = Glb {
            header: Header {
                magic: *b"glTF",
                version: 2,
                length: 0,
            },
            json: Cow::Borrowed(&json),
            bin: Some(Cow::Borrowed(bytes)),
        };
        fs::write(path, glb.to_vec().unwrap()).unwrap();
    } else {
        fs::write(path.with_extension("bin"), bytes).unwrap();
        fs::write(path, json).unwrap();
    }
}

#[test]
fn animation_import_skips_images_and_preserves_channels_and_archive_bytes() {
    for extension in ["gltf", "glb"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let source = root.join(format!("source.{extension}"));
        let bytes = [0.0_f32, 1.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .chain(*b"bad!")
            .collect::<Vec<_>>();
        let mut document = json!({
            "asset": {"version": "2.0"},
            "buffers": [{"byteLength": bytes.len()}],
            "bufferViews": [
                {"buffer": 0, "byteLength": 8},
                {"buffer": 0, "byteOffset": 8, "byteLength": 24},
                {"buffer": 0, "byteOffset": 32, "byteLength": 4},
            ],
            "accessors": [
                {
                    "bufferView": 0, "componentType": 5126, "count": 2, "type": "SCALAR",
                    "min": [0], "max": [1],
                },
                {"bufferView": 1, "componentType": 5126, "count": 2, "type": "VEC3"},
            ],
            "nodes": [{"name": "Root"}, {"name": "Excluded"}],
            "animations": [
                {
                    "name": "Idle",
                    "samplers": [{"input": 0, "output": 1, "interpolation": "STEP"}],
                    "channels": [{"sampler": 0, "target": {"node": 0, "path": "translation"}}],
                },
                {
                    "name": "Walk",
                    "samplers": [{"input": 0, "output": 1}],
                    "channels": [
                        {"sampler": 0, "target": {"node": 0, "path": "translation"}},
                        {"sampler": 0, "target": {"node": 1, "path": "translation"}},
                    ],
                },
            ],
        });
        if extension == "gltf" {
            document["buffers"][0]["uri"] = json!("source.bin");
        }

        write_source(&source, &document, &bytes);
        fs::write(
            root.join("first.toml"),
            format!("[animation]\nsrc = 'source.{extension}'\n"),
        )
        .unwrap();
        fs::write(
            root.join("walk.toml"),
            format!(
                "[animation]\nsrc = 'source.{extension}'\nname = 'Walk'\nexclude = ['Excluded']\n"
            ),
        )
        .unwrap();
        let manifest = root.join("pak.toml");
        fs::write(
            &manifest,
            "[[content.group]]\nassets = ['first.toml', 'walk.toml']\n",
        )
        .unwrap();
        let original = root.join("original.pak");
        PakBuf::bake_with_dir_without_cargo_watches(&manifest, &original, root).unwrap();

        document["images"] = if extension == "glb" {
            json!([{"bufferView": 2, "mimeType": "image/png"}])
        } else {
            fs::write(root.join("invalid.png"), b"not a png").unwrap();
            json!([{"uri": "missing.png"}, {"uri": "invalid.png"}])
        };
        write_source(&source, &document, &bytes);
        assert!(gltf::import(&source).is_err());

        let output = root.join("images.pak");
        PakBuf::bake_with_dir_without_cargo_watches(&manifest, &output, root).unwrap();
        let bytes = fs::read(original).unwrap();
        assert_eq!(&bytes[..20], b"ATTACKGOAT-PAK-V1.13");
        assert_eq!(bytes, fs::read(&output).unwrap());

        let mut pak = PakBuf::open(output).unwrap();
        for (name, interpolation) in [
            ("first", Interpolation::Step),
            ("walk", Interpolation::Linear),
        ] {
            let key = pak.animation(name).unwrap();
            assert!(pak.read_compressed_animation(key).unwrap().is_none());
            let animation = pak.read_animation(key).unwrap();
            assert_eq!(animation.channels().len(), 1);
            let channel = &animation.channels()[0];
            assert_eq!(channel.target(), "Root");
            assert_eq!(channel.inputs(), [0, 1000]);
            assert_eq!(channel.interpolation(), interpolation);
            assert_eq!(
                channel.outputs(),
                &Outputs::Translations(vec![[0.0, 0.0, 0.0], [1.0, 2.0, 3.0]])
            );
        }
    }
}

fn skinned_source(root: &Path) {
    let bytes = [
        0.125_f32, 0.625, 0.0, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.6, 0.8,
        1.0, 1.0, 1.0, 1.0, 1.0, 1.0,
    ]
    .into_iter()
    .flat_map(f32::to_le_bytes)
    .collect::<Vec<_>>();
    let mut channels = Vec::new();
    for node in [0, 1] {
        for (sampler, property) in ["translation", "rotation", "scale"].into_iter().enumerate() {
            channels.push(json!({"sampler": sampler, "target": {"node": node, "path": property}}));
        }
    }
    let document = json!({
        "asset": {"version": "2.0"},
        "buffers": [{"byteLength": bytes.len()}],
        "bufferViews": [
            {"buffer": 0, "byteLength": 8},
            {"buffer": 0, "byteOffset": 8, "byteLength": 24},
            {"buffer": 0, "byteOffset": 32, "byteLength": 32},
            {"buffer": 0, "byteOffset": 64, "byteLength": 24},
        ],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": 2, "type": "SCALAR", "min": [0.125], "max": [0.625]},
            {"bufferView": 1, "componentType": 5126, "count": 2, "type": "VEC3"},
            {"bufferView": 2, "componentType": 5126, "count": 2, "type": "VEC4"},
            {"bufferView": 3, "componentType": 5126, "count": 2, "type": "VEC3"},
        ],
        "nodes": [{"name": "Root", "children": [1]}, {"name": "Child"}],
        "skins": [{"joints": [1, 0]}],
        "animations": [{
            "samplers": [{"input": 0, "output": 1}, {"input": 0, "output": 2},
                         {"input": 0, "output": 3, "interpolation": "STEP"}],
            "channels": channels
        }],
    });
    for name in ["sampled", "original"] {
        write_source(&root.join(format!("{name}.glb")), &document, &bytes);
        fs::write(
            root.join(format!("{name}.toml")),
            format!("[animation]\nsrc = '{name}.glb'"),
        )
        .unwrap();
    }
    fs::copy(root.join("sampled.toml"), root.join("alias.toml")).unwrap();
}

#[test]
fn mixed_animation_storage_preserves_aliases_and_independent_reads() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    skinned_source(root);
    let manifest = root.join("pak.toml");
    fs::write(
        &manifest,
        r#"
        [content]
        compression = 'snap'
        animation-compression = 'acl'
        [[content.group]]
        assets = ['sampled.toml', 'alias.toml']
        [[content.group]]
        animation-compression = 'none'
        assets = ['original.toml']
    "#,
    )?;
    let path = root.join("mixed.pak");
    PakBuf::bake_with_dir_without_cargo_watches(&manifest, &path, root)?;
    assert_eq!(&fs::read(&path)?[..20], b"ATTACKGOAT-PAK-V1.13");
    let mut pak = PakBuf::open(&path)?;
    assert!(pak.validate_hash()?);
    assert_eq!(pak.animation_count(), 2);
    let key = pak.animation("sampled").unwrap();
    let alias = pak.animation("alias").unwrap();
    assert_eq!(alias, key);
    assert!(
        pak.entries()
            .any(|entry| entry == ("alias", AssetKey::Animation(key)))
    );
    assert_eq!(pak.animation_keys().filter(|&k| k == key).count(), 1);
    assert!(pak.animation("missing").is_none());
    let original = pak.animation("original").unwrap();
    assert!(pak.read_compressed_animation(original)?.is_none());
    let source = pak.read_animation(original)?;
    assert_eq!(source.channels()[0].inputs(), [125, 625]);
    let clip = pak.read_compressed_animation(key)?.unwrap();
    assert_eq!(clip.format(), AnimationFormat::Acl);
    assert_eq!(clip.as_bytes().as_ptr().align_offset(16), 0);
    assert_eq!(clip.targets(), ["Child", "Root"]);
    assert_eq!(clip.first_millis(), 125);
    assert_eq!(clip.duration_millis(), 500);
    assert_eq!(clip.sample_count(), 63);
    assert_eq!(clip.sample_interval_millis(), 8);
    assert_eq!(clip.endpoint(), &*source.uniform(8)?.endpoint);
    assert_eq!(
        clip.as_bytes(),
        pak.read_compressed_animation(alias)?.unwrap().as_bytes()
    );
    let decoded = pak.read_animation(key)?;
    assert_eq!(decoded, pak.read_animation(alias)?);
    assert_ne!(source, decoded);
    drop(pak);

    assert_eq!(decoded, clip.decompress()?);
    for (before, after) in source.channels().iter().zip(decoded.channels()) {
        assert_eq!(after.target(), before.target());
        assert_eq!(after.interpolation(), before.interpolation());
        assert_eq!(&after.inputs()[62..], &[621, 625]);
    }
    let dense = decoded.uniform(8)?;
    let mut out = [Transform::default(); 2];
    assert!(clip.decode_row_into(63, &mut out).is_err());
    assert!(clip.decode_row_into(0, &mut out[..1]).is_err());
    for (i, row) in dense.samples.chunks_exact(2).enumerate() {
        clip.decode_row_into(i as u32, &mut out)?;
        assert_eq!(row, out);
    }
    assert_eq!(&*dense.endpoint, clip.endpoint());

    // Both APIs and the alias must use the same stored stream.
    let mut damaged = 0;
    for entry in fs::read_dir(root)? {
        let file = entry?.path();
        if !matches!(
            file.extension().and_then(|s| s.to_str()),
            Some("pak" | "pakseg")
        ) {
            continue;
        }
        let mut data = fs::read(&file)?;
        let mut tail = &mut data[..];
        while let Some(start) = tail
            .windows(clip.as_bytes().len())
            .position(|w| w == clip.as_bytes())
        {
            tail[start + 4] ^= 1;
            tail = &mut tail[start + clip.as_bytes().len()..];
            damaged += 1;
        }
        fs::write(file, data)?;
    }
    assert_eq!(damaged, 1);
    let mut pak = PakBuf::open(&path)?;
    assert_eq!(pak.read_animation(original)?, source);
    assert!(pak.read_compressed_animation(alias).is_err());
    assert!(pak.read_animation(key).is_err());
    Ok(())
}

#[test]
fn animation_policies_reject_conflicts_and_incomplete_skins() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    skinned_source(root);
    let manifest = root.join("pak.toml");
    let path = root.join("test.pak");
    for other in ["alias", "sampled"] {
        fs::write(
            &manifest,
            format!(
                r#"
            [[content.group]]
            animation-compression = 'acl'
            assets = ['sampled.toml']
            [[content.group]]
            assets = ['{other}.toml']
        "#
            ),
        )?;
        let err = PakBuf::bake_with_dir_without_cargo_watches(&manifest, &path, root).unwrap_err();
        assert!(format!("{err:#}").contains("conflicting"), "{err:#}");
    }
    fs::write(
        root.join("sampled.toml"),
        "[animation]\nsrc = 'sampled.glb'\nexclude = ['Child']",
    )?;
    fs::write(
        &manifest,
        "[[content.group]]\nanimation-compression = 'acl'\nassets = ['sampled.toml']",
    )?;
    let err = PakBuf::bake_with_dir_without_cargo_watches(manifest, path, root).unwrap_err();
    assert!(format!("{err:#}").contains("excluded channels"), "{err:#}");
    Ok(())
}
