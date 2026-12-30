//! Lexical colouring for Markdown fences. Scan a block once for line states,
//! then materialize UTF-8 ranges only for the rows requested by the viewport.
use crate::InkRun;
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Language {
    Plain,
    Python,
    Rust,
    C,
    Cpp,
    CSharp,
    Java,
    Kotlin,
    Swift,
    Go,
    Js,
    Ts,
    Php,
    Ruby,
    Lua,
    R,
    Matlab,
    Julia,
    Fortran,
    Bash,
    Powershell,
    Sql,
    Json,
    Yaml,
    Toml,
    Html,
    Xml,
    Css,
    Diff,
    Slint,
}
use Language::*;

fn language(tag: &str) -> Language {
    match tag.to_ascii_lowercase().as_str() {
        "python" | "python3" | "py" | "py3" | "pycon" => Python,
        "rust" | "rs" => Rust,
        "c" | "h" => C,
        "cpp" | "c++" | "hpp" | "cc" | "cxx" | "c++17" | "c++20" | "c++23" => Cpp,
        "cs" | "csharp" | "c#" => CSharp,
        "java" => Java,
        "kotlin" | "kt" | "kts" => Kotlin,
        "swift" => Swift,
        "go" | "golang" => Go,
        "javascript" | "js" | "jsx" | "mjs" | "node" => Js,
        "typescript" | "ts" | "tsx" => Ts,
        "php" => Php,
        "rb" | "ruby" => Ruby,
        "lua" => Lua,
        "r" | "rscript" => R,
        "matlab" | "octave" | "m" => Matlab,
        "julia" | "jl" => Julia,
        "fortran" | "f90" | "f95" | "f03" | "f08" => Fortran,
        "sh" | "bash" | "shell" | "zsh" | "console" => Bash,
        "powershell" | "pwsh" | "ps1" => Powershell,
        "sql" | "sqlite" | "pgsql" | "postgresql" | "mysql" => Sql,
        "json" | "jsonc" | "json5" => Json,
        "yaml" | "yml" => Yaml,
        "toml" | "ini" => Toml,
        "html" | "html5" => Html,
        "xml" | "svg" | "xhtml" => Xml,
        "css" | "scss" | "less" => Css,
        "diff" | "patch" => Diff,
        "slint" => Slint,
        _ => Plain,
    }
}

pub(super) fn line_comment(tag: &str) -> Option<&'static str> {
    match language(tag) {
        Rust | Java | Js | Ts | C | Cpp | CSharp | Kotlin | Go | Php | Slint | Swift => Some("//"),
        Python | R | Ruby | Bash | Julia | Powershell | Toml | Yaml => Some("#"),
        Sql | Lua => Some("--"),
        Matlab => Some("%"),
        Fortran => Some("!"),
        _ => None,
    }
}

pub(super) fn suggestions(prefix: &str) -> Vec<slint::SharedString> {
    const TAGS: &[&str] = &[
        "python",
        "rust",
        "cpp",
        "javascript",
        "typescript",
        "sql",
        "bash",
        "c",
        "csharp",
        "fortran",
        "matlab",
        "julia",
        "r",
        "java",
        "go",
        "kotlin",
        "swift",
        "php",
        "ruby",
        "lua",
        "powershell",
        "json",
        "yaml",
        "toml",
        "html",
        "xml",
        "css",
        "diff",
        "slint",
        "mermaid",
        "math",
        "plot",
        "latex",
    ];
    let prefix = prefix.to_ascii_lowercase();
    if !matches!(language(&prefix), Plain) || TAGS.contains(&prefix.as_str()) {
        return Vec::new();
    }
    TAGS.iter()
        .filter(|name| name.starts_with(&prefix))
        .take(6)
        .map(|name| (*name).into())
        .collect()
}

pub(super) fn label(info: &str) -> String {
    let token = info
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(['{', '}'])
        .trim_start_matches('.')
        .split(',')
        .next()
        .unwrap_or("");
    let tag = token.strip_prefix("language-").unwrap_or(token);
    let name = match language(tag) {
        Python => "Python",
        Rust => "Rust",
        C => "C",
        Cpp => "C++",
        CSharp => "C#",
        Java => "Java",
        Kotlin => "Kotlin",
        Swift => "Swift",
        Go => "Go",
        Js => "JavaScript",
        Ts => "TypeScript",
        Php => "PHP",
        Ruby => "Ruby",
        Lua => "Lua",
        R => "R",
        Matlab => "MATLAB",
        Julia => "Julia",
        Fortran => "Fortran",
        Bash => "Bash",
        Powershell => "PowerShell",
        Sql => "SQL",
        Json => "JSON",
        Yaml => "YAML",
        Toml => "TOML",
        Html => "HTML",
        Xml => "XML",
        Css => "CSS",
        Diff => "Diff",
        Slint => "Slint",
        Plain if tag.is_empty() => "Код",
        Plain => return tag.chars().take(40).collect(),
    };
    name.into()
}

// Negative shade ids are the code palette in Theme. Positive ones belong to
// author-defined tag colours. The default foreground needs no overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ink {
    Keyword = 1,
    String,
    Number,
    Comment,
    Function,
    Type,
    Name,
    Operator,
}
use Ink::{Comment, Function, Keyword, Name, Number, Operator, Type};

const FLOW: &str = "if else for while break continue return";
const C_WORDS: &str = "auto case const default do enum extern goto inline register restrict sizeof static struct switch typedef union volatile";
const CLASS: &str = "abstract case catch class const default do enum extends finally import interface new private protected public static switch this throw try";
const BUILTINS: &str = "void bool boolean char byte double float int long short signed unsigned string uint usize isize str u8 u16 u32 u64 u128 i8 i16 i32 i64 i128 f32 f64";
fn has(list: &str, word: &str) -> bool {
    list.split_ascii_whitespace().any(|w| w == word)
}

impl Language {
    fn classify(self, word: &str, rest: &str, prev: Option<u8>) -> Option<Ink> {
        let lower;
        let w = if matches!(self, Sql | Powershell | Fortran) {
            lower = word.to_ascii_lowercase();
            lower.as_str()
        } else {
            word
        };
        let next = rest.trim_start();
        if matches!(self, Json | Toml | Yaml | Css) {
            return if next.starts_with([':', '=']) {
                Some(Name)
            } else if matches!(w, "true" | "false" | "null" | "yes" | "no" | "on" | "off") {
                Some(Number)
            } else if self == Css && matches!(prev, Some(b'.' | b'#' | b'@')) {
                Some(Type)
            } else {
                None
            };
        }
        let keywords = match self {
            Rust => {
                "as async await const crate dyn enum extern fn impl in let loop match mod move mut pub ref self Self static struct super trait type unsafe use where yield"
            }
            Python => {
                "and as assert async await class def del elif except finally from global import in is lambda nonlocal not or pass raise try with yield match case"
            }
            Js | Ts => {
                "as async await case catch class const debugger default delete do enum export extends finally from function get import in instanceof let new of set static super switch this throw try typeof var void with yield"
            }
            Java => {
                "assert final implements instanceof native package super throws synchronized transient strictfp"
            }
            CSharp => {
                "as async await base checked delegate event explicit fixed foreach get implicit in internal is lock namespace operator out override params partial readonly record ref sealed set struct typeof unchecked unsafe using var virtual where yield"
            }
            Cpp => {
                "alignas alignof bool catch class concept constexpr consteval constinit decltype delete explicit final friend mutable namespace new noexcept operator override private protected public requires template this throw try typename using virtual"
            }
            Kotlin => {
                "as by constructor data fun in init is object open override package sealed super suspend typealias val var when"
            }
            Swift => {
                "as associatedtype defer extension fileprivate func guard in init internal is let open operator override protocol struct subscript typealias var where"
            }
            Go => {
                "case chan const default defer fallthrough func go goto import interface map package range select struct switch type var"
            }
            Php => {
                "array declare echo elseif empty endfor endforeach endif endwhile final foreach function global implements include instanceof namespace require use var yield"
            }
            Lua => "and do elseif end function in local not or repeat then until",
            Ruby => {
                "alias and begin class def do elsif end ensure in module next not or rescue self super then unless until when yield"
            }
            Julia => {
                "abstract baremodule begin catch const do elseif end export finally function global import in let local macro module mutable primitive quote struct try using where"
            }
            Matlab => {
                "case catch classdef elseif end function global otherwise parfor persistent properties methods switch try"
            }
            Fortran => {
                "allocate allocatable call case contains cycle deallocate dimension do else elseif end enddo endif exit function implicit in inout intent module none only out parameter print program read result select stop subroutine then type use write"
            }
            R => "function in next repeat library require",
            Sql => {
                "add all alter and as asc begin between by case cast check column commit constraint create cross database default delete desc distinct drop else end except exists foreign from full group having in index inner insert intersect into is join key left like limit not offset on or order outer over partition primary references returning right rollback row rows select set table then union unique update values view when where with"
            }
            Bash => {
                "case declare do done elif esac export fi function in local select then until unset source echo printf read set shift exit"
            }
            Powershell => {
                "begin catch class do elseif end enum filter finally foreach function in param process switch throw trap try until using var"
            }
            Slint => {
                "animate as callback component export for function global import in inherits in-out out private property public pure return states struct transitions"
            }
            _ => "",
        };
        if has(keywords, w)
            || (self != Sql && has(FLOW, w))
            || (matches!(self, C | Cpp) && has(C_WORDS, w))
            || (matches!(self, Java | CSharp | Kotlin | Swift | Php) && has(CLASS, w))
            || (self == Ts
                && has(
                    "abstract declare implements interface is keyof module namespace private protected public readonly satisfies type",
                    w,
                ))
        {
            return Some(Keyword);
        }
        if has(
            "true false True False None null NULL nil undefined NaN nan inf Inf nullptr self TRUE FALSE nothing",
            w,
        ) || (self == Python && w == "self")
        {
            return Some(Number);
        }
        if matches!(prev, Some(b'@' | b'$')) {
            return Some(Name);
        }
        if matches!(self, Bash | Powershell | Php) && word.starts_with('$') {
            return Some(Name);
        }
        if matches!(
            self,
            C | Cpp | CSharp | Go | Java | Kotlin | Rust | Ts | Swift | Sql | Fortran | Slint
        ) && (has(BUILTINS, w)
            || (self == Ts && has("number any unknown never bigint symbol", w))
            || (self == Sql
                && has(
                    "varchar date decimal numeric text integer real timestamp",
                    w,
                ))
            || (self == Fortran && has("real integer logical character complex precision", w))
            || (self == Slint && has("length color image duration angle brush", w)))
        {
            return Some(Type);
        }
        if next.starts_with('(')
            || (self == Rust && next.starts_with('!'))
            || (self == Powershell && w.contains('-'))
            || (self == Python
                && has(
                    "print len range enumerate zip dict list tuple set str int bool float super",
                    w,
                ))
        {
            return Some(Function);
        }
        if !matches!(self, Sql | Fortran | Bash | Matlab | R | Powershell)
            && word.starts_with(char::is_uppercase)
        {
            return Some(Type);
        }
        None
    }
}

// Carry only lexical context across physical lines. A new fence always starts
// in state zero, even when the previous block ends halfway through a string.
const BLOCK: i32 = 1;
const TRIPLE_DQ: i32 = 2;
const TRIPLE_SQ: i32 = 3;
const TEMPLATE: i32 = 4;
const XML_COMMENT: i32 = 5;
const TAG: i32 = 6;
const LUA_COMMENT: i32 = 7;
const JULIA_COMMENT: i32 = 8;
const PS_COMMENT: i32 = 9;
const MATLAB_COMMENT: i32 = 10;
const LUA_STRING: i32 = 11;
const SQL_STRING: i32 = 12;
const RUST_STRING: i32 = 13;

fn quoted(s: &str, quote: u8, doubled: bool) -> (usize, bool) {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && !doubled {
            i = (i + 2).min(bytes.len());
        } else if bytes[i] == quote {
            if doubled && bytes.get(i + 1) == Some(&quote) {
                i += 2;
            } else {
                return (i + 1, true);
            }
        } else {
            i += 1;
        }
    }
    (i, false)
}

fn number_len(s: &str) -> usize {
    let b = s.as_bytes();
    if b.len() > 2 && b[0] == b'0' && matches!(b[1], b'x' | b'X' | b'o' | b'O' | b'b' | b'B') {
        return 2 + b[2..]
            .iter()
            .take_while(|c| c.is_ascii_hexdigit() || **c == b'_')
            .count();
    }
    let mut i = 0;
    while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
        i += 1;
    }
    if b.get(i) == Some(&b'.') && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
        i += 1;
        while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
            i += 1;
        }
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let start = i + 1 + usize::from(matches!(b.get(i + 1), Some(b'+' | b'-')));
        if b.get(start).is_some_and(u8::is_ascii_digit) {
            i = start + 1;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
        }
    }
    i
}

fn scan<const PAINT: bool>(
    lang: Language,
    text: &str,
    mut state: i32,
    mut emit: impl FnMut(Range<usize>, Ink),
) -> i32 {
    if lang == Plain {
        return 0;
    }
    if lang == Diff {
        let color = match text.as_bytes().first() {
            Some(b'+') => Ink::String,
            Some(b'-') => Operator,
            Some(b'@') => Keyword,
            _ => return 0,
        };
        emit(0..text.len(), color);
        return 0;
    }
    let markup = matches!(lang, Html | Xml);
    let c_like = matches!(
        lang,
        C | Cpp | CSharp | Java | Rust | Js | Ts | Go | Kotlin | Swift | Php | Slint | Json
    );
    let hash = matches!(
        lang,
        Python | Ruby | R | Bash | Powershell | Yaml | Toml | Julia | Php
    );
    let mut i = 0;
    while i < text.len() {
        let s = &text[i..];
        let b = s.as_bytes()[0];
        let mut skip = 0;
        if state == 0 || state == TAG {
            if b.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if markup && s.starts_with("<!--") {
                state = XML_COMMENT;
                skip = 4;
            } else if markup && b == b'<' {
                state = TAG;
                let end = s
                    .find(|c: char| c.is_whitespace() || c == '>')
                    .unwrap_or(s.len());
                emit(i..i + end, Keyword);
                i += end;
                continue;
            } else if markup && b == b'>' {
                state = 0;
                emit(i..i + 1, Keyword);
                i += 1;
                continue;
            } else if markup && state == 0 {
                i += s.find('<').unwrap_or(s.len());
                continue;
            } else if (c_like || matches!(lang, Sql | Css)) && s.starts_with("/*") {
                state = BLOCK;
                skip = 2;
            } else if lang == Lua && s.starts_with("--[[") {
                state = LUA_COMMENT;
                skip = 4;
            } else if lang == Lua && s.starts_with("[[") {
                state = LUA_STRING;
                skip = 2;
            } else if lang == Powershell && s.starts_with("<#") {
                state = PS_COMMENT;
                skip = 2;
            } else if lang == Matlab && s.starts_with("%{") {
                state = MATLAB_COMMENT;
                skip = 2;
            } else if lang == Julia && s.starts_with("#=") {
                state = JULIA_COMMENT;
                skip = 2;
            } else if (c_like && s.starts_with("//"))
                || (hash && b == b'#' && !(lang == Bash && i > 0 && text.as_bytes()[i - 1] == b'$'))
                || (matches!(lang, Sql | Lua) && s.starts_with("--"))
                || (lang == Matlab && b == b'%')
                || (lang == Fortran && b == b'!')
                || (lang == Toml && b == b';')
            {
                emit(i..text.len(), Comment);
                break;
            } else if matches!(lang, Python | Julia | Kotlin | Toml | Swift | Java)
                && s.starts_with("\"\"\"")
            {
                state = TRIPLE_DQ;
                skip = 3;
            } else if matches!(lang, Python | Toml) && s.starts_with("'''") {
                state = TRIPLE_SQ;
                skip = 3;
            } else if b == b'`' && matches!(lang, Js | Ts | Go | Bash) {
                state = TEMPLATE;
                skip = 1;
            } else if lang == Rust && s.starts_with("r#\"") {
                state = RUST_STRING;
                skip = 3;
            } else if b == b'\''
                && lang == Rust
                && s[1..].starts_with(|c: char| c == '_' || c.is_alphabetic())
                && !s[1..].chars().nth(1).is_some_and(|c| c == '\'')
            {
                i += 1;
                continue;
            } else if b == b'\''
                && lang == Matlab
                && i > 0
                && text[..i]
                    .ends_with(|c: char| c.is_alphanumeric() || matches!(c, ']' | ')' | '}' | '.'))
            {
                emit(i..i + 1, Operator);
                i += 1;
                continue;
            } else if matches!(b, b'"' | b'\'' | b'`') {
                let (len, closed) = quoted(&s[1..], b, matches!(lang, Sql | Matlab | Fortran));
                let stop = i + 1 + len;
                let key = matches!(lang, Json | Yaml | Toml)
                    && text[stop..].trim_start().starts_with([':', '=']);
                emit(i..stop, if key { Name } else { Ink::String });
                if !closed && lang == Sql && b == b'\'' {
                    state = SQL_STRING;
                }
                i = stop;
                continue;
            } else if b.is_ascii_digit() {
                let len = number_len(s);
                emit(i..i + len, Number);
                i += len;
                continue;
            } else if b == b'#' && matches!(lang, C | Cpp | CSharp | Rust) {
                let len = s
                    .find(|c: char| c.is_whitespace() || c == '(')
                    .unwrap_or(s.len());
                emit(i..i + len, Name);
                i += len;
                continue;
            } else {
                let ch = s.chars().next().unwrap();
                let dash = matches!(lang, Powershell | Css | Slint | Toml | Yaml | Xml | Html);
                if ch.is_alphabetic()
                    || ch == '_'
                    || (b == b'$' && matches!(lang, Bash | Php | Powershell | Js | Ts))
                {
                    let end = s[ch.len_utf8()..]
                        .find(|c: char| !(c.is_alphanumeric() || c == '_' || (dash && c == '-')))
                        .map_or(text.len(), |n| i + ch.len_utf8() + n);
                    if PAINT {
                        let prev = i.checked_sub(1).map(|p| text.as_bytes()[p]);
                        let color = if markup {
                            Some(Name)
                        } else {
                            lang.classify(&text[i..end], &text[end..], prev)
                        };
                        if let Some(color) = color {
                            emit(i..end, color);
                        }
                    }
                    i = end;
                } else {
                    if "+-*/%=!<>|&^?:@".contains(ch) {
                        let len = match s.as_bytes() {
                            [
                                b'=' | b'!' | b'<' | b'>' | b'+' | b'-' | b'*' | b'/',
                                b'=',
                                ..,
                            ]
                            | [b'-' | b'=', b'>', ..]
                            | [b':', b':', ..]
                            | [b'*', b'*', ..]
                            | [b'&', b'&', ..]
                            | [b'|', b'|', ..] => 2,
                            _ => 1,
                        };
                        emit(i..i + len, Operator);
                        i += len;
                    } else {
                        i += ch.len_utf8();
                    }
                }
                continue;
            }
        }
        let (marker, color) = match state {
            BLOCK => ("*/", Comment),
            XML_COMMENT => ("-->", Comment),
            LUA_COMMENT => ("]]", Comment),
            JULIA_COMMENT => ("=#", Comment),
            PS_COMMENT => ("#>", Comment),
            MATLAB_COMMENT => ("%}", Comment),
            TRIPLE_DQ => ("\"\"\"", Ink::String),
            TRIPLE_SQ => ("'''", Ink::String),
            TEMPLATE => ("`", Ink::String),
            LUA_STRING => ("]]", Ink::String),
            SQL_STRING => ("'", Ink::String),
            RUST_STRING => ("\"#", Ink::String),
            _ => return 0,
        };
        let remain = &s[skip..];
        let len = if state == TEMPLATE || state == SQL_STRING {
            let (n, ok) = quoted(remain, marker.as_bytes()[0], state == SQL_STRING);
            ok.then_some(n)
        } else {
            remain.find(marker).map(|n| n + marker.len())
        };
        let end = i + skip + len.unwrap_or(remain.len());
        emit(i..end, color);
        i = end;
        if len.is_some() {
            state = 0;
        }
    }
    state
}

pub(super) fn prepare(rows: &mut [crate::NoteBlock], info: &str, closed: bool) {
    let title: slint::SharedString = label(info).into();
    let lang = language(&title);
    let end = rows.len() - usize::from(closed);
    rows[0].code_head = true;
    rows[0].language = title.clone();
    if closed {
        rows[end].code_tail = true;
    }
    let mut state = 0;
    for row in &mut rows[1..end] {
        row.language = title.clone();
        row.lex_state = state;
        state = scan::<false>(lang, &row.raw, state, |_, _| {});
    }
}

pub(super) fn runs(text: &str, tag: &str, state: i32) -> Vec<InkRun> {
    let mut result = Vec::new();
    // Bound the cost of native caret measurement on generated/minified code.
    if text.len() > 4096 {
        return result;
    }
    scan::<true>(language(tag), text, state, |r, ink| {
        let mut offset = r.start;
        for piece in text[r].split_inclusive(char::is_whitespace) {
            if result.len() >= 128 {
                break;
            }
            let word = piece.trim_end();
            if !word.is_empty() {
                result.push(InkRun {
                    start: offset as i32,
                    end: (offset + word.len()) as i32,
                    value: word.into(),
                    letters: word.chars().count() as i32,
                    shade: -(ink as i32),
                    ..Default::default()
                });
            }
            offset += piece.len();
        }
    });
    result
}
