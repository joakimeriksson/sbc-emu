//! Just enough JSON for the lock-step protocols' NDJSON lines (`--lockstep`, `--cosim`): a reader
//! that keeps integers exact (times are nanoseconds) and a string quoter for the writers.

/// A JSON string literal for `s`.
pub(crate) fn quote(s: &str) -> String {
    let mut q = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => q += "\\\"",
            '\\' => q += "\\\\",
            c if (c as u32) < 0x20 => q += &format!("\\u{:04x}", c as u32),
            c => q.push(c),
        }
    }
    q + "\""
}

/// How deep arrays and objects may nest (the protocols' messages need 4).
const MAX_DEPTH: usize = 64;

/// A parsed JSON value.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    /// integers stay exact (times are nanoseconds)
    Int(i128),
    Float(f64),
    Str(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>, String),
}

impl Json {
    pub(crate) fn parse(s: &str) -> Result<Json, String> {
        let b = s.as_bytes();
        let mut i = 0;
        let v = Self::value(b, &mut i, 0)?;
        Self::ws(b, &mut i);
        if i != b.len() { return Err(format!("JSON: trailing text at {i}")) }
        // keep an object's own text, to record it as it came
        Ok(match v { Json::Object(fields, _) => Json::Object(fields, s.to_owned()), v => v })
    }
    fn ws(b: &[u8], i: &mut usize) {
        while *i < b.len() && b[*i].is_ascii_whitespace() { *i += 1 }
    }
    fn value(b: &[u8], i: &mut usize, depth: usize) -> Result<Json, String> {
        Self::ws(b, i);
        // arrays and objects nest by recursion: a line nested deeper is refused, not a stack overflow
        if depth > MAX_DEPTH { return Err(format!("JSON: nested deeper than {MAX_DEPTH} at {i}")) }
        let err = |i: usize| format!("JSON: unexpected input at {i}");
        match b.get(*i) {
            Some(b'{') => {
                *i += 1;
                let mut fields = Vec::new();
                Self::ws(b, i);
                if b.get(*i) == Some(&b'}') { *i += 1; return Ok(Json::Object(fields, String::new())) }
                loop {
                    Self::ws(b, i);
                    let Json::Str(k) = Self::value(b, i, depth + 1)? else { return Err(err(*i)) };
                    Self::ws(b, i);
                    if b.get(*i) != Some(&b':') { return Err(err(*i)) }
                    *i += 1;
                    fields.push((k, Self::value(b, i, depth + 1)?));
                    Self::ws(b, i);
                    match b.get(*i) {
                        Some(b',') => *i += 1,
                        Some(b'}') => { *i += 1; return Ok(Json::Object(fields, String::new())) }
                        _ => return Err(err(*i)),
                    }
                }
            }
            Some(b'[') => {
                *i += 1;
                let mut items = Vec::new();
                Self::ws(b, i);
                if b.get(*i) == Some(&b']') { *i += 1; return Ok(Json::Array(items)) }
                loop {
                    items.push(Self::value(b, i, depth + 1)?);
                    Self::ws(b, i);
                    match b.get(*i) {
                        Some(b',') => *i += 1,
                        Some(b']') => { *i += 1; return Ok(Json::Array(items)) }
                        _ => return Err(err(*i)),
                    }
                }
            }
            Some(b'"') => {
                *i += 1;
                let mut s = String::new();
                loop {
                    let c = *b.get(*i).ok_or("JSON: unterminated string")?;
                    *i += 1;
                    match c {
                        b'"' => return Ok(Json::Str(s)),
                        b'\\' => {
                            let e = *b.get(*i).ok_or("JSON: unterminated string")?;
                            *i += 1;
                            match e {
                                b'n' => s.push('\n'), b't' => s.push('\t'), b'r' => s.push('\r'), b'b' => s.push('\u{8}'), b'f' => s.push('\u{c}'),
                                b'u' => {
                                    let h = std::str::from_utf8(b.get(*i..*i + 4).ok_or("JSON: bad escape")?).map_err(|_| "JSON: bad escape")?;
                                    *i += 4;
                                    s.push(char::from_u32(u32::from_str_radix(h, 16).map_err(|_| "JSON: bad escape")?).unwrap_or('\u{fffd}'));
                                }
                                c => s.push(c as char),
                            }
                        }
                        _ => {
                            // a UTF-8 sequence as it is
                            let start = *i - 1;
                            while *i < b.len() && b[*i] & 0xc0 == 0x80 { *i += 1 }
                            s.push_str(std::str::from_utf8(&b[start..*i]).map_err(|_| "JSON: bad UTF-8")?);
                        }
                    }
                }
            }
            Some(b't') if b[*i..].starts_with(b"true") => { *i += 4; Ok(Json::Bool(true)) }
            Some(b'f') if b[*i..].starts_with(b"false") => { *i += 5; Ok(Json::Bool(false)) }
            Some(b'n') if b[*i..].starts_with(b"null") => { *i += 4; Ok(Json::Null) }
            Some(c) if *c == b'-' || c.is_ascii_digit() => {
                let start = *i;
                while *i < b.len() && (b[*i].is_ascii_digit() || b"+-.eE".contains(&b[*i])) { *i += 1 }
                let t = std::str::from_utf8(&b[start..*i]).unwrap();
                t.parse::<i128>().map(Json::Int).or_else(|_| t.parse::<f64>().map(Json::Float)).map_err(|_| err(start))
            }
            _ => Err(err(*i)),
        }
    }
    pub(crate) fn get(&self, key: &str) -> Option<&Json> {
        match self { Json::Object(f, _) => f.iter().find(|(k, _)| k == key).map(|(_, v)| v), _ => None }
    }
    pub(crate) fn str(&self) -> Option<&str> {
        match self { Json::Str(s) => Some(s), _ => None }
    }
    pub(crate) fn u64(&self) -> Option<u64> {
        match self { Json::Int(n) => u64::try_from(*n).ok(), Json::Float(f) if *f >= 0.0 && f.fract() == 0.0 => Some(*f as u64), _ => None }
    }
    pub(crate) fn f64(&self) -> Option<f64> {
        match self { Json::Int(n) => Some(*n as f64), Json::Float(f) => Some(*f), _ => None }
    }
    pub(crate) fn bool(&self) -> Option<bool> {
        match self { Json::Bool(b) => Some(*b), _ => None }
    }
    pub(crate) fn array(&self) -> Option<&[Json]> {
        match self { Json::Array(a) => Some(a), _ => None }
    }
    /// An object as it came (others: a short form, for messages).
    pub(crate) fn text(&self) -> String {
        match self { Json::Object(_, s) if !s.is_empty() => s.clone(), other => format!("{other:?}") }
    }
}

#[cfg(test)]
mod tests {
    use super::Json;

    /// (The brackets are built from their codes: emu-core's `snap_skips` scanner reads this
    /// source and would trip over unbalanced ones in string literals.)
    #[test]
    fn deep_nesting_is_refused_not_a_stack_overflow() {
        let (open, close, brace) = (char::from(0x5b).to_string(), char::from(0x5d).to_string(), char::from(0x7b).to_string());
        let nested = |n: usize| format!("{}1{}", open.repeat(n), close.repeat(n));
        assert!(Json::parse(&nested(64)).is_ok());
        assert!(Json::parse(&nested(65)).is_err_and(|e| e.contains("nested deeper")));
        // far deeper than any thread's stack would take
        let bomb = format!("{open}{brace}\"a\":").repeat(1_000_000);
        assert!(Json::parse(&bomb).is_err());
    }
}
