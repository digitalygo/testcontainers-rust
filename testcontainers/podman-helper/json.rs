//! Read only the literal ASCII strings emitted for Libpod identity fields. Preserve
//! escapes verbatim (never interpret an escaped spelling as an authority field).
use std::collections::BTreeMap;

pub enum Value<'a> {
    Object(BTreeMap<&'a str, Self>),
    Array(Vec<Self>),
    String(&'a str),
    Null,
    Zero,
    Other,
}

impl<'a> Value<'a> {
    pub fn field(&self, key: &str) -> &Self {
        if let Self::Object(map) = self {
            return map.get(key).unwrap_or(&Self::Other);
        }
        &Self::Other
    }

    pub fn text(&self, key: &str) -> Option<&'a str> {
        match self.field(key) {
            Self::String(s) => Some(s),
            _ => None,
        }
    }
}

pub fn parse(input: &[u8]) -> Option<Value<'_>> {
    let mut p = Parser(std::str::from_utf8(input).ok()?, 262144);
    let v = p.value(64)?;
    p.space();
    p.0.is_empty().then_some(v)
}

struct Parser<'a>(&'a str, usize);

impl<'a> Parser<'a> {
    fn space(&mut self) {
        self.0 = self.0.trim_start_matches([' ', '\n', '\r', '\t']);
    }

    fn take(&mut self, prefix: &str) -> bool {
        if let Some(rest) = self.0.strip_prefix(prefix) {
            self.0 = rest;
            return true;
        }
        false
    }

    fn string(&mut self) -> Option<&'a str> {
        self.take("\"").then_some(())?;
        let mut chars = self.0.char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => {
                    let s = &self.0[..i];
                    self.0 = chars.as_str();
                    return Some(s);
                }
                '\\' => match chars.next()?.1 {
                    'u' => {
                        for _ in 0..4 {
                            chars.next()?.1.is_ascii_hexdigit().then_some(())?;
                        }
                    }
                    '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' => (),
                    _ => return None,
                },
                c if c < ' ' => return None,
                _ => (),
            }
        }
        None
    }

    fn digits(&mut self) -> Option<()> {
        let before = self.0.len();
        self.0 = self.0.trim_start_matches(|c: char| c.is_ascii_digit());
        (before != self.0.len()).then_some(())
    }

    fn value(&mut self, depth: usize) -> Option<Value<'a>> {
        let next = depth.checked_sub(1)?;
        self.1 = self.1.checked_sub(1)?;
        self.space();
        if self.take("{") {
            let mut fields = BTreeMap::new();
            self.space();
            if !self.take("}") {
                loop {
                    self.space();
                    let key = self.string()?;
                    self.space();
                    self.take(":").then_some(())?;
                    if fields.insert(key, self.value(next)?).is_some() {
                        return None;
                    }
                    self.space();
                    if self.take("}") {
                        break;
                    }
                    self.take(",").then_some(())?;
                }
            }
            Some(Value::Object(fields))
        } else if self.take("[") {
            let mut items = Vec::new();
            self.space();
            if !self.take("]") {
                loop {
                    items.push(self.value(next)?);
                    self.space();
                    if self.take("]") {
                        break;
                    }
                    self.take(",").then_some(())?;
                }
            }
            Some(Value::Array(items))
        } else if self.0.starts_with('"') {
            self.string().map(Value::String)
        } else {
            if self.take("null") {
                return Some(Value::Null);
            }
            let literal = self.0;
            if !(self.take("true") || self.take("false")) {
                self.take("-");
                if !self.take("0") {
                    self.digits()?;
                }
                if self.take(".") {
                    self.digits()?;
                }
                if self.take("e") || self.take("E") {
                    if !self.take("+") {
                        self.take("-");
                    }
                    self.digits()?;
                }
            }
            Some(if literal.strip_prefix('0') == Some(self.0) {
                Value::Zero
            } else {
                Value::Other
            })
        }
    }
}
