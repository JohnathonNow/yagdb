use super::invalid;
use super::store::{be32, Store};
use crate::property::PropertyValue;
use serde_json::{json, Value};
use std::convert::TryInto;
use std::io;

pub(super) struct Decoded {
    pub value: PropertyValue,
    pub blocks: usize,
    pub stringified: bool,
}

fn native(value: PropertyValue, blocks: usize) -> Decoded {
    Decoded {
        value,
        blocks,
        stringified: false,
    }
}

fn text(value: impl Into<String>, blocks: usize) -> Decoded {
    Decoded {
        value: PropertyValue::String(value.into()),
        blocks,
        stringified: true,
    }
}

fn integer(value: i64, blocks: usize) -> Decoded {
    // YAGDB numbers are f64. Keep integers outside the exact integer range as
    // decimal strings instead of silently rounding an identifier or counter.
    if !(-(1i64 << 53)..=(1i64 << 53)).contains(&value) {
        text(value.to_string(), blocks)
    } else {
        native(PropertyValue::Number(value as f64), blocks)
    }
}

fn number(value: f64, blocks: usize) -> Decoded {
    if value.is_finite() {
        native(PropertyValue::Number(value), blocks)
    } else {
        text(value.to_string(), blocks)
    }
}

pub(super) fn bits(words: &[u64], offset: usize, width: usize) -> io::Result<u64> {
    if width == 0 || width > 64 || offset.saturating_add(width) > words.len() * 64 {
        return Err(invalid("Truncated or invalid packed Neo4j value"));
    }
    let shift = offset % 64;
    let mut value = words[offset / 64] >> shift;
    if shift + width > 64 {
        value |= words[offset / 64 + 1] << (64 - shift);
    }
    Ok(value
        & if width == 64 {
            u64::MAX
        } else {
            (1u64 << width) - 1
        })
}

fn require(words: &[u64], count: usize) -> io::Result<()> {
    if words.len() < count {
        Err(invalid("Property extends past its Neo4j property record"))
    } else {
        Ok(())
    }
}

pub(super) fn decode(words: &[u64], strings: Store<'_>, arrays: Store<'_>) -> io::Result<Decoded> {
    require(words, 1)?;
    let first = words[0];
    let payload = first >> 28;
    let result = match (first >> 24) & 15 {
        1 => native(PropertyValue::Boolean(payload & 1 != 0), 1),
        2 => integer(payload as i8 as i64, 1),
        3 => integer(payload as i16 as i64, 1),
        4 => native(
            PropertyValue::String(character(payload as u16 as u64)?.to_string()),
            1,
        ),
        5 => integer(payload as i32 as i64, 1),
        6 if payload & 1 != 0 => integer((payload >> 1) as i64, 1),
        6 => {
            require(words, 2)?;
            integer(words[1] as i64, 2)
        }
        7 => number(f32::from_bits(payload as u32) as f64, 1),
        8 => {
            require(words, 2)?;
            number(f64::from_bits(words[1]), 2)
        }
        9 => native(
            PropertyValue::String(
                String::from_utf8(strings.dynamic_value(payload)?).map_err(invalid)?,
            ),
            1,
        ),
        10 => text(
            serde_json::to_string(&dynamic_array(&arrays.dynamic_value(payload)?)?)
                .map_err(invalid)?,
            1,
        ),
        11 => return short_string(words),
        12 => {
            let kind = ((first >> 28) & 15) as u8;
            let len = ((first >> 32) & 63) as usize;
            let width = ((first >> 38) & 63) as usize;
            let width = if width == 0 { 64 } else { width };
            let blocks = (44 + len * width).div_ceil(64);
            require(words, blocks)?;
            let values = primitive_array(words, 44, len, width, kind)?;
            text(serde_json::to_string(&values).map_err(invalid)?, blocks)
        }
        13 => {
            let dimension = ((first >> 32) & 15) as usize;
            if (first >> 28) & 15 != 1 || !(2..=3).contains(&dimension) || first & (1 << 56) != 0 {
                return Err(invalid("Unsupported Neo4j geometry encoding"));
            }
            require(words, dimension + 1)?;
            let coordinates = words[1..=dimension]
                .iter()
                .map(|&v| finite_json(f64::from_bits(v)))
                .collect::<io::Result<Vec<_>>>()?;
            text(
                json!({"srid": (first >> 40) & 65535, "coordinates": coordinates}).to_string(),
                dimension + 1,
            )
        }
        14 => return temporal(words),
        kind => return Err(invalid(format!("Invalid Neo4j property type {kind}"))),
    };
    Ok(result)
}

fn short_string(words: &[u64]) -> io::Result<Decoded> {
    let codec = ((words[0] >> 28) & 31) as u8;
    let len = ((words[0] >> 33) & 63) as usize;
    let width = match codec {
        0 | 10 => 8,
        1 | 2 | 11 | 12 => 4,
        3..=5 => 5,
        6..=8 => 6,
        9 => 7,
        _ => return Err(invalid(format!("Unknown Neo4j short string codec {codec}"))),
    };
    let blocks = (39 + len * width).div_ceil(64);
    require(words, blocks)?;
    let mut bytes = Vec::with_capacity(len);
    for i in 0..len {
        let code = bits(words, 39 + i * width, width)? as u8;
        bytes.push(translate(codec, code)?);
    }
    let value = if codec == 9 || codec == 10 {
        bytes.into_iter().map(char::from).collect()
    } else {
        String::from_utf8(bytes).map_err(invalid)?
    };
    Ok(native(PropertyValue::String(value), blocks))
}

fn translate(codec: u8, code: u8) -> io::Result<u8> {
    let table: &[u8] = match codec {
        0 | 10 => return Ok(code),
        1 => b"0123456789 .-+,'",
        2 => b"0123456789 -:/+,",
        3 => b" ABCDEFGHIJKLMNOPQRSTUVWXYZ_.-:/",
        4 => b" abcdefghijklmnopqrstuvwxyz_.-:/",
        5 => b",abcdefghijklmnopqrstuvwxyz_.-+@",
        6 => {
            return Ok(match code {
                0 => b' ',
                1..=26 => b'a' + code - 1,
                32..=41 => b'0' + code - 32,
                42..=63 => b"_.-:/+,'@|;*?&%#()$<>="[(code - 42) as usize],
                _ => return Err(invalid("Invalid URI string character")),
            })
        }
        7 => b" ABCDEFGHIJKLMNOPQRSTUVWXYZ01234_abcdefghijklmnopqrstuvwxyz56789",
        8 => b" ABCDEFGHIJKLMNOPQRSTUVWXYZ_.-:/;abcdefghijklmnopqrstuvwxyz+,'@|",
        9 => {
            return Ok(match code {
                0x17 => b'.',
                0x37 => b'-',
                0x40 => b' ',
                0x60 => b'_',
                0..=0x3f => code + 0xc0,
                0x5b..=0x5f => b'0' + code - 0x5b,
                0x7b..=0x7f => b'5' + code - 0x7b,
                _ => code,
            })
        }
        11 => b"0123456789abcdef",
        12 => b"0123456789ABCDEF",
        _ => return Err(invalid("Unknown short string codec")),
    };
    table
        .get(code as usize)
        .copied()
        .filter(|&v| v != 0)
        .ok_or_else(|| invalid("Invalid character in Neo4j short string"))
}

fn character(value: u64) -> io::Result<char> {
    char::from_u32(value as u32).ok_or_else(|| invalid("Invalid Neo4j character value"))
}

fn finite_json(value: f64) -> io::Result<Value> {
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .ok_or_else(|| invalid("Non-finite value in Neo4j array or point"))
}

fn primitive_array(
    words: &[u64],
    offset: usize,
    len: usize,
    width: usize,
    kind: u8,
) -> io::Result<Vec<Value>> {
    let max_width = match kind {
        1 => 1,
        2 => 8,
        3 | 4 => 16,
        5 | 7 => 32,
        6 | 8 => 64,
        _ => {
            return Err(invalid(format!(
                "Invalid Neo4j primitive array type {kind}"
            )))
        }
    };
    // Empty short arrays encode a zero bit width, which the short-array
    // header interprets as 64 even for byte/bool/int element types.
    if len == 0 {
        return Ok(Vec::new());
    }
    if width == 0
        || width > max_width
        || len > 1_000_000
        || offset.saturating_add(len.saturating_mul(width)) > words.len() * 64
    {
        return Err(invalid("Invalid or oversized Neo4j primitive array"));
    }
    (0..len)
        .map(|i| {
            let v = bits(words, offset + i * width, width)?;
            Ok(match kind {
                1 => Value::Bool(v != 0),
                2 => json!(v as i8),
                3 => json!(v as i16),
                4 => Value::String(character(v)?.to_string()),
                5 => json!(v as i32),
                6 => json!(v as i64),
                7 => finite_json(f32::from_bits(v as u32) as f64)?,
                8 => finite_json(f64::from_bits(v))?,
                _ => unreachable!(),
            })
        })
        .collect()
}

pub(super) fn dynamic_array(bytes: &[u8]) -> io::Result<Vec<Value>> {
    let kind = *bytes
        .first()
        .ok_or_else(|| invalid("Empty Neo4j array payload"))?;
    if kind == 9 {
        if bytes.len() < 5 {
            return Err(invalid("Truncated Neo4j string array"));
        }
        let len = be32(&bytes[1..]) as usize;
        if len > (bytes.len() - 5) / 4 || len > 1_000_000 {
            return Err(invalid("Invalid string array length"));
        }
        let mut cursor = 5;
        let mut values = Vec::with_capacity(len);
        for _ in 0..len {
            let size = bytes
                .get(cursor..cursor + 4)
                .ok_or_else(|| invalid("Truncated string array"))?;
            let size = be32(size) as usize;
            cursor += 4;
            let value = bytes
                .get(cursor..cursor.saturating_add(size))
                .ok_or_else(|| invalid("Truncated string array value"))?;
            values.push(Value::String(
                std::str::from_utf8(value).map_err(invalid)?.into(),
            ));
            cursor += size;
        }
        if cursor != bytes.len() {
            return Err(invalid("Trailing bytes in string array"));
        }
        return Ok(values);
    }
    if kind == 13 || kind == 14 {
        return composite_array(bytes);
    }
    if bytes.len() < 3 {
        return Err(invalid("Truncated Neo4j numeric array"));
    }
    let used = bytes[1] as usize;
    let width = bytes[2] as usize;
    if width == 0 {
        if bytes.len() != 3 || !(1..=8).contains(&kind) {
            return Err(invalid("Invalid empty numeric array"));
        }
        return Ok(Vec::new());
    }
    if !(1..=8).contains(&used) || bytes.len() == 3 {
        return Err(invalid("Invalid packed array length"));
    }
    let valid_bits = (bytes.len() - 4) * 8 + used;
    if valid_bits % width != 0 {
        return Err(invalid("Misaligned packed array values"));
    }
    let words: Vec<u64> = bytes[3..]
        .chunks(8)
        .map(|chunk| {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            u64::from_le_bytes(word)
        })
        .collect();
    primitive_array(&words, 0, valid_bits / width, width, kind)
}

fn composite_array(bytes: &[u8]) -> io::Result<Vec<Value>> {
    let geometry = bytes[0] == 13;
    let header = if geometry { 6 } else { 2 };
    if bytes.len() <= header {
        return Err(invalid("Truncated composite array"));
    }
    if bytes[header] != if geometry { 8 } else { 6 } {
        return Err(invalid("Invalid composite array element type"));
    }
    let values = dynamic_array(&bytes[header..])?;
    let kind = bytes[1];
    let width = if geometry {
        if kind != 1 || !(2..=3).contains(&bytes[2]) {
            return Err(invalid("Invalid point array"));
        }
        bytes[2] as usize
    } else {
        match kind {
            1 | 2 => 1,
            3 | 4 => 2,
            5 => 3,
            6 => 4,
            _ => return Err(invalid("Invalid temporal array")),
        }
    };
    if values.len() % width != 0 {
        return Err(invalid("Invalid composite array length"));
    }
    values
        .chunks_exact(width)
        .map(|chunk| {
            if geometry {
                return Ok(
                    json!({"srid": u16::from_be_bytes([bytes[4], bytes[5]]), "coordinates": chunk}),
                );
            }
            let mut data = [0u64; 4];
            let mut longs = Vec::with_capacity(width);
            for value in chunk {
                longs.push(
                    value
                        .as_i64()
                        .ok_or_else(|| invalid("Invalid temporal array element"))?
                        as u64,
                );
            }
            data[0] = (14 << 24) | ((kind as u64) << 28);
            match kind {
                1 | 2 => data[1] = longs[0],
                3 => {
                    data[0] |= longs[1] << 32;
                    data[1] = longs[0];
                }
                4 => {
                    data[0] |= longs[1] << 32;
                    let offset = longs[1] as i64;
                    let local = longs[0] as i64;
                    if !(-64800..=64800).contains(&offset)
                        || !(0..86_400_000_000_000).contains(&local)
                    {
                        return Err(invalid("Invalid time array element"));
                    }
                    data[1] = (local - offset * 1_000_000_000) as u64;
                }
                5 => {
                    data[0] |= longs[1] << 33;
                    if longs[2] & 1 != 0 {
                        data[0] |= 1 << 32;
                    }
                    data[1] = longs[0];
                    data[2] = longs[2] >> 1;
                }
                6 => {
                    data[0] |= longs[3] << 32;
                    data[1..4].copy_from_slice(&longs[..3]);
                }
                _ => unreachable!(),
            }
            Ok(temporal(&data)?.value.to_json_value())
        })
        .collect()
}

fn temporal(words: &[u64]) -> io::Result<Decoded> {
    let first = words[0];
    let kind = (first >> 28) & 15;
    let count = match kind {
        1 | 2 => {
            if first & (1 << 32) != 0 {
                1
            } else {
                2
            }
        }
        3 | 4 => 2,
        5 => 3,
        6 => 4,
        _ => return Err(invalid("Invalid Neo4j temporal type")),
    };
    require(words, count)?;
    let long = if count == 1 {
        (first >> 33) as i64
    } else {
        words[1] as i64
    };
    let result = match kind {
        1 => {
            let days: i32 = long
                .checked_add(719163)
                .and_then(|v| v.try_into().ok())
                .ok_or_else(|| invalid("Neo4j date out of range"))?;
            let date = chrono::NaiveDate::from_num_days_from_ce_opt(days)
                .ok_or_else(|| invalid("Neo4j date out of range"))?;
            native(PropertyValue::Date(date), count)
        }
        2 => text(time(long)?, count),
        3 => {
            let dt = timestamp(long, first >> 32)?;
            text(dt.naive_utc().to_string().replace(' ', "T"), count)
        }
        4 => {
            let offset = (first >> 32) as i32;
            if !(-64800..=64800).contains(&offset) {
                return Err(invalid("Invalid Neo4j offset time"));
            }
            // The stored UTC nanoseconds are not wrapped at midnight: they
            // can be negative or exceed one day for a valid local time.
            let local = long
                .checked_add(i64::from(offset) * 1_000_000_000)
                .ok_or_else(|| invalid("Invalid Neo4j offset time"))?;
            let zone = chrono::FixedOffset::east_opt(offset)
                .ok_or_else(|| invalid("Invalid time offset"))?;
            text(format!("{}{zone}", time(local)?), count)
        }
        5 => {
            // Neo4j stores an epoch second for both offset and named-zone
            // datetimes; YAGDB's DateTime type represents the instant in UTC.
            if first & (1 << 32) != 0 && !(-64800..=64800).contains(&(words[2] as i32)) {
                return Err(invalid("Invalid datetime offset"));
            }
            native(
                PropertyValue::DateTime(timestamp(long, first >> 33)?),
                count,
            )
        }
        6 => text(
            json!({"months": words[1] as i64, "days": words[2] as i64,
            "seconds": words[3] as i64, "nanoseconds": (first >> 32) as i32})
            .to_string(),
            count,
        ),
        _ => unreachable!(),
    };
    Ok(result)
}

fn time(nanos: i64) -> io::Result<String> {
    if !(0..86_400_000_000_000).contains(&nanos) {
        return Err(invalid("Invalid Neo4j time of day"));
    }
    let time = chrono::NaiveTime::from_num_seconds_from_midnight_opt(
        (nanos / 1_000_000_000) as u32,
        (nanos % 1_000_000_000) as u32,
    )
    .ok_or_else(|| invalid("Invalid Neo4j time"))?;
    Ok(time.to_string())
}

fn timestamp(seconds: i64, nanos: u64) -> io::Result<chrono::DateTime<chrono::Utc>> {
    if nanos >= 1_000_000_000 {
        return Err(invalid("Invalid Neo4j timestamp nanoseconds"));
    }
    chrono::DateTime::from_timestamp(seconds, nanos as u32)
        .ok_or_else(|| invalid("Neo4j datetime out of range"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packed(fields: &[(u64, usize)]) -> Vec<u64> {
        let size: usize = fields.iter().map(|(_, size)| size).sum();
        let mut words = vec![0u64; size.div_ceil(64)];
        let mut offset = 0;
        for &(value, width) in fields {
            for bit in 0..width {
                words[(offset + bit) / 64] |= ((value >> bit) & 1) << ((offset + bit) % 64);
            }
            offset += width;
        }
        words
    }

    #[test]
    fn short_string_codecs_preserve_characters_across_word_boundaries() {
        let cases: Vec<(u64, usize, Vec<u8>, &str)> = vec![
            (0, 8, "東京".as_bytes().to_vec(), "東京"),
            (1, 4, (0..16).collect(), "0123456789 .-+,'"),
            (2, 4, (0..16).collect(), "0123456789 -:/+,"),
            (3, 5, vec![0, 1, 26, 27, 28, 29, 30, 31], " AZ_.-:/"),
            (4, 5, vec![0, 1, 26, 27, 28, 29, 30, 31], " az_.-:/"),
            (5, 5, vec![0, 1, 26, 27, 28, 29, 30, 31], ",az_.-+@"),
            (6, 6, vec![0, 1, 26, 32, 41, 42, 63], " az09_="),
            (
                7,
                6,
                vec![0, 1, 26, 27, 31, 32, 33, 58, 59, 63],
                " AZ04_az59",
            ),
            (
                8,
                6,
                vec![0, 1, 26, 27, 31, 32, 33, 58, 59, 63],
                " AZ_/;az+|",
            ),
            (
                9,
                7,
                vec![0, 0x17, 0x37, 0x40, 0x41, 0x5b, 0x60, 0x61, 0x7b, 0x7f],
                "À.- A0_a59",
            ),
            (10, 8, vec![0xc0, 0xff], "Àÿ"),
            (11, 4, (0..16).collect(), "0123456789abcdef"),
            (12, 4, (0..16).collect(), "0123456789ABCDEF"),
        ];
        for (codec, width, codes, expected) in cases {
            let mut fields = vec![(0, 24), (11, 4), (codec, 5), (codes.len() as u64, 6)];
            fields.extend(codes.into_iter().map(|c| (u64::from(c), width)));
            let decoded = short_string(&packed(&fields)).unwrap();
            assert_eq!(
                decoded.value,
                PropertyValue::String(expected.into()),
                "codec {}",
                codec
            );
        }
    }

    #[test]
    fn empty_short_arrays_and_signed_numeric_arrays() {
        let header = [0, 0, 0, 32];
        let empty_store = Store::dynamic(&header, true).unwrap();
        for kind in 1..=8 {
            let words = [(12 << 24) | (kind << 28)];
            assert_eq!(
                decode(&words, empty_store, empty_store).unwrap().value,
                PropertyValue::String("[]".into())
            );
        }
        for (kind, width, values, expected) in [
            (1, 1, vec![0, 1, 1], json!([false, true, true])),
            (2, 8, vec![255, 128, 127], json!([-1, -128, 127])),
            (3, 16, vec![65535, 32768, 32767], json!([-1, -32768, 32767])),
            (4, 16, vec![65, 937], json!(["A", "Ω"])),
            (5, 32, vec![u32::MAX as u64], json!([-1])),
            (
                6,
                64,
                vec![i64::MIN as u64, i64::MAX as u64],
                json!([i64::MIN, i64::MAX]),
            ),
            (7, 32, vec![(-1.5f32).to_bits() as u64], json!([-1.5])),
            (8, 64, vec![(-2.25f64).to_bits()], json!([-2.25])),
        ] {
            let mut fields = vec![
                (0, 24),
                (12, 4),
                (kind, 4),
                (values.len() as u64, 6),
                ((width % 64) as u64, 6),
            ];
            fields.extend(values.into_iter().map(|v| (v, width)));
            let decoded = decode(&packed(&fields), empty_store, empty_store).unwrap();
            let PropertyValue::String(value) = decoded.value else {
                panic!("Expected JSON string");
            };
            assert_eq!(serde_json::from_str::<Value>(&value).unwrap(), expected);
        }
    }

    fn long_array(values: &[i64]) -> Vec<u8> {
        let mut bytes = vec![6, 8, 64];
        for value in values {
            bytes.extend(value.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn temporal_scalars_and_arrays_keep_values_and_offsets() {
        assert_eq!(
            temporal(&[(14 << 24) | (1 << 28), (-1i64) as u64])
                .unwrap()
                .value
                .to_json_value(),
            json!("1969-12-31")
        );
        let date = [14, 1]
            .iter()
            .copied()
            .chain(long_array(&[-1, 0]))
            .collect::<Vec<_>>();
        assert_eq!(
            dynamic_array(&date).unwrap(),
            vec![json!("1969-12-31"), json!("1970-01-01")]
        );
        let time = [14, 4]
            .iter()
            .copied()
            .chain(long_array(&[3_600_000_000_000, 3600]))
            .collect::<Vec<_>>();
        assert_eq!(dynamic_array(&time).unwrap(), vec![json!("01:00:00+01:00")]);
        for (utc, offset, expected) in [
            (-3_600_000_000_000i64, 7200i32, "01:00:00+02:00"),
            (90_000_000_000_000, -7200, "23:00:00-02:00"),
        ] {
            let words = [
                (14 << 24) | (4 << 28) | (u64::from(offset as u32) << 32),
                utc as u64,
            ];
            assert_eq!(
                temporal(&words).unwrap().value.to_json_value(),
                json!(expected)
            );
        }
        let midnight = [14, 4]
            .iter()
            .copied()
            .chain(long_array(&[0, 14 * 3600]))
            .collect::<Vec<_>>();
        assert_eq!(
            dynamic_array(&midnight).unwrap(),
            vec![json!("00:00:00+14:00")]
        );
        let datetime = [14, 5]
            .iter()
            .copied()
            .chain(long_array(&[0, 123456789, (-3600 << 1) | 1]))
            .collect::<Vec<_>>();
        assert_eq!(
            dynamic_array(&datetime).unwrap(),
            vec![json!("1970-01-01T00:00:00.123456789+00:00")]
        );
        let duration = [14, 6]
            .iter()
            .copied()
            .chain(long_array(&[1, 2, -3, 4]))
            .collect::<Vec<_>>();
        let values = dynamic_array(&duration).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(values[0].as_str().unwrap()).unwrap(),
            json!({"months":1,"days":2,"seconds":-3,"nanoseconds":4})
        );
    }

    #[test]
    fn malformed_values_return_errors() {
        for bytes in [
            vec![6, 8, 65, 0],
            vec![6, 9, 64, 0],
            vec![9, 255, 255, 255, 255],
            vec![13, 1, 2, 1, 16, 230, 13, 0],
        ] {
            assert!(dynamic_array(&bytes).is_err());
        }
        assert!(short_string(&[(11 << 24) | (31 << 28)]).is_err());
        assert!(temporal(&[(14 << 24) | (5 << 28)]).is_err());
        assert!(timestamp(0, 1_000_000_000).is_err());
    }
}
