//! Wire format for protocol version 1. See `PROTOCOL.md`.

use std::fmt;
use std::io::{self, Read, Write};

use crate::Value;

pub const PROTOCOL_VERSION: u16 = 1;
pub const MAX_FRAME: usize = 64 << 20;

pub const MSG_HELLO: u8 = 1;
pub const MSG_CALL: u8 = 2;
pub const MSG_CALLBACK_RESULT: u8 = 3;
pub const MSG_SHUTDOWN: u8 = 4;
pub const MSG_HELLO_REPLY: u8 = 10;
pub const MSG_RESULT: u8 = 11;
pub const MSG_CALLBACK: u8 = 12;

const KIND_NULL: u8 = 0;
const KIND_FALSE: u8 = 1;
const KIND_TRUE: u8 = 2;
const KIND_NUMBER: u8 = 3;
const KIND_STRING: u8 = 4;
const KIND_ERROR: u8 = 5;

/// A malformed frame or value. Hosts treat this as a fatal protocol error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolError(pub String);

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "protocol error: {}", self.0)
    }
}

impl std::error::Error for ProtocolError {}

fn bad(msg: impl Into<String>) -> ProtocolError {
    ProtocolError(msg.into())
}

/// Cursor over one frame payload.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], ProtocolError> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&end| end <= self.buf.len())
            .ok_or_else(|| bad("truncated frame"))?;
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub fn u8(&mut self) -> Result<u8, ProtocolError> {
        Ok(self.take(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16, ProtocolError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    pub fn u32(&mut self) -> Result<u32, ProtocolError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn u64(&mut self) -> Result<u64, ProtocolError> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_be_bytes(a))
    }

    pub fn string(&mut self) -> Result<String, ProtocolError> {
        let len = self.u32()? as usize;
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| bad("string is not UTF-8"))
    }

    pub fn value(&mut self) -> Result<Value, ProtocolError> {
        match self.u8()? {
            KIND_NULL => Ok(Value::Null),
            KIND_FALSE => Ok(Value::Bool(false)),
            KIND_TRUE => Ok(Value::Bool(true)),
            KIND_NUMBER => Ok(Value::Number(f64::from_bits(self.u64()?))),
            KIND_STRING => Ok(Value::String(self.string()?)),
            KIND_ERROR => Ok(Value::Error(self.string()?)),
            kind => Err(bad(format!("unknown value kind {kind}"))),
        }
    }

    pub fn finish(&self) -> Result<(), ProtocolError> {
        if self.pos == self.buf.len() {
            Ok(())
        } else {
            Err(bad("trailing bytes in frame"))
        }
    }
}

/// Builder for one frame payload.
#[derive(Default)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn new(message: u8) -> Self {
        Writer { buf: vec![message] }
    }

    pub fn u8(mut self, v: u8) -> Self {
        self.buf.push(v);
        self
    }

    pub fn u16(mut self, v: u16) -> Self {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn u32(mut self, v: u32) -> Self {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn u64(mut self, v: u64) -> Self {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn string(self, s: &str) -> Self {
        self.u32(s.len() as u32).bytes(s.as_bytes())
    }

    fn bytes(mut self, b: &[u8]) -> Self {
        self.buf.extend_from_slice(b);
        self
    }

    pub fn value(self, v: &Value) -> Self {
        match v {
            Value::Null => self.u8(KIND_NULL),
            Value::Bool(false) => self.u8(KIND_FALSE),
            Value::Bool(true) => self.u8(KIND_TRUE),
            Value::Number(n) => self.u8(KIND_NUMBER).u64(n.to_bits()),
            Value::String(s) => self.u8(KIND_STRING).string(s),
            Value::Error(s) => self.u8(KIND_ERROR).string(s),
        }
    }

    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

/// Reads one frame. Returns `Ok(None)` on a clean end of stream.
pub fn read_frame(r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut len_buf[got..])? {
            0 if got == 0 => return Ok(None),
            0 => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated frame header")),
            n => got += n,
        }
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("bad frame length {len}")));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(Some(payload))
}

pub fn write_frame(w: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    if payload.is_empty() || payload.len() > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "frame too large"));
    }
    w.write_all(&(payload.len() as u32).to_be_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_round_trip() {
        let values = [
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Number(-0.5),
            Value::Number(f64::NAN),
            Value::String("héllo".into()),
            Value::Error("boom".into()),
        ];
        for v in values {
            let payload = Writer::new(MSG_RESULT).u64(7).value(&v).finish();
            let mut r = Reader::new(&payload);
            assert_eq!(r.u8().unwrap(), MSG_RESULT);
            assert_eq!(r.u64().unwrap(), 7);
            let back = r.value().unwrap();
            r.finish().unwrap();
            match (&v, &back) {
                (Value::Number(a), Value::Number(b)) if a.is_nan() => assert!(b.is_nan()),
                _ => assert_eq!(v, back),
            }
        }
    }

    #[test]
    fn truncated_and_unknown_values_are_errors() {
        assert!(Reader::new(&[KIND_STRING, 0, 0, 0, 9, b'a']).value().is_err());
        assert!(Reader::new(&[42]).value().is_err());
    }

    #[test]
    fn frames_round_trip_and_reject_oversize() {
        let mut wire = Vec::new();
        write_frame(&mut wire, b"\x01abc").unwrap();
        let mut cursor = io::Cursor::new(wire);
        assert_eq!(read_frame(&mut cursor).unwrap().unwrap(), b"\x01abc");
        assert!(read_frame(&mut cursor).unwrap().is_none());

        let mut bad = io::Cursor::new(((MAX_FRAME + 1) as u32).to_be_bytes().to_vec());
        assert!(read_frame(&mut bad).is_err());
    }
}

#[cfg(test)]
mod manifest_tests {
    use crate::{Manifest, PressPlugin, Timeout};

    #[test]
    fn timeouts_round_trip_through_the_manifest_spelling() {
        assert_eq!(Timeout::Default.as_str(), "default");
        assert_eq!(Timeout::None.as_str(), "none");
        assert_eq!(Timeout::parse("none"), Some(Timeout::None));
        assert_eq!(Timeout::parse(""), None);
    }

    #[test]
    fn manifest_describes_the_builder() {
        let plugin = PressPlugin::new("Demo", "1.2.3")
            .function("one", |_| Ok(crate::Value::Null))
            .function_with_timeout("loop", Timeout::None, |_| Ok(crate::Value::Null));
        let manifest = plugin.manifest();
        assert_eq!(manifest.tag, "Demo");
        // The default executable is derived from the tag.
        assert_eq!(manifest.executable, "bin/demo");
        assert_eq!(
            manifest.functions,
            vec![
                crate::FunctionSpec { name: "one".into(), timeout: Timeout::Default },
                crate::FunctionSpec { name: "loop".into(), timeout: Timeout::None },
            ]
        );
        let json = manifest.to_json();
        assert!(json.contains("\"protocol\": 1"));
        assert!(json.contains("\"executable\": \"bin/demo\""));
        assert!(json.contains("{ \"name\": \"loop\", \"timeout\": \"none\" }"));
    }

    #[test]
    fn manifest_json_string_escapes() {
        let manifest = Manifest {
            tag: "a\"b".into(),
            version: "1".into(),
            executable: "bin\\x".into(),
            functions: Vec::new(),
        };
        let json = manifest.to_json();
        assert!(json.contains("\"tag\": \"a\\\"b\""), "{json}");
        assert!(json.contains("\"executable\": \"bin\\\\x\""), "{json}");
        assert!(json.ends_with("  ]\n}\n"));
    }
}
