use pak::{Pak as _, PakBuf};

// A .pak file "Mesh" has the following basic structure:
//   Mesh -> Primitive[] -> base Geometry
//                       -> layout-keyed LodSet[] -> Lod[] -> TrianglePatch[]
//
// Where:
//   "->": Specifies "Owns a"
//   "[]": Specifies "Array of"
//   Mesh: A collection of primitives
//   Primitive: One canonical geometry and material, with optional alternatives
//   Lod: Its own vertex/index pair and producing error
//   TrianglePatch: Checked ranges, actual bounds and an optional geometric cone
//
// Each set has one vertex layout and a source level followed by requested reductions.
// Canonical rendering reads primitive.base(); alternatives never add primitives.

fn main() {
    // Opening the .pak reads a small header only
    let mut pak = PakBuf::open("target/examples/scene.pak")
        .expect("Unable to open pak file - run bake_pak example first");

    // Resolve the name once, then use the typed key for subsequent reads.
    let key = pak.mesh("mesh_01").expect("missing mesh_01");
    let mesh = pak.read_mesh(key).unwrap();
    println!("Mesh {key}:\n{mesh:#?}");
}
