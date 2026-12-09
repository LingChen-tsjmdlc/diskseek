#[derive(Clone)]
enum Atom {
    Char(char),
    Any,
    Class(Vec<(char, char)>, bool),
}

#[derive(Clone, Copy)]
enum Quant {
    One,
    ZeroOrMore,
    OneOrMore,
    ZeroOrOne,
}

#[derive(Clone)]
struct Piece {
    atom: Atom,
    quant: Quant,
}

pub struct Regex {
    pieces: Vec<Piece>,
    anchored_start: bool,
    anchored_end: bool,
    plain: Option<String>,
}

/// 匹配单个正则原子。
fn atom_matches(atom: &Atom, c: char) -> bool {
    match atom {
        Atom::Char(x) => *x == c,
        Atom::Any => c != '\n',
        Atom::Class(ranges, negated) => {
            let hit = ranges.iter().any(|(a, b)| *a <= c && c <= *b);
            if *negated { !hit } else { hit }
        }
    }
}

impl Regex {
    /// 判断整串是否命中。
    pub fn is_match(&self, text: &str) -> bool {
        if let Some(literal) = &self.plain {
            return match (self.anchored_start, self.anchored_end) {
                (true, true) => text == literal,
                (true, false) => text.starts_with(literal),
                (false, true) => text.ends_with(literal),
                (false, false) => text.contains(literal),
            };
        }
        let chars: Vec<char> = text.chars().collect();
        if self.anchored_start { return self.matches_from(&chars, 0, 0); }
        (0..=chars.len()).any(|start| self.matches_from(&chars, 0, start))
    }

    /// 从指定位置尝试匹配。
    fn matches_from(&self, chars: &[char], pi: usize, ci: usize) -> bool {
        if pi == self.pieces.len() {
            return !self.anchored_end || ci == chars.len();
        }
        let piece = &self.pieces[pi];
        match piece.quant {
            Quant::One => {
                ci < chars.len()
                    && atom_matches(&piece.atom, chars[ci])
                    && self.matches_from(chars, pi + 1, ci + 1)
            }
            Quant::ZeroOrOne => {
                if ci < chars.len()
                    && atom_matches(&piece.atom, chars[ci])
                    && self.matches_from(chars, pi + 1, ci + 1)
                {
                    return true;
                }
                self.matches_from(chars, pi + 1, ci)
            }
            Quant::ZeroOrMore | Quant::OneOrMore => {
                let mut k = ci;
                while k < chars.len() && atom_matches(&piece.atom, chars[k]) {
                    k += 1;
                }
                let min = if matches!(piece.quant, Quant::OneOrMore) { ci + 1 } else { ci };
                if min > k {
                    return false;
                }
                for j in (min..=k).rev() {
                    if self.matches_from(chars, pi + 1, j) {
                        return true;
                    }
                }
                false
            }
        }
    }
}

/// 编译正则为可匹配的结构。
/// # Errors
/// 正则语法非法时返回 `INVALID_ARGUMENT`。
pub fn compile(pattern: &str) -> Result<Regex, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut pieces: Vec<Piece> = Vec::new();
    let mut anchored_start = false;
    let mut anchored_end = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '^' && i == 0 {
            anchored_start = true;
            i += 1;
            continue;
        }
        if c == '$' && i + 1 == chars.len() {
            anchored_end = true;
            i += 1;
            continue;
        }
        if c == '(' || c == ')' || c == '|' || c == '{' || c == '}' {
            return Err("这一版正则不支持分组、选择和重复次数".into());
        }
        let atom = match c {
            '.' => { i += 1; Atom::Any }
            '\\' => {
                i += 1;
                let e = *chars.get(i).ok_or("反斜杠后面缺字符")?;
                i += 1;
                Atom::Char(e)
            }
            '[' => {
                i += 1;
                let negated = chars.get(i) == Some(&'^');
                if negated { i += 1; }
                let mut ranges = Vec::new();
                loop {
                    let a = *chars.get(i).ok_or("字符类缺右方括号")?;
                    if a == ']' { i += 1; break; }
                    i += 1;
                    if chars.get(i) == Some(&'-') && chars.get(i + 1) != Some(&']') {
                        i += 1;
                        let b = *chars.get(i).ok_or("字符类缺结束")?;
                        i += 1;
                        ranges.push((a, b));
                    } else {
                        ranges.push((a, a));
                    }
                }
                Atom::Class(ranges, negated)
            }
            '*' | '+' | '?' => return Err("量词前面缺内容".into()),
            _ => { i += 1; Atom::Char(c) }
        };
        let quant = match chars.get(i) {
            Some('*') => { i += 1; Quant::ZeroOrMore }
            Some('+') => { i += 1; Quant::OneOrMore }
            Some('?') => { i += 1; Quant::ZeroOrOne }
            _ => Quant::One,
        };
        pieces.push(Piece { atom, quant });
    }
    let plain = pieces.iter().map(|piece| match (&piece.atom, piece.quant) {
        (Atom::Char(c), Quant::One) => Some(*c),
        _ => None,
    }).collect::<Option<String>>();
    Ok(Regex { pieces, anchored_start, anchored_end, plain })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// 验证字面量与通配符。
    fn literal_and_wildcards() {
        let r = compile("mod.*\\.rs$").unwrap();
        assert!(r.is_match("mod.rs"));
        assert!(r.is_match("module_x.rs"));
        assert!(!r.is_match("mod.txt"));
    }

    #[test]
    /// 验证锚点与字符类。
    fn anchors_and_classes() {
        let r = compile("^[a-z]+[0-9]?$").unwrap();
        assert!(r.is_match("abc"));
        assert!(r.is_match("abc9"));
        assert!(!r.is_match("9abc"));
        assert!(!r.is_match("abc12"));
    }
}
