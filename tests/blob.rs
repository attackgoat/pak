#[cfg(feature = "bake")]
use {
    pak::{AssetKey, BlobKey, Pak as _, PakBuf},
    std::{
        collections::{BTreeMap, BTreeSet},
        fs,
        io::{Error, ErrorKind, Read as _, Seek as _, SeekFrom, Write as _},
        path::PathBuf,
        sync::LazyLock,
    },
};

#[cfg(feature = "bake")]
static CARGO_MANIFEST_DIR: LazyLock<PathBuf> =
    LazyLock::new(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
#[cfg(feature = "bake")]
static TESTS_DATA_DIR: LazyLock<PathBuf> = LazyLock::new(|| CARGO_MANIFEST_DIR.join("tests/data"));

#[cfg(feature = "bake")]
#[test]
fn bake_blob_asset_toml() -> Result<(), Error> {
    let data_dir = TESTS_DATA_DIR.join("blob");
    let pak_src = data_dir.join("pak.toml");
    let pak_dst = std::env::temp_dir().join(format!("pak-blob-{}.pak", std::process::id()));

    PakBuf::bake(&pak_src, &pak_dst).unwrap();

    let source_files = PakBuf::source_files(&pak_src).unwrap();
    assert!(source_files.contains(&pak_src));
    assert!(source_files.contains(&data_dir.join("payload.toml")));
    assert!(source_files.contains(&data_dir.join("payload.bin")));
    assert!(source_files.contains(&data_dir.join("payload.name.bin.toml")));
    assert!(source_files.contains(&data_dir.join("payload.name.bin")));

    let mut pak = PakBuf::open(&pak_dst)?;
    assert!(pak.validate_hash()?);
    assert_eq!(pak.blob_count(), 2);
    assert_eq!(
        pak.read_blob(pak.blob("payload").unwrap())?,
        b"blob payload\n".to_vec()
    );
    assert_eq!(
        pak.read_blob(pak.blob("payload.name.bin").unwrap())?,
        b"dotted blob payload\n".to_vec()
    );

    fs::remove_file(pak_dst)?;

    Ok(())
}

#[cfg(feature = "bake")]
#[test]
fn bitmap_font_and_raw_blob_from_the_same_source_have_distinct_keys() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let definition = "info face=\"Test\" size=1\n\
                      common lineHeight=1 base=1 scaleW=1 scaleH=1 pages=1\n\
                      page id=0 file=\"page.png\"\n\
                      chars count=1\n\
                      char id=65 x=0 y=0 width=1 height=1 xoffset=0 yoffset=0 xadvance=1 page=0\n";
    fs::write(root.join("font.fnt"), definition)?;
    image::RgbaImage::from_pixel(1, 1, image::Rgba([255; 4])).save(root.join("page.png"))?;
    fs::write(root.join("font.toml"), "[bitmap-font]\nsrc = 'font.fnt'\n")?;
    fs::write(
        root.join("pak.toml"),
        "[[content.group]]\nassets = ['font.toml', 'font.fnt']\n",
    )?;

    let output = root.join("fonts.pak");
    PakBuf::bake(root.join("pak.toml"), &output)?;
    let mut pak = PakBuf::open(output)?;
    let font = pak.bitmap_font("font").unwrap();
    let blob = pak.blob("font.fnt").unwrap();
    assert_ne!(font.hash_value(), blob.hash_value());
    assert_eq!(pak.blob("font"), None);
    assert_eq!(pak.bitmap_font("font.fnt"), None);
    assert!(pak.bitmap_font_keys().eq([font]));
    assert!(
        pak.entries()
            .any(|entry| entry == ("font", AssetKey::BitmapFont(font)))
    );
    assert_eq!(pak.read_bitmap_font(font)?.def(), definition);
    assert_eq!(pak.read_blob(blob)?, definition.as_bytes());
    Ok(())
}

#[cfg(feature = "bake")]
#[test]
fn bake_with_dir_resolves_project_rooted_asset_globs() -> Result<(), Error> {
    let generated_dir =
        std::env::temp_dir().join(format!("pak-project-rooted-{}", std::process::id()));
    fs::create_dir_all(&generated_dir)?;

    let pak_src = generated_dir.join("pak.toml");
    let pak_dst = generated_dir.join("blob.pak");
    fs::write(
        &pak_src,
        "[content]\ncompression = 'snap'\n\n[[content.group]]\nassets = ['/blob/payload.toml']\n",
    )?;

    PakBuf::bake_with_dir(&pak_src, &pak_dst, &*TESTS_DATA_DIR).unwrap();

    let source_files = PakBuf::source_files_with_dir(&pak_src, &*TESTS_DATA_DIR).unwrap();
    assert!(source_files.contains(&pak_src));
    assert!(source_files.contains(&TESTS_DATA_DIR.join("blob/payload.toml")));
    assert!(source_files.contains(&TESTS_DATA_DIR.join("blob/payload.bin")));

    let mut pak = PakBuf::open(&pak_dst)?;
    assert!(pak.validate_hash()?);
    assert_eq!(pak.blob_count(), 1);
    assert_eq!(
        pak.read_blob(pak.blob("blob/payload").unwrap())?,
        b"blob payload\n".to_vec()
    );

    fs::remove_dir_all(generated_dir)?;

    Ok(())
}

#[cfg(feature = "bake")]
#[test]
fn hash_validation_is_explicit() -> Result<(), Error> {
    let generated_dir =
        std::env::temp_dir().join(format!("pak-hash-validation-{}", std::process::id()));
    fs::create_dir_all(&generated_dir)?;

    let pak_src = generated_dir.join("pak.toml");
    let pak_dst = generated_dir.join("blob.pak");
    fs::write(
        &pak_src,
        "[content]\ncompression = 'snap'\n\n[[content.group]]\nassets = ['/blob/payload.toml']\n",
    )?;

    PakBuf::bake_with_dir(&pak_src, &pak_dst, &*TESTS_DATA_DIR).unwrap();
    assert!(PakBuf::open(&pak_dst)?.validate_hash()?);

    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&pak_dst)?;
    file.seek(SeekFrom::End(-1))?;
    let mut byte = [0];
    file.read_exact(&mut byte)?;
    file.seek(SeekFrom::End(-1))?;
    file.write_all(&[byte[0].wrapping_add(1)])?;
    drop(file);

    let pak = PakBuf::open(&pak_dst)?;
    assert!(!pak.validate_hash()?);

    fs::remove_dir_all(generated_dir)?;

    Ok(())
}

#[cfg(feature = "bake")]
#[test]
fn parallel_bakes_preserve_blob_keys_and_sidecars_across_roots() -> anyhow::Result<()> {
    let mut expected = None;
    for workers in [1, 4, 4] {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        for idx in 0..32 {
            fs::write(
                root.join(format!("asset_{idx:02}.bin")),
                vec![idx as u8; idx * 4096 + 1],
            )?;
        }
        fs::write(root.join("alias.toml"), "[blob]\nsrc = '/asset_31.bin'\n")?;
        fs::write(
            root.join("pak.toml"),
            "[content]\ncompression = 'snap'\n\
             [[content.group]]\nname = 'small'\nassets = ['asset_0*.bin']\n\
             [[content.group]]\nname = 'large'\nassets = ['asset_[1-3]*.bin', 'alias.toml']\n",
        )?;
        let output = root.join("assets.pak");
        rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()?
            .install(|| {
                PakBuf::bake_with_dir_without_cargo_watches(root.join("pak.toml"), &output, root)
            })?;

        let mut pak = PakBuf::open(&output)?;
        assert!(pak.validate_hash()?);
        let entries = pak
            .entries()
            .map(|(name, key)| (name.to_owned(), key))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(entries.len(), 33);
        assert_eq!(entries["alias"], entries["asset_31.bin"]);
        let mut keys = BTreeSet::new();
        for idx in 0..32 {
            let name = format!("asset_{idx:02}.bin");
            let key = pak.blob(&name).unwrap();
            assert_eq!(entries[&name], AssetKey::Blob(key));
            assert!(keys.insert(key));
            assert_eq!(pak.read_blob(key)?, fs::read(root.join(name))?);
        }
        assert_eq!(pak.blob_keys().collect::<BTreeSet<_>>(), keys);

        #[cfg(debug_assertions)]
        assert_eq!(pak.segment_file_names().count(), 2);
        let mut files = BTreeMap::new();
        for name in std::iter::once("assets.pak").chain(pak.segment_file_names()) {
            files.insert(name.to_owned(), blake3::hash(&fs::read(root.join(name))?));
        }
        let snapshot = (entries, files);
        if let Some(expected) = &expected {
            assert_eq!(&snapshot, expected);
        } else {
            expected = Some(snapshot);
        }
    }
    Ok(())
}

#[cfg(feature = "bake")]
#[test]
fn blob_recipe_key_survives_source_edits_and_unrelated_assets() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let manifest = root.join("pak.toml");
    let output = root.join("assets.pak");
    let source = root.join("payload.bin");
    fs::write(&manifest, "[[content.group]]\nassets = ['*.bin']\n")?;
    fs::write(&source, b"one")?;
    PakBuf::bake(&manifest, &output)?;
    let mut original = PakBuf::open(&output)?;
    assert!(original.validate_hash()?);
    let hash = original.blob("payload.bin").unwrap().hash_value();
    let key = BlobKey::from_hash(hash);
    assert_eq!(key.to_string(), format!("{hash:016x}"));
    assert_eq!(original.read_blob(key)?, b"one");
    assert_eq!(
        original
            .read_blob(BlobKey::from_hash(hash ^ 1))
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    let digest = blake3::hash(&fs::read(&output)?);

    fs::write(&source, b"two")?;
    PakBuf::bake(&manifest, &output)?;
    let mut edited = PakBuf::open(&output)?;
    assert!(edited.validate_hash()?);
    assert_eq!(edited.blob("payload.bin"), Some(key));
    assert_eq!(edited.read_blob(key)?, b"two");
    assert_ne!(blake3::hash(&fs::read(&output)?), digest);

    // A lexically earlier source with identical bytes is a distinct recipe.
    fs::write(root.join("added.bin"), b"two")?;
    PakBuf::bake(&manifest, &output)?;
    let mut expanded = PakBuf::open(&output)?;
    assert_eq!(expanded.blob("payload.bin"), Some(key));
    assert_ne!(expanded.blob("added.bin").unwrap(), key);
    assert_eq!(expanded.read_blob(key)?, b"two");
    Ok(())
}

#[cfg(feature = "bake")]
#[test]
fn a_name_cannot_alias_two_different_recipes() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::write(root.join("shared.bin"), b"first")?;
    fs::write(root.join("other.bin"), b"second")?;
    fs::write(root.join("shared.bin.toml"), "[blob]\nsrc = 'other.bin'\n")?;
    fs::write(
        root.join("pak.toml"),
        "[[content.group]]\nassets = ['shared.bin', 'shared.bin.toml']\n",
    )?;

    let output = root.join("ambiguous.pak");
    let error = PakBuf::bake(root.join("pak.toml"), &output).unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("shared.bin") && message.contains("different asset keys"),
        "{message}"
    );
    assert!(!output.exists());
    Ok(())
}

#[cfg(feature = "bake")]
#[test]
fn per_payload_codecs_round_trip() -> Result<(), Error> {
    let generated_dir =
        std::env::temp_dir().join(format!("pak-payload-codecs-{}", std::process::id()));
    fs::create_dir_all(&generated_dir)?;
    fs::write(generated_dir.join("none.bin"), b"uncompressed payload")?;
    fs::write(generated_dir.join("snap.bin"), b"snap payload".repeat(64))?;
    fs::write(
        generated_dir.join("brotli.bin"),
        b"brotli payload".repeat(64),
    )?;
    let manifest = generated_dir.join("pak.toml");
    fs::write(
        &manifest,
        "[content]\ncompression = 'snap'\n\n[[content.group]]\nname = 'none'\ncompression = 'none'\nassets = ['none.bin']\n\n[[content.group]]\nname = 'snap'\nassets = ['snap.bin']\n\n[[content.group]]\nname = 'brotli'\ncompression = 'brotli'\nquality = 4\nassets = ['brotli.bin']\n",
    )?;
    let destination = generated_dir.join("payloads.pak");

    PakBuf::bake(&manifest, &destination).unwrap();
    let mut pak = PakBuf::open(&destination)?;
    assert_eq!(
        pak.read_blob(pak.blob("none.bin").unwrap())?,
        b"uncompressed payload"
    );
    assert_eq!(
        pak.read_blob(pak.blob("snap.bin").unwrap())?,
        b"snap payload".repeat(64)
    );
    assert_eq!(
        pak.read_blob(pak.blob("brotli.bin").unwrap())?,
        b"brotli payload".repeat(64)
    );

    fs::remove_dir_all(generated_dir)?;
    Ok(())
}
