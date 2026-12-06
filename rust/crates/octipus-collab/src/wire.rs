//! Admission checks on Yjs v1 structs, before any transaction changes state.

use yrs::Update;
use yrs::updates::decoder::Decode;

/// Why an update cannot be admitted as a plain edit of the root body text.
/// GC, skip and deleted ranges carry no inserted content.
/// Decode errors are returned rather than applying a partial update.
#[must_use]
pub fn text_only_update_problem(bytes: &[u8]) -> Option<String> {
    if let Err(problem) = check_text(bytes) {
        return Some(if problem.starts_with("it ") {
            problem
        } else {
            format!("unreadable ({problem})")
        });
    }
    Update::decode_v1(bytes)
        .err()
        .map(|_| "unreadable (Unexpected end of array)".into())
}

fn check_text(bytes: &[u8]) -> Result<(), String> {
    let mut reader = Reader::new(bytes);
    for _ in 0..reader.uint()? {
        let count = reader.uint()?;
        reader.uint()?; // Client id.
        let mut clock = reader.clock()?; // First struct clock.
        for _ in 0..count {
            let info = reader.byte()?;
            let content = info & 31;
            if content == 0 || content == 10 {
                clock = clock
                    .checked_add(reader.clock()?)
                    .filter(|c| u32::try_from(*c).is_ok())
                    .ok_or("Yjs clock exceeds u32")?;
                continue;
            }
            let origin = info & 128 != 0;
            let right = info & 64 != 0;
            if origin {
                reader.id()?;
            }
            if right {
                reader.id()?;
            }
            if !origin && !right {
                if reader.uint()? == 1 {
                    let root = reader.string()?;
                    if root != "body" {
                        return Err(format!("it writes the root type \"{root}\""));
                    }
                } else {
                    return Err("it writes inside a nested type".into());
                }
            }
            if info & 32 != 0 {
                return Err("it writes a map entry".into());
            }
            let length = match content {
                1 => reader.clock()?,
                4 => {
                    let text = reader.string()?;
                    if text.contains('\r') {
                        return Err("it inserts a carriage return".into());
                    }
                    text.encode_utf16().count() as u64
                }
                n => {
                    let name = match n {
                        2 => "ContentJSON",
                        3 => "ContentBinary",
                        5 => "ContentEmbed",
                        6 => "ContentFormat",
                        7 => "ContentType",
                        8 => "ContentAny",
                        9 => "ContentDoc",
                        _ => return Err("unreadable (Invalid content reference)".into()),
                    };
                    return Err(format!("it inserts {name} content"));
                }
            };
            clock = clock
                .checked_add(length)
                .filter(|c| u32::try_from(*c).is_ok())
                .ok_or("Yjs clock exceeds u32")?;
        }
    }
    for _ in 0..reader.uint()? {
        reader.uint()?; // Delete-set client id.
        for _ in 0..reader.uint()? {
            let clock = reader.clock()?;
            let len = reader.clock()?;
            if clock + len > u64::from(u32::MAX) {
                return Err("Yjs clock exceeds u32".into());
            }
        }
    }
    Ok(())
}

pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    pub(crate) fn byte(&mut self) -> Result<u8, String> {
        let byte = *self.bytes.get(self.at).ok_or("Unexpected end of array")?;
        self.at += 1;
        Ok(byte)
    }

    pub(crate) fn uint(&mut self) -> Result<u64, String> {
        let mut value = 0_u64;
        for shift in (0..=49).step_by(7) {
            let byte = self.byte()?;
            value |= u64::from(byte & 127) << shift;
            if value > 9_007_199_254_740_991 {
                return Err("Integer out of range".into());
            }
            if byte & 128 == 0 {
                return Ok(value);
            }
        }
        Err("Integer out of range".into())
    }

    fn id(&mut self) -> Result<(), String> {
        self.uint()?;
        self.clock()?;
        Ok(())
    }

    pub(crate) fn clock(&mut self) -> Result<u64, String> {
        let value = self.uint()?;
        if value > u64::from(u32::MAX) {
            return Err("Yjs clock exceeds u32".into());
        }
        Ok(value)
    }

    pub(crate) fn string(&mut self) -> Result<&'a str, String> {
        let length = usize::try_from(self.uint()?).map_err(|e| e.to_string())?;
        let end = self
            .at
            .checked_add(length)
            .ok_or("String length overflow")?;
        let bytes = self
            .bytes
            .get(self.at..end)
            .ok_or("Unexpected end of array")?;
        self.at = end;
        std::str::from_utf8(bytes).map_err(|e| e.to_string())
    }

    pub(crate) fn done(&self) -> bool {
        self.at == self.bytes.len()
    }
}

/// lib0's unsigned variable-length integer encoding.
pub(crate) fn write_uint(bytes: &mut Vec<u8>, mut value: u64) {
    while value > 127 {
        bytes.push((value.to_le_bytes()[0] & 127) | 128);
        value >>= 7;
    }
    bytes.push(value.to_le_bytes()[0]);
}
