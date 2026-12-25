use super::*;

#[test]
fn lexes_basic() {
    let t = tokenize("CREATE TABLE t (a INT, b);").unwrap();
    assert_eq!(
        t,
        vec![
            Token::Ident("CREATE".into()),
            Token::Ident("TABLE".into()),
            Token::Ident("t".into()),
            Token::LParen,
            Token::Ident("a".into()),
            Token::Ident("INT".into()),
            Token::Comma,
            Token::Ident("b".into()),
            Token::RParen,
            Token::Semicolon,
            Token::Eof,
        ]
    );
}

#[test]
fn lexes_numbers_and_strings() {
    let t = tokenize("1, -2, 3.5, 'hi'").unwrap();
    assert_eq!(
        t,
        vec![
            Token::Int(1),
            Token::Comma,
            Token::Int(-2),
            Token::Comma,
            Token::Float(3.5),
            Token::Comma,
            Token::Str("hi".into()),
            Token::Eof
        ]
    );
    // after a value, `-` is a binary operator (not a sign)
    let t = tokenize("a-2").unwrap();
    assert_eq!(
        t,
        vec![
            Token::Ident("a".into()),
            Token::Op("-".into()),
            Token::Int(2),
            Token::Eof
        ]
    );
}

#[test]
fn lexes_vertical_tab_whitespace() {
    let t = tokenize("SELECT\u{000B}1").unwrap();
    assert_eq!(
        t,
        vec![Token::Ident("SELECT".into()), Token::Int(1), Token::Eof]
    );
}
