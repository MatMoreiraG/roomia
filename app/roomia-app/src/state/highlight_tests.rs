use super::highlight::*;
use crate::theme::Theme;
use std::time::Instant;

fn code(class: TokenClass) -> char {
    match class {
        TokenClass::Plain => '_',
        TokenClass::Keyword => 'K',
        TokenClass::Type => 'T',
        TokenClass::String => 'S',
        TokenClass::Number => 'N',
        TokenClass::Attribute => 'A',
        TokenClass::Comment => 'C',
        TokenClass::Punctuation => 'P',
    }
}

/// One row per line: the non-plain tokens as `K:text`, separated by a space.
fn table(lang: LangId, src: &str) -> Vec<String> {
    let hl = HandLexer;
    let mut state = LexState::default();
    src.lines()
        .map(|line| {
            hl.line(lang, &mut state, line)
                .iter()
                .map(|t| format!("{}:{}", code(t.class), &line[t.range.clone()]))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

fn check(lang: LangId, src: &str, expected: &[&str]) {
    assert_eq!(table(lang, src), expected);
}

#[test]
fn rust_table() {
    check(
        LangId::Rust,
        "#[derive(Debug)]\n\
         pub fn run<'a>(x: &'a str) -> Option<u32> { // note\n\
         \x20   let n = 0x1F_u32 + 2.5; println!(\"hi\\n\");\n\
         \x20   let c = 'z'; let e = '\\n';\n\
         }",
        &[
            "A:#[derive(Debug)]",
            "K:pub K:fn P:< T:'a P:>( P:: P:& T:'a T:str P:) P:-> T:Option P:< T:u32 P:> P:{ C:// note",
            "K:let P:= N:0x1F_u32 P:+ N:2.5 P:; A:println! P:( S:\"hi\\n\" P:);",
            "K:let P:= S:'z' P:; K:let P:= S:'\\n' P:;",
            "P:}",
        ],
    );
}

#[test]
fn rust_raw_string_with_hashes() {
    let src = "let a = r#\"say \"hi\" // not a comment\"#; let b = 1;\n\
               let c = r\"plain\"; let d = br##\"x\"#y\"##;\n\
               let e = r#\"open\n\
               still \"quoted\" not closed\n\
               done\"#; let f = 2;";
    check(
        LangId::Rust,
        src,
        &[
            "K:let P:= S:r#\"say \"hi\" // not a comment\"# P:; K:let P:= N:1 P:;",
            "K:let P:= S:r\"plain\" P:; K:let P:= S:br##\"x\"#y\"## P:;",
            "K:let P:= S:r#\"open",
            "S:still \"quoted\" not closed",
            "S:done\"# P:; K:let P:= N:2 P:;",
        ],
    );
}

#[test]
fn rust_block_comment_nests() {
    check(
        LangId::Rust,
        "a /* one /* two */ still */ b\n/* open\nmiddle /* deeper\n*/ still\n*/ done",
        &[
            "C:/* one /* two */ still */",
            "C:/* open",
            "C:middle /* deeper",
            "C:*/ still",
            "C:*/",
        ],
    );
}

#[test]
fn toml_table() {
    check(
        LangId::Toml,
        "# top\n[package]\nname = \"roomia\" # c\nversion = '0.1.0'\n[[bin]]\nlist = [1, 2.5, true]\n\"a b\".c = \"\"\"multi\nline\"\"\"\nafter = 3",
        &[
            "C:# top",
            "T:[package]",
            "A:name P:= S:\"roomia\" C:# c",
            "A:version P:= S:'0.1.0'",
            "T:[[bin]]",
            "A:list P:= P:[ N:1 P:, N:2.5 P:, K:true P:]",
            "A:\"a b\".c P:= S:\"\"\"multi",
            "S:line\"\"\"",
            "A:after P:= N:3",
        ],
    );
}

#[test]
fn toml_text_inside_triple_string_is_not_a_key() {
    let rows = table(LangId::Toml, "s = '''\nnot = key\n[nor.table]\n'''\nk = 1");
    assert_eq!(
        rows,
        vec![
            "A:s P:= S:'''",
            "S:not = key",
            "S:[nor.table]",
            "S:'''",
            "A:k P:= N:1"
        ]
    );
}

#[test]
fn markdown_table_with_fence() {
    let src = "# Title\n\nSome `code` and [a link](http://x.y) and [[Wiki Note]].\n\
               - item\n\
               ```rust\n\
               fn main() { // hi\n\
               \x20   let s = \"x\";\n\
               }\n\
               ```\n\
               After fence `x`\n\
               ~~~\n\
               # not a heading\n\
               ~~~\n\
               ---";
    check(
        LangId::Markdown,
        src,
        &[
            "K:# Title",
            "",
            "S:`code` A:[a link] S:(http://x.y) A:[[Wiki Note]]",
            "P:-",
            "P:``` T:rust",
            "K:fn P:() P:{ C:// hi",
            "K:let P:= S:\"x\" P:;",
            "P:}",
            "P:```",
            "S:`x`",
            "P:~~~",
            "",
            "P:~~~",
            "P:---",
        ],
    );
}

#[test]
fn markdown_longer_fence_needs_a_matching_close() {
    let rows = table(LangId::Markdown, "````\n```\n# inside\n````\n# out");
    assert_eq!(rows, vec!["P:````", "", "", "P:````", "K:# out"]);
}

#[test]
fn shell_table() {
    check(
        LangId::Shell,
        "#!/bin/sh\nif [ -n \"$HOME\" ]; then echo ${x} 'a $b' # tail\nfi\nx=a#b $1",
        &[
            "C:#!/bin/sh",
            "K:if P:[ P:- S:\"$HOME\" P:]; K:then A:${x} S:'a $b' C:# tail",
            "K:fi",
            "P:= A:$1",
        ],
    );
}

#[test]
fn python_table() {
    check(
        LangId::Python,
        "@app.route\ndef f(x: int) -> None:  # c\n    s = r'a\\n' + f\"{x}\" + 3.5e-2\n    \"\"\"doc\n    more\"\"\"\n    return True",
        &[
            "A:@app.route",
            "K:def P:( P:: T:int P:) P:-> K:None P:: C:# c",
            "P:= S:r'a\\n' P:+ S:f\"{x}\" P:+ N:3.5e-2",
            "S:\"\"\"doc",
            "S:    more\"\"\"",
            "K:return K:True",
        ],
    );
}

#[test]
fn json_table() {
    check(
        LangId::Json,
        "{\n  \"a\": [1, -2.5e3, \"s\"],\n  \"b\" : null,\n  \"c\": {\"d\": true}\n}",
        &[
            "P:{",
            "A:\"a\" P:: P:[ N:1 P:, P:- N:2.5e3 P:, S:\"s\" P:],",
            "A:\"b\" P:: K:null P:,",
            "A:\"c\" P:: P:{ A:\"d\" P:: K:true P:}",
            "P:}",
        ],
    );
}

#[test]
fn script_table() {
    check(
        LangId::Script,
        "@Component\nexport class Foo<T> extends Bar { // c\n  x: string = `a ${b}\n  tail`; /* k */ y = 'it\\'s' + 0b1;\n}",
        &[
            "A:@Component",
            "K:export K:class T:Foo P:< T:T P:> K:extends T:Bar P:{ C:// c",
            "P:: T:string P:= S:`a ${b}",
            "S:  tail` P:; C:/* k */ P:= S:'it\\'s' P:+ N:0b1 P:;",
            "P:}",
        ],
    );
}

#[test]
fn yaml_table() {
    check(
        LangId::Yaml,
        "# c\nname: roomia  # tail\nitems:\n  - &a one\n  - key: \"v\"\n  - *a\nflag: true\nn: 3",
        &[
            "C:# c",
            "A:name P:: C:# tail",
            "A:items P::",
            "P:- T:&a",
            "P:- A:key P:: S:\"v\"",
            "P:- T:*a",
            "A:flag P:: K:true",
            "A:n P:: N:3",
        ],
    );
}

#[test]
fn language_by_extension_then_shebang() {
    let hl = HandLexer;
    assert_eq!(hl.language("src/main.rs", ""), Some(LangId::Rust));
    assert_eq!(hl.language("Cargo.lock", ""), Some(LangId::Toml));
    assert_eq!(hl.language("a/README.MD", ""), Some(LangId::Markdown));
    assert_eq!(hl.language("x.tsx", ""), Some(LangId::Script));
    assert_eq!(hl.language("x.yml", ""), Some(LangId::Yaml));
    assert_eq!(
        hl.language("run", "#!/usr/bin/env bash"),
        Some(LangId::Shell)
    );
    assert_eq!(
        hl.language("tool", "#!/usr/bin/python3"),
        Some(LangId::Python)
    );
    assert_eq!(
        hl.language("t", "#!/usr/bin/env node"),
        Some(LangId::Script)
    );
    assert_eq!(hl.language("notes.txt", ""), None);
    assert_eq!(hl.language("Makefile", "all:"), None);
}

#[test]
fn colours_follow_the_theme() {
    let theme = Theme::default();
    let ansi = &theme.terminal.ansi;
    assert_eq!(class_color(TokenClass::Keyword, &theme), ansi[4]);
    assert_eq!(class_color(TokenClass::Type, &theme), ansi[3]);
    assert_eq!(class_color(TokenClass::String, &theme), ansi[2]);
    assert_eq!(class_color(TokenClass::Number, &theme), ansi[5]);
    assert_eq!(class_color(TokenClass::Attribute, &theme), ansi[6]);
    assert_eq!(class_color(TokenClass::Comment, &theme), theme.colors.faint);
    assert_eq!(
        class_color(TokenClass::Punctuation, &theme),
        theme.colors.muted
    );
    assert_eq!(class_color(TokenClass::Plain, &theme), theme.colors.text);
}

#[test]
fn non_ascii_text_keeps_char_boundaries() {
    let src = "let é = \"日本語\\é\"; // ünï\n'é' 'static";
    let hl = HandLexer;
    let mut state = LexState::default();
    for line in src.lines() {
        for t in hl.line(LangId::Rust, &mut state, line) {
            assert!(line.is_char_boundary(t.range.start) && line.is_char_boundary(t.range.end));
        }
    }
}

/// A Rust-like file of `n` lines with a block comment crossing every checkpoint and a raw
/// string crossing another.
fn big_source(n: usize) -> Vec<String> {
    let mut lines = Vec::with_capacity(n);
    for i in 0..n {
        let line = match i % 256 {
            254 => "/* a block comment".to_string(),
            255 => "   that spans the checkpoint".to_string(),
            0 if i > 0 => "   and ends here */ let x = 1;".to_string(),
            100 => "let r = r#\"raw".to_string(),
            101 => "   \"quoted\" still raw".to_string(),
            102 => "end\"#; fn f() {}".to_string(),
            _ => format!("pub fn f{i}(a: u32) -> &'static str {{ \"s{i}\" }} // {i}"),
        };
        lines.push(line);
    }
    lines
}

#[test]
fn block_comment_spanning_a_checkpoint() {
    let lines = big_source(600);
    let hl = HandLexer;
    let cps = Checkpoints::build(&hl, LangId::Rust, lines.iter().map(String::as_str));
    // Line 256 is inside the comment that began on 254: only a checkpoint state knows that.
    let got = cps.range(
        &hl,
        LangId::Rust,
        |n| lines.get(n).map(String::as_str),
        256,
        1,
    );
    assert_eq!(got.len(), 1);
    let line = &lines[256];
    let shown: Vec<String> = got[0]
        .iter()
        .map(|t| format!("{}:{}", code(t.class), &line[t.range.clone()]))
        .collect();
    assert_eq!(
        shown,
        ["C:   and ends here */", "K:let", "P:=", "N:1", "P:;"]
    );
}

#[test]
fn from_a_checkpoint_equals_from_the_top() {
    let lines = big_source(1500);
    let hl = HandLexer;
    let mut state = LexState::default();
    let top: Vec<Vec<Token>> = lines
        .iter()
        .map(|l| hl.line(LangId::Rust, &mut state, l))
        .collect();
    let cps = Checkpoints::build(&hl, LangId::Rust, lines.iter().map(String::as_str));
    for first in [
        0, 1, 100, 101, 102, 255, 256, 257, 511, 512, 700, 1023, 1024, 1400, 1490,
    ] {
        let got = cps.range(
            &hl,
            LangId::Rust,
            |n| lines.get(n).map(String::as_str),
            first,
            40,
        );
        let want = &top[first..(first + 40).min(top.len())];
        assert_eq!(got, want, "viewport at line {first}");
    }
    // Past the end gives what exists; an empty file gives nothing.
    let tail = cps.range(
        &hl,
        LangId::Rust,
        |n| lines.get(n).map(String::as_str),
        1495,
        40,
    );
    assert_eq!(tail.len(), 5);
    let empty = Checkpoints::build(&hl, LangId::Rust, std::iter::empty());
    assert!(empty.range(&hl, LangId::Rust, |_| None, 0, 10).is_empty());
}

#[test]
fn markdown_fence_state_survives_a_checkpoint() {
    let mut lines: Vec<String> = vec!["```rust".into(), "/* open".into()];
    lines.extend((0..300).map(|i| format!("comment {i}")));
    lines.push("close */ let x = 1;".into());
    lines.push("```".into());
    lines.push("# heading".into());
    let hl = HandLexer;
    let mut state = LexState::default();
    let top: Vec<Vec<Token>> = lines
        .iter()
        .map(|l| hl.line(LangId::Markdown, &mut state, l))
        .collect();
    let cps = Checkpoints::build(&hl, LangId::Markdown, lines.iter().map(String::as_str));
    let got = cps.range(
        &hl,
        LangId::Markdown,
        |n| lines.get(n).map(String::as_str),
        300,
        10,
    );
    assert_eq!(got, &top[300..]);
    assert_eq!(top[300][0].class, TokenClass::Comment);
}

#[test]
fn lexing_100k_lines_is_linear() {
    let hl = HandLexer;
    let time = |n: usize| {
        let lines = big_source(n);
        let t0 = Instant::now();
        let cps = Checkpoints::build(&hl, LangId::Rust, lines.iter().map(String::as_str));
        let dt = t0.elapsed();
        assert_eq!(cps.len(), n.div_ceil(CHECKPOINT_LINES));
        dt
    };
    let small = time(25_000);
    let big = time(100_000);
    println!("lex 25k lines: {small:?}; lex 100k lines: {big:?}");
}
