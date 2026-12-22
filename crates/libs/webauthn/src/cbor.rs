//! The CBOR of authenticators. Port of `@levischuck/tiny-cbor` 0.2.13, whose
//! encoder says how long an item in authenticator data was: a number that is
//! not in its shortest form comes out shorter than it went in.
//!
//! <https://github.com/LeviSchuck/tiny-cbor>

use floway_json::string;

use crate::Error;

const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// TypeScript overflows its stack on what is nested deeper, sooner or later.
const MAX_DEPTH: u32 = 500;

#[derive(Debug, Clone, PartialEq)]
pub enum Cbor {
    Number(f64),
    /// An integer that a JavaScript number does not hold exactly.
    Big(i128),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Cbor>),
    Map(Vec<(Key, Cbor)>),
    Tag(Box<(Cbor, Cbor)>),
    Bool(bool),
    Null,
    Undefined,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Key {
    Number(f64),
    Text(String),
}

impl Key {
    /// Whether a JavaScript `Map` takes them for the same.
    fn is(&self, other: &Self) -> bool {
        matches!((self, other), (Self::Number(a), Self::Number(b)) if a.is_nan() && b.is_nan()) || self == other
    }
}

impl Cbor {
    /// The value of a map under a number.
    pub fn at(&self, key: i32) -> Option<&Self> {
        self.entry(&Key::Number(f64::from(key)))
    }

    /// The same under a name.
    pub fn named(&self, name: &str) -> Option<&Self> {
        self.entry(&Key::Text(name.to_owned()))
    }

    fn entry(&self, key: &Key) -> Option<&Self> {
        let Self::Map(entries) = self else { return None };
        entries.iter().find(|(known, _)| known.is(key)).map(|(_, value)| value)
    }

    pub fn as_number(&self) -> Option<f64> {
        match self {
            Self::Number(number) => Some(*number),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }
}

/// `decodeFirst`: the first item of a sequence.
pub fn decode_first(bytes: &[u8]) -> Result<Cbor, Error> {
    if bytes.is_empty() {
        return Err(Error::new("No data"));
    }
    let mut decoder = Decoder { bytes, at: 0, depth: 0 };
    decoder.next()
}

struct Decoder<'b> {
    bytes: &'b [u8],
    at: usize,
    depth: u32,
}

const MALFORMED_MAP: &str = "Map is not supported or well formed";

impl Decoder<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let taken = self.bytes.get(self.at..self.at + N)?;
        self.at += N;
        taken.try_into().ok()
    }

    /// `decodeLength`: the number after the initial byte.
    fn length(&mut self, argument: u8) -> Result<u64, Error> {
        if argument < 24 {
            return Ok(argument.into());
        }
        let length = match argument {
            24 => self.take::<1>().map(|bytes| bytes[0].into()),
            25 => self.take().map(|bytes| u16::from_be_bytes(bytes).into()),
            26 => self.take().map(|bytes| u32::from_be_bytes(bytes).into()),
            27 => self.take().map(u64::from_be_bytes),
            _ => None,
        };
        length
            .filter(|length| argument == 27 || *length >= 24)
            .ok_or_else(|| Error::new("Length not supported or not well formed"))
    }

    fn bytes(&mut self, argument: u8) -> Result<Vec<u8>, Error> {
        let length = self.length(argument)?;
        if length > MAX_SAFE_INTEGER {
            return Err(Error::new("ByteString length is too large"));
        }
        let rest = &self.bytes[self.at..];
        let taken = usize::try_from(length).ok().and_then(|length| rest.get(..length));
        let taken = taken.ok_or_else(|| Error::new("CBOR string extends beyond the input"))?;
        self.at += taken.len();
        Ok(taken.to_vec())
    }

    fn is_over(&self) -> bool {
        self.at >= self.bytes.len()
    }

    fn next(&mut self) -> Result<Cbor, Error> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(Error::new("Maximum call stack size exceeded"));
        }
        let item = self.item();
        self.depth -= 1;
        item
    }

    fn item(&mut self) -> Result<Cbor, Error> {
        let start = self.at;
        let [initial] = self
            .take()
            .ok_or_else(|| Error::new("CBOR stream ended before tag value"))?;
        let argument = initial & 0x1f;
        Ok(match initial >> 5 {
            0 => integer(self.length(argument)?),
            1 => match self.length(argument)? {
                value if value <= MAX_SAFE_INTEGER => Cbor::Number(-(value as f64) - 1.0),
                value => Cbor::Big(-i128::from(value) - 1),
            },
            2 => Cbor::Bytes(self.bytes(argument)?),
            3 => {
                let bytes = self.bytes(argument)?;
                // As `TextDecoder` does, which takes a byte order mark away.
                let text = bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(&bytes);
                Cbor::Text(String::from_utf8_lossy(text).into_owned())
            }
            4 => {
                let mut items = Vec::new();
                for _ in 0..self.length(argument)? {
                    if self.is_over() {
                        return Err(Error::new("array is not supported or well formed"));
                    }
                    items.push(self.next()?);
                }
                Cbor::Array(items)
            }
            5 => {
                let mut entries: Vec<(Key, Cbor)> = Vec::new();
                for _ in 0..self.length(argument)? {
                    if self.is_over() {
                        return Err(Error::new(MALFORMED_MAP));
                    }
                    let key = self.next()?;
                    if self.is_over() {
                        return Err(Error::new(MALFORMED_MAP));
                    }
                    let key = match key {
                        Cbor::Number(number) => Key::Number(number),
                        Cbor::Text(text) => Key::Text(text),
                        _ => return Err(Error::new(MALFORMED_MAP)),
                    };
                    if entries.iter().any(|(known, _)| known.is(&key)) {
                        return Err(Error::new(MALFORMED_MAP));
                    }
                    let value = self.next()?;
                    entries.push((key, value));
                }
                Cbor::Map(entries)
            }
            6 => {
                let tag = integer(self.length(argument)?);
                Cbor::Tag(Box::new((tag, self.next()?)))
            }
            _ => self.simple(argument, start)?,
        })
    }

    fn simple(&mut self, argument: u8, start: usize) -> Result<Cbor, Error> {
        let ended = |bits: &str| Error(format!("CBOR stream ended before end of Float {bits}"));
        Ok(match argument {
            20 => Cbor::Bool(false),
            21 => Cbor::Bool(true),
            22 => Cbor::Null,
            23 => Cbor::Undefined,
            25 => match self.take().map(u16::from_be_bytes).ok_or_else(|| ended("16"))? {
                0x7c00 => Cbor::Number(f64::INFINITY),
                0x7e00 => Cbor::Number(f64::NAN),
                0xfc00 => Cbor::Number(f64::NEG_INFINITY),
                _ => return Err(Error::new("Float16 data is unsupported")),
            },
            26 => Cbor::Number(self.take().map(f32::from_be_bytes).ok_or_else(|| ended("32"))?.into()),
            27 => Cbor::Number(self.take().map(f64::from_be_bytes).ok_or_else(|| ended("64"))?),
            _ => return Err(Error(format!("Unsupported or not well formed at {start}"))),
        })
    }
}

fn integer(value: u64) -> Cbor {
    if value <= MAX_SAFE_INTEGER {
        Cbor::Number(value as f64)
    } else {
        Cbor::Big(value.into())
    }
}

pub fn encode(item: &Cbor) -> Vec<u8> {
    let mut out = Vec::new();
    write(item, &mut out);
    out
}

/// `encodeLength`: the initial byte of `major` and its number.
fn write_length(major: u8, value: u64, out: &mut Vec<u8>) {
    let major = major << 5;
    if let Ok(value) = u8::try_from(value) {
        if value > 23 {
            out.push(major | 24);
            out.push(value);
        } else {
            out.push(major | value);
        }
    } else if let Ok(value) = u16::try_from(value) {
        out.push(major | 25);
        out.extend(value.to_be_bytes());
    } else if let Ok(value) = u32::try_from(value) {
        out.push(major | 26);
        out.extend(value.to_be_bytes());
    } else {
        out.push(major | 27);
        out.extend(value.to_be_bytes());
    }
}

fn write_number(number: f64, out: &mut Vec<u8>) {
    if number.fract() == 0.0 && number.abs() <= MAX_SAFE_INTEGER as f64 {
        if number < 0.0 {
            write_length(1, -number as u64 - 1, out);
        } else {
            write_length(0, number as u64, out);
        }
    } else if number.is_nan() {
        out.extend([0xfa, 0x7f, 0xc0, 0, 0]);
    } else if number.is_infinite() || f64::from(number as f32) == number {
        out.push(0xfa);
        out.extend((number as f32).to_be_bytes());
    } else {
        out.push(0xfb);
        out.extend(number.to_be_bytes());
    }
}

fn write(item: &Cbor, out: &mut Vec<u8>) {
    match item {
        Cbor::Bool(false) => out.push(0xf4),
        Cbor::Bool(true) => out.push(0xf5),
        Cbor::Null => out.push(0xf6),
        Cbor::Undefined => out.push(0xf7),
        Cbor::Number(number) => write_number(*number, out),
        Cbor::Big(number) if *number < 0 => write_length(1, (-number - 1) as u64, out),
        Cbor::Big(number) => write_length(0, *number as u64, out),
        Cbor::Bytes(bytes) => {
            write_length(2, bytes.len() as u64, out);
            out.extend(bytes);
        }
        Cbor::Text(text) => write_text(text, out),
        Cbor::Array(items) => {
            write_length(4, items.len() as u64, out);
            for item in items {
                write(item, out);
            }
        }
        Cbor::Map(entries) => {
            write_length(5, entries.len() as u64, out);
            for (key, value) in entries {
                match key {
                    Key::Number(number) => write_number(*number, out),
                    Key::Text(text) => write_text(text, out),
                }
                write(value, out);
            }
        }
        Cbor::Tag(tagged) => {
            let (tag, value) = &**tagged;
            let tag = match tag {
                Cbor::Number(tag) => *tag as u64,
                Cbor::Big(tag) => *tag as u64,
                _ => unreachable!("a tag is a number"),
            };
            write_length(6, tag, out);
            write(value, out);
        }
    }
}

/// The length counts UTF-16 units, wrong as that is.
fn write_text(text: &str, out: &mut Vec<u8>) {
    write_length(3, string::length(text) as u64, out);
    out.extend(text.as_bytes());
}
