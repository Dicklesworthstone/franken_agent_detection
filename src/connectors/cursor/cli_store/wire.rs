//! Cursor references content-addressed nodes by raw 32-byte IDs. Inspect only
//! the known transcript fields; unknown length-delimited values stay opaque.

use anyhow::{Result, bail, ensure};

#[derive(Clone, Copy)]
enum Value<'a> {
    Bytes(&'a [u8]),
    Int(u64),
    Other,
}

pub(crate) struct Fields<'a>(Vec<(u64, Value<'a>)>);

fn integer(bytes: &mut &[u8]) -> Result<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let Some((&byte, rest)) = bytes.split_first() else {
            bail!("incomplete Cursor protobuf varint")
        };
        *bytes = rest;
        ensure!(shift != 63 || byte < 2, "invalid Cursor protobuf varint");
        n |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Ok(n);
        }
    }
    bail!("invalid Cursor protobuf varint")
}
fn take<'a>(bytes: &mut &'a [u8], count: usize) -> Result<&'a [u8]> {
    let Some((value, rest)) = bytes.split_at_checked(count) else {
        bail!("truncated Cursor protobuf field")
    };
    *bytes = rest;
    Ok(value)
}
impl<'a> Fields<'a> {
    pub(crate) fn parse(mut data: &'a [u8]) -> Result<Self> {
        let mut fields = Vec::new();
        while !data.is_empty() {
            ensure!(
                fields.len() < 262_144,
                "Cursor protobuf field budget exceeded"
            );
            let tag = integer(&mut data)?;
            ensure!(
                tag >> 3 != 0 && tag >> 3 < (1 << 29),
                "invalid Cursor protobuf tag"
            );
            let value = match tag & 7 {
                0 => Value::Int(integer(&mut data)?),
                1 => {
                    take(&mut data, 8)?;
                    Value::Other
                }
                2 => {
                    let len = usize::try_from(integer(&mut data)?)?;
                    Value::Bytes(take(&mut data, len)?)
                }
                5 => {
                    take(&mut data, 4)?;
                    Value::Other
                }
                _ => bail!("unsupported Cursor protobuf wire type"),
            };
            fields.push((tag >> 3, value));
        }
        Ok(Self(fields))
    }
    pub(crate) fn all(&self, tag: u64) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.0.iter().filter_map(move |&(n, v)| match v {
            Value::Bytes(bytes) if n == tag => Some(bytes),
            _ => None,
        })
    }
    /// A required reference field cannot silently change its wire type.
    #[cfg(feature = "grok-sqlite")]
    pub(crate) fn all_bytes(&self, tag: u64) -> Result<impl Iterator<Item = &'a [u8]> + '_> {
        ensure!(
            self.0
                .iter()
                .all(|&(number, value)| number != tag || matches!(value, Value::Bytes(_))),
            "invalid protobuf reference type for field {tag}"
        );
        Ok(self.all(tag))
    }
    pub(super) fn text(&self, tag: u64) -> Option<&'a str> {
        std::str::from_utf8(self.all(tag).next()?)
            .ok()
            .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
    }
    pub(super) fn int(&self, tag: u64) -> Option<u64> {
        self.0.iter().find_map(|&(n, v)| match v {
            Value::Int(value) if n == tag => Some(value),
            _ => None,
        })
    }
    pub(super) fn timestamp(&self, tag: u64) -> Option<i64> {
        self.0.iter().find_map(|&(n, v)| match v {
            Value::Int(t @ 1_000_000_000_000..=99_999_999_999_999) if n == tag => {
                i64::try_from(t).ok()
            }
            _ => None,
        })
    }
}
