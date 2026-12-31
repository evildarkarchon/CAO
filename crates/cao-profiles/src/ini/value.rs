//! INI values and QSettings-compatible scalar and list conversions.

/// One INI value read from or written to a QSettings-format file.
///
/// Numbers and bools are not typed on disk: every scalar reads as a string and
/// converts on demand, so they are stored as [`Value::String`]. Lenient getters
/// convert unparseable text to `0` or `false` rather than failing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Value {
    /// `@Invalid()`, a missing key, or a legacy empty QSettings list.
    Invalid,
    /// A string scalar (including numbers and bools such as `true`, `3`, and
    /// `2104533975.04`).
    String(String),
    /// A list split on unquoted commas. Elements are never lists themselves.
    List(Vec<Value>),
    /// A QSettings `@…)` encoding (`@Variant(…)`, `@String(…)`, `@ByteArray(…)`, …),
    /// kept verbatim so unknown keys survive saves unchanged. Legacy QSettings files
    /// encode a one-element list as `@Variant(…)`; [`Value::list_entries`] decodes
    /// that shape.
    Encoded(String),
}

/// What a missing key reads as.
pub(crate) static INVALID: Value = Value::Invalid;

/// `QDataStream` type ids (Qt_4_0) that a one-element list can hold.
const TYPE_INT: u32 = 2;
const TYPE_UINT: u32 = 3;
const TYPE_LONGLONG: u32 = 4;
const TYPE_ULONGLONG: u32 = 5;
const TYPE_VARIANT_LIST: u32 = 9;
const TYPE_STRING: u32 = 10;

impl Value {
    /// Encodes a list of integer IDs as an INI value.
    ///
    /// An empty list writes as an empty string (`key=`), a single element as a
    /// plain decimal scalar (`key=85`), and two or more elements as a
    /// comma-separated list (`key=85, 86, 115`). Legacy `@Invalid()` and
    /// `@Variant(…)` encodings remain accepted on read.
    pub(crate) fn int_list(values: &[u32]) -> Self {
        match values {
            [] => Self::String(String::new()),
            [value] => Self::String(value.to_string()),
            _ => Self::List(
                values
                    .iter()
                    .map(|value| Self::String(value.to_string()))
                    .collect(),
            ),
        }
    }

    /// A string scalar as is (including `@String(…)`), or `""` for lists and other
    /// non-string values.
    pub(crate) fn to_qstring(&self) -> String {
        self.as_str().unwrap_or_default().to_owned()
    }

    /// Lenient boolean conversion: a string is false only when it is empty, `0`, or
    /// `false` in any case, so `no` and `1` are true. Non-strings are false.
    pub(crate) fn to_bool(&self) -> bool {
        self.as_str().is_some_and(|text| {
            let lower = text.to_lowercase();
            !(lower.is_empty() || lower == "0" || lower == "false")
        })
    }

    /// Base-10 64-bit integer parse with surrounding whitespace allowed, or `0`
    /// when the text does not parse.
    pub(crate) fn to_i64(&self) -> i64 {
        self.as_str().map_or(0, parse_i64)
    }

    /// [`Value::to_i64`] truncated to 32 bits, so `4294967297` reads as `1`.
    pub(crate) fn to_i32(&self) -> i32 {
        self.to_i64() as i32
    }

    /// Unsigned 64-bit parse truncated to 32 bits. Negative or unparseable text
    /// reads as `0`.
    pub(crate) fn to_u32(&self) -> u32 {
        self.as_str()
            .map_or(0, |text| text.trim().parse::<u64>().unwrap_or(0) as u32)
    }

    /// Each entry of a list value, unconverted, so a strict reader can check
    /// every entry at full width and quote it as written.
    ///
    /// A comma list gives its elements, a plain scalar gives itself, and
    /// `@Invalid()`, a missing key, or an empty scalar give `[]`. A legacy
    /// `@Variant(…)` list's integers become their decimal text, untruncated.
    ///
    /// Returns `None` for something that is not empty and cannot be read as a
    /// list: a `@Variant(…)` that is not a `QVariantList` of integers or
    /// strings, or is cut short, and any other `@…)` encoding but
    /// `@String(…)`. Reading those as empty would let the next save overwrite
    /// the user's value with nothing.
    pub(crate) fn list_entries(&self) -> Option<Vec<Value>> {
        match self {
            Self::Invalid => Some(Vec::new()),
            Self::List(elements) => Some(elements.clone()),
            Self::Encoded(raw) if raw.starts_with("@Variant(") => {
                decode_variant_list(&raw["@Variant(".len()..])
            }
            _ => match self.as_str() {
                Some(text) if text.trim().is_empty() => Some(Vec::new()),
                Some(_) => Some(vec![self.clone()]),
                None => None,
            },
        }
    }

    /// The text after `key=` that a file holds for this value, escaped as CAO
    /// writes it, such as `85, 86` or `@Variant(\0\0\0\t…)`. A message quoting
    /// a rejected value uses it, since [`Value::to_qstring`] gives `""` for a
    /// list or an encoded value.
    pub(crate) fn to_written(&self) -> String {
        super::write::value_text(self)
    }

    /// The text scalar conversions read from: a plain string, or the inside of
    /// `@String(…)`.
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            Self::Encoded(raw) => raw.strip_prefix("@String(")?.strip_suffix(')'),
            Self::Invalid | Self::List(_) => None,
        }
    }
}

/// See [`Value::to_i64`].
fn parse_i64(text: &str) -> i64 {
    text.trim().parse().unwrap_or(0)
}

/// Decodes the payload of a legacy QSettings `@Variant(…)` `QVariantList` of
/// integers or strings so existing users' one-element lists still load unchanged.
/// `payload` is the unescaped text, one Latin-1 char per byte; the trailing `)` is
/// ignored because the stream stops before it.
///
/// Each element is a [`Value::String`]: a `QString` as is, an integer as its
/// decimal text at full width, so the caller picks how to convert it.
///
/// Returns `None` when the payload is not a `QVariantList`, is truncated, or holds an
/// unsupported element type. [`Value::list_entries`] reports all of these as
/// unreadable.
fn decode_variant_list(payload: &str) -> Option<Vec<Value>> {
    // Non-Latin-1 code units map to `?`, matching QSettings' Latin-1 payload bytes.
    let bytes: Vec<u8> = payload
        .encode_utf16()
        .map(|unit| u8::try_from(unit).unwrap_or(b'?'))
        .collect();
    let mut stream = Stream(&bytes);
    if stream.u32()? != TYPE_VARIANT_LIST {
        return None;
    }
    let count = stream.u32()?;
    let mut elements = Vec::new();
    for _ in 0..count {
        // Qt_4_0 streams carry no null flag after the type id.
        let element = match stream.u32()? {
            // Decode each integer type at its own signedness and width.
            TYPE_INT => (stream.u32()? as i32).to_string(),
            TYPE_UINT => stream.u32()?.to_string(),
            TYPE_LONGLONG => (stream.u64()? as i64).to_string(),
            TYPE_ULONGLONG => stream.u64()?.to_string(),
            TYPE_STRING => stream.qstring()?,
            _ => return None,
        };
        elements.push(Value::String(element));
    }
    Some(elements)
}

/// A big-endian QDataStream reader over a byte slice.
struct Stream<'a>(&'a [u8]);

impl Stream<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*head)
    }

    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_be_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.take().map(u64::from_be_bytes)
    }

    /// A `QString`: a byte length (`0xFFFFFFFF` for a null string), then UTF-16BE.
    fn qstring(&mut self) -> Option<String> {
        let length = self.u32()?;
        if length == u32::MAX {
            return Some(String::new());
        }
        let length = usize::try_from(length).ok()?;
        if length % 2 != 0 || length > self.0.len() {
            return None;
        }
        let (text, rest) = self.0.split_at(length);
        self.0 = rest;
        let (pairs, _) = text.as_chunks::<2>();
        let units: Vec<u16> = pairs.iter().map(|&pair| u16::from_be_bytes(pair)).collect();
        Some(String::from_utf16_lossy(&units))
    }
}

impl From<&str> for Value {
    fn from(text: &str) -> Self {
        Self::String(text.to_owned())
    }
}

impl From<String> for Value {
    fn from(text: String) -> Self {
        Self::String(text)
    }
}

impl From<bool> for Value {
    /// Booleans serialize as `true` and `false`.
    fn from(value: bool) -> Self {
        Self::String(if value { "true" } else { "false" }.to_owned())
    }
}

impl From<i32> for Value {
    fn from(value: i32) -> Self {
        Self::String(value.to_string())
    }
}

impl From<u32> for Value {
    fn from(value: u32) -> Self {
        Self::String(value.to_string())
    }
}
