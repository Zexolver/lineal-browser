//! Finds the modules a module imports, without running or fully parsing it.
//!
//! An engine loads a module's dependencies the moment it compiles it, and asks for each one
//! synchronously. The network isn't synchronous, so before a module is handed to the engine its
//! dependencies are fetched ahead of time, and theirs in turn. This scanner tells us what to
//! fetch. It only has to be good at the common shapes: anything it misses is still loaded
//! (later and more slowly) when the engine asks for it.

/// The specifiers of a module's static imports (`import ... from "x"`, `import "x"`,
/// `export ... from "x"`), in source order, without duplicates.
pub fn static_imports(source: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut lexer = Lexer { src: source.as_bytes(), at: 0, regex_ok: true };
    while let Some(token) = lexer.next() {
        let specifier = match token {
            Token::Word("import") => lexer.import_clause(),
            Token::Word("export") => lexer.export_from(),
            _ => None,
        };
        if let Some(specifier) = specifier
            && !found.contains(&specifier)
        {
            found.push(specifier);
        }
    }
    found
}

#[derive(Debug, Clone, PartialEq)]
enum Token<'a> {
    Word(&'a str),
    Str(String),
    Punct(u8),
    /// A template literal, regular expression or number: nothing we look inside.
    Other,
}

struct Lexer<'a> {
    src: &'a [u8],
    at: usize,
    /// Whether a `/` here would start a regular expression rather than divide.
    regex_ok: bool,
}

impl<'a> Lexer<'a> {
    fn peek_byte(&self, ahead: usize) -> Option<u8> {
        self.src.get(self.at + ahead).copied()
    }

    fn skip_space_and_comments(&mut self) {
        loop {
            match (self.peek_byte(0), self.peek_byte(1)) {
                (Some(b' ' | b'\t' | b'\n' | b'\r'), _) => self.at += 1,
                (Some(b'/'), Some(b'/')) => {
                    while self.peek_byte(0).is_some_and(|b| b != b'\n') {
                        self.at += 1;
                    }
                }
                (Some(b'/'), Some(b'*')) => {
                    self.at += 2;
                    while self.at < self.src.len()
                        && !(self.peek_byte(0) == Some(b'*') && self.peek_byte(1) == Some(b'/'))
                    {
                        self.at += 1;
                    }
                    self.at = (self.at + 2).min(self.src.len());
                }
                // Other whitespace (no-break space, line separators) is multi-byte UTF-8.
                (Some(0xc2), Some(0xa0)) => self.at += 2,
                _ => return,
            }
        }
    }

    fn next(&mut self) -> Option<Token<'a>> {
        self.skip_space_and_comments();
        let start = self.at;
        let b = self.peek_byte(0)?;
        let token = match b {
            b'"' | b'\'' => Token::Str(self.string(b)),
            b'`' => {
                self.template();
                Token::Other
            }
            b'/' if self.regex_ok => {
                self.regex();
                Token::Other
            }
            b if b.is_ascii_alphabetic() || b == b'_' || b == b'$' || b >= 0x80 => {
                while self
                    .peek_byte(0)
                    .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80)
                {
                    self.at += 1;
                }
                Token::Word(std::str::from_utf8(&self.src[start..self.at]).unwrap_or(""))
            }
            b if b.is_ascii_digit() => {
                while self.peek_byte(0).is_some_and(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_') {
                    self.at += 1;
                }
                Token::Other
            }
            b => {
                self.at += 1;
                Token::Punct(b)
            }
        };
        // After a value, `/` divides; after an operator or keyword, it starts a regex.
        self.regex_ok = match &token {
            Token::Word(w) => matches!(
                *w,
                "return"
                    | "typeof"
                    | "instanceof"
                    | "in"
                    | "of"
                    | "new"
                    | "delete"
                    | "void"
                    | "throw"
                    | "case"
                    | "do"
                    | "else"
                    | "yield"
                    | "await"
            ),
            Token::Str(_) | Token::Other => false,
            Token::Punct(p) => !matches!(p, b')' | b']'),
        };
        Some(token)
    }

    /// A quoted string, with escapes resolved as far as specifiers need (they rarely have any).
    fn string(&mut self, quote: u8) -> String {
        self.at += 1;
        let mut out = Vec::new();
        while let Some(b) = self.peek_byte(0) {
            self.at += 1;
            match b {
                b if b == quote => break,
                b'\\' => {
                    if let Some(next) = self.peek_byte(0) {
                        self.at += 1;
                        out.push(next);
                    }
                }
                b'\n' => break, // unterminated
                b => out.push(b),
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn template(&mut self) {
        self.at += 1;
        while let Some(b) = self.peek_byte(0) {
            self.at += 1;
            match b {
                b'`' => return,
                b'\\' => self.at += 1,
                b'$' if self.peek_byte(0) == Some(b'{') => {
                    // `${ ... }`: ordinary code until the matching brace.
                    self.at += 1;
                    let mut depth = 1;
                    self.regex_ok = true;
                    while depth > 0 {
                        match self.next() {
                            Some(Token::Punct(b'{')) => depth += 1,
                            Some(Token::Punct(b'}')) => depth -= 1,
                            Some(_) => {}
                            None => return,
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn regex(&mut self) {
        self.at += 1;
        let mut in_class = false;
        while let Some(b) = self.peek_byte(0) {
            self.at += 1;
            match b {
                b'\\' => self.at += 1,
                b'[' => in_class = true,
                b']' => in_class = false,
                b'/' if !in_class => break,
                b'\n' => return, // not a regex after all; carry on from here
                _ => {}
            }
        }
        while self.peek_byte(0).is_some_and(|b| b.is_ascii_alphabetic()) {
            self.at += 1; // flags
        }
    }

    /// After `import`: the specifier, unless this is `import(...)` or `import.meta`.
    fn import_clause(&mut self) -> Option<String> {
        loop {
            match self.next()? {
                Token::Str(s) => return Some(s),
                // `import(` is dynamic and `import.` is `import.meta`: not static imports.
                Token::Punct(b'(' | b'.') => return None,
                Token::Punct(b'{') => self.skip_braces()?,
                Token::Punct(b',' | b'*') | Token::Word(_) => {}
                _ => return None,
            }
        }
    }

    /// After `export`: the specifier of `export * from "x"` / `export { a } from "x"`.
    fn export_from(&mut self) -> Option<String> {
        match self.next()? {
            Token::Punct(b'*') => {}
            Token::Punct(b'{') => self.skip_braces()?,
            _ => return None, // `export const ...`, `export default ...`, `export function ...`
        }
        loop {
            match self.next()? {
                Token::Word("from") => {
                    return match self.next()? {
                        Token::Str(s) => Some(s),
                        _ => None,
                    };
                }
                // `export * as name from`
                Token::Word(_) | Token::Str(_) => {}
                _ => return None, // `export { a };` with no `from`
            }
        }
    }

    fn skip_braces(&mut self) -> Option<()> {
        loop {
            match self.next()? {
                Token::Punct(b'}') => return Some(()),
                Token::Punct(b'{') => return None, // not an import list
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::static_imports;

    #[test]
    fn the_shapes_of_static_imports() {
        let source = r#"
            import a from "./a.js";
            import * as ns from './ns.js';
            import { b, c as d } from "./named.js";
            import e, { f } from "./mixed.js";
            import g, * as h from "./both.js";
            import "./side-effect.js";
            import{x}from"./minified.js";import y from"./minified2.js";
            export * from "./star.js";
            export * as all from "./star-as.js";
            export { p, q as r } from "./reexport.js";
            import json from "./data.json" with { type: "json" };
        "#;
        assert_eq!(
            static_imports(source),
            [
                "./a.js",
                "./ns.js",
                "./named.js",
                "./mixed.js",
                "./both.js",
                "./side-effect.js",
                "./minified.js",
                "./minified2.js",
                "./star.js",
                "./star-as.js",
                "./reexport.js",
                "./data.json"
            ]
        );
    }

    #[test]
    fn things_that_are_not_static_imports() {
        let source = r#"
            const lazy = import("./dynamic.js");
            console.log(import.meta.url);
            export const x = 1; export default function () {} export { x as y };
            const s = "import z from './in-string.js'";
            const t = `import z from "./in-template.js" ${ 'import "./nested.js"' }`;
            // import c from "./in-line-comment.js";
            /* import d from "./in-block-comment.js"; */
            const re = /import "\/in-regex.js"/g, div = a / b / c;
            obj.import("./method.js"); const from = "./not-a-specifier.js";
            export class A { static from = "./field.js" }
        "#;
        assert_eq!(static_imports(source), Vec::<String>::new());
    }

    #[test]
    fn imports_survive_surrounding_noise() {
        let source = "const r=/[/\"]/.test(x)?1:2;import a from\"./after-regex.js\";var q=x/2;import b from'./after-division.js';\
                      `t${ {a:1}.a }`;import\"./after-template.js\";/**/import/*c*/c/*c*/from/*c*/\"./commented.js\";\
                      import a2 from \"./after-regex.js\";";
        assert_eq!(
            static_imports(source),
            ["./after-regex.js", "./after-division.js", "./after-template.js", "./commented.js"]
        );
    }

    #[test]
    fn broken_input_does_not_hang_or_panic() {
        for source in [
            "import",
            "import {",
            "import { a",
            "export {",
            "export * from",
            "`${",
            "/unterminated",
            "'open",
            "import a from",
            "é import 'x'",
        ] {
            let _ = static_imports(source);
        }
        assert_eq!(static_imports("é; import 'x'"), ["x"]);
    }
}
