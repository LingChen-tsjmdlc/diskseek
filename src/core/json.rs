pub enum Json {
    S(String),
    U(u64),
    I(i64),
    // 百分比用这个：输出固定两位小数，不丢精度也不写成字符串。
    F(f64),
    B(bool),
    Null,
    A(Vec<Json>),
    O(Vec<(String, Json)>),
}

impl Json {
    /// 把值序列化成 JSON 文本。
    pub fn text(&self) -> String {
        match self {
            Json::S(v) => quote(v),
            Json::U(v) => v.to_string(),
            Json::I(v) => v.to_string(),
            Json::F(v) => format!("{:.2}", v),
            Json::B(v) => if *v { "true".into() } else { "false".into() },
            Json::Null => "null".into(),
            Json::A(items) => {
                let parts: Vec<String> = items.iter().map(|x| x.text()).collect();
                format!("[{}]", parts.join(","))
            }
            Json::O(fields) => {
                let parts: Vec<String> = fields.iter()
                    .map(|(k, v)| format!("{}:{}", quote(k), v.text()))
                    .collect();
                format!("{{{}}}", parts.join(","))
            }
        }
    }

    /// 按键取对象字段。
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::O(f) => f.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// 取字符串值。
    pub fn as_str(&self) -> Option<&str> {
        match self { Json::S(s) => Some(s), _ => None }
    }

    /// 取整数值。
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Json::I(n) => Some(*n),
            Json::U(n) => Some(*n as i64),
            _ => None,
        }
    }

    /// 取布尔值。
    pub fn as_bool(&self) -> Option<bool> {
        match self { Json::B(b) => Some(*b), _ => None }
    }

    #[allow(dead_code)]
    /// 取浮点值。
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::F(v) => Some(*v),
            Json::I(n) => Some(*n as f64),
            Json::U(n) => Some(*n as f64),
            _ => None,
        }
    }
}

/// 转义并加引号输出字符串。
fn quote(v: &str) -> String {
    let mut out = String::with_capacity(v.len() + 2);
    out.push('"');
    for c in v.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 解析一行 JSON 文本。
/// # Errors
/// 输入不是合法 JSON 时返回解析错误。
pub fn parse(s: &str) -> std::result::Result<Json, String> {
    let mut p = Parser { b: s.as_bytes(), i: 0 };
    p.ws();
    let v = p.value()?;
    p.ws();
    if p.i != p.b.len() {
        return Err("JSON 后面有多余内容".into());
    }
    Ok(v)
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    /// 跳过空白字符。
    fn ws(&mut self) {
        while self.i < self.b.len()
            && matches!(self.b[self.i], b' ' | b'\n' | b'\r' | b'\t')
        {
            self.i += 1;
        }
    }

    /// 查看当前字符但不推进。
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    /// 解析字面量 true/false/null。
    fn lit(&mut self, word: &[u8]) -> std::result::Result<(), String> {
        if self.i + word.len() > self.b.len()
            || &self.b[self.i..self.i + word.len()] != word
        {
            return Err("字面量写错了".into());
        }
        self.i += word.len();
        Ok(())
    }

    /// 解析字符串字面量。
    fn string(&mut self) -> std::result::Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err("这里要是带引号的字符串".into());
        }
        self.i += 1;
        let mut buf: Vec<u8> = Vec::new();
        loop {
            let c = self.peek().ok_or("字符串缺结束引号")?;
            self.i += 1;
            match c {
                b'"' => break,
                b'\\' => {
                    let e = self.peek().ok_or("转义写了一半")?;
                    self.i += 1;
                    match e {
                        b'"' => buf.push(b'"'),
                        b'\\' => buf.push(b'\\'),
                        b'/' => buf.push(b'/'),
                        b'n' => buf.push(b'\n'),
                        b'r' => buf.push(b'\r'),
                        b't' => buf.push(b'\t'),
                        b'b' => buf.push(8),
                        b'f' => buf.push(12),
                        b'u' => {
                            if self.i + 4 > self.b.len() {
                                return Err("\\u 后面要有 4 位".into());
                            }
                            let hex = std::str::from_utf8(&self.b[self.i..self.i + 4])
                                .map_err(|_| "\\u 不是十六进制")?;
                            let n = u32::from_str_radix(hex, 16)
                                .map_err(|_| "\\u 不是十六进制")?;
                            self.i += 4;
                            let ch = char::from_u32(n).ok_or("\\u 不是有效字符")?;
                            let mut tmp = [0u8; 4];
                            buf.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
                        }
                        _ => return Err("不认识的转义".into()),
                    }
                }
                _ => buf.push(c),
            }
        }
        String::from_utf8(buf).map_err(|_| "字符串不是有效 UTF-8".into())
    }

    /// 解析数字字面量。
    fn number(&mut self) -> std::result::Result<Json, String> {
        let start = self.i;
        while self.i < self.b.len()
            && matches!(self.b[self.i], b'0'..=b'9' | b'-' | b'+' | b'.')
        {
            self.i += 1;
        }
        let raw = std::str::from_utf8(&self.b[start..self.i])
            .map_err(|_| "数字不是有效 UTF-8")?;
        if raw.contains('.') {
            return raw.parse::<f64>().map(Json::F)
                .map_err(|_| "不支持的数字写法".into());
        }
        if let Ok(n) = raw.parse::<i64>() {
            return Ok(Json::I(n));
        }
        if let Ok(n) = raw.parse::<u64>() {
            return Ok(Json::U(n));
        }
        Err("不支持的数字写法".into())
    }

    /// 解析对象。
    fn object(&mut self) -> std::result::Result<Json, String> {
        self.i += 1;
        let mut fields: Vec<(String, Json)> = Vec::new();
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Json::O(fields));
        }
        loop {
            self.ws();
            let k = self.string()?;
            self.ws();
            if self.peek() != Some(b':') {
                return Err("对象里缺冒号".into());
            }
            self.i += 1;
            let v = self.value()?;
            fields.push((k, v));
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => { self.i += 1; break; }
                _ => return Err("对象里缺逗号或右花括号".into()),
            }
        }
        Ok(Json::O(fields))
    }

    /// 解析数组。
    fn array(&mut self) -> std::result::Result<Json, String> {
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(Json::A(items));
        }
        loop {
            items.push(self.value()?);
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => { self.i += 1; break; }
                _ => return Err("数组里缺逗号或右方括号".into()),
            }
        }
        Ok(Json::A(items))
    }

    /// 按首字符分派解析任意值。
    fn value(&mut self) -> std::result::Result<Json, String> {
        self.ws();
        match self.peek().ok_or("JSON 提前结束")? {
            b'"' => Ok(Json::S(self.string()?)),
            b'{' => self.object(),
            b'[' => self.array(),
            b't' => { self.lit(b"true")?; Ok(Json::B(true)) }
            b'f' => { self.lit(b"false")?; Ok(Json::B(false)) }
            b'n' => { self.lit(b"null")?; Ok(Json::Null) }
            b'-' | b'0'..=b'9' => self.number(),
            _ => Err("不认识的 JSON 值".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// 验证浮点数保留两位小数。
    fn float_keeps_two_decimals() {
        assert_eq!(Json::F(37.42).text(), "37.42");
        assert_eq!(Json::F(100.0).text(), "100.00");
        assert_eq!(Json::F(0.0).text(), "0.00");
    }

    #[test]
    /// 验证浮点值解析后再序列化一致。
    fn float_roundtrip() {
        let parsed = parse("37.42").unwrap();
        assert_eq!(parsed.as_f64(), Some(37.42));
        assert_eq!(parse(&Json::F(62.5).text()).unwrap().as_f64(), Some(62.5));
    }
}
