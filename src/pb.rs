//! Minimal protobuf wire codec — just the primitives c4zap needs, zero deps.
//!
//! We hand-roll rather than pull prost + a protoc/protox build step: the set of
//! messages we touch typed is small (the rest pass through as opaque `Any`
//! bytes), and this keeps the protocol core dependency-free and offline-testable.
//! `proto/c4zap.proto` is the schema of record; this encodes/decodes a subset.

/// A decoded wire field value.
pub enum Val<'a> {
    Varint(u64),
    Len(&'a [u8]),
    Fixed32([u8; 4]),
    Fixed64([u8; 8]),
}

/// Iterator over the top-level fields of a protobuf message.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    fn varint(&mut self) -> Option<u64> {
        let mut shift = 0u32;
        let mut out = 0u64;
        loop {
            let b = *self.buf.get(self.pos)?;
            self.pos += 1;
            out |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Some(out);
            }
            shift += 7;
            if shift > 63 {
                return None;
            }
        }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.buf.get(self.pos..self.pos + n)?;
        self.pos += n;
        Some(s)
    }
}

impl<'a> Iterator for Reader<'a> {
    /// (field_number, value)
    type Item = (u32, Val<'a>);
    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.buf.len() {
            return None;
        }
        let tag = self.varint()?;
        let field = (tag >> 3) as u32;
        let wire = tag & 7;
        let val = match wire {
            0 => Val::Varint(self.varint()?),
            2 => {
                let len = self.varint()? as usize;
                Val::Len(self.take(len)?)
            }
            5 => {
                let b = self.take(4)?;
                Val::Fixed32([b[0], b[1], b[2], b[3]])
            }
            1 => {
                let b = self.take(8)?;
                Val::Fixed64([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
            }
            _ => return None, // 3/4 groups: unused in proto3
        };
        Some((field, val))
    }
}

// ---- writing ----

pub fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn tag(out: &mut Vec<u8>, field: u32, wire: u8) {
    put_varint(out, ((field as u64) << 3) | wire as u64);
}

/// varint field (uint32/uint64/int32-nonneg/enum). Omits proto3 default 0.
pub fn put_uint(out: &mut Vec<u8>, field: u32, v: u64) {
    if v == 0 {
        return;
    }
    tag(out, field, 0);
    put_varint(out, v);
}

/// bool field (omits default false).
pub fn put_bool(out: &mut Vec<u8>, field: u32, v: bool) {
    if v {
        put_uint(out, field, 1);
    }
}

/// length-delimited field (bytes/string/embedded message). Omits empty.
pub fn put_bytes(out: &mut Vec<u8>, field: u32, v: &[u8]) {
    if v.is_empty() {
        return;
    }
    tag(out, field, 2);
    put_varint(out, v.len() as u64);
    out.extend_from_slice(v);
}

pub fn put_str(out: &mut Vec<u8>, field: u32, v: &str) {
    put_bytes(out, field, v.as_bytes());
}

/// Always-emit length-delimited (for a present-but-empty embedded message).
pub fn put_bytes_always(out: &mut Vec<u8>, field: u32, v: &[u8]) {
    tag(out, field, 2);
    put_varint(out, v.len() as u64);
    out.extend_from_slice(v);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip() {
        for v in [0u64, 1, 127, 128, 300, 16384, u32::MAX as u64, u64::MAX] {
            let mut b = Vec::new();
            put_varint(&mut b, v);
            let mut r = Reader::new(&b);
            assert_eq!(r.varint(), Some(v), "v={v}");
        }
    }

    #[test]
    fn fields_roundtrip() {
        let mut b = Vec::new();
        put_str(&mut b, 1, "getZapInfo");
        put_uint(&mut b, 4, 42);
        put_bytes(&mut b, 3, &[0xde, 0xad]);
        let mut got_str = String::new();
        let mut got_id = 0u64;
        let mut got_bytes = vec![];
        for (f, v) in Reader::new(&b) {
            match (f, v) {
                (1, Val::Len(s)) => got_str = String::from_utf8_lossy(s).into(),
                (4, Val::Varint(n)) => got_id = n,
                (3, Val::Len(x)) => got_bytes = x.to_vec(),
                _ => panic!("unexpected field {f}"),
            }
        }
        assert_eq!(got_str, "getZapInfo");
        assert_eq!(got_id, 42);
        assert_eq!(got_bytes, vec![0xde, 0xad]);
    }

    #[test]
    fn proto3_defaults_omitted() {
        let mut b = Vec::new();
        put_uint(&mut b, 2, 0);
        put_bool(&mut b, 3, false);
        put_bytes(&mut b, 4, &[]);
        assert!(b.is_empty(), "proto3 zero/empty fields must not be emitted");
    }
}
