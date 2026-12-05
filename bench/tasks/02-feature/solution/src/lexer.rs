use crate::ParseError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    Word(String),
    Str(String),
    Op(String),
    Open,
    Close,
    End,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: TokenKind,
    pub pos: usize,
}

pub struct Lexer<'a> {
    input: &'a str,
    pos: usize,
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b':' | b'/')
}

impl<'a> Lexer<'a> {
    pub fn new(input: &'a str) -> Self {
        Lexer { input, pos: 0 }
    }

    pub fn next_token(&mut self) -> Result<Token, ParseError> {
        let bytes = self.input.as_bytes();
        while self.pos < bytes.len() && bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
        let start = self.pos;
        let Some(&byte) = bytes.get(start) else {
            return Ok(Token {
                kind: TokenKind::End,
                pos: start,
            });
        };
        if is_word_byte(byte) {
            while self.pos < bytes.len() && is_word_byte(bytes[self.pos]) {
                self.pos += 1;
            }
            let word = self.input[start..self.pos].to_string();
            return Ok(Token {
                kind: TokenKind::Word(word),
                pos: start,
            });
        }
        if byte == b'(' || byte == b')' {
            self.pos += 1;
            let kind = if byte == b'(' { TokenKind::Open } else { TokenKind::Close };
            return Ok(Token { kind, pos: start });
        }
        if byte == b'"' {
            return self.string(start);
        }
        for op in ["!=", "<=", ">=", "=", "<", ">", "~"] {
            if self.input[start..].starts_with(op) {
                self.pos += op.len();
                return Ok(Token {
                    kind: TokenKind::Op(op.to_string()),
                    pos: start,
                });
            }
        }
        Err(ParseError {
            pos: start,
            message: "unexpected character".to_string(),
        })
    }

    fn string(&mut self, start: usize) -> Result<Token, ParseError> {
        let mut text = String::new();
        let mut chars = self.input[start + 1..].char_indices();
        while let Some((offset, c)) = chars.next() {
            match c {
                '"' => {
                    self.pos = start + 1 + offset + 1;
                    return Ok(Token {
                        kind: TokenKind::Str(text),
                        pos: start,
                    });
                }
                '\\' => match chars.next() {
                    Some((_, escaped @ ('"' | '\\'))) => text.push(escaped),
                    Some((offset, _)) => {
                        return Err(ParseError {
                            pos: start + 1 + offset - 1,
                            message: "bad escape".to_string(),
                        })
                    }
                    None => break,
                },
                _ => text.push(c),
            }
        }
        Err(ParseError {
            pos: self.input.len(),
            message: "unterminated string".to_string(),
        })
    }
}
