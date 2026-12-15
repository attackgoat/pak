use pak::{AssetKey, PakBuf};

fn main() -> anyhow::Result<()> {
    // Set RUST_LOG=trace in your environment variables to see log output
    pretty_env_logger::init();

    let output = "target/examples/scene.pak";
    PakBuf::bake("tests/data/scene/pak.toml", output)?;
    let pak = PakBuf::open(output)?;

    // Named entries include aliases. Use mesh_keys() to visit each mesh once, including inline meshes.
    for (name, asset) in pak.entries() {
        if let AssetKey::Mesh(key) = asset {
            println!("{name}: {key}");
        }
    }

    Ok(())
}
