use super::InputError;

#[derive(Debug)]
pub(super) enum Token<'a> {
    Bare(&'a str),
    Quoted(String),
    Open,
    Close,
    Left,
    Right,
    Comma,
}

impl Token<'_> {
    pub(super) fn text(&self) -> Result<&str, InputError> {
        match self {
            Self::Bare(text) => Ok(text),
            Self::Quoted(text) => Ok(text),
            _ => Err(InputError::Syntax),
        }
    }
}

// For dependency statement structure, a quoted word hides its contents. Scan
// escape boundaries without decoding escapes in directives Go doesn't use.
pub(super) fn raw_word<'a>(line: &mut &'a str) -> Result<Option<&'a str>, InputError> {
    let text = line.trim_start_matches([' ', '\t', '\r']);
    if text.is_empty() || text.starts_with("//") {
        return Ok(None);
    }
    let end = match text.as_bytes()[0] {
        b'(' | b')' | b'[' | b']' | b'{' | b'}' | b',' => 1,
        quote @ (b'"' | b'`') => quoted_end(text, char::from(quote))?,
        _ => {
            let mut end = text.len();
            for (index, ch) in text.char_indices() {
                if ch == '/' && text[index..].starts_with("/*") {
                    return Err(InputError::Syntax);
                }
                if matches!(
                    ch,
                    ' ' | '\t' | '\r' | '(' | ')' | '[' | ']' | '{' | '}' | ','
                ) || ch == '/' && text[index..].starts_with("//")
                {
                    end = index;
                    break;
                }
                if ch.is_control() || ch.is_whitespace() {
                    return Err(InputError::Syntax);
                }
            }
            end
        }
    };
    let (word, rest) = text.split_at(end);
    *line = rest;
    Ok(Some(word))
}

fn quoted_end(text: &str, quote: char) -> Result<usize, InputError> {
    let mut chars = text.char_indices();
    chars.next();
    while let Some((index, ch)) = chars.next() {
        if ch == quote {
            return Ok(index + 1);
        }
        if ch == '\\' && quote == '"' {
            chars.next();
        }
    }
    Err(InputError::Syntax)
}

pub(super) fn lex(mut line: &str) -> Result<Vec<Token<'_>>, InputError> {
    let mut tokens = Vec::new();
    loop {
        line = line.trim_start_matches([' ', '\t', '\r']);
        if line.is_empty() || line.starts_with("//") {
            return Ok(tokens);
        }
        // Even a version-specific replacement or retract range needs at most
        // six tokens including its directive. Do not tokenize a long bad row.
        if tokens.len() == 6 {
            return Err(InputError::Syntax);
        }
        let token = match line.as_bytes()[0] {
            b'(' => Token::Open,
            b')' => Token::Close,
            b'[' => Token::Left,
            b']' => Token::Right,
            b',' => Token::Comma,
            b'"' => {
                let (value, rest) = quoted(&line[1..])?;
                tokens.push(Token::Quoted(value));
                line = rest;
                continue;
            }
            _ => {
                let mut end = line.len();
                for (index, ch) in line.char_indices() {
                    if ch == '/' && line[index..].starts_with("/*") {
                        return Err(InputError::Syntax);
                    }
                    if matches!(ch, ' ' | '\t' | '\r' | '(' | ')' | '[' | ']' | ',')
                        || ch == '/' && line[index..].starts_with("//")
                    {
                        end = index;
                        break;
                    }
                    if ch.is_control() || ch.is_whitespace() || matches!(ch, '"' | '`' | '{' | '}')
                    {
                        return Err(InputError::Syntax);
                    }
                }
                tokens.push(Token::Bare(&line[..end]));
                line = &line[end..];
                continue;
            }
        };
        tokens.push(token);
        line = &line[1..];
    }
}

fn quoted(line: &str) -> Result<(String, &str), InputError> {
    let mut rest = line.as_bytes();
    let mut value = Vec::new();
    while let Some((&byte, tail)) = rest.split_first() {
        rest = tail;
        match byte {
            b'"' => {
                return Ok((
                    String::from_utf8(value).map_err(|_| InputError::Syntax)?,
                    &line[line.len() - rest.len()..],
                ))
            }
            b'\\' => escape(&mut rest, &mut value)?,
            0..=31 | 127 => return Err(InputError::Syntax),
            _ => value.push(byte),
        }
    }
    Err(InputError::Syntax)
}

fn escape(rest: &mut &[u8], value: &mut Vec<u8>) -> Result<(), InputError> {
    let (&code, tail) = rest.split_first().ok_or(InputError::Syntax)?;
    *rest = tail;
    let byte = match code {
        b'a' => 7,
        b'b' => 8,
        b'f' => 12,
        b'n' => b'\n',
        b'r' => b'\r',
        b't' => b'\t',
        b'v' => 11,
        b'\\' | b'"' => code,
        b'0'..=b'7' => {
            let octal = u32::from(code - b'0') * 64 + digits(rest, 2, 8)?;
            u8::try_from(octal).map_err(|_| InputError::Syntax)?
        }
        b'x' => digits(rest, 2, 16)? as u8,
        b'u' | b'U' => {
            let scalar = char::from_u32(digits(rest, if code == b'u' { 4 } else { 8 }, 16)?)
                .ok_or(InputError::Syntax)?;
            value.extend_from_slice(scalar.encode_utf8(&mut [0; 4]).as_bytes());
            return Ok(());
        }
        _ => return Err(InputError::Syntax),
    };
    value.push(byte);
    Ok(())
}

fn digits(rest: &mut &[u8], count: usize, radix: u32) -> Result<u32, InputError> {
    let (digits, tail) = rest.split_at_checked(count).ok_or(InputError::Syntax)?;
    let mut value = 0;
    for &byte in digits {
        value = value * radix + char::from(byte).to_digit(radix).ok_or(InputError::Syntax)?;
    }
    *rest = tail;
    Ok(value)
}
