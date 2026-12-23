use super::invalid;
use std::convert::TryInto;
use std::io;

const PAGE_SIZE: usize = 8192;
const MAX_DYNAMIC_BYTES: usize = 64 * 1024 * 1024;

pub(super) fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}

pub(super) fn be64(bytes: &[u8]) -> u64 {
    u64::from_be_bytes(bytes[..8].try_into().unwrap())
}

pub(super) fn reference(low: u32, high: u64) -> Option<u64> {
    if low == u32::MAX && high == 0 {
        None
    } else {
        Some(u64::from(low) | high)
    }
}

#[derive(Clone, Debug)]
pub(super) struct StoreFormat {
    pub aligned: bool,
    pub description: String,
}

impl StoreFormat {
    pub fn read(metadata: &[u8]) -> io::Result<Self> {
        if metadata.len() < 45 || metadata[36] != 1 {
            return Err(invalid("Invalid Neo4j metadata store"));
        }
        let legacy = be64(&metadata[37..45]);
        if legacy != 0xcf1bbcdcb7a56463 {
            let len = (legacy & 255) as usize;
            if len > 7 {
                return Err(invalid("Unsupported Neo4j store version"));
            }
            let version: String = (0..len)
                .map(|i| (legacy >> (8 * (i + 1))) as u8 as char)
                .collect();
            let aligned = match version.as_str() {
                "SF4.0.0" | "SF4.3.0" => false,
                "AF4.1.a" | "AF4.3.0" => true,
                _ => {
                    return Err(invalid(format!(
                        "Unsupported Neo4j store version {version:?}"
                    )))
                }
            };
            return Ok(Self {
                aligned,
                description: version,
            });
        }
        if metadata.len() < 117 {
            return Err(invalid("Truncated Neo4j store ID"));
        }
        let mut id = Vec::with_capacity(64);
        for slot in metadata[45..117].chunks_exact(9) {
            if slot[0] != 1 {
                return Err(invalid("Invalid Neo4j store ID record"));
            }
            id.extend_from_slice(&slot[1..]);
        }
        if id[0] != 1 {
            return Err(invalid("Unsupported Neo4j store ID serialization version"));
        }
        let mut cursor = 17;
        let engine = Self::text(&id, &mut cursor)?;
        let family = Self::text(&id, &mut cursor)?;
        let version = id
            .get(cursor..cursor + 2)
            .ok_or_else(|| invalid("Truncated store version"))?;
        if engine != "record" || !matches!(family, "standard" | "aligned") || version != [1, 1] {
            return Err(invalid(format!(
                "Unsupported Neo4j store: {engine}/{family} {}.{} (supported: standard/aligned 1.1)", version[0], version[1]
            )));
        }
        Ok(Self {
            aligned: family == "aligned",
            description: format!("{engine}/{family} 1.1"),
        })
    }

    fn text<'a>(data: &'a [u8], cursor: &mut usize) -> io::Result<&'a str> {
        let len = *data
            .get(*cursor)
            .ok_or_else(|| invalid("Truncated store ID"))? as usize;
        *cursor += 1;
        let bytes = data
            .get(*cursor..*cursor + len)
            .ok_or_else(|| invalid("Truncated store ID"))?;
        *cursor += len;
        std::str::from_utf8(bytes).map_err(invalid)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Store<'a> {
    data: &'a [u8],
    size: usize,
    page_size: usize,
    records_per_page: usize,
}

impl<'a> Store<'a> {
    pub fn new(data: &'a [u8], size: usize, aligned: bool) -> io::Result<Self> {
        if size == 0 || size > PAGE_SIZE {
            return Err(invalid(format!("Invalid Neo4j record size {size}")));
        }
        let records_per_page = PAGE_SIZE / size;
        let page_size = if aligned {
            PAGE_SIZE
        } else {
            records_per_page * size
        };
        Ok(Self {
            data,
            size,
            page_size,
            records_per_page,
        })
    }

    pub fn dynamic(data: &'a [u8], aligned: bool) -> io::Result<Self> {
        if data.len() < 4 {
            return Err(invalid("Missing dynamic store header"));
        }
        let size = be32(data) as usize;
        if size <= 8 {
            return Err(invalid("Invalid dynamic store record size"));
        }
        Self::new(data, size, aligned)
    }

    pub fn len(&self) -> usize {
        self.data.len() / self.page_size * self.records_per_page
            + (self.data.len() % self.page_size) / self.size
    }

    pub fn record(&self, id: u64) -> io::Result<&'a [u8]> {
        let id: usize = id.try_into().map_err(invalid)?;
        let offset = (id / self.records_per_page)
            .checked_mul(self.page_size)
            .and_then(|page| page.checked_add(id % self.records_per_page * self.size))
            .ok_or_else(|| invalid("Neo4j record offset overflow"))?;
        self.data
            .get(offset..offset.saturating_add(self.size))
            .ok_or_else(|| invalid(format!("Neo4j record {id} is outside the store")))
    }

    pub fn records(&self) -> impl Iterator<Item = (u64, &'a [u8])> + '_ {
        (0..self.len()).map(move |i| (i as u64, self.record(i as u64).unwrap()))
    }

    pub fn dynamic_value(&self, mut id: u64) -> io::Result<Vec<u8>> {
        let mut result = Vec::new();
        let mut cycle = Cycle::new(id);
        loop {
            if id == 0 {
                return Err(invalid("Dynamic value refers to reserved record zero"));
            }
            let record = self.record(id)?;
            if record[0] & 0x10 == 0 || (record[0] & 0x80 == 0) != result.is_empty() {
                return Err(invalid(format!("Invalid dynamic value record {id}")));
            }
            let len = (be32(record) & 0x00ff_ffff) as usize;
            if len > self.size - 8 || len == 0 || result.len() + len > MAX_DYNAMIC_BYTES {
                return Err(invalid("Invalid or oversized Neo4j dynamic value"));
            }
            result.extend_from_slice(&record[8..8 + len]);
            match reference(be32(&record[4..]), u64::from(record[0] & 15) << 32) {
                None => return Ok(result),
                Some(next) => {
                    if len != self.size - 8 {
                        return Err(invalid("Non-final dynamic record has a short payload"));
                    }
                    cycle.advance(next)?;
                    id = next;
                }
            }
        }
    }
}

// Brent's cycle detector keeps chain traversal bounded without allocating a
// hash set for every property or string in a large graph.
pub(super) struct Cycle {
    anchor: u64,
    power: usize,
    distance: usize,
}

impl Cycle {
    pub fn new(start: u64) -> Self {
        Self {
            anchor: start,
            power: 1,
            distance: 0,
        }
    }

    pub fn advance(&mut self, next: u64) -> io::Result<()> {
        if next == self.anchor {
            return Err(invalid("Cycle in Neo4j record chain"));
        }
        self.distance += 1;
        if self.distance == self.power {
            self.anchor = next;
            self.power = self.power.saturating_mul(2);
            self.distance = 0;
        }
        Ok(())
    }
}
