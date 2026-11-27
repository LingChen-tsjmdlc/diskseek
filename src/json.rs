pub enum Json {
    S(String),
    U(u64),
    I(i64),
    B(bool),
    A(Vec<Json>),
    O(Vec<(String, Json)>),
}

impl Json {
    pub fn text(&self) -> String {
        match self {
            Json::S(v) => quote(v),
            Json::U(v) => v.to_string(),
            Json::I(v) => v.to_string(),
            Json::B(v) => if *v { "true".into() } else { "false".into() },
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
}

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
