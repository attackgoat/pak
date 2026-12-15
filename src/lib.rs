pub mod anim;
pub mod bitmap;
pub mod bitmap_font;
pub mod index;
pub mod mesh;
pub mod opacity_micromap;
pub mod scene;

#[cfg(feature = "bake")]
pub mod buf;

mod compression;
mod mesh_lod_report;

use {
    self::{
        anim::{Animation, CompressedAnimation},
        bitmap::{Bitmap, BitmapCompression, BitmapInfo, CompressedBitmap},
        bitmap_font::BitmapFont,
        compression::Compression,
        mesh::Mesh,
        opacity_micromap::{OpacityMicromap, OpacityMicromapInfo, OpacityMicromapKey},
        scene::Scene,
    },
    bitflags::bitflags,
    log::{trace, warn},
    paste::paste,
    serde::{
        Deserialize, Deserializer, Serialize,
        de::{DeserializeOwned, Error as _, MapAccess, Visitor},
    },
    std::{
        collections::{BTreeMap, HashMap},
        fmt::{Debug, Display, Formatter},
        fs::File,
        hash::Hash,
        io::{BufReader, Cursor, Error, ErrorKind, Read, Seek, SeekFrom},
        marker::PhantomData,
        mem::size_of,
        ops::Range,
        path::Path,
    },
};

pub type Vec3 = [f32; 3];
pub type Quat = [f32; 4];
pub type Mat4 = [f32; 16];

pub(crate) const PAK_HASH_LEN: usize = size_of::<u64>();
pub const MAX_STORED_PAYLOAD_BYTES: u64 = 1024 * 1024 * 1024;

const FNV_OFFSET: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

fn update_hash(hash: u64, data: &[u8]) -> u64 {
    data.iter().fold(hash, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME)
    })
}

pub(crate) fn pak_hash_stream(reader: &mut impl Read, len: u64) -> Result<u64, Error> {
    let mut hash = FNV_OFFSET;
    let mut remaining = len;
    let mut buf = [0; 8192];

    while remaining > 0 {
        let limit = if remaining < buf.len() as u64 {
            remaining as usize
        } else {
            buf.len()
        };
        let read = reader.read(&mut buf[..limit])?;
        if read == 0 {
            return Err(Error::from(ErrorKind::UnexpectedEof));
        }

        hash = update_hash(hash, &buf[..read]);
        remaining -= read as u64;
    }

    Ok(hash)
}

fn read_hash_trailer(reader: &mut impl Read) -> Result<u64, Error> {
    let mut hash = [0; PAK_HASH_LEN];
    reader.read_exact(&mut hash)?;
    let (hash, consumed) =
        bincode::serde::decode_from_slice::<u64, _>(&hash, bincode::config::legacy())
            .map_err(|_| Error::from(ErrorKind::InvalidData))?;

    if consumed == PAK_HASH_LEN {
        Ok(hash)
    } else {
        Err(Error::from(ErrorKind::InvalidData))
    }
}

/// Only the ordered rows belong to the wire format. The index is local to this process.
#[derive(Clone, Debug, Serialize)]
#[serde(transparent)]
struct Table<K, V> {
    rows: Vec<(K, V)>,
    #[serde(skip)]
    index: HashMap<K, usize>,
}

impl<K, V> Default for Table<K, V> {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            index: HashMap::new(),
        }
    }
}

impl<'de, K, V> Deserialize<'de> for Table<K, V>
where
    K: Copy + Deserialize<'de> + Display + Eq + Hash,
    V: Deserialize<'de>,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let rows = Vec::<(K, V)>::deserialize(deserializer)?;
        let mut index = HashMap::with_capacity(rows.len());
        for (idx, &(key, _)) in rows.iter().enumerate() {
            if index.insert(key, idx).is_some() {
                return Err(D::Error::custom(format_args!("duplicate pak key {key}")));
            }
        }

        Ok(Self { rows, index })
    }
}

impl<K: Copy + Display + Eq + Hash, V> Table<K, V> {
    fn get(&self, key: K) -> Option<&V> {
        let &idx = self.index.get(&key)?;
        Some(&self.rows[idx].1)
    }

    fn keys(&self) -> impl Iterator<Item = K> {
        self.rows.iter().map(|&(key, _)| key)
    }

    fn len(&self) -> usize {
        self.rows.len()
    }

    fn require(&self, key: K, reference: &str) -> Result<&V, Error> {
        self.get(key).ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidData,
                format!("unknown {reference} key {key}"),
            )
        })
    }

    fn values(&self) -> impl Iterator<Item = &V> {
        self.rows.iter().map(|(_, value)| value)
    }
}

#[cfg(any(feature = "bake", test))]
impl<K: Copy + Display + Eq + Hash, V> Table<K, V> {
    fn get_mut(&mut self, key: K) -> Option<&mut V> {
        let &idx = self.index.get(&key)?;
        Some(&mut self.rows[idx].1)
    }

    fn insert(&mut self, key: K, value: V) -> std::io::Result<()> {
        let std::collections::hash_map::Entry::Vacant(entry) = self.index.entry(key) else {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("duplicate pak key {key}"),
            ));
        };
        entry.insert(self.rows.len());
        self.rows.push((key, value));
        Ok(())
    }

    fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.rows.iter_mut().map(|(_, value)| value)
    }
}

// BTreeMap's default deserializer would silently replace duplicate aliases.
fn deserialize_aliases<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, AssetKey>, D::Error> {
    struct Aliases;

    impl<'de> Visitor<'de> for Aliases {
        type Value = BTreeMap<String, AssetKey>;

        fn expecting(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map of unique pak aliases")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut aliases = BTreeMap::new();
            while let Some((name, key)) = map.next_entry()? {
                if aliases.insert(name, key).is_some() {
                    return Err(A::Error::custom("duplicate pak alias"));
                }
            }
            Ok(aliases)
        }
    }

    deserializer.deserialize_map(Aliases)
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Data {
    // These fields are handled by bincode serialization as-is
    generation: [u8; 32],
    segments: Vec<SegmentMeta>,
    #[serde(deserialize_with = "deserialize_aliases")]
    aliases: BTreeMap<String, AssetKey>,
    materials: Table<MaterialKey, MaterialInfo>,
    opacity_micromap_infos: Vec<OpacityMicromapInfo>,

    // These fields are loaded on demand
    anims: Table<AnimationKey, AnimationData>,
    bitmap_fonts: Table<BitmapFontKey, DataRef<BitmapFont>>,
    bitmaps: Table<BitmapKey, BitmapData>,
    blobs: Table<BlobKey, DataRef<Vec<u8>>>,
    meshes: Table<MeshKey, DataRef<Mesh>>,
    opacity_micromaps: Table<OpacityMicromapPayloadKey, DataRef<OpacityMicromap>>,
    scenes: Table<SceneKey, DataRef<Scene>>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct SegmentMeta {
    name: String,
    filename: String,
    generation: [u8; 32],
    hash: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
enum AnimationData {
    Channels(DataRange),
    Compressed(DataRange),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct BitmapData {
    info: BitmapInfo,
    raw: DataRef<Bitmap>,
    compressed: Option<DataRef<CompressedBitmap>>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct DataRange {
    segment: u16,
    range: Range<u64>,
    compression: Option<Compression>,
}

#[derive(Deserialize, PartialEq, Serialize)]
enum DataRef<T> {
    Ref(DataRange),
    #[serde(skip)]
    #[allow(dead_code)]
    Marker(PhantomData<T>),
}

impl<T> Clone for DataRef<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Ref(range) => Self::Ref(range.clone()),
            Self::Marker(_) => Self::Marker(PhantomData),
        }
    }
}

impl<T> DataRef<T> {
    fn data_range(&self) -> Result<DataRange, Error> {
        match self {
            Self::Ref(data_ref) if data_ref.range.end >= data_ref.range.start => {
                Ok(data_ref.clone())
            }
            Self::Ref(_) => Err(Error::from(ErrorKind::InvalidData)),
            Self::Marker(_) => Err(Error::from(ErrorKind::InvalidInput)),
        }
    }
}

impl<K: Copy + Display + Eq + Hash, V> Table<K, DataRef<V>> {
    fn data_range(&self, key: K) -> Result<DataRange, Error> {
        self.get(key).ok_or(ErrorKind::InvalidInput)?.data_range()
    }
}

fn valid_segment_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= 64
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}

impl<T> Debug for DataRef<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("DataRef")
    }
}

macro_rules! hash_key {
    ($name:ident) => {
        #[derive(
            Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
        )]
        #[serde(transparent)]
        pub struct $name(u64);

        impl $name {
            pub const fn from_hash(hash: u64) -> Self {
                Self(hash)
            }

            pub const fn hash_value(self) -> u64 {
                self.0
            }
        }

        impl Display for $name {
            fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
                write!(f, "{:016x}", self.0)
            }
        }
    };
}

macro_rules! asset_keys {
    ($($variant:ident => $table:ident),* $(,)?) => {
        paste! {
            $(hash_key!([<$variant Key>]);)*

            /// A typed key for an asset that can be named in the pak.
            #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
            pub enum AssetKey {
                $(
                    $variant([<$variant Key>]),
                )*
            }

            impl AssetKey {
                fn exists_in(self, data: &Data) -> bool {
                    match self {
                        $(Self::$variant(key) => data.$table.get(key).is_some(),)*
                    }
                }

                $(
                    pub const fn [<as_ $variant:snake>](&self) -> Option<[<$variant Key>]> {
                        match self {
                            Self::$variant(key) => Some(*key),
                            _ => None,
                        }
                    }
                )*
            }

            $(
                impl From<[<$variant Key>]> for AssetKey {
                    fn from(key: [<$variant Key>]) -> Self {
                        Self::$variant(key)
                    }
                }
            )*
        }
    };
}

asset_keys!(
    Animation => anims,
    Bitmap => bitmaps,
    BitmapFont => bitmap_fonts,
    Blob => blobs,
    Material => materials,
    Mesh => meshes,
    Scene => scenes,
);
hash_key!(OpacityMicromapPayloadKey);

/// Holds bitmap handles to match what was setup in the asset `.toml` file.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct MaterialInfo {
    /// Whether base-color alpha should reject fragments below the engine cutoff.
    pub alpha_test: bool,

    /// Three or four channel base color, aka albedo or diffuse, of the material.
    pub color: BitmapKey,

    /// A standard three channel emissive color map.
    pub emissive: Option<BitmapKey>,

    /// A standard three channel normal map.
    pub normal: Option<BitmapKey>,

    /// Optional RGBA material parameter map: metal, rough, height or occlusion, transmission.
    pub params: Option<BitmapKey>,

    /// Compact authored material properties and parameter-channel usage.
    pub params_used: MaterialParameterFlags,

    /// Application-defined material data, using the same value types as scene data.
    pub data: scene::DataMap,
}

impl MaterialInfo {
    /// Returns the data for the given key, if it exists.
    pub fn data(&self, key: &str) -> Option<scene::DataRef<'_>> {
        self.data.get(key)
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct MaterialParameterFlags: u8 {
        const METAL = 1 << 0;
        const ROUGH = 1 << 1;
        const HEIGHT = 1 << 2;
        const TRANSMISSION = 1 << 3;
        const OCCLUSION = 1 << 4;
        const LANDSCAPE = 1 << 6;
    }
}

/// Resolve an asset name once, then use its typed key to read the payload.
/// References inside the archive already carry keys, including for unnamed assets.
pub trait Pak {
    // --- Look up typed keys by name

    fn animation(&self, name: impl AsRef<str>) -> Option<AnimationKey>;

    fn bitmap_font(&self, name: impl AsRef<str>) -> Option<BitmapFontKey>;

    fn bitmap(&self, name: impl AsRef<str>) -> Option<BitmapKey>;

    fn blob(&self, name: impl AsRef<str>) -> Option<BlobKey>;

    fn material(&self, name: impl AsRef<str>) -> Option<MaterialKey>;

    fn mesh(&self, name: impl AsRef<str>) -> Option<MeshKey>;

    fn scene(&self, name: impl AsRef<str>) -> Option<SceneKey>;

    // --- Read by key, including assets without names

    /// Reads ordinary channels, automatically decoding compressed animations.
    fn read_animation(&mut self, key: impl Into<AnimationKey>) -> Result<Animation, Error>;

    fn read_bitmap_font(&mut self, key: impl Into<BitmapFontKey>) -> Result<BitmapFont, Error>;

    fn read_bitmap(&mut self, key: impl Into<BitmapKey>) -> Result<Bitmap, Error>;

    fn read_blob(&mut self, key: impl Into<BlobKey>) -> Result<Vec<u8>, Error>;

    /// Opens a seekable reader over the corresponding blob payload.
    ///
    /// This is experimental and only supports blobs without outer payload compression. The reader
    /// skips the bincode length prefix and exposes only the byte payload.
    fn stream_blob(&self, key: impl Into<BlobKey>) -> Result<BlobStream, Error>;

    fn read_material(&self, key: impl Into<MaterialKey>) -> Option<MaterialInfo>;

    fn read_mesh(&mut self, key: impl Into<MeshKey>) -> Result<Mesh, Error>;

    fn read_scene(&mut self, key: impl Into<SceneKey>) -> Result<Scene, Error>;
}

/// Main serialization container for the `.pak` file format.
#[derive(Debug)]
pub struct PakBuf {
    data: Data,
    readers: Vec<SegmentReader>,
}

#[derive(Debug)]
struct SegmentReader {
    stream: Box<dyn Stream>,
    range_base: u64,
    payload_start: u64,
    payload_end: u64,
    expected_hash: Option<u64>,
}

impl PakBuf {
    /// Returns the external payload filenames required beside the root pak.
    pub fn segment_file_names(&self) -> impl Iterator<Item = &str> {
        self.data
            .segments
            .iter()
            .map(|segment| segment.filename.as_str())
    }

    pub fn animation_count(&self) -> usize {
        self.data.anims.len()
    }

    /// All stored animations in archive order, including unnamed animations.
    pub fn animation_keys(&self) -> impl Iterator<Item = AnimationKey> {
        self.data.anims.keys()
    }

    pub fn bitmap_count(&self) -> usize {
        self.data.bitmaps.len()
    }

    /// All stored bitmaps in archive order, including inline bitmaps.
    pub fn bitmap_keys(&self) -> impl Iterator<Item = BitmapKey> {
        self.data.bitmaps.keys()
    }

    pub fn opacity_micromap_count(&self) -> usize {
        self.data.opacity_micromaps.len()
    }

    /// All stored payload keys in archive order, independent of composite lookups.
    pub fn opacity_micromap_keys(&self) -> impl Iterator<Item = OpacityMicromapPayloadKey> {
        self.data.opacity_micromaps.keys()
    }

    pub fn opacity_micromap_infos(&self) -> &[OpacityMicromapInfo] {
        &self.data.opacity_micromap_infos
    }

    pub fn opacity_micromap(
        &self,
        composite: OpacityMicromapKey,
    ) -> Option<OpacityMicromapPayloadKey> {
        self.data
            .opacity_micromap_infos
            .binary_search_by_key(&composite, |info| info.key)
            .ok()
            .map(|index| self.data.opacity_micromap_infos[index].payload)
    }

    pub fn read_opacity_micromap(
        &mut self,
        payload_key: impl Into<OpacityMicromapPayloadKey>,
    ) -> Result<OpacityMicromap, Error> {
        let range = self.data.opacity_micromaps.data_range(payload_key.into())?;
        let payload: OpacityMicromap = self.deserialize(&range)?;
        payload
            .validate()
            .map_err(|_| Error::from(ErrorKind::InvalidData))?;

        Ok(payload)
    }

    fn animation_data(&self, key: AnimationKey) -> Result<AnimationData, Error> {
        let entry = self.data.anims.get(key).ok_or(ErrorKind::InvalidInput)?;
        if let AnimationData::Compressed(range) = entry
            && range.compression.is_some()
        {
            return Err(Error::from(ErrorKind::InvalidData));
        }
        Ok(entry.clone())
    }

    /// Reads a compressed animation or returns `None` without loading uncompressed
    /// channels. The returned clip is independent of the archive.
    pub fn read_compressed_animation(
        &mut self,
        key: impl Into<AnimationKey>,
    ) -> Result<Option<CompressedAnimation>, Error> {
        let AnimationData::Compressed(range) = self.animation_data(key.into())? else {
            return Ok(None);
        };
        self.deserialize(&range).map(Some)
    }

    /// Returns header-resident bitmap information without reading either payload variant.
    pub fn bitmap_info(&self, key: impl Into<BitmapKey>) -> Option<BitmapInfo> {
        self.data.bitmaps.get(key.into()).map(|bitmap| bitmap.info)
    }

    /// Reads only the optional block-compressed payload for a bitmap.
    pub fn read_compressed_bitmap(
        &mut self,
        key: impl Into<BitmapKey>,
    ) -> Result<Option<CompressedBitmap>, Error> {
        let key = key.into();
        let (info, range) = {
            let bitmap = self
                .data
                .bitmaps
                .get(key)
                .ok_or_else(|| Error::from(ErrorKind::InvalidInput))?;
            let Some(compressed) = &bitmap.compressed else {
                return if bitmap.info.has_compressed() {
                    Err(Error::from(ErrorKind::InvalidData))
                } else {
                    Ok(None)
                };
            };
            (bitmap.info, compressed.data_range()?)
        };

        trace!("deserializing compressed bitmap {key}");
        let compressed: CompressedBitmap = self.deserialize(&range)?;
        if info.compression() != Some(compressed.format())
            || compressed
                .validate(info.width(), info.height(), info.mip_levels())
                .is_err()
        {
            return Err(Error::from(ErrorKind::InvalidData));
        }

        Ok(Some(compressed))
    }

    pub fn bitmap_font_count(&self) -> usize {
        self.data.bitmap_fonts.len()
    }

    /// All stored bitmap fonts in archive order, including unnamed fonts.
    pub fn bitmap_font_keys(&self) -> impl Iterator<Item = BitmapFontKey> {
        self.data.bitmap_fonts.keys()
    }

    pub fn blob_count(&self) -> usize {
        self.data.blobs.len()
    }

    /// All stored blobs in archive order, including inline blobs.
    pub fn blob_keys(&self) -> impl Iterator<Item = BlobKey> {
        self.data.blobs.keys()
    }

    fn deserialize<T>(&mut self, range: &DataRange) -> Result<T, Error>
    where
        T: DeserializeOwned,
    {
        let len_u64 = range
            .range
            .end
            .checked_sub(range.range.start)
            .ok_or_else(|| Error::from(ErrorKind::InvalidData))?;
        if len_u64 > MAX_STORED_PAYLOAD_BYTES {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "stored pak payload exceeds allocation limit",
            ));
        }
        let len: usize = len_u64
            .try_into()
            .map_err(|_| Error::new(ErrorKind::InvalidData, "pak payload is too large"))?;
        let segment = self
            .readers
            .get_mut(range.segment as usize)
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "unknown pak segment ID"))?;
        let pos = segment
            .range_base
            .checked_add(range.range.start)
            .ok_or_else(|| Error::from(ErrorKind::InvalidData))?;
        let end = segment
            .range_base
            .checked_add(range.range.end)
            .ok_or_else(|| Error::from(ErrorKind::InvalidData))?;
        if pos < segment.payload_start || end > segment.payload_end {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "pak range lies outside segment payload bounds",
            ));
        }
        trace!("Read segment {} data: {len} bytes", range.segment);

        // Create a zero-filled buffer
        let mut buf = Vec::new();
        buf.try_reserve_exact(len).map_err(|_| {
            Error::new(
                ErrorKind::OutOfMemory,
                "unable to allocate stored pak payload buffer",
            )
        })?;
        buf.resize(len, 0);

        // Read the data into our buffer
        segment.stream.seek(SeekFrom::Start(pos))?;
        segment.stream.read_exact(&mut buf)?;
        let data = buf.as_slice();

        // Optionally create a compression reader (or just use the one we have)
        if let Some(compressed) = range.compression {
            let mut reader = compressed.new_reader(data);
            let decoded =
                bincode::serde::decode_from_std_read(&mut reader, bincode::config::legacy())
                    .map_err(|err| {
                        warn!("Unable to deserialize: {}", err);

                        Error::from(ErrorKind::InvalidData)
                    })?;

            let mut trailing = [0; 1];
            match reader.read(&mut trailing) {
                Ok(0) => Ok(decoded),
                Ok(_) => {
                    warn!("Trailing bytes after deserialized data");

                    Err(Error::from(ErrorKind::InvalidData))
                }
                Err(err) => {
                    warn!("Unable to verify deserialized data end: {}", err);

                    Err(Error::from(ErrorKind::InvalidData))
                }
            }
        } else {
            let (decoded, consumed) =
                bincode::serde::decode_from_slice(data, bincode::config::legacy()).map_err(
                    |err| {
                        warn!("Unable to deserialize: {}", err);

                        Error::from(ErrorKind::InvalidData)
                    },
                )?;

            if consumed == data.len() {
                Ok(decoded)
            } else {
                warn!("Trailing bytes after deserialized data");

                Err(Error::from(ErrorKind::InvalidData))
            }
        }
    }

    fn read_root(
        mut stream: impl Stream + 'static,
    ) -> Result<(Data, Box<dyn Stream>, u64, u64), Error> {
        fn decode<T>(stream: &mut impl Read, msg: &str) -> Result<T, Error>
        where
            T: DeserializeOwned,
        {
            bincode::serde::decode_from_std_read(stream, bincode::config::legacy())
                .map_err(|err| Error::new(ErrorKind::InvalidData, format!("{msg}: {err}")))
        }

        let magic_bytes: [u8; 20] = decode(&mut stream, "Unable to read magic bytes")?;
        if &magic_bytes != b"ATTACKGOAT-PAK-V1.13" {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "incompatible pak format; expected V1.13, rebake the archive",
            ));
        }

        // Read the number of bytes we must 'skip' in order to read the main data
        let skip: u64 = decode(&mut stream, "Unable to read skip length")?;

        let compression: Option<Compression> =
            decode(&mut stream, "Unable to read compression data")?;
        let payload_start = stream.stream_position()?;
        if skip < payload_start {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "pak index offset precedes payload prefix",
            ));
        }

        // Read the main data, excluding the hash trailer. The trailer is not validated here.
        let stream_end = stream.seek(SeekFrom::End(0))?;
        let header_end = stream_end
            .checked_sub(PAK_HASH_LEN as u64)
            .ok_or_else(|| Error::from(ErrorKind::InvalidData))?;
        let header_len = header_end
            .checked_sub(skip)
            .ok_or_else(|| Error::from(ErrorKind::InvalidData))?;
        stream.seek(SeekFrom::Start(skip))?;

        let data: Data = if let Some(compressed) = compression {
            let mut header = (&mut stream).take(header_len);
            let mut compressed = compressed.new_reader(&mut header);
            decode(&mut compressed, "Unable to read header")?
        } else {
            let mut header = (&mut stream).take(header_len);
            decode(&mut header, "Unable to read header")?
        };

        Self::validate_header(&data)?;

        trace!(
            "read header: {} bytes ({} aliases)",
            header_len,
            data.aliases.len()
        );

        Ok((data, Box::new(stream), payload_start, skip))
    }

    fn validate_header(data: &Data) -> Result<(), Error> {
        for (name, &key) in &data.aliases {
            if name.is_empty() || !key.exists_in(data) {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    format!("invalid pak alias {name:?} for {key:?}"),
                ));
            }
        }

        for material in data.materials.values() {
            for key in [
                Some(material.color),
                material.emissive,
                material.normal,
                material.params,
            ]
            .into_iter()
            .flatten()
            {
                data.bitmaps.require(key, "material bitmap")?;
            }
        }

        if data
            .opacity_micromap_infos
            .windows(2)
            .any(|infos| infos[0].key >= infos[1].key)
        {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "opacity micromap keys are not strictly sorted",
            ));
        }

        for info in &data.opacity_micromap_infos {
            data.meshes
                .require(info.key.mesh, "opacity micromap mesh")?;
            data.opacity_micromaps
                .require(info.payload, "opacity micromap payload")?;
            let material = data
                .materials
                .require(info.key.material, "opacity micromap material")?;
            let bitmap = data
                .bitmaps
                .require(material.color, "opacity micromap bitmap")?;
            if info.key.source_mip >= bitmap.info.mip_levels()
                || bitmap.info.compression() != Some(BitmapCompression::Bc3)
                || bitmap.compressed.is_none()
            {
                return Err(Error::from(ErrorKind::InvalidData));
            }
        }

        Ok(())
    }

    pub fn from_stream(stream: impl Stream + 'static) -> Result<Self, Error> {
        let (data, stream, payload_start, payload_end) = Self::read_root(stream)?;
        if !data.segments.is_empty() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "pak declares external segments; use PakBuf::open",
            ));
        }
        Ok(Self {
            data,
            readers: vec![SegmentReader {
                stream,
                range_base: 0,
                payload_start,
                payload_end,
                expected_hash: None,
            }],
        })
    }

    /// Named aliases and their typed keys, sorted by name. Several names may share a key.
    pub fn entries(&self) -> impl Iterator<Item = (&str, AssetKey)> {
        self.data
            .aliases
            .iter()
            .map(|(name, &key)| (name.as_str(), key))
    }

    /// Names in the alias table. Use the per-kind key iterators to include inline assets.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.data.aliases.keys().map(String::as_str)
    }

    pub fn validate_hash(&self) -> Result<bool, Error> {
        for segment in &self.readers {
            if !Self::segment_hash_is_valid(segment)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn segment_hash_is_valid(segment: &SegmentReader) -> Result<bool, Error> {
        let mut reader = segment.stream.open()?;
        let stream_end = reader.seek(SeekFrom::End(0))?;
        let payload_len = stream_end
            .checked_sub(PAK_HASH_LEN as u64)
            .ok_or_else(|| Error::from(ErrorKind::InvalidData))?;
        reader.seek(SeekFrom::Start(0))?;
        let actual = pak_hash_stream(&mut reader, payload_len)?;
        let expected = read_hash_trailer(&mut reader)?;
        Ok(actual == expected
            && segment
                .expected_hash
                .is_none_or(|expected_hash| expected_hash == actual))
    }

    pub fn mesh_count(&self) -> usize {
        self.data.meshes.len()
    }

    /// All stored meshes in archive order, including inline meshes.
    pub fn mesh_keys(&self) -> impl Iterator<Item = MeshKey> {
        self.data.meshes.keys()
    }

    pub fn material_count(&self) -> usize {
        self.data.materials.len()
    }

    /// All stored materials in archive order, including inline materials.
    pub fn material_keys(&self) -> impl Iterator<Item = MaterialKey> {
        self.data.materials.keys()
    }

    /// Opens the given path and decodes a `Pak`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref().to_path_buf();
        let file = File::open(&path)?;
        let buf = BufReader::new(file);
        let (data, root, root_payload_start, root_payload_end) = Self::read_root(PakFile { buf })?;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let mut readers = vec![SegmentReader {
            stream: root,
            range_base: 0,
            payload_start: root_payload_start,
            payload_end: root_payload_end,
            expected_hash: None,
        }];
        for (index, segment) in data.segments.iter().enumerate() {
            let mut components = Path::new(&segment.filename).components();
            if !valid_segment_name(&segment.name)
                || !matches!(components.next(), Some(std::path::Component::Normal(_)))
                || components.next().is_some()
            {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "invalid pak segment metadata",
                ));
            }
            let segment_path = parent.join(&segment.filename);
            let file = File::open(&segment_path).map_err(|error| {
                Error::new(
                    error.kind(),
                    format!("unable to open pak segment {}: {error}", segment.name),
                )
            })?;
            let mut stream = PakFile {
                buf: BufReader::new(file),
            };
            let magic: [u8; 20] =
                bincode::serde::decode_from_std_read(&mut stream, bincode::config::legacy())
                    .map_err(|_| {
                        Error::new(ErrorKind::InvalidData, "truncated pak segment header")
                    })?;
            let id: u16 =
                bincode::serde::decode_from_std_read(&mut stream, bincode::config::legacy())
                    .map_err(|_| {
                        Error::new(ErrorKind::InvalidData, "truncated pak segment header")
                    })?;
            let name: String =
                bincode::serde::decode_from_std_read(&mut stream, bincode::config::legacy())
                    .map_err(|_| {
                        Error::new(ErrorKind::InvalidData, "truncated pak segment header")
                    })?;
            let generation: [u8; 32] =
                bincode::serde::decode_from_std_read(&mut stream, bincode::config::legacy())
                    .map_err(|_| {
                        Error::new(ErrorKind::InvalidData, "truncated pak segment header")
                    })?;
            if &magic != b"ATTACKGOAT-SEG-V1.2 "
                || id as usize != index + 1
                || name != segment.name
                || generation != segment.generation
            {
                return Err(Error::new(ErrorKind::InvalidData, "wrong pak segment file"));
            }
            let payload_start = stream.stream_position()?;
            let length = stream.seek(SeekFrom::End(0))?;
            if length < payload_start + PAK_HASH_LEN as u64 {
                return Err(Error::new(ErrorKind::InvalidData, "truncated pak segment"));
            }
            readers.push(SegmentReader {
                stream: Box::new(stream),
                range_base: payload_start,
                payload_start,
                payload_end: length - PAK_HASH_LEN as u64,
                expected_hash: Some(segment.hash),
            });
        }
        Ok(Self { data, readers })
    }

    pub fn scene_count(&self) -> usize {
        self.data.scenes.len()
    }

    /// All stored scenes in archive order, including unnamed scenes.
    pub fn scene_keys(&self) -> impl Iterator<Item = SceneKey> {
        self.data.scenes.keys()
    }
}

impl Pak for PakBuf {
    fn animation(&self, name: impl AsRef<str>) -> Option<AnimationKey> {
        self.data.aliases.get(name.as_ref())?.as_animation()
    }

    fn bitmap_font(&self, name: impl AsRef<str>) -> Option<BitmapFontKey> {
        self.data.aliases.get(name.as_ref())?.as_bitmap_font()
    }

    fn bitmap(&self, name: impl AsRef<str>) -> Option<BitmapKey> {
        self.data.aliases.get(name.as_ref())?.as_bitmap()
    }

    fn blob(&self, name: impl AsRef<str>) -> Option<BlobKey> {
        self.data.aliases.get(name.as_ref())?.as_blob()
    }

    fn material(&self, name: impl AsRef<str>) -> Option<MaterialKey> {
        self.data.aliases.get(name.as_ref())?.as_material()
    }

    fn mesh(&self, name: impl AsRef<str>) -> Option<MeshKey> {
        self.data.aliases.get(name.as_ref())?.as_mesh()
    }

    fn scene(&self, name: impl AsRef<str>) -> Option<SceneKey> {
        self.data.aliases.get(name.as_ref())?.as_scene()
    }

    fn read_animation(&mut self, key: impl Into<AnimationKey>) -> Result<Animation, Error> {
        let key = key.into();

        trace!("deserializing animation {key}");

        match self.animation_data(key)? {
            AnimationData::Channels(range) => self.deserialize(&range),
            AnimationData::Compressed(range) => self
                .deserialize::<CompressedAnimation>(&range)?
                .decompress(),
        }
    }

    fn read_bitmap_font(&mut self, key: impl Into<BitmapFontKey>) -> Result<BitmapFont, Error> {
        let key = key.into();

        trace!("deserializing bitmap font {key}");

        let range = self.data.bitmap_fonts.data_range(key)?;
        self.deserialize(&range)
    }

    fn read_bitmap(&mut self, key: impl Into<BitmapKey>) -> Result<Bitmap, Error> {
        let key = key.into();

        trace!("deserializing bitmap {key}");

        let (info, range) = {
            let bitmap = self.data.bitmaps.get(key).ok_or(ErrorKind::InvalidInput)?;
            (bitmap.info, bitmap.raw.data_range()?)
        };
        let bitmap = self.deserialize(&range)?;
        if info.matches_raw(&bitmap) {
            Ok(bitmap)
        } else {
            Err(Error::from(ErrorKind::InvalidData))
        }
    }

    fn read_blob(&mut self, key: impl Into<BlobKey>) -> Result<Vec<u8>, Error> {
        let key = key.into();

        trace!("deserializing blob {key}");

        let range = self.data.blobs.data_range(key)?;
        self.deserialize(&range)
    }

    fn stream_blob(&self, key: impl Into<BlobKey>) -> Result<BlobStream, Error> {
        let range = self.data.blobs.data_range(key.into())?;
        if range.compression.is_some() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "streaming compressed pak blobs is not supported",
            ));
        }
        let segment = self
            .readers
            .get(range.segment as usize)
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "unknown pak segment ID"))?;
        let mut reader = segment.stream.open()?;
        let pos = segment
            .range_base
            .checked_add(range.range.start)
            .ok_or_else(|| Error::from(ErrorKind::InvalidData))?;
        let end = segment
            .range_base
            .checked_add(range.range.end)
            .ok_or_else(|| Error::from(ErrorKind::InvalidData))?;
        let stored_len = range
            .range
            .end
            .checked_sub(range.range.start)
            .ok_or_else(|| Error::from(ErrorKind::InvalidData))?;
        if pos < segment.payload_start || end > segment.payload_end {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "pak range lies outside segment payload bounds",
            ));
        }
        if stored_len < size_of::<u64>() as u64 {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "blob range is shorter than its length prefix",
            ));
        }
        reader.seek(SeekFrom::Start(pos))?;
        let payload_len = read_bincode_legacy_len(&mut reader)?;
        if payload_len != stored_len - size_of::<u64>() as u64 {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "blob length prefix does not exactly match its stored range",
            ));
        }
        let start = reader.stream_position()?;

        Ok(BlobStream {
            reader,
            start,
            len: payload_len,
            pos: 0,
        })
    }

    fn read_material(&self, key: impl Into<MaterialKey>) -> Option<MaterialInfo> {
        self.data.materials.get(key.into()).cloned()
    }

    fn read_mesh(&mut self, key: impl Into<MeshKey>) -> Result<Mesh, Error> {
        let key = key.into();

        trace!("deserializing mesh {key}");

        let range = self.data.meshes.data_range(key)?;
        let mesh: Mesh = self.deserialize(&range)?;
        if let Some(blob) = mesh.blob() {
            self.data.blobs.require(blob, "mesh blob")?;
        }

        Ok(mesh)
    }

    fn read_scene(&mut self, key: impl Into<SceneKey>) -> Result<Scene, Error> {
        let key = key.into();

        trace!("deserializing scene {key}");

        let range = self.data.scenes.data_range(key)?;
        let scene: Scene = self.deserialize(&range)?;
        for reference in scene.refs() {
            if let Some(mesh) = reference.mesh() {
                self.data.meshes.require(mesh, "scene mesh")?;
            }

            for &material in reference.materials() {
                self.data.materials.require(material, "scene material")?;
            }
        }

        Ok(scene)
    }
}

#[derive(Debug)]
pub struct BlobStream {
    reader: Box<dyn Stream>,
    start: u64,
    len: u64,
    pos: u64,
}

impl BlobStream {
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Read for BlobStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.len {
            return Ok(0);
        }

        let remaining = usize::try_from(self.len - self.pos).unwrap_or(usize::MAX);
        let count = buf.len().min(remaining);
        let count = self.reader.read(&mut buf[..count])?;
        self.pos += count as u64;
        Ok(count)
    }
}

impl Seek for BlobStream {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let next = match pos {
            SeekFrom::Start(pos) => pos,
            SeekFrom::End(offset) => self.len.saturating_add_signed(offset),
            SeekFrom::Current(offset) => self.pos.saturating_add_signed(offset),
        }
        .min(self.len);
        let absolute = self
            .start
            .checked_add(next)
            .ok_or_else(|| Error::from(ErrorKind::InvalidInput))?;
        self.reader.seek(SeekFrom::Start(absolute))?;
        self.pos = next;
        Ok(self.pos)
    }
}

fn read_bincode_legacy_len(reader: &mut dyn Read) -> Result<u64, Error> {
    let mut bytes = [0u8; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

#[derive(Debug)]
struct PakFile {
    buf: BufReader<File>,
}

impl From<&'static [u8]> for PakBuf {
    fn from(data: &'static [u8]) -> Self {
        Self::from_stream(Cursor::new(data)).expect("invalid pak data")
    }
}

pub trait Stream: Debug + Read + Seek + Send {
    fn open(&self) -> Result<Box<dyn Stream>, Error>;
}

impl Stream for PakFile {
    fn open(&self) -> Result<Box<dyn Stream>, Error> {
        let file = self.buf.get_ref().try_clone()?;
        Ok(Box::new(PakFile {
            buf: BufReader::new(file),
        }))
    }
}

impl Read for PakFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.buf.read(buf)
    }
}

impl Seek for PakFile {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.buf.seek(pos)
    }
}

impl Stream for Cursor<&'static [u8]> {
    fn open(&self) -> Result<Box<dyn Stream>, Error> {
        Ok(Box::new(Cursor::new(*self.get_ref())))
    }
}

#[cfg(test)]
mod test {
    use super::*;

    const BITMAP: BitmapKey = BitmapKey::from_hash(0x0123_4567_89ab_cdef);
    const BLOB: BlobKey = BlobKey::from_hash(0xabcd_ef01_2345_6789);
    const MATERIAL: MaterialKey = MaterialKey::from_hash(0xfedc_ba98_7654_3210);
    const MESH: MeshKey = MeshKey::from_hash(0x1234_5678_9abc_def0);
    const MICROMAP: OpacityMicromapPayloadKey = OpacityMicromapPayloadKey::from_hash(0xedde);
    const SCENE: SceneKey = SceneKey::from_hash(0xfeed_cafe_f00d_abcd);

    impl Stream for Cursor<Vec<u8>> {
        fn open(&self) -> Result<Box<dyn Stream>, Error> {
            Ok(Box::new(Cursor::new(self.get_ref().clone())))
        }
    }

    fn root_prefix() -> Vec<u8> {
        bincode::serde::encode_to_vec(
            (*b"ATTACKGOAT-PAK-V1.13", 0u64, None::<Compression>),
            bincode::config::legacy(),
        )
        .unwrap()
    }

    fn store<T: Serialize>(bytes: &mut Vec<u8>, value: &T) -> DataRef<T> {
        let start = bytes.len() as u64;
        bincode::serde::encode_into_std_write(value, bytes, bincode::config::legacy()).unwrap();
        data_ref(start..bytes.len() as u64, None)
    }

    fn root_stream(mut bytes: Vec<u8>, data: &Data) -> Cursor<Vec<u8>> {
        let offset = bytes.len() as u64;
        bytes[20..28].copy_from_slice(&offset.to_le_bytes());
        bincode::serde::encode_into_std_write(data, &mut bytes, bincode::config::legacy()).unwrap();
        let hash = update_hash(FNV_OFFSET, &bytes);
        bytes.extend_from_slice(&hash.to_le_bytes());
        Cursor::new(bytes)
    }

    fn store_material(bytes: &mut Vec<u8>, data: &mut Data) {
        use bitmap::{BitmapColor, BitmapFormat, CompressedMip};

        let compressed = CompressedBitmap::new(
            BitmapCompression::Bc3,
            vec![CompressedMip::new(1, 1, vec![0; 16])],
        );
        let bitmap = Bitmap::new(BitmapColor::Srgb, BitmapFormat::Rgba, 1, 1, [0; 4])
            .with_compressed(compressed.clone());
        data.bitmaps
            .insert(
                BITMAP,
                BitmapData {
                    info: BitmapInfo::new(&bitmap),
                    raw: store(bytes, &bitmap),
                    compressed: Some(store(bytes, &compressed)),
                },
            )
            .unwrap();
        data.materials
            .insert(
                MATERIAL,
                MaterialInfo {
                    alpha_test: true,
                    color: BITMAP,
                    emissive: None,
                    normal: None,
                    params: None,
                    params_used: MaterialParameterFlags::empty(),
                    data: Default::default(),
                },
            )
            .unwrap();
    }

    fn opacity_micromap_info(recipe: u8) -> OpacityMicromapInfo {
        OpacityMicromapInfo {
            key: OpacityMicromapKey {
                mesh: MESH,
                primitive: 0,
                material: MATERIAL,
                source_mip: 0,
                recipe: opacity_micromap::OpacityMicromapRecipe([recipe; 32]),
            },
            payload: MICROMAP,
        }
    }

    fn data_ref<T>(range: Range<u64>, compression: Option<Compression>) -> DataRef<T> {
        DataRef::Ref(DataRange {
            segment: 0,
            range,
            compression,
        })
    }

    fn empty_pak() -> PakBuf {
        PakBuf {
            data: Data::default(),
            readers: vec![SegmentReader {
                stream: Box::new(Cursor::new(&[] as &'static [u8])),
                range_base: 0,
                payload_start: 0,
                payload_end: u64::MAX,
                expected_hash: None,
            }],
        }
    }

    #[test]
    fn invalid_read_keys_return_invalid_input() {
        let mut pak = empty_pak();
        let animation = AnimationKey::from_hash(1);
        for err in [
            pak.read_animation(animation).unwrap_err(),
            pak.read_compressed_animation(animation)
                .err()
                .expect("unknown animation key should fail"),
            pak.read_bitmap_font(BitmapFontKey::from_hash(2))
                .unwrap_err(),
            pak.read_bitmap(BITMAP).unwrap_err(),
            pak.read_compressed_bitmap(BITMAP).unwrap_err(),
            pak.read_blob(BLOB).unwrap_err(),
            pak.stream_blob(BLOB).unwrap_err(),
            pak.read_mesh(MESH).unwrap_err(),
            pak.read_opacity_micromap(MICROMAP).unwrap_err(),
            pak.read_scene(SCENE).unwrap_err(),
        ] {
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
        }
        assert_eq!(pak.bitmap_info(BITMAP), None);
        assert_eq!(pak.read_material(MATERIAL), None);
    }

    #[test]
    fn root_requires_v1_13_even_for_empty_archives() {
        for magic in [b"ATTACKGOAT-PAK-V1.11", b"ATTACKGOAT-PAK-V1.12"] {
            let mut bytes = root_prefix();
            bytes[..20].copy_from_slice(magic);
            let err = PakBuf::from_stream(root_stream(bytes, &Data::default())).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidData);
            assert!(err.to_string().contains("V1.13"));
        }
    }

    #[test]
    fn archive_order_includes_inline_assets_and_names_share_typed_keys() {
        let inline = BlobKey::from_hash(0x2345_6789);
        let mut bytes = root_prefix();
        let mut data = Data::default();
        data.blobs
            .insert(BLOB, store(&mut bytes, &vec![1]))
            .unwrap();
        data.blobs
            .insert(inline, store(&mut bytes, &vec![2]))
            .unwrap();
        data.aliases.insert("z".into(), BLOB.into());
        data.aliases.insert("a".into(), BLOB.into());

        let mut pak = PakBuf::from_stream(root_stream(bytes, &data)).unwrap();
        assert!(pak.validate_hash().unwrap());
        assert_eq!(pak.blob_keys().collect::<Vec<_>>(), [BLOB, inline]);
        assert_eq!(pak.keys().collect::<Vec<_>>(), ["a", "z"]);
        assert_eq!(
            pak.entries().collect::<Vec<_>>(),
            [("a", AssetKey::Blob(BLOB)), ("z", AssetKey::Blob(BLOB))]
        );
        assert_eq!(pak.blob("a").unwrap().hash_value(), 0xabcd_ef01_2345_6789);
        assert_eq!(pak.mesh("a"), None);
        assert_eq!(pak.read_blob(pak.blob("z").unwrap()).unwrap(), [1]);
        assert_eq!(pak.read_blob(inline).unwrap(), [2]);
        assert_eq!(inline.to_string(), "0000000023456789");
    }

    #[test]
    fn tables_store_only_ordered_rows_and_reject_duplicate_keys() {
        let mut table = Table::default();
        table.insert(BLOB, 7u8).unwrap();
        table.insert(BlobKey::from_hash(0), 2).unwrap();
        assert!(table.insert(BLOB, 9).is_err());
        assert_eq!(table.get(BLOB), Some(&7));
        for value in table.values_mut() {
            *value += 1;
        }
        let config = bincode::config::legacy();
        let expected = vec![(BLOB.hash_value(), 8u8), (0, 3)];
        assert_eq!(
            bincode::serde::encode_to_vec(&table, config).unwrap(),
            bincode::serde::encode_to_vec(expected, config).unwrap()
        );

        let duplicate = vec![(BLOB, 7u8), (BLOB, 9)];
        let bytes = bincode::serde::encode_to_vec(duplicate, config).unwrap();
        assert!(
            bincode::serde::decode_from_slice::<Table<BlobKey, u8>, _>(&bytes, config).is_err()
        );
    }

    #[test]
    fn header_rejects_duplicate_empty_and_dangling_aliases() {
        let mut bytes = root_prefix();
        let mut data = Data::default();
        data.blobs
            .insert(BLOB, store(&mut bytes, &vec![1]))
            .unwrap();
        data.aliases.insert("first".into(), BLOB.into());
        data.aliases.insert("other".into(), BLOB.into());
        let mut stream = root_stream(bytes.clone(), &data);
        let pos = stream
            .get_ref()
            .windows(5)
            .position(|name| name == b"other")
            .unwrap();
        stream.get_mut()[pos..pos + 5].copy_from_slice(b"first");
        assert_eq!(
            PakBuf::from_stream(stream).unwrap_err().kind(),
            ErrorKind::InvalidData
        );

        for (name, target) in [
            ("", AssetKey::Blob(BLOB)),
            ("absent", AssetKey::Blob(BlobKey::from_hash(0))),
            (
                "wrong kind",
                AssetKey::Mesh(MeshKey::from_hash(BLOB.hash_value())),
            ),
        ] {
            data.aliases = BTreeMap::from([(name.into(), target)]);
            let err = PakBuf::from_stream(root_stream(bytes.clone(), &data)).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidData);
        }
    }

    #[test]
    fn header_checks_every_material_bitmap_even_for_inline_materials() {
        let mut bytes = root_prefix();
        let mut data = Data::default();
        store_material(&mut bytes, &mut data);
        let pak = PakBuf::from_stream(root_stream(bytes.clone(), &data)).unwrap();
        assert_eq!(pak.material_keys().collect::<Vec<_>>(), [MATERIAL]);
        assert_eq!(pak.read_material(MATERIAL).unwrap().color, BITMAP);
        assert_eq!(pak.bitmap_keys().collect::<Vec<_>>(), [BITMAP]);

        const MISSING: BitmapKey = BitmapKey::from_hash(0);
        for mutate in [
            (|m: &mut MaterialInfo| m.color = MISSING) as fn(&mut MaterialInfo),
            |m| m.emissive = Some(MISSING),
            |m| m.normal = Some(MISSING),
            |m| m.params = Some(MISSING),
        ] {
            let mut invalid = data.clone();
            mutate(invalid.materials.get_mut(MATERIAL).unwrap());
            let err = PakBuf::from_stream(root_stream(bytes.clone(), &invalid)).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidData);
        }
    }

    #[test]
    fn scene_and_mesh_check_references_only_when_read() {
        let mut bytes = root_prefix();
        let mut data = Data::default();
        let scene = Scene::new(
            [],
            [scene::ReferenceData {
                mesh: Some(MESH),
                materials: vec![MATERIAL],
                ..Default::default()
            }],
        )
        .unwrap();
        data.scenes
            .insert(SCENE, store(&mut bytes, &scene))
            .unwrap();
        let mut pak = PakBuf::from_stream(root_stream(bytes.clone(), &data)).unwrap();
        assert_eq!(
            pak.read_scene(SCENE).unwrap_err().kind(),
            ErrorKind::InvalidData
        );

        let mut mesh = Mesh::new(vec![], None).unwrap();
        mesh.set_blob(BLOB);
        data.meshes.insert(MESH, store(&mut bytes, &mesh)).unwrap();
        let mut pak = PakBuf::from_stream(root_stream(bytes.clone(), &data)).unwrap();
        assert_eq!(
            pak.read_scene(SCENE).unwrap_err().kind(),
            ErrorKind::InvalidData
        );

        store_material(&mut bytes, &mut data);
        let mut pak = PakBuf::from_stream(root_stream(bytes.clone(), &data)).unwrap();
        let scene = pak.read_scene(SCENE).unwrap();
        let reference = scene.refs().next().unwrap();
        assert_eq!(reference.mesh(), Some(MESH));
        assert_eq!(reference.materials(), &[MATERIAL]);
        assert_eq!(
            pak.read_mesh(MESH).unwrap_err().kind(),
            ErrorKind::InvalidData
        );

        data.blobs
            .insert(BLOB, store(&mut bytes, &vec![1]))
            .unwrap();
        let mut pak = PakBuf::from_stream(root_stream(bytes, &data)).unwrap();
        assert_eq!(pak.read_mesh(MESH).unwrap().blob(), Some(BLOB));
    }

    #[test]
    fn opacity_micromap_header_keys_must_be_sorted_and_valid() {
        let mut bytes = root_prefix();
        let mut data = Data::default();
        store_material(&mut bytes, &mut data);
        let primitive = mesh::Primitive::new(0, mesh::test::grid(2, false)).unwrap();
        let mesh = Mesh::new(vec![primitive], None).unwrap();
        data.meshes.insert(MESH, store(&mut bytes, &mesh)).unwrap();
        let payload = OpacityMicromap::new([], [], [], [-1, -2], [], 2, 0).unwrap();
        data.opacity_micromaps
            .insert(MICROMAP, store(&mut bytes, &payload))
            .unwrap();
        let first = opacity_micromap_info(0);
        let second = opacity_micromap_info(1);
        data.opacity_micromap_infos = vec![first, second];
        let mut pak = PakBuf::from_stream(root_stream(bytes, &data)).unwrap();
        assert_eq!(pak.opacity_micromap_keys().collect::<Vec<_>>(), [MICROMAP]);
        assert_eq!(pak.opacity_micromap(second.key), Some(MICROMAP));
        let key = pak.opacity_micromap(first.key).unwrap();
        assert_eq!(pak.read_opacity_micromap(key).unwrap(), payload);

        for infos in [vec![second, first], vec![first, first]] {
            data.opacity_micromap_infos = infos;
            assert_eq!(
                PakBuf::validate_header(&data).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
        for mutate in [
            (|info: &mut OpacityMicromapInfo| info.key.mesh = MeshKey::from_hash(0))
                as fn(&mut OpacityMicromapInfo),
            |info| info.key.material = MaterialKey::from_hash(0),
            |info| info.payload = OpacityMicromapPayloadKey::from_hash(0),
            |info| info.key.source_mip = 1,
        ] {
            data.opacity_micromap_infos = vec![first];
            mutate(&mut data.opacity_micromap_infos[0]);
            assert_eq!(
                PakBuf::validate_header(&data).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn invalid_data_ref_range_returns_invalid_data() {
        let mut pak = empty_pak();
        let (start, end) = (10, 5);
        pak.data
            .blobs
            .insert(BLOB, data_ref(start..end, None))
            .unwrap();

        assert_eq!(
            pak.read_blob(BLOB)
                .expect_err("invalid blob range should error")
                .kind(),
            ErrorKind::InvalidData,
        );
    }

    #[test]
    fn trailing_asset_bytes_return_invalid_data() {
        let mut encoded = root_prefix();
        let start = encoded.len() as u64;
        store(&mut encoded, &b"blob".to_vec());
        encoded.extend_from_slice(b"junk");
        let mut data = Data::default();
        data.blobs
            .insert(BLOB, data_ref(start..encoded.len() as u64, None))
            .unwrap();
        let mut pak = PakBuf::from_stream(root_stream(encoded, &data)).unwrap();

        assert_eq!(
            pak.read_blob(BLOB)
                .expect_err("trailing asset bytes should error")
                .kind(),
            ErrorKind::InvalidData,
        );
    }

    #[test]
    fn compressed_bitmap_read_skips_invalid_raw_range() {
        use crate::bitmap::{
            BitmapColor, BitmapCompression, BitmapFormat, CompressedBitmap, CompressedMip,
        };

        let compressed = CompressedBitmap::new(
            BitmapCompression::Bc1Srgb,
            vec![CompressedMip::new(1, 1, vec![7; 8])],
        );
        let source = Bitmap::new(BitmapColor::Srgb, BitmapFormat::Rgb, 1, 1, [1, 2, 3])
            .with_compressed(compressed.clone());
        let info = BitmapInfo::new(&source);
        let mut bytes = root_prefix();
        let start = bytes.len() as u64;
        bytes.extend_from_slice(&[0xff; 16]);
        let mut data = Data::default();
        data.bitmaps
            .insert(
                BITMAP,
                BitmapData {
                    info,
                    raw: data_ref(start..bytes.len() as u64, None),
                    compressed: Some(store(&mut bytes, &compressed)),
                },
            )
            .unwrap();
        let mut pak = PakBuf::from_stream(root_stream(bytes, &data)).unwrap();

        assert_eq!(pak.bitmap_info(BITMAP), Some(info));
        assert_eq!(
            pak.read_compressed_bitmap(BITMAP).unwrap(),
            Some(compressed)
        );
        assert_eq!(
            pak.read_bitmap(BITMAP)
                .expect_err("raw sentinel should not deserialize")
                .kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn stream_blob_reads_payload_without_bincode_prefix() {
        let payload = vec![1, 2, 3, 4];
        let mut bytes = root_prefix();
        let mut data = Data::default();
        data.blobs
            .insert(BLOB, store(&mut bytes, &payload))
            .unwrap();
        let mut pak = PakBuf::from_stream(root_stream(bytes, &data)).unwrap();

        assert_eq!(pak.read_blob(BLOB).unwrap(), payload);

        let mut stream = pak.stream_blob(BLOB).unwrap();
        assert_eq!(stream.len(), 4);
        stream.seek(SeekFrom::Start(1)).unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, [2, 3, 4]);
    }

    #[test]
    fn root_index_offset_cannot_precede_payload_prefix() {
        let mut encoded = root_prefix();
        encoded.extend_from_slice(&[0; PAK_HASH_LEN]);

        assert_eq!(
            PakBuf::read_root(Cursor::new(encoded)).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn ranges_must_stay_inside_payload_bounds() {
        let mut pak = empty_pak();
        pak.readers[0].payload_start = 10;
        pak.readers[0].payload_end = 20;
        let range = DataRange {
            segment: 0,
            range: 0..1,
            compression: None,
        };

        assert_eq!(
            pak.deserialize::<Vec<u8>>(&range).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn stored_payload_allocation_is_bounded() {
        let mut pak = empty_pak();
        let range = DataRange {
            segment: 0,
            range: 0..MAX_STORED_PAYLOAD_BYTES + 1,
            compression: None,
        };

        assert_eq!(
            pak.deserialize::<Vec<u8>>(&range).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn blob_stream_requires_exact_length_prefix_and_range() {
        for payload in [vec![0; 7], {
            let mut payload = 1_u64.to_le_bytes().to_vec();
            payload.extend_from_slice(&[1, 2]);
            payload
        }] {
            let mut bytes = root_prefix();
            let start = bytes.len() as u64;
            bytes.extend_from_slice(&payload);
            let mut data = Data::default();
            data.blobs
                .insert(BLOB, data_ref(start..bytes.len() as u64, None))
                .unwrap();
            let pak = PakBuf::from_stream(root_stream(bytes, &data)).unwrap();

            assert_eq!(
                pak.stream_blob(BLOB).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
    }
}
