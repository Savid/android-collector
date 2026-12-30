//! Reads Telegram's TL-serialized objects, as Telegram for Android stores them in cache4.db.
//!
//! The decoder is driven by a schema: every constructor tdlib's telegram_api.tl has defined
//! since 2019 (telegram_api_history.tl), plus the few local-only constructors Telegram for
//! Android writes for secret chats, described here in the same syntax. Constructor IDs are unique,
//! so old rows written by older app versions decode with their own old layouts.
//!
//! Objects decode to JSON values: `{"_": constructor name, field: value...}`; ints and longs
//! are numbers, int128/int256 and bytes are hex strings, `true` flags are booleans.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::{Map, Value};

pub const VECTOR: u32 = 0x1CB5C415;
pub const BOOL_TRUE: u32 = 0x997275B5;
pub const BOOL_FALSE: u32 = 0xBC799737;
pub const NULL: u32 = 0x56730BCC;

/// What Telegram for Android stores on the phone itself, which is not part of the public API.
const ANDROID_LOCAL: &str = "
message_secret#555555fa flags:# unread:flags.0?true out:flags.1?true mentioned:flags.4?true media_unread:flags.5?true id:int ttl:int from_user_id:int peer_id:Peer date:int message:string media:MessageMedia entities:Vector<MessageEntity> via_bot_name:flags.11?string reply_to_random_id:flags.3?long grouped_id:flags.17?long = Message;
documentEncrypted#55555558 id:long access_hash:long date:int mime_type:string size:int thumb:PhotoSize dc_id:int attributes:Vector<DocumentAttribute> key:bytes iv:bytes = Document;
fileEncryptedLocation#55555554 dc_id:int volume_id:long local_id:int secret:long key:bytes iv:bytes = FileLocation;
";

const HISTORY: &str = include_str!("telegram_api_history.tl");

#[derive(Clone, Debug)]
pub struct Param {
    pub name: String,
    pub ty: String,
    pub flag_field: Option<String>,
    pub flag_bit: u32,
}

#[derive(Clone, Debug)]
pub struct Ctor {
    pub name: String,
    pub id: u32,
    pub params: Vec<Param>,
}

pub struct Schema {
    pub by_id: HashMap<u32, Ctor>,
    pub by_name: HashMap<String, u32>,
}

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '.'
}

/// One schema line, as `^name#hex( args)? = Result;` matches it; None for anything else.
fn parse_line(line: &str) -> Option<(String, u32, String)> {
    let line = line.trim();
    let hash = line.find('#')?;
    let name = &line[..hash];
    if name.is_empty() || !name.chars().all(is_ident) {
        return None;
    }
    let rest = &line[hash + 1..];
    let hex_len = rest
        .find(|c: char| !c.is_ascii_hexdigit())
        .unwrap_or(rest.len());
    if hex_len == 0 {
        return None;
    }
    let id = u32::from_str_radix(&rest[..hex_len], 16).ok()?;
    let rest = &rest[hex_len..];
    // Arguments must be separated from the id by whitespace; then everything up to '='.
    let eq = rest.find('=')?;
    let args = &rest[..eq];
    if !args.is_empty() && !args.starts_with(char::is_whitespace) {
        return None;
    }
    let result = rest[eq + 1..].trim_start();
    let rlen = result
        .find(|c: char| !(is_ident(c) || c == '<' || c == '>'))
        .unwrap_or(result.len());
    if rlen == 0 || !result[rlen..].trim_start().starts_with(';') {
        return None;
    }
    Some((name.to_string(), id, args.to_string()))
}

impl Schema {
    pub fn new(text: &str) -> Schema {
        let mut by_id = HashMap::new();
        let mut by_name = HashMap::new();
        for line in text.lines() {
            let Some((name, id, args)) = parse_line(line) else {
                continue;
            };
            let mut params = Vec::new();
            for arg in args.split_whitespace() {
                if arg.starts_with('{') {
                    break; // generic function-style definitions; not used by stored objects
                }
                let (pname, ptype) = arg.split_once(':').unwrap_or((arg, ""));
                let mut p = Param {
                    name: pname.into(),
                    ty: ptype.into(),
                    flag_field: None,
                    flag_bit: 0,
                };
                if let Some((field, rest)) = ptype.split_once('.')
                    && !field.is_empty()
                    && field.chars().all(|c| c.is_alphanumeric() || c == '_')
                    && let Some((bit, ty)) = rest.split_once('?')
                    && !bit.is_empty()
                    && bit.chars().all(|c| c.is_ascii_digit())
                    && !ty.is_empty()
                {
                    p.flag_field = Some(field.into());
                    p.flag_bit = bit.parse().unwrap_or(0);
                    p.ty = ty.into();
                }
                params.push(p);
            }
            by_name.entry(name.clone()).or_insert(id);
            by_id.entry(id).or_insert(Ctor { name, id, params });
        }
        Schema { by_id, by_name }
    }

    pub fn named(&self, name: &str) -> Option<&Ctor> {
        self.by_id.get(self.by_name.get(name)?)
    }

    pub fn default_schema() -> &'static Schema {
        static S: OnceLock<Schema> = OnceLock::new();
        S.get_or_init(|| Schema::new(&format!("{ANDROID_LOCAL}\n{HISTORY}")))
    }
}

struct Reader<'a> {
    s: &'a Schema,
    d: &'a [u8],
    pos: usize,
    depth: usize,
    /// The outermost object as far as it was read, kept when a nested read fails.
    partial: Option<Map<String, Value>>,
}

type R<T> = Result<T, String>;

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> R<&'a [u8]> {
        if self.pos + n > self.d.len() {
            return Err(format!("unexpected end of data at {}", self.pos));
        }
        let b = &self.d[self.pos..self.pos + n];
        self.pos += n;
        Ok(b)
    }

    fn int(&mut self) -> R<i32> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn uint(&mut self) -> R<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn long(&mut self) -> R<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn bytes(&mut self) -> R<&'a [u8]> {
        let mut n = self.take(1)?[0] as usize;
        let head = if n == 254 {
            let b = self.take(3)?;
            n = b[0] as usize | (b[1] as usize) << 8 | (b[2] as usize) << 16;
            4
        } else {
            1
        };
        let b = self.take(n)?;
        self.take((4 - (head + n) % 4) % 4)?;
        Ok(b)
    }

    fn value(&mut self, t: &str) -> R<Value> {
        Ok(match t {
            "int" => Value::from(self.int()?),
            "long" => Value::from(self.long()?),
            "double" => {
                let f = f64::from_le_bytes(self.take(8)?.try_into().unwrap());
                serde_json::Number::from_f64(f)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            }
            "int128" => Value::String(crate::hex(self.take(16)?)),
            "int256" => Value::String(crate::hex(self.take(32)?)),
            "string" => Value::String(String::from_utf8_lossy(self.bytes()?).into_owned()),
            "bytes" => Value::String(crate::hex(self.bytes()?)),
            "Bool" => {
                let c = self.uint()?;
                if c != BOOL_TRUE && c != BOOL_FALSE {
                    return Err(format!("bad Bool 0x{c:08x} at {}", self.pos - 4));
                }
                Value::Bool(c == BOOL_TRUE)
            }
            _ => {
                if let Some(inner) = vector_of(t) {
                    if t.starts_with('V') {
                        let c = self.uint()?;
                        if c != VECTOR {
                            return Err(format!(
                                "expected Vector, got 0x{c:08x} at {}",
                                self.pos - 4
                            ));
                        }
                    }
                    let n = self.int()?;
                    if !(0..=1_000_000).contains(&n) {
                        return Err(format!("bad vector length {n}"));
                    }
                    let mut out = Vec::with_capacity(n.min(1024) as usize);
                    for _ in 0..n {
                        out.push(self.value(inner)?);
                    }
                    Value::Array(out)
                } else if t.starts_with(|c: char| c.is_lowercase()) || t.starts_with('%') {
                    let name = t.trim_start_matches('%');
                    let Some(ctor) = self.s.named(name) else {
                        return Err(format!("unknown bare type {t}"));
                    };
                    Value::Object(self.body(ctor)?)
                } else {
                    self.object()?
                }
            }
        })
    }

    fn object(&mut self) -> R<Value> {
        let cid = self.uint()?;
        if cid == NULL {
            return Ok(Value::Null);
        }
        let Some(ctor) = self.s.by_id.get(&cid) else {
            return Err(format!(
                "unknown constructor 0x{cid:08x} at {}",
                self.pos - 4
            ));
        };
        Ok(Value::Object(self.body(ctor)?))
    }

    fn body(&mut self, ctor: &Ctor) -> R<Map<String, Value>> {
        // Formatting and pages nest inside themselves, and a sender picks how
        // deeply. Running out of stack would end every source, not one row.
        if self.depth >= 64 {
            return Err(format!("nested too deeply at {}", self.pos));
        }
        let mut obj = Map::new();
        obj.insert("_".into(), Value::String(ctor.name.clone()));
        let outermost = self.depth == 0;
        self.depth += 1;
        for p in &ctor.params {
            let r = self.param(p, &obj);
            match r {
                Ok(Some(v)) => {
                    obj.insert(p.name.clone(), v);
                }
                Ok(None) => {}
                Err(e) => {
                    if outermost {
                        self.partial = Some(obj);
                    }
                    self.depth -= 1;
                    return Err(e);
                }
            }
        }
        self.depth -= 1;
        Ok(obj)
    }

    fn param(&mut self, p: &Param, obj: &Map<String, Value>) -> R<Option<Value>> {
        if p.ty == "#" {
            return Ok(Some(Value::from(self.uint()?)));
        }
        if let Some(field) = &p.flag_field {
            let flags = obj.get(field).and_then(Value::as_i64).unwrap_or(0);
            let present = (flags >> p.flag_bit) & 1 == 1;
            if p.ty == "true" {
                return Ok(Some(Value::Bool(present)));
            }
            if !present {
                return Ok(None);
            }
        }
        self.value(&p.ty).map(Some)
    }
}

fn vector_of(t: &str) -> Option<&str> {
    let rest = t
        .strip_prefix("Vector<")
        .or_else(|| t.strip_prefix("vector<"))?;
    let inner = rest.strip_suffix('>')?;
    (!inner.is_empty()).then_some(inner)
}

/// Decodes one top-level object.
///
/// Returns the object and None, or, when a nested constructor is unknown or the data is cut
/// short, the fields of the outermost object read so far and the error.
pub fn decode(schema: &Schema, data: &[u8]) -> (Map<String, Value>, Option<String>) {
    let mut r = Reader {
        s: schema,
        d: data,
        pos: 0,
        depth: 0,
        partial: None,
    };
    match r.object() {
        Ok(Value::Object(m)) => (m, None),
        Ok(_) => (Map::new(), None),
        Err(e) => (r.partial.take().unwrap_or_default(), Some(e)),
    }
}

/// Serializes objects in the same layout, for building test data.
pub mod write {
    use super::*;

    pub fn bytes(b: &[u8]) -> Vec<u8> {
        let mut out = if b.len() < 254 {
            vec![b.len() as u8]
        } else {
            let n = b.len() as u32;
            vec![0xfe, n as u8, (n >> 8) as u8, (n >> 16) as u8]
        };
        out.extend_from_slice(b);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out
    }

    pub fn string(s: &str) -> Vec<u8> {
        bytes(s.as_bytes())
    }

    pub struct Writer<'a> {
        pub s: &'a Schema,
    }

    impl Writer<'_> {
        /// `o` is `{"_": name, ...}`; `_id` picks a constructor by id instead (older layouts).
        pub fn obj(&self, o: &Value) -> Vec<u8> {
            if o.is_null() {
                return NULL.to_le_bytes().to_vec();
            }
            let ctor = match o.get("_id").and_then(Value::as_u64) {
                Some(id) => &self.s.by_id[&(id as u32)],
                None => self
                    .s
                    .named(o["_"].as_str().expect("constructor name"))
                    .expect("known constructor"),
            };
            let mut out = ctor.id.to_le_bytes().to_vec();
            out.extend(self.body(ctor, o));
            out
        }

        fn body(&self, ctor: &Ctor, o: &Value) -> Vec<u8> {
            let mut flags: HashMap<&str, u32> = HashMap::new();
            for p in &ctor.params {
                let Some(field) = &p.flag_field else { continue };
                let v = o.get(&p.name).unwrap_or(&Value::Null);
                let on = if p.ty == "true" {
                    crate::json::truthy(v)
                } else {
                    !v.is_null()
                };
                if on {
                    *flags.entry(field.as_str()).or_default() |= 1 << p.flag_bit;
                }
            }
            let mut out = Vec::new();
            for p in &ctor.params {
                let v = o.get(&p.name).unwrap_or(&Value::Null);
                if p.ty == "#" {
                    let given = v.as_u64().unwrap_or(0) as u32;
                    out.extend(
                        (flags.get(p.name.as_str()).copied().unwrap_or(0) | given).to_le_bytes(),
                    );
                } else if p.flag_field.is_some() && (p.ty == "true" || v.is_null()) {
                    continue;
                } else {
                    out.extend(self.value(&p.ty, v));
                }
            }
            out
        }

        fn value(&self, t: &str, v: &Value) -> Vec<u8> {
            match t {
                "int" => (v.as_i64().expect("int") as i32).to_le_bytes().to_vec(),
                "long" => v.as_i64().expect("long").to_le_bytes().to_vec(),
                "double" => v.as_f64().expect("double").to_le_bytes().to_vec(),
                "string" => string(v.as_str().expect("string")),
                "bytes" => bytes(&unhex(v.as_str().expect("hex bytes"))),
                "Bool" => (if v.as_bool().expect("bool") {
                    BOOL_TRUE
                } else {
                    BOOL_FALSE
                })
                .to_le_bytes()
                .to_vec(),
                "int128" | "int256" => unhex(v.as_str().expect("hex")),
                _ => {
                    if let Some(inner) = vector_of(t) {
                        let items = v.as_array().expect("array");
                        let mut out = if t.starts_with('V') {
                            VECTOR.to_le_bytes().to_vec()
                        } else {
                            vec![]
                        };
                        out.extend((items.len() as i32).to_le_bytes());
                        for x in items {
                            out.extend(self.value(inner, x));
                        }
                        out
                    } else if t.starts_with(|c: char| c.is_lowercase()) {
                        self.body(self.s.named(t).expect("known type"), v)
                    } else {
                        self.obj(v)
                    }
                }
            }
        }
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len() / 2)
            .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endless_nesting_is_an_error_not_a_crash() {
        let s = Schema::new(
            "textPlain#744694e0 text:string = RichText;\ntextBold#6724abc4 text:RichText = RichText;",
        );
        let nested = |levels: usize| {
            let mut d = 0x6724abc4u32.to_le_bytes().repeat(levels);
            d.extend(0x744694e0u32.to_le_bytes());
            d.extend([1, b'x', 0, 0]);
            d
        };
        assert_eq!(decode(&s, &nested(60)).1, None);
        let error = decode(&s, &nested(500_000)).1.unwrap();
        assert!(error.contains("nested too deeply"));
    }
}
