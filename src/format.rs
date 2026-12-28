//! Schematic format loading.
//!
//! Pure litematic pairs are routed to the Blockscope backend by `main`. This
//! loader remains the fallback for mixed-format comparisons and all other
//! containers. Format detection is independent of the file extension.

use std::io::{BufReader, Read, Write};
use std::path::Path;
use std::sync::LazyLock;

use flate2::read::GzDecoder;
use nucleation::UniversalSchematic;
use nucleation::formats;
use nucleation::formats::error::Result as DecodeResult;
use nucleation::formats::limits::DecodeLimits;
use nucleation::formats::manager::{FormatManager, SchematicImporter};
use nucleation::formats::structure_nbt::StructureNbtFormat;
use nucleation::nbt::io::read_nbt_with_limits;
use nucleation::nbt::{Endian, NbtMap, NbtValue};
use quartz_nbt::io::{Flavor, write_nbt};

use crate::error::{Error, Result};

// get_manager() holds a mutex across detection and decoding. Importers only
// need &self, so share one immutable registry between the two input workers.
// Keep the order of Nucleation 0.22's get_manager(), including world probes last.
static FORMATS: LazyLock<FormatManager> = LazyLock::new(|| {
    let mut manager = FormatManager::new();
    manager.register_importer(formats::litematic::LitematicFormat);
    manager.register_importer(formats::schematic::SchematicFormat);
    manager.register_importer(formats::mcstructure::McStructureFormat);
    manager.register_importer(formats::snapshot::SnapshotFormat);
    manager.register_importer(JavaStructure);
    manager.register_importer(formats::structure_snbt::StructureSnbtFormat);
    manager.register_importer(formats::classic_schematic::ClassicSchematicFormat);
    manager.register_importer(formats::world::McaFormat);
    manager.register_importer(formats::world::WorldZipFormat);
    manager
});

/// Input budget for Nucleation decoders, overriding their 256 MiB default.
const MAX_NUCLEATION_INPUT: usize = 1024 * 1024 * 1024;

fn nucleation_limits() -> DecodeLimits {
    DecodeLimits {
        max_input_bytes: MAX_NUCLEATION_INPUT,
        ..DecodeLimits::default()
    }
}

pub struct Loaded {
    pub schematic: UniversalSchematic,
    /// The format that actually parsed the file, which may differ from the
    /// extension when a file is misnamed.
    pub format: String,
    pub entities: usize,
}

pub fn load(path: &Path) -> Result<Loaded> {
    let file = std::fs::File::open(path)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("schematic");
    let size = file.metadata()?.len();
    if size > MAX_NUCLEATION_INPUT as u64 {
        return Err(Error::message(format!(
            "{name} exceeds the input byte limit"
        )));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(MAX_NUCLEATION_INPUT as u64 + 1)
        .read_to_end(&mut bytes)?;
    load_bytes(&bytes, name)
}

fn load_bytes(bytes: &[u8], name: &str) -> Result<Loaded> {
    if bytes.is_empty() {
        return Err(Error::message(format!("{name} is empty")));
    }

    let (format, schematic) = FORMATS
        .read_bounded_with_format(bytes, &nucleation_limits())
        .map_err(|error| Error::message(format!("{name} could not be read: {error}")))?;
    let entities = schematic.default_region.entities.len()
        + schematic
            .other_regions
            .values()
            .map(|region| region.entities.len())
            .sum::<usize>();
    Ok(Loaded {
        schematic,
        format,
        entities,
    })
}

/// Nucleation accepts vanilla list coordinates but not the int arrays
/// emitted by some tools. It also rejects vanilla's typeless placeholders.
/// Retry only inside this importer, never after another format rejects input.
struct JavaStructure;

impl SchematicImporter for JavaStructure {
    fn name(&self) -> String {
        "nbt (structure)".into()
    }

    fn detect(&self, data: &[u8]) -> bool {
        StructureNbtFormat.detect(data)
    }

    fn detect_bounded(&self, data: &[u8], limits: &DecodeLimits) -> bool {
        StructureNbtFormat.detect_bounded(data, limits)
    }

    fn read(&self, data: &[u8]) -> DecodeResult<UniversalSchematic> {
        self.read_bounded(data, &DecodeLimits::default())
    }

    fn read_bounded(&self, data: &[u8], limits: &DecodeLimits) -> DecodeResult<UniversalSchematic> {
        let error = match StructureNbtFormat.read_bounded(data, limits) {
            Ok(schematic) => return Ok(schematic),
            Err(error) => error,
        };
        let Some(normalized) = normalize_structure(data, limits)? else {
            return Err(error);
        };
        StructureNbtFormat.read_bounded(&normalized, limits)
    }
}

fn normalize_structure(data: &[u8], limits: &DecodeLimits) -> DecodeResult<Option<Vec<u8>>> {
    limits.check_input(data)?;
    let root = if data.starts_with(&[0x1f, 0x8b]) {
        let stream = GzDecoder::new(data).take(limits.max_decompressed_bytes as u64);
        read_nbt_with_limits(&mut BufReader::new(stream), Endian::Big, limits.nbt())?
    } else {
        let mut stream = data.take(limits.max_decompressed_bytes as u64);
        read_nbt_with_limits(&mut stream, Endian::Big, limits.nbt())?
    };
    let NbtValue::Compound(mut root) = root else {
        return Ok(None);
    };

    let mut changed = normalize_coords(&mut root, "size");
    if let Some(NbtValue::List(blocks)) = root.get_mut("blocks") {
        for block in blocks {
            if let NbtValue::Compound(block) = block {
                changed |= normalize_coords(block, "pos");
            }
        }
    }
    if let Some(NbtValue::List(entities)) = root.get_mut("entities") {
        // Enforce the original count before skipping any placeholders.
        let count = entities.len();
        if count > limits.max_entities {
            return Ok(None);
        }
        entities.retain_mut(|entry| {
            let NbtValue::Compound(entry) = entry else {
                return true;
            };
            if let Some(NbtValue::Compound(nbt)) = entry.get("nbt")
                && nbt.get("id").is_none()
                && nbt.get("Id").is_none()
            {
                return false;
            }
            if let Some(NbtValue::List(pos)) = entry.get_mut("pos")
                && pos.len() == 3
            {
                for value in pos {
                    if let NbtValue::Float(v) = value {
                        *value = NbtValue::Double(f64::from(*v));
                        changed = true;
                    }
                }
            }
            true
        });
        changed |= count != entities.len();
    }
    if !changed {
        return Ok(None);
    }

    // Widening coordinates can grow the encoded tree. Bound the write as
    // well as the subsequent native decode, which checks all semantic limits.
    let mut out = BoundedBytes {
        bytes: Vec::new(),
        limit: limits.max_input_bytes.min(limits.max_decompressed_bytes),
    };
    write_nbt(
        &mut out,
        None,
        &root.into_quartz_nbt(),
        Flavor::Uncompressed,
    )?;
    Ok(Some(out.bytes))
}

fn normalize_coords(entry: &mut NbtMap, key: &str) -> bool {
    let Some(value) = entry.get_mut(key) else {
        return false;
    };
    match value {
        NbtValue::IntArray(coords) if coords.len() == 3 => {
            *value = NbtValue::List(coords.iter().copied().map(NbtValue::Int).collect());
            true
        }
        NbtValue::List(coords) if coords.len() == 3 => {
            let mut changed = false;
            for value in coords {
                let v = match value {
                    NbtValue::Byte(v) => i32::from(*v),
                    NbtValue::Short(v) => i32::from(*v),
                    _ => continue,
                };
                *value = NbtValue::Int(v);
                changed = true;
            }
            changed
        }
        _ => false,
    }
}

struct BoundedBytes {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for BoundedBytes {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.limit - self.bytes.len() {
            return Err(std::io::Error::other("normalized NBT byte limit exceeded"));
        }
        self.bytes.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.bytes.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(snbt: &str, flavor: Flavor) -> Vec<u8> {
        let root = quartz_nbt::snbt::parse(snbt).unwrap();
        let mut bytes = Vec::new();
        write_nbt(&mut bytes, None, &root, flavor).unwrap();
        bytes
    }

    #[test]
    fn raw_and_gzip_structures_keep_their_label_and_block_data() {
        let structure = r#"{
            DataVersion: 3465, size: [257,1,1],
            palette: [{Name:"minecraft:chest", Properties:{facing:"west"}}],
            blocks: [{pos:[256,0,0], state:0, nbt:{id:"minecraft:chest"}}]
        }"#;
        for flavor in [Flavor::Uncompressed, Flavor::GzCompressed] {
            let loaded = load_bytes(&fixture(structure, flavor), "misnamed.schem").unwrap();
            assert_eq!(loaded.format, "nbt (structure)");
            assert_eq!(loaded.schematic.metadata.source_data_version, Some(3465));
            let region = &loaded.schematic.default_region;
            assert_eq!(region.size, (257, 1, 1));
            let block = region.get_block(256, 0, 0).unwrap();
            assert_eq!(block.get_name(), "minecraft:chest");
            assert_eq!(block.get_property("facing").unwrap().as_str(), "west");
            assert_eq!(region.block_entities.len(), 1);
        }
        let mut truncated = fixture(structure, Flavor::Uncompressed);
        truncated.pop();
        assert!(load_bytes(&truncated, "truncated.nbt").is_err());
    }

    #[test]
    fn array_coordinates_and_single_alternative_palette() {
        let structure = r#"{
            size:[I;2,1,1], palettes:[[{Name:"minecraft:stone"}]],
            blocks:[{pos:[I;1,0,0], state:0}]
        }"#;
        for flavor in [Flavor::Uncompressed, Flavor::GzCompressed] {
            let loaded = load_bytes(&fixture(structure, flavor), "array.nbt").unwrap();
            assert_eq!(loaded.format, "nbt (structure)");
            let block = loaded.schematic.get_block(1, 0, 0).unwrap();
            assert_eq!(block.get_name(), "minecraft:stone");
        }
    }

    #[test]
    fn skips_placeholders_without_losing_real_entities() {
        let data = fixture(
            r#"{size:[1,1,1], palette:[], blocks:[], entities:[
                {pos:[0d,0d,0d], nbt:{}},
                {pos:[0.5d,0d,0.25d], nbt:{id:"minecraft:pig"}}
            ]}"#,
            Flavor::GzCompressed,
        );
        let loaded = load_bytes(&data, "entities.nbt").unwrap();
        assert_eq!(loaded.entities, 1);
        let entity = &loaded.schematic.default_region.entities[0];
        assert_eq!(entity.id, "minecraft:pig");
        assert_eq!(entity.position, (0.5, 0.0, 0.25));
        let limits = DecodeLimits {
            max_entities: 1,
            ..nucleation_limits()
        };
        assert!(FORMATS.read_bounded(&data, &limits).is_err());
    }

    #[test]
    fn rejects_oversized_and_malformed_structures_even_with_legacy_coordinates() {
        for structure in [
            "{size:[16385,1,1],palette:[],blocks:[]}",
            "{size:[I;1024,1024,1024],palette:[],blocks:[]}",
            "{size:[I;2147483647,2147483647,2147483647],palette:[],blocks:[]}",
            "{size:[I;1,1],palette:[],blocks:[]}",
            "{size:[I;1,1,1],palettes:[[],[]],blocks:[]}",
            "{size:[I;1,1,1],palette:[],palettes:[[]],blocks:[]}",
            "{size:[1,1,1],palette:[],blocks:[{pos:[I;0,0,0],state:0}]}",
            "{size:[1,1,1],palette:[{Name:stone}],blocks:[{pos:[I;1,0,0],state:0}]}",
        ] {
            let bytes = fixture(structure, Flavor::Uncompressed);
            assert!(load_bytes(&bytes, "bad.nbt").is_err(), "{structure}");
        }
    }

    #[test]
    fn compatibility_decode_respects_gzip_and_nbt_budgets() {
        let data = fixture(
            "{size:[I;1,1,1],palette:[{Name:stone}],blocks:[{pos:[I;0,0,0],state:0}]}",
            Flavor::GzCompressed,
        );
        for limits in [
            DecodeLimits {
                max_decompressed_bytes: 32,
                ..nucleation_limits()
            },
            DecodeLimits {
                max_nbt_depth: 2,
                ..nucleation_limits()
            },
            DecodeLimits {
                max_palette_entries: 0,
                ..nucleation_limits()
            },
        ] {
            assert!(FORMATS.read_bounded(&data, &limits).is_err());
        }
    }
}
