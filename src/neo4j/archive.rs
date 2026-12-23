use super::{invalid, StoreFormat};
use flate2::read::MultiGzDecoder;
use memmap2::Mmap;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path};

pub(super) const STORE_NAMES: [&str; 13] = [
    "neostore",
    "neostore.nodestore.db",
    "neostore.nodestore.db.labels",
    "neostore.relationshipstore.db",
    "neostore.propertystore.db",
    "neostore.propertystore.db.strings",
    "neostore.propertystore.db.arrays",
    "neostore.labeltokenstore.db",
    "neostore.labeltokenstore.db.names",
    "neostore.relationshiptypestore.db",
    "neostore.relationshiptypestore.db.names",
    "neostore.propertystore.db.index",
    "neostore.propertystore.db.index.keys",
];

// Only private temporary files are mapped. No archive paths are unpacked, and
// all write handles are closed before these read-only mappings are created.
pub(super) struct Archive {
    maps: HashMap<&'static str, Option<Mmap>>,
    _directory: tempfile::TempDir,
}

impl Archive {
    pub fn open(path: &Path, progress: &mut impl FnMut(&str)) -> io::Result<Self> {
        let file = File::open(path)?;
        let mut source = BufReader::with_capacity(1024 * 1024, file);
        let magic = source.fill_buf()?;
        let versioned_gzip = magic.starts_with(b"DGV1");
        let versioned_zstd = magic.starts_with(b"DZV1");
        let gzip = versioned_gzip || magic.starts_with(&[0x1f, 0x8b]);
        let zstd = versioned_zstd || magic.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]);
        if !gzip && !zstd {
            return Err(invalid(
                "Unsupported Neo4j dump archive (expected DGV1/DZV1, gzip or Zstandard)",
            ));
        }
        if versioned_gzip || versioned_zstd {
            source.consume(4);
        }
        let mut stream: Box<dyn Read> = if gzip {
            Box::new(MultiGzDecoder::new(source))
        } else {
            let mut decoder = zstd::stream::read::Decoder::new(source)?;
            decoder.window_log_max(27)?;
            Box::new(decoder)
        };
        if zstd {
            // Neo4j's Zstandard payload starts with its own marker and size
            // metadata, before the tar archive (gzip has neither).
            let mut header = [0; 24];
            stream.read_exact(&mut header)?;
            if &header[..4] != b"zstd" || header[4..8] != [0, 0, 0, 1] {
                return Err(invalid("Unsupported Neo4j Zstandard archive metadata"));
            }
        }

        let directory = tempfile::tempdir()?;
        let mut archive = tar::Archive::new(stream);
        let mut found = HashMap::new();
        let mut buffer = vec![0; 1024 * 1024];
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = entry.path()?;
            let mut components = path.components().filter(|c| *c != Component::CurDir);
            let name = match (components.next(), components.next()) {
                (Some(Component::Normal(name)), None) => name.to_str(),
                _ => None,
            };
            let name = match name.and_then(|name| STORE_NAMES.iter().find(|&&n| n == name)) {
                Some(&name) => name,
                None => continue,
            };
            if !entry.header().entry_type().is_file() {
                return Err(invalid(format!("Store {name} is not a regular file")));
            }
            if found.insert(name, ()).is_some() {
                return Err(invalid(format!("Duplicate store {name} in dump")));
            }
            progress(&format!("Extracting {name} ({} bytes)", entry.size()));
            let mut output = File::create(directory.path().join(name))?;
            loop {
                let read = entry.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                output.write_all(&buffer[..read])?;
            }
            if name == "neostore" {
                // Reject incompatible engines/versions as soon as metadata is
                // available, before extracting the rest of a large archive.
                drop(output);
                let mut metadata = Vec::with_capacity(117);
                File::open(directory.path().join(name))?
                    .take(117)
                    .read_to_end(&mut metadata)?;
                StoreFormat::read(&metadata)?;
            }
        }
        // Read through the compression footer too: a truncated archive or a
        // bad checksum must fail even when tar has reached its end marker.
        io::copy(&mut archive.into_inner(), &mut io::sink())?;
        let mut maps = HashMap::new();
        for name in STORE_NAMES {
            if !found.contains_key(name) {
                return Err(invalid(format!("Missing required Neo4j store {name}")));
            }
            let file = File::open(directory.path().join(name))?;
            let map = if file.metadata()?.len() == 0 {
                None
            } else {
                // SAFETY: This file is private to this Archive's TempDir. It is
                // never modified or truncated while the mapping is alive.
                Some(unsafe { Mmap::map(&file)? })
            };
            maps.insert(name, map);
        }
        Ok(Self {
            maps,
            _directory: directory,
        })
    }

    pub fn bytes(&self, name: &str) -> &[u8] {
        self.maps[name].as_deref().unwrap_or(&[])
    }

    pub fn format(&self) -> io::Result<StoreFormat> {
        StoreFormat::read(self.bytes("neostore"))
    }
}
