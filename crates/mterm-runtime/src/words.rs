//! Word splitting for the built-in starter shell: quotes, escapes, `$VAR`,
//! `~`, wildcards and redirections.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redirect {
    /// `< file`
    In,
    /// `>`, `>>`; fd 1
    Out { append: bool },
    /// `2>`, `2>>`
    Err { append: bool },
    /// `&>`
    Both,
    /// `2>&1`
    ErrToOut,
    /// `>&2`
    OutToErr,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Token {
    /// A word, and its wildcard pattern if it had unquoted `*` or `?`.
    Word(String, Option<String>),
    Redirect(Redirect),
}

// The flag resets after the last word are never read.
#[allow(unused_assignments)]
pub fn tokenize(line: &str, home: &str, var: &dyn Fn(&str) -> Option<String>) -> Vec<Token> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let (mut word, mut pattern) = (String::new(), String::new());
    let (mut started, mut wild, mut quoted) = (false, false, false);
    let mut i = 0;

    // Append literal text: wildcard characters in it are escaped.
    macro_rules! literal {
        ($c:expr) => {{
            let c: char = $c;
            word.push(c);
            if matches!(c, '*' | '?' | '\\') {
                pattern.push('\\');
            }
            pattern.push(c);
            started = true;
        }};
    }
    macro_rules! finish {
        () => {
            if started {
                out.push(Token::Word(std::mem::take(&mut word), wild.then(|| pattern.clone())));
                pattern.clear();
                (started, wild, quoted) = (false, false, false);
            }
        };
    }
    // `$name`, `${name}`, `$?` starting at `chars[*i]`.
    let expand = |i: &mut usize| -> Option<String> {
        let next = *chars.get(*i + 1)?;
        let (name, end) = if next == '{' {
            let close = chars[*i + 2..].iter().position(|&c| c == '}')? + *i + 2;
            (chars[*i + 2..close].iter().collect::<String>(), close + 1)
        } else if next == '?' {
            ("?".to_string(), *i + 2)
        } else if next.is_ascii_alphabetic() || next == '_' {
            let mut j = *i + 1;
            while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            (chars[*i + 1..j].iter().collect(), j)
        } else {
            return None;
        };
        *i = end;
        Some(var(&name).unwrap_or_default())
    };

    while i < chars.len() {
        let c = chars[i];
        match c {
            ' ' | '\t' => finish!(),
            '#' if !started => break,
            '\\' => {
                i += 1;
                if let Some(&n) = chars.get(i) {
                    literal!(n);
                    quoted = true;
                }
            }
            '\'' => {
                (started, quoted) = (true, true);
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    literal!(chars[i]);
                    i += 1;
                }
            }
            '"' => {
                (started, quoted) = (true, true);
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && matches!(chars.get(i + 1), Some('"' | '\\' | '$' | '`')) {
                        i += 1;
                        literal!(chars[i]);
                        i += 1;
                    } else if chars[i] == '$' {
                        match expand(&mut i) {
                            Some(v) => v.chars().for_each(|c| literal!(c)),
                            None => {
                                literal!('$');
                                i += 1;
                            }
                        }
                    } else {
                        literal!(chars[i]);
                        i += 1;
                    }
                }
            }
            '$' => match expand(&mut i) {
                Some(v) => {
                    // Unquoted expansions are split into separate words.
                    for c in v.chars() {
                        if c.is_whitespace() {
                            finish!();
                        } else {
                            literal!(c);
                        }
                    }
                    continue;
                }
                None => literal!('$'),
            },
            '~' if !started && matches!(chars.get(i + 1), None | Some('/' | ' ' | '\t')) => {
                home.chars().for_each(|c| literal!(c));
            }
            '*' | '?' => {
                word.push(c);
                pattern.push(c);
                (started, wild) = (true, true);
            }
            '<' => {
                finish!();
                out.push(Token::Redirect(Redirect::In));
            }
            '&' if chars.get(i + 1) == Some(&'>') => {
                finish!();
                out.push(Token::Redirect(Redirect::Both));
                i += 1;
            }
            '>' => {
                let fd2 = !quoted && word == "2";
                if fd2 || (!quoted && word == "1") {
                    word.clear();
                    pattern.clear();
                    started = false;
                }
                finish!();
                let next = chars.get(i + 1);
                let redirect = if next == Some(&'&') && matches!(chars.get(i + 2), Some('1' | '2')) {
                    let to = chars[i + 2];
                    i += 2;
                    match (fd2, to) {
                        (true, '1') => Some(Redirect::ErrToOut),
                        (false, '2') => Some(Redirect::OutToErr),
                        _ => None,
                    }
                } else {
                    let append = next == Some(&'>');
                    i += append as usize;
                    Some(if fd2 { Redirect::Err { append } } else { Redirect::Out { append } })
                };
                out.extend(redirect.map(Token::Redirect));
            }
            c => literal!(c),
        }
        i += 1;
    }
    finish!();
    out
}

/// Match a pattern from [`tokenize`] against one file name.
pub fn matches(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    fn go(p: &[char], n: &[char]) -> bool {
        match p.first() {
            None => n.is_empty(),
            Some('*') => (0..=n.len()).any(|k| go(&p[1..], &n[k..])),
            Some('?') => !n.is_empty() && go(&p[1..], &n[1..]),
            Some('\\') if p.len() > 1 => n.first() == Some(&p[1]) && go(&p[2..], &n[1..]),
            Some(c) => n.first() == Some(c) && go(&p[1..], &n[1..]),
        }
    }
    // Hidden files need an explicit leading dot.
    (!name.starts_with('.') || pattern.starts_with('.')) && go(&p, &n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        tokenize(line, "/root", &|n| (n == "HOME").then(|| "/root".into()))
            .into_iter()
            .map(|t| match t {
                Token::Word(w, _) => w,
                Token::Redirect(r) => format!("{r:?}"),
            })
            .collect()
    }

    #[test]
    fn quoting_and_redirects() {
        assert_eq!(words(r#"echo $HOME/x '$HOME' "a $HOME" a\ b"#), ["echo", "/root/x", "$HOME", "a /root", "a b"]);
        assert_eq!(words("ls 2>/dev/null"), ["ls", "Err { append: false }", "/dev/null"]);
        assert_eq!(words("x 2>&1"), ["x", "ErrToOut"]);
        assert!(matches("*.conf", "a.conf") && !matches("*", ".hidden") && !matches(r"\*", "a"));
    }
}
